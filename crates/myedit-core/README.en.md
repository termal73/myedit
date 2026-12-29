# myedit-core

[Español](README.md) · **English**

Text engine of **My Edit**, an editor for Windows designed to open and edit
huge files (several GB, more than 100 M lines) instantly.
This crate has no interface: the UI (`app`, egui) is written separately against
the public API of `Document`.

## Overview

```
 file on disk ──mmap (read-only)──► Original ──┐
                                    + index    │
 inserted text ──────────► "add" blocks ───────┼──► piece tree (persistent B-tree)
                                               │        │
                                               │        ├─► reads by line / bytes
                                               │        ├─► windowed search
                                               │        ├─► undo/redo (roots)
                                               │        └─► streaming save
```

| Module        | Responsibility |
|---------------|----------------|
| `source.rs`   | Opens the file with the right sharing mode and maps it into memory (`memmap2`). Its own temporary files. |
| `direct.rs`   | Unbuffered (uncached) reads for bulk scans of files larger than RAM, aligned buffers and the `ReadMode` policy. |
| `index.rs`    | Sparse line index, built in parallel and published progressively. |
| `tree.rs`     | Compact pieces (16 B), summary (bytes + line breaks) and persistent B-tree with path copying. |
| `view.rs`     | Read-only queries: line↔offset, line ranges, display segments, chunk iteration. |
| `encoding.rs` | Encoding detection, transcoding to UTF-8 and re-encoding on save. |
| `search.rs`   | Literal and regex search, forwards and backwards, with parallel windows for distant matches; whole word. |
| `fastscan.rs` | SIMD primitives: ASCII case-insensitive literal, line-ending counting, word boundaries. |
| `find_all.rs` | Parallel "find all" by chunks with an ordered merge: results in file order while searching, with line number and preview; compact storage (8–12 bytes per match). |
| `document.rs` | `Document`: editing, undo, saving, integration of background jobs. |
| `change_log.rs` | Bounded log of changes (byte spans + line shifts) read by `changed_since`, `edits_since`, `map_offsets_since` and `line_changes_since`; multi-cursor batches, undo/redo and bulk/unknown changes (replace all, reload) are recorded. |

## 1. Storage: mmap + piece table

* The original file is opened **read-only** and mapped in full
  (`memmap2::Mmap`; on x64 the system pages on demand, so opening 2 GB
  takes ~2 ms).
* Edits never touch the map: new text is appended to an *append-only* buffer
  ("add") and the document is a sequence of **pieces**
  `(buffer, start, length)`.
* The current add buffer is a growing `Vec<u8>`; when a snapshot is needed
  (saving, background search) it is **frozen** into an immutable `Arc<Vec<u8>>`
  (without copying it) and another one is started. The same happens when it
  reaches 4 MiB, so typing never reallocates a huge buffer. This makes
  snapshots `Send + Sync` without `unsafe` or locks.
* Each piece takes **16 bytes**: buffer id (24 bits) + offset (40 bits), a
  32-bit length, and line breaks + 3 flags in another 32 (pieces of the
  original are at most 256 MiB long; files of up to 1 TB).
* Pieces live in a **persistent B-tree** (`Arc<Node>`): leaves with up to
  64 contiguous pieces in an array and internal nodes with up to 32 children,
  each with the `Summary` of its subtree: bytes, number of line breaks, whether
  it starts with `\n`, whether it ends with `\r`, and how many pieces are still
  unindexed. The summary is a monoid: concatenating `…\r` + `\n…` subtracts one
  break, so a CRLF split between two pieces counts only once.
* Insert, delete, offset→line and line→offset are **O(log n)** in the number of
  pieces, and the depth is 4-5 levels even with 60 M pieces.
* Mutation with `Arc::make_mut`: a node that is not shared is modified in place;
  if a snapshot or the undo history shares it, only the path is copied
  (copy-on-write). Cloning a tree is O(1).
* Typing consecutive characters does not create one piece per key: if the
  previous piece ends exactly where the new text starts in the add buffer, it is
  **extended** (up to 64 KiB per piece, so that scans within a piece stay cheap).

### Files larger than RAM: uncached reads

Scanning a mapped file brings every page into the process *working set* and the
system cache. With a file larger than RAM (16 GB on a 16 GB machine) that evicts
the other programs, and it also reads at page-fault speed (~1–2 GB/s, far below
an NVMe drive). That is why **bulk scans** (line index, distant find
next/previous, find all, the replace-all plan, saving, JSON analysis and
filters) read the original file with **unbuffered** `ReadFile`
(`FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED`, a second handle obtained with
`ReOpenFile`, same sharing mode) into 4 KiB-aligned buffers owned by each
thread:

* nothing goes through the cache or the map, so the process memory stays bounded
  (8–16 MB buffers per thread) and the system's available memory does not
  collapse;
* each read is a single 8–16 MB request and parallel scans have one in flight
  per thread, which saturates the disk (splitting each read into several
  concurrent requests turned out to be slower);
* reads under 2 MB (painting, cursor, previews, index queries) still use the
  map: they only touch the visible pages;
* if an unbuffered read fails (e.g. sectors larger than 4 KiB), that read and
  the following ones fall back to the map.

The policy (`OpenOptions::read_mode`, the app's "Lectura de archivos grandes"
(large file reading) setting) is `Auto` by default: uncached if the file takes up at
least 40 % of physical RAM or 60 % of the RAM available when it is opened (and is
≥ 256 MB); otherwise, cached reads, so that repeated searches over a file that
fits in RAM run at memory speed. `Cached` and `Uncached` force each mode.
Files that another process has open for writing always use the map (an unbuffered
read would not see its writes that are still in the cache).

The file is still mapped in full for random access: on x64 the mapping only
reserves address space, and only the pages that are read are resident. Sliding
views of 64–128 MB (as in EmEditor) are not used: the whole read API lends
`&[u8]` from the map with the lifetime of the snapshot, and with bulk scans
outside the map the remaining *working set* (visited screens) is small (≈20 MB
after 300 random jumps in 16 GB).

## 2. Line index

* Terminators: `\n`, `\r\n` and lone `\r`. Lines are numbered from 0; a file
  that ends with a break has an empty last line.
* Two checkpoint tables:
  * `(line, offset)` every 1,024 lines (≈16 MB for 10⁹ lines);
  * `L(end of block)` every 64 KiB, which bounds the scan when lines are huge
    (a 2 GB file with a single line).
* Any query does a binary search and a `memchr` (SIMD) scan of at most
  `min(1,024 lines, 64 KiB)`.
* **Construction**:
  1. `open()` indexes the first MiB synchronously → the first screen is ready
     when it returns (≈2 ms).
  2. The rest is split into 4 MiB segments processed by a pool of threads with
     `std::thread::scope` (one per core, 8 at most; `rayon` is not needed).
     Each segment counts lines with relative numbers; the coordinating thread
     merges them **in order** with a prefix sum and publishes every 32 MiB.
  3. CRLFs split between blocks or segments are resolved because each scan can
     look at the next byte of the map.
* While indexing, `line_count()` returns `known` (lines whose start is already
  known), `complete = false` and `estimated` (extrapolated from bytes) to size
  the scroll bar. Pieces that point to areas not yet indexed are marked as
  incomplete, and `poll()` recalculates them.
* You can edit while indexing is in progress (even in the unindexed area); line
  numbers after the first incomplete piece are not exposed until the index is
  finished.

## 3. Encodings

Internally the document is **always UTF-8**:

1. **BOM**: UTF-8 / UTF-16 LE / UTF-16 BE.
2. UTF-16 without a BOM, if the pattern of alternating null bytes is unambiguous.
3. UTF-8 validity over a **512 KiB** sample (a sequence truncated at the end of
   the sample is still UTF-8).
4. If it is not UTF-8: **`chardetng`** (Firefox's detector) → Windows-1252,
   Shift_JIS, GBK, windows-1251, ISO-8859-x… (`Encoding::Other(&encoding_rs::Encoding)`).

* UTF-8 files are mapped as they are (no conversion). Invalid sequences are shown
  as U+FFFD but are saved byte for byte if they are not edited.
* UTF-16 and legacy encodings are **transcoded to UTF-8 once**:
  * up to 16 MiB (`INLINE_TRANSCODE_LIMIT`), in memory and synchronously;
  * above that, a background thread writes a UTF-8 temporary file in `%TEMP%`
    (with progress, `LoadState::Transcoding`), which is then mapped and indexed.
    During the conversion the document is empty and read-only
    (`EditError::NotReady`). The temporary file is deleted when the document is
    closed.
* On save, text is **re-encoded to the original encoding** and the BOM is kept.
  Characters that cannot be represented (e.g. `日` in Windows-1252) are written
  as `?` and reported in `SaveReport::unmappable_chars`.
* **Line endings are preserved byte for byte**. `line_ending()` returns the
  dominant style and `newline()` the text the UI must insert when Enter is
  pressed.

## 4. Read API for the UI

```rust
let mut doc = Document::open(r"C:\logs\huge.log")?;
// every frame:
for ev in doc.poll() { /* DocEvent::IndexProgress, Saved, ... → repaint */ }
let lc = doc.line_count();               // LineCount { known, complete, estimated }
let text = doc.line(n);                  // Option<Cow<str>>, 1 MiB max.
let chunk = doc.line_slice(n, col, 4096); // window into a giant line
```

* `line(n)` returns a `Cow` **borrowed** from the map when the line is valid
  UTF-8 within a single piece; it is truncated to `MAX_LINE_FETCH` (1 MiB).
* `line_slice(n, col_start, max_bytes)` lets you walk through a 2 GB line.
* **Display segments** for very long lines: `display_segment_count(n)` and
  `display_segment(n, k)` cut the line into virtual chunks of
  `DISPLAY_SEGMENT_BYTES` (32 KiB, adjusted to UTF-8 boundaries). They exist only
  in the view: they are not inserted into the text or written on save, and
  concatenated they reproduce the exact line.
* `offset_of_line`, `line_of_offset`, `line_range`, `line_len`, `byte_len`,
  `bytes(range)`, `text(range)`, `chunks(range)` (copy-free iteration).

## 5. Editing and undo

* `insert(offset, &str)`, `delete(range)`, `replace(range, &str)`.
  Offsets must fall on UTF-8 character boundaries (`EditError::NotCharBoundary`).
* **Undo/redo** stores versions of the tree (its root), which share every
  unmodified node: undoing or redoing is an O(1) root swap, even after replacing
  30 M matches.
* Grouping: continuous typing is merged into a single step
  (`break_undo_coalescing()` ends the run), and `begin_undo_group()` /
  `end_undo_group()` group explicitly. "Replace all" is a single step.
* **Batch edits** (multiple cursors / column selection):
  `apply_edits(&[(range, text)])` atomically applies sorted, non-overlapping
  ranges (offsets as they were before the batch) as **a single** undo step. Up to
  64 edits (or few relative to the number of pieces) are applied one by one
  within a group; large batches are spliced into a new tree in one
  O(pieces + edits) pass and stored as a version swap: undo and redo are still
  O(1) with thousands of cursors.
* `is_dirty()` compares with the mark of the last save.
* **Undo memory limit**: `DEFAULT_UNDO_LIMIT` = 200 MB, configurable with
  `set_undo_limit()`. Each step counts only the memory that it alone keeps alive:
  the inserted text, the nodes copied by its edits (path copying) and the pieces
  it removed. When the limit is exceeded, redo steps are discarded first and then
  the **oldest** undo steps (until usage drops to 75 %; the last step is always
  kept, even if it exceeds the limit on its own); `poll()` emits
  `DocEvent::UndoTrimmed { dropped }`. Old add and original blocks that nothing
  references any more are freed. If the saved state is no longer reachable, the
  document stays "dirty".
* **Undo disk limit**: the output of huge transformations is spilled to temporary
  files `%TEMP%\.myedit-{pid}-{n}.tmp`; their bytes are charged to the step that
  created them against `DEFAULT_UNDO_DISK_LIMIT` = 8 GB (`set_undo_disk_limit()`),
  with the same rules as the memory limit. Temporary files that nothing references
  any more are deleted when the history is trimmed, when redo steps are discarded
  (editing after undoing), with `clear_undo()` and after the remapping that
  follows a save.
* **Leftovers from a forced exit**: at startup, the app deletes in the background
  (`remove_stale_temp_files()`) the `.myedit-{pid}-{n}.tmp` files in the temporary
  folder whose process no longer exists; never those of a live process (nor when
  that cannot be determined).

## 6. Search

* `SearchQuery::plain(..)` / `SearchQuery::regex(..)` (+ `.case_insensitive()`) →
  `compile()` → `Matcher` (`Send + Sync`, reusable).
* Case-sensitive literal: `memchr::memmem` (SIMD, ~17 GB/s). Case-insensitive
  literal and regex: the `regex` crate over bytes, in multi-line mode and with
  CRLF (`^`/`$` per line).
* The document is scanned in overlapping **8 MiB windows** (`pattern length − 1`
  for literals, 64 KiB for regex), and each match is accepted only by the window
  in whose non-overlapping part it starts: there are no duplicates or losses at
  window or piece boundaries. If the document has not been edited, the window is
  read directly from the map without copying.
* `find_next(&m, from)`, `find_prev(&m, before)`.
* `find_all(&m, Some(MAX_HIGHLIGHT_MATCHES))`: a background thread over a
  snapshot, with cancellation (`Arc<AtomicBool>`), progress and results through a
  channel. It delivers at most `report_limit` ranges (10,000 for highlighting) but
  **keeps counting** to the end (`found()`).
* `replace_all(&m, "text")` (regex supports `$1`, `${name}`) builds a new set of
  pieces in O(pieces + matches); literal replacement text is added once to the add
  buffer and all matches share it. Matches are not stored in any list: the scan
  feeds a builder that fills B-tree leaves bottom-up (each unchanged stretch of the
  original is a single piece). 30.7 M replacements over 2 GB: ~1 GB of pieces.
  `Snapshot::plan_replace_all_tracked` reports the phase (`ReplacePhase::Searching`
  with bytes scanned → `Applying` → `Done`).
  `replace_ranges(&ranges, "text")` replaces ranges that were already found.

## 7. Saving

1. An O(1) snapshot is taken and a thread writes the pieces to a temporary file
   **in the same folder** (`.<name>.<pid>-<n>.myedit.tmp`) with a 4 MiB
   `BufWriter`, re-encoding block by block. The temporary file inherits the
   hidden/system/archive attributes and the creation date of the original.
2. `sync_all()` (FlushFileBuffers).
3. `rename` over the original, with **one retry after 50 ms** if it fails with
   access denied or a sharing violation (antivirus, indexer).
4. The new file is mapped and indexed in the background; when that finishes, if
   there have been no edits in the meantime, the document switches to it
   (`DocEvent::Remapped`, a single piece again).

**The mmap of the original and Windows.** The original is opened with
`FILE_SHARE_READ | FILE_SHARE_DELETE`. With that sharing mode, `std::fs::rename`
(which on Windows 10+ uses `FileRenameInfoEx` with POSIX semantics) **can replace
the file even while it is mapped**: the name now points to the new file and our
mapping keeps reading the old bytes until we release it (verified on NTFS). That
is how the undo history survives a save. If the file system does not allow it
(FAT32/exFAT, some network shares), the fallback path applies: **all mappings** of
the original are **released** (which clears the undo history), the rename is
retried and the file is reopened. If that still fails, the document maps the
temporary file already written, so the content is not lost, and the error is
returned.

* `save()` / `save_as(path, SaveOptions)` run in the background (progress with
  `save_progress()`, completion with `DocEvent::Saved`/`SaveFailed`);
  `save_blocking()` and `save_as_blocking()` save synchronously. You can keep
  editing during a save.
* `SaveOptions { encoding, bom }` lets you convert when saving as.
* ACLs are not copied: the new file inherits those of the folder.

## 8. External changes

* The original is opened **without** write sharing: other processes can read,
  rename or delete it, but not modify it while it is mapped, so the index and the
  view are never inconsistent.
* If another process already has it open for writing (a live log), opening it
  without write sharing would fail; in that case it is retried with write sharing
  and `shared_write()` returns `true`. In that mode, whatever the other process
  appends is not visible until `reload()`, and Windows prevents it from truncating
  the file while it is mapped.
* `check_external_change()` compares the size and modification date with those at
  the time of opening/saving (it also detects whether another program replaced the
  file through a rename); `reload()` discards the changes and opens it again.

## Concurrency

`Document`, `Snapshot` and `Matcher` are `Send + Sync`. Read methods use `&self`;
long jobs (index, transcoding, saving, find all) run in their own threads and are
integrated with `poll()`, which is cheap and meant to be called once per frame.

## Performance

Measured with `cargo run --release -p myedit-core --example bench_open -- --save`
(generated 2 GiB file, 37.9 M lines, in the OS cache; Windows 11):

| Operation | Time |
|---|---|
| `Document::open()` | 0.7–0.9 ms |
| First screen (open + 60 lines) | 0.8–0.9 ms (18,588 lines already known, ~38 M estimated) |
| Full index (parallel, 8 threads) | 180–186 ms (≈11.5–12 GB/s); previously sequential: 0.95 s |
| Random `line(n)` | 4.5 µs |
| Random `line_of_offset` | 1.35 µs |
| Insert at a random line (10,000 edits) | 11 µs/edit; `line(n)` afterwards: 7 µs |
| Undo 10,000 steps | 8 ms |
| Literal `find_next`, whole file | 137–153 ms (14–15.6 GB/s) |
| Case-insensitive `find_next` | 214 ms (10 GB/s) |
| Regex `find_all` `^\d{5}77777 ` | 147 ms (14.6 GB/s, 379 matches) |
| Frequent literal `find_all` | 405 ms (348,966 matches, 10,000 delivered) |
| `save_as` 2 GiB (blocking, includes fsync) | 1.0–1.4 s (1.5–2.2 GB/s) |

When the file is not in the cache, the index is limited by disk speed.

File larger than RAM (`--example bench_huge`; a 15.65 GiB JSON with 677 M lines,
16 GB of RAM, NVMe Crucial P5 Plus with a measured ceiling of 4.2–5.5 GB/s for
unbuffered reads):

| Operation | v0.2.0 (mmap) | uncached reads |
|---|---|---|
| Full index | 10.9 s (1.5 GB/s) | 3.7 s (4.5 GB/s) |
| `find_next` with no matches | 5.7 s | 4.3 s (3.9 GB/s) |
| Literal / regex `find_all` | 5.2–6.2 s | 3.7 s (4.5 GB/s) |
| Maximum process *working set* | 12.6 GB | 0.27 GB |
| System available memory (minimum) | ~0 MB | ~9.9 GB (unchanged) |

## Known limitations

* Regex matches longer than 64 KiB that cross a window boundary may be lost or
  truncated. `find_prev` with regex uses forward iteration within each window.
* UTF-16 files and legacy encodings larger than 16 MiB go through a full
  conversion before they can be shown (with progress).
* The text of add blocks is freed in whole blocks: a block is only freed when no
  piece of the document or the history references it.
* ISO-2022-JP and other 7-bit encodings are valid UTF-8 and are detected as
  UTF-8; they have to be forced with `OpenOptions { encoding: Some(..) }`.
* Binary files are not detected (they are opened as UTF-8/Windows-1252 and saved
  intact if they are not edited).
* The file's ACLs are not preserved on save.
