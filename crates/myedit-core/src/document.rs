//! The [`Document`]: piece table + line index + undo + background jobs.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::SystemTime;

use crate::change_log::{Change, ChangeLog, EditSpan};
use crate::direct::{memory_status, wants_direct, AlignedBuf, DirectWriter, ReadMode};
use crate::encoding::{
    detect, detect_forced, encode_stream, transcode_to_utf8, Detected, Encoding, LineEnding,
    Transcoder, INLINE_TRANSCODE_LIMIT,
};
use crate::index::{IndexMode, IndexParams, Original};
use crate::lines::LineDelta;
use crate::search::{self, scan_forward_windows, FindAll, Found, Matcher};
use crate::source::{
    copy_in_place, identify, identify_file, needs_local_copy, open_shared, preserve_created,
    preserved_attributes, rename_with_retry, replace_blocker, resolve_save_target, FileIdent,
    Source, TempFile,
};
use crate::tree::{Buf, Bufs, Piece, Splicer, Tree, MAX_ADD_PIECE, MAX_OFFSET, MAX_PIECE};
use crate::view::{lossy, Chunks, LineCount, Scratch, View};

#[path = "recovery.rs"]
mod recovery;
pub use recovery::{rebuild_from_delta, DeltaSeg, EditDelta, UndoKind, UndoStepInfo};

/// Default cap on undo history memory (see [`Document::set_undo_limit`]).
pub const DEFAULT_UNDO_LIMIT: u64 = 200 << 20;

/// Default cap on the temp-file (spill) bytes charged to undo history (see
/// [`Document::set_undo_disk_limit`]).
pub const DEFAULT_UNDO_DISK_LIMIT: u64 = 8 << 30;

/// The growing add buffer is frozen into the buffer table once it reaches
/// this size, so typing never reallocates (copies) a huge buffer and
/// freezing never copies more than this.
const ADD_CHUNK: usize = 4 << 20;

/// "Replace all" with regex expansions writes the replacement text into
/// blocks of this size (no giant reallocations).
const REPLACE_BLOCK: usize = 16 << 20;

/// [`Document::line`] returns at most this many bytes of a line; use
/// [`Document::line_slice`] to window through longer lines.
pub const MAX_LINE_FETCH: u64 = 1 << 20;

/// Options for [`Document::open_with`].
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    /// Force an encoding instead of detecting it.
    pub encoding: Option<Encoding>,
    /// Read the file into memory / a local temp copy instead of mapping it,
    /// as is done automatically for network and removable volumes.
    pub force_local_copy: bool,
    /// How bulk passes (indexing, search, replace, save, JSON scans) read
    /// the file: unbuffered for files that do not fit in RAM by default.
    pub read_mode: ReadMode,
    /// Raw bytes: no encoding detection, no BOM stripping, no transcoding
    /// (the content is the file's bytes, shown as UTF-8 where valid). For
    /// binary files and the hex view; saving writes the bytes back as is.
    pub binary: bool,
}

/// Files on network/removable volumes below this size are read into memory;
/// larger ones are copied to a local temp file in the background.
pub const LOCAL_MEMORY_LIMIT: u64 = 64 << 20;

/// Options for saving. `None` keeps the document's current setting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveOptions {
    pub encoding: Option<Encoding>,
    pub bom: Option<bool>,
    /// Save even though the file the document reads from was truncated or
    /// rewritten by another program ([`SaveConflict::SourceDamaged`]): what
    /// is in memory is written, vanished parts as NUL bytes.
    pub allow_damaged: bool,
    /// Overwrite the document's own file even though it changed on disk
    /// since it was opened or saved ([`SaveConflict::ExternalChange`]).
    pub overwrite_changed: bool,
    /// How an existing file is replaced.
    pub method: SaveMethod,
    /// Copy the existing file here first (in the save's background thread,
    /// before it is replaced). A failed copy does not stop the save; it is
    /// reported in [`SaveReport::backup_error`].
    pub backup: Option<PathBuf>,
}

/// How a save replaces an existing file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SaveMethod {
    /// Atomically (temp file + rename); stops with a [`SaveConflict`] when
    /// that would break hard links or cannot work for this file.
    #[default]
    Auto,
    /// Atomically, even if the file has other hard links (they keep the
    /// old content).
    Replace,
    /// Writes the content directly into the existing file: its hard links,
    /// owner, permissions and attributes stay, and it works for files that
    /// cannot be replaced (bind mounts, folders without write permission).
    /// Not atomic: a failure half-way leaves the file incomplete.
    InPlace,
}

/// A save that needs the user's decision; nothing was written. Carried
/// by the `io::Error` of a refused save ([`SaveConflict::of`]) and by
/// [`DocEvent::SaveConflict`]. Retry with the matching [`SaveOptions`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveConflict {
    /// The file the document reads from shrank or was rewritten by another
    /// program: part of the content would be saved as NUL bytes
    /// ([`SaveOptions::allow_damaged`]; better: reload or "Guardar como").
    SourceDamaged,
    /// The file changed on disk since it was opened or saved; saving would
    /// discard that change ([`SaveOptions::overwrite_changed`]).
    ExternalChange,
    /// The file has this many hard links: replacing it breaks them
    /// ([`SaveMethod::Replace`]), writing in place keeps them
    /// ([`SaveMethod::InPlace`]).
    HardLinks(u64),
    /// The file cannot be replaced (the reason), but it can be written in
    /// place ([`SaveMethod::InPlace`]).
    NeedsInPlace(String),
}

impl SaveConflict {
    /// The conflict behind a save error, if that is what it is.
    pub fn of(e: &io::Error) -> Option<&SaveConflict> {
        e.get_ref().and_then(|x| x.downcast_ref::<SaveConflict>())
    }

    fn into_error(self) -> io::Error {
        io::Error::other(self)
    }
}

impl fmt::Display for SaveConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveConflict::SourceDamaged => f.write_str(
                "El archivo cambió en disco / se truncó: parte del contenido ya no se puede leer y se guardaría como bytes nulos (se perderían datos). Recarga o usa «Guardar como»",
            ),
            SaveConflict::ExternalChange => f.write_str(
                "El archivo cambió en disco desde que se abrió: si lo guardas se perderán esos cambios. Recarga o usa «Guardar como»",
            ),
            SaveConflict::HardLinks(n) => write!(
                f,
                "Este archivo tiene {n} enlaces duros: ¿guardar en el sitio (mantiene los enlaces; se perderá el historial de deshacer) o reemplazar (rompe los enlaces)?"
            ),
            SaveConflict::NeedsInPlace(why) => write!(
                f,
                "{why}. Se puede escribir directamente en el archivo (no es atómico: si falla a medias, el archivo quedaría incompleto; se perderá el historial de deshacer)"
            ),
        }
    }
}

impl std::error::Error for SaveConflict {}

/// Result of a successful save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveReport {
    pub path: PathBuf,
    pub bytes_written: u64,
    pub encoding: Encoding,
    /// Characters not representable in the target encoding, written as `?`.
    pub unmappable_chars: u64,
    /// The backup copy asked for with [`SaveOptions::backup`] failed.
    pub backup_error: Option<String>,
}

/// An in-place save about to overwrite `target` with the content staged
/// in `staged` (encoded in `encoding`, with a BOM if `bom`). See
/// [`Document::set_staged_save_hook`].
#[derive(Clone, Debug)]
pub struct StagedSave {
    pub staged: PathBuf,
    pub target: PathBuf,
    pub encoding: Encoding,
    pub bom: bool,
    pub line_ending: LineEnding,
}

/// Called before an in-place save starts overwriting its file; an error
/// cancels the save (nothing is overwritten).
pub type StagedSaveHook = Box<dyn FnMut(&StagedSave) -> io::Result<()> + Send + Sync>;

/// Loading status, for progress UI.
#[derive(Clone, Debug, PartialEq)]
pub enum LoadState {
    /// A file on a network/removable volume is being copied to a local temp
    /// file; the document is empty and read-only until [`DocEvent::Loaded`].
    Copying {
        progress: f32,
    },
    /// A non-UTF-8 file is being converted to UTF-8 in the background; the
    /// document is empty and read-only until [`DocEvent::Loaded`].
    Transcoding {
        progress: f32,
    },
    /// Content is available; the line count is still growing.
    Indexing {
        progress: f32,
    },
    Ready,
    Failed(String),
}

/// Something that changed during [`Document::poll`].
#[derive(Clone, Debug, PartialEq)]
pub enum DocEvent {
    /// Background transcoding finished; content is now available.
    Loaded,
    LoadFailed(String),
    /// More lines are known (redraw scrollbars / line count).
    IndexProgress,
    /// The line index is complete.
    IndexComplete,
    /// A background save finished.
    Saved(SaveReport),
    SaveFailed(String),
    /// A background save stopped before replacing anything because it
    /// needs the user's decision; retry with `options` adjusted.
    SaveConflict {
        target: PathBuf,
        options: SaveOptions,
        conflict: SaveConflict,
    },
    /// After a save the document switched to mapping the newly written file
    /// (content unchanged; offsets stay valid).
    Remapped,
    /// The undo history exceeded the undo memory limit and its `dropped`
    /// oldest steps were discarded (they can no longer be undone).
    UndoTrimmed {
        dropped: u64,
    },
}

/// Why an edit was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditError {
    /// Offset or range beyond the end of the document.
    OutOfBounds,
    /// Offset falls inside a UTF-8 multi-byte sequence.
    NotCharBoundary,
    /// The document is still being transcoded.
    NotReady,
    /// Ranges passed to `replace_ranges` are unsorted or overlap.
    InvalidRanges,
    /// A [`ReplacePlan`] was computed for an older version of the document.
    Stale,
    /// The edit (or the undo / redo step) would change bytes outside the
    /// document's editable range ([`Document::set_editable_range`]: the
    /// narrowed region).
    OutsideEditable,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            EditError::OutOfBounds => "offset out of bounds",
            EditError::NotCharBoundary => "offset is not on a UTF-8 character boundary",
            EditError::NotReady => "document is still loading",
            EditError::InvalidRanges => "ranges must be sorted and non-overlapping",
            EditError::Stale => "the document changed since the replacement was planned",
            EditError::OutsideEditable => "the edit falls outside the editable range",
        })
    }
}

impl std::error::Error for EditError {}

type Slot<T> = Arc<Mutex<Option<T>>>;

fn take_slot<T>(s: &Slot<T>) -> Option<T> {
    s.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn put_slot<T>(s: &Slot<T>, v: T) {
    *s.lock().unwrap_or_else(|e| e.into_inner()) = Some(v);
}

/// Where a background load gets its bytes from.
enum LoadInput {
    /// Already readable (mapped or in memory); only needs transcoding.
    Ready(Source),
    /// A file on a network/removable volume, first copied to a local temp
    /// file (never mapped in place).
    Copy { file: fs::File, len: u64 },
}

/// Runs `f` with a writer to the (empty) temp file `tmp`: unbuffered when
/// `unbuffered` is set (big files: nothing is left in the system cache),
/// falling back to cached writes if unbuffered I/O cannot be used.
fn write_temp_with<R>(
    tmp: &TempFile,
    unbuffered: bool,
    f: impl FnOnce(&mut dyn Write) -> io::Result<R>,
) -> io::Result<R> {
    if unbuffered {
        if let Ok(mut w) = DirectWriter::open(tmp.file()) {
            let r = f(&mut w)?;
            w.finish()?;
            return Ok(r);
        }
    }
    let mut w = CopyingWriter {
        out: tmp.file(),
        buf: Vec::with_capacity(4 << 20),
    };
    let r = f(&mut w)?;
    w.flush()?;
    Ok(r)
}

/// A buffered writer that always copies through its buffer (unlike
/// `BufWriter`, which hands big slices straight to `write(2)`). The slices
/// come from the file mapping: copying them in user space turns a page that
/// vanished under the mapping into the zeros of `sigbus_unix` (counted as
/// damage), where the kernel would fail the write with EFAULT.
struct CopyingWriter<'a> {
    out: &'a fs::File,
    buf: Vec<u8>,
}

impl Write for CopyingWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = self.buf.capacity() - self.buf.len();
        if room == 0 {
            self.flush()?;
            return self.write(data);
        }
        let n = room.min(data.len());
        self.buf.extend_from_slice(&data[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.write_all(&self.buf)?;
        self.buf.clear();
        Ok(())
    }
}

/// Copies `file` (from its start) into a new local temp file and maps it.
fn copy_to_local(
    mut file: fs::File,
    len: u64,
    params: IndexParams,
    progress: &AtomicU64,
    cancel: &AtomicBool,
) -> io::Result<Source> {
    file.seek(SeekFrom::Start(0))?;
    let mut tmp = TempFile::create_in(&std::env::temp_dir(), 0)?;
    let unbuffered = wants_direct(params.read_mode, len, memory_status());
    write_temp_with(&tmp, unbuffered, |w| {
        let mut buf = vec![0u8; 4 << 20];
        let mut done = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let n = match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            w.write_all(&buf[..n])?;
            done += n as u64;
            progress.store(done, Ordering::Relaxed);
        }
        Ok(())
    })?;
    drop(file);
    let f = tmp
        .take_file()
        .ok_or_else(|| io::Error::other("temp file closed"))?;
    let path = tmp.disarm();
    Source::map(f, Some(path.clone()), true).inspect_err(|_| {
        let _ = fs::remove_file(&path);
    })
}

/// Bytes of the source decoded per unbuffered read while transcoding.
const TRANSCODE_BLOCK: usize = 8 << 20;

struct LoadJob {
    progress: Arc<AtomicU64>,
    /// 0 = copying to a local file, 1 = transcoding / indexing.
    phase: Arc<AtomicU8>,
    copy_total: u64,
    total: u64,
    cancel: Arc<AtomicBool>,
    slot: Slot<io::Result<Arc<Original>>>,
}

impl LoadJob {
    fn spawn(input: LoadInput, det: Detected, params: IndexParams) -> LoadJob {
        let progress = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let slot: Slot<io::Result<Arc<Original>>> = Arc::new(Mutex::new(None));
        let (copy_total, total, phase0) = match &input {
            LoadInput::Ready(s) => (0, (s.bytes().len() - det.bom_len) as u64, 1),
            LoadInput::Copy { len, .. } => (*len, len.saturating_sub(det.bom_len as u64), 0),
        };
        let phase = Arc::new(AtomicU8::new(phase0));
        let (p, c, s, ph) = (
            Arc::clone(&progress),
            Arc::clone(&cancel),
            Arc::clone(&slot),
            Arc::clone(&phase),
        );
        let work = move || {
            let res = (|| {
                let source = match input {
                    LoadInput::Ready(s) => s,
                    LoadInput::Copy { file, len } => {
                        let s = copy_to_local(file, len, params, &p, &c)?;
                        p.store(0, Ordering::Relaxed);
                        ph.store(1, Ordering::Relaxed);
                        s
                    }
                };
                if det.encoding == Encoding::Utf8 {
                    return Ok(Original::new(
                        Arc::new(source.with_start(det.bom_len)),
                        params,
                        IndexMode::Background,
                    )
                    .0);
                }
                let mut tmp = TempFile::create_in(&std::env::temp_dir(), 0)?;
                let len = source.bytes().len();
                let from = det.bom_len.min(len);
                // Big files: read the source with unbuffered I/O and write
                // the UTF-8 copy the same way (neither stays in the cache).
                let uncached = wants_direct(params.read_mode, len as u64, memory_status());
                if uncached {
                    source.enable_direct();
                }
                write_temp_with(&tmp, uncached, |mut w| {
                    if !source.has_direct() {
                        let src = &source.bytes()[from..];
                        return transcode_to_utf8(src, det.encoding, &mut w, Some(&p), Some(&c));
                    }
                    let mut tr = Transcoder::new(det.encoding);
                    let mut aligned = AlignedBuf::new();
                    let mut at = from;
                    loop {
                        if c.load(Ordering::Relaxed) {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "transcoding cancelled",
                            ));
                        }
                        let n = (len - at).min(TRANSCODE_BLOCK);
                        let last = at + n == len;
                        let piece = match source.read_direct(at as u64, n, &mut aligned) {
                            Ok(b) => b,
                            Err(_) => &source.bytes()[at..at + n],
                        };
                        tr.feed(piece, last, &mut w)?;
                        at += n;
                        p.store((at - from) as u64, Ordering::Relaxed);
                        if last {
                            return Ok(());
                        }
                    }
                })?;
                drop(source);
                let file = tmp
                    .take_file()
                    .ok_or_else(|| io::Error::other("temp file closed"))?;
                let path = tmp.disarm();
                let src = match Source::map(file, Some(path.clone()), true) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = fs::remove_file(&path);
                        return Err(e);
                    }
                };
                Ok(Original::new(Arc::new(src), params, IndexMode::Background).0)
            })();
            put_slot(&s, res);
        };
        if let Err(e) = thread::Builder::new()
            .name("myedit-load".into())
            .spawn(work)
        {
            put_slot(&slot, Err(e));
        }
        LoadJob {
            progress,
            phase,
            copy_total,
            total,
            cancel,
            slot,
        }
    }
}

impl Drop for LoadJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct SaveJob {
    /// The path the user saves to (kept as the document's path).
    target: PathBuf,
    /// `target` with symbolic links resolved: the file really written.
    real: PathBuf,
    opts: SaveOptions,
    encoding: Encoding,
    bom: bool,
    version: u64,
    marker: u64,
    progress: Arc<AtomicU64>,
    total: u64,
    in_place: bool,
    background: bool,
    slot: Slot<io::Result<(TempFile, u64)>>,
    /// In-place saves: the copy into the file, once the temp file is done.
    copy: Option<CopyStage>,
    /// Error of the backup copy ([`SaveOptions::backup`]), set by the
    /// background thread.
    backup_error: Slot<String>,
}

struct CopyStage {
    slot: Slot<io::Result<u64>>,
    /// History marker / version the file will hold.
    marker: u64,
    version: u64,
    unmappable: u64,
    /// The staged content when the document does not map it (deleted
    /// once copied).
    _staged: Option<TempFile>,
}

struct PendingRemap {
    original: Arc<Original>,
    version: u64,
}

/// What tells a changed file apart: size, modification time and identity
/// (a same-size replacement within the timestamp granularity, e.g. by
/// rename, is a different inode / file index).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    id: Option<(u64, u64)>,
}

impl FileStamp {
    fn of(m: &fs::Metadata, ident: Option<FileIdent>) -> FileStamp {
        FileStamp {
            len: m.len(),
            modified: m.modified().ok(),
            id: ident.map(|i| i.id),
        }
    }

    fn read(p: &Path) -> Option<FileStamp> {
        let m = fs::metadata(p).ok()?;
        Some(FileStamp::of(&m, identify(p)))
    }

    /// Identities are compared only when both are known.
    fn differs(&self, other: &FileStamp) -> bool {
        self.len != other.len
            || self.modified != other.modified
            || matches!((self.id, other.id), (Some(a), Some(b)) if a != b)
    }
}

/// Deletes of more pieces than this are recorded as tree versions
/// ([`Op::Swap`]) instead of copying the removed pieces.
const SWAP_PIECES: usize = 1024;

/// Batches of at most this many edits ([`Document::apply_edits`]) are applied
/// as individual tree edits; larger ones are spliced into a new tree.
const BATCH_SEQUENTIAL: u64 = 64;

/// Bookkeeping bytes charged per recorded operation, and per recorded piece.
const OP_COST: u64 = 64;
const PIECE_COST: u64 = std::mem::size_of::<Piece>() as u64;

/// An undoable edit. Small edits record the pieces they inserted/removed
/// (16 bytes each), so the live tree is never shared with the history and is
/// edited in place. Bulk edits (replace all, huge deletes) record whole tree
/// versions, which share all unchanged nodes: undoing them is an O(1) swap.
enum Op {
    Insert {
        at: u64,
        len: u64,
        pieces: Vec<Piece>,
    },
    Delete {
        at: u64,
        len: u64,
        pieces: Vec<Piece>,
    },
    Swap(Box<Versions>),
}

/// Tree versions around a bulk edit; `after` is captured when the step is
/// undone (needed for redo).
struct Versions {
    before: Tree,
    after: Option<Tree>,
    /// The edits that turn `before` into `after`, in order, when known
    /// (logged again by undo/redo, see [`ChangeLog`]).
    changes: Option<Box<[Change]>>,
    /// One edit covering every change of the step (`before` offsets):
    /// what the editable range guard checks and maps on undo / redo.
    span: EditSpan,
}

struct Group {
    id: u64,
    ops: Vec<Op>,
    typing: bool,
    /// Memory only this step keeps alive (recorded pieces, inserted text,
    /// tree nodes no longer in the document).
    cost: u64,
    /// Temp-file (spill) bytes this step added; charged against the disk
    /// budget the way `cost` is charged against the memory budget.
    disk: u64,
}

struct History {
    undo: Vec<Group>,
    redo: Vec<Group>,
    depth: u32,
    next_id: u64,
    /// Marker (id of the top undo group, 0 = none) matching the file on disk.
    saved: Option<u64>,
    can_coalesce: bool,
    /// Sum of `cost` over undo and redo groups.
    total: u64,
    /// Sum of `disk` over undo and redo groups.
    disk: u64,
    /// Discarded steps may have been the last users of buffers (bulk text,
    /// spill files): the buffer table needs a scan.
    gc_pending: bool,
    /// Steps dropped by the memory limit, not yet reported by `poll`.
    trimmed: u64,
}

/// Drops big values (old trees) off the calling (UI) thread.
fn drop_in_background<T: Send + 'static>(v: T) {
    // If the thread cannot be spawned the value is dropped right here.
    let _ = thread::Builder::new()
        .name("myedit-drop".into())
        .spawn(move || drop(v));
}

impl History {
    fn new() -> History {
        History {
            undo: Vec::new(),
            redo: Vec::new(),
            depth: 0,
            next_id: 1,
            saved: Some(0),
            can_coalesce: false,
            total: 0,
            disk: 0,
            gc_pending: false,
            trimmed: 0,
        }
    }

    fn marker(&self) -> u64 {
        self.undo.last().map_or(0, |g| g.id)
    }

    fn new_group(&mut self, typing: bool) -> Group {
        let id = self.next_id;
        self.next_id += 1;
        Group {
            id,
            ops: Vec::new(),
            typing,
            cost: 0,
            disk: 0,
        }
    }

    fn clear_redo(&mut self) {
        if self.redo.is_empty() {
            return;
        }
        for g in &self.redo {
            self.total -= g.cost;
            self.disk -= g.disk;
            // Only bulk steps add whole buffers (replace text, spill files)
            // that nothing else may reference; small edits live in the
            // shared add blocks, not worth a scan.
            self.gc_pending |= g.disk > 0 || g.ops.iter().any(|o| matches!(o, Op::Swap(_)));
        }
        drop_in_background(std::mem::take(&mut self.redo));
    }

    fn push(&mut self, op: Op, typing: bool, cost: u64, disk: u64) {
        self.clear_redo();
        self.total += cost;
        self.disk += disk;
        if self.depth > 0 {
            if let Some(g) = self.undo.last_mut() {
                g.ops.push(op);
                g.cost += cost;
                g.disk += disk;
                return;
            }
        }
        let mut g = self.new_group(typing);
        g.ops = vec![op];
        g.cost = cost;
        g.disk = disk;
        self.undo.push(g);
    }
}

/// Pieces covering `buf[start..start + len]`, at most `MAX_ADD_PIECE` each.
/// Whether a line starts at a position whose preceding byte is `prev` and
/// whose own byte is `cur` (`None`: start / end of the content).
fn starts_line(prev: Option<u8>, cur: Option<u8>) -> bool {
    match prev {
        Some(b'\n') => true,
        Some(b'\r') => cur != Some(b'\n'),
        _ => false,
    }
}

/// Line facts of a range about to be replaced (see `Document::delta_pre`).
#[derive(Clone, Copy)]
struct DeltaPre {
    line: u64,
    old_end: u64,
    at_line_start: bool,
    /// The range is not empty and ends exactly at the start of `old_end`.
    end_at_line_start: bool,
}

impl DeltaPre {
    /// The [`LineDelta`] once the new text ends on line `new_end`
    /// (`new_end_at_start`: exactly at its start). When the edit starts
    /// inside a line and both the removed and the new text end with a
    /// complete line break, the line after the edit is untouched (e.g. the
    /// `\n` of a `\r\n` removed: the lone `\r` still ends the line): the
    /// delta then ends one line earlier so that line maps to `new_end`.
    fn delta(self, removed: u64, new_end: u64, new_end_at_start: bool) -> LineDelta {
        let mut d = LineDelta {
            line: self.line,
            old_end: self.old_end,
            new_end,
            at_line_start: self.at_line_start,
        };
        if removed > 0
            && !self.at_line_start
            && self.end_at_line_start
            && new_end_at_start
            && d.old_end > d.line
            && d.new_end > d.line
        {
            d.old_end -= 1;
            d.new_end -= 1;
        }
        d
    }
}

fn add_pieces(bufs: &Bufs, buf: u32, start: u64, len: u64) -> Vec<Piece> {
    let mut v = Vec::with_capacity(len.div_ceil(MAX_ADD_PIECE) as usize);
    let mut s = start;
    while s < start + len {
        let l = MAX_ADD_PIECE.min(start + len - s);
        v.push(bufs.make_piece(buf, s, l));
        s += l;
    }
    v
}

/// Pieces over `bytes`, which are `buf[start..]`, at most `MAX_ADD_PIECE`
/// each.
fn pieces_of_bytes(buf: u32, start: u64, bytes: &[u8], out: &mut impl FnMut(Piece)) {
    let mut s = 0;
    while s < bytes.len() {
        let e = (s + MAX_ADD_PIECE as usize).min(bytes.len());
        out(Piece::of_bytes(buf, start + s as u64, &bytes[s..e]));
        s = e;
    }
}

/// A plan keeps at most this much new text in memory; the rest is spilled
/// to a temp file (see [`PlanOut`]).
const PLAN_SPILL: u64 = 256 << 20;

#[cfg(test)]
thread_local! {
    /// Tests: a lower spill threshold for plans built on this thread.
    pub(crate) static PLAN_SPILL_TEST: Cell<Option<u64>> = const { Cell::new(None) };
}

fn plan_spill_limit() -> u64 {
    #[cfg(test)]
    if let Some(v) = PLAN_SPILL_TEST.with(Cell::get) {
        return v;
    }
    PLAN_SPILL
}

/// The new text of a plan: add blocks in memory up to [`PLAN_SPILL`]
/// bytes, then a temp file that becomes a file-backed buffer (mapped and
/// deleted when no longer referenced, like a transcoded original), so a
/// rewrite of a huge document never holds all its output in RAM.
struct PlanOut {
    table_len: usize,
    blocks: Vec<Vec<u8>>,
    mem: u64,
    limit: u64,
    spill: Option<Spill>,
}

struct Spill {
    id: u32,
    tmp: TempFile,
    buf: Vec<u8>,
    len: u64,
}

impl Spill {
    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.tmp.file().write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }
}

impl PlanOut {
    fn new(table_len: usize) -> PlanOut {
        PlanOut {
            table_len,
            blocks: Vec::new(),
            mem: 0,
            limit: plan_spill_limit(),
            spill: None,
        }
    }

    /// Appends `bytes`, handing the pieces that cover them to `out`.
    fn push(&mut self, bytes: &[u8], out: &mut impl FnMut(Piece)) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.spill.is_none() && self.mem + bytes.len() as u64 > self.limit {
            // From here on everything goes to the file: its id follows the
            // memory blocks, none of which is created after it.
            self.spill = Some(Spill {
                id: (self.table_len + self.blocks.len()) as u32,
                tmp: TempFile::create_in(&std::env::temp_dir(), 0)?,
                buf: Vec::with_capacity(4 << 20),
                len: 0,
            });
        }
        if let Some(s) = &mut self.spill {
            pieces_of_bytes(s.id, s.len, bytes, out);
            s.len += bytes.len() as u64;
            if s.buf.len() + bytes.len() > s.buf.capacity() {
                s.flush()?;
            }
            if bytes.len() > s.buf.capacity() {
                s.tmp.file().write_all(bytes)?;
            } else {
                s.buf.extend_from_slice(bytes);
            }
            return Ok(());
        }
        if self
            .blocks
            .last()
            .is_none_or(|b| b.len() + bytes.len() > REPLACE_BLOCK)
        {
            self.blocks
                .push(Vec::with_capacity(REPLACE_BLOCK.max(bytes.len())));
        }
        let id = (self.table_len + self.blocks.len() - 1) as u32;
        let b = self.blocks.last_mut().expect("block");
        let at = b.len() as u64;
        b.extend_from_slice(bytes);
        self.mem += bytes.len() as u64;
        pieces_of_bytes(id, at, bytes, out);
        Ok(())
    }

    /// The buffers to append to the table, and the bytes held in memory.
    fn finish(self) -> io::Result<(Vec<Buf>, u64)> {
        let mut bufs: Vec<Buf> = self
            .blocks
            .into_iter()
            .map(|mut b| {
                b.shrink_to_fit();
                Buf::Add(Arc::new(b))
            })
            .collect();
        if let Some(mut s) = self.spill {
            s.flush()?;
            let mut tmp = s.tmp;
            let file = tmp
                .take_file()
                .ok_or_else(|| io::Error::other("temp file closed"))?;
            let path = tmp.disarm();
            let src = match Source::map(file, Some(path.clone()), true) {
                Ok(src) => src,
                Err(e) => {
                    let _ = fs::remove_file(&path);
                    return Err(e);
                }
            };
            let (o, _) = Original::new(Arc::new(src), IndexParams::default(), IndexMode::Sync);
            bufs.push(Buf::Original(o));
        }
        Ok((bufs, self.mem))
    }
}

/// Phase of a [`Snapshot::plan_replace_all_tracked`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplacePhase {
    /// Scanning for matches (the new piece set is built on the fly);
    /// [`ReplaceProgress::scanned`] bytes of the document are done.
    Searching,
    /// Scan finished; assembling the new piece tree.
    Applying,
    /// Plan ready (or cancelled).
    Done,
}

/// Shared progress of a background "replace all".
#[derive(Debug, Default)]
pub struct ReplaceProgress {
    scanned: AtomicU64,
    phase: AtomicU8,
}

impl ReplaceProgress {
    pub fn new() -> ReplaceProgress {
        ReplaceProgress::default()
    }

    /// Bytes of the document scanned so far.
    pub fn scanned(&self) -> u64 {
        self.scanned.load(Ordering::Relaxed)
    }

    pub fn phase(&self) -> ReplacePhase {
        match self.phase.load(Ordering::Acquire) {
            0 => ReplacePhase::Searching,
            1 => ReplacePhase::Applying,
            _ => ReplacePhase::Done,
        }
    }
}

/// The result of a "replace all" computed on a [`Snapshot`] (typically in a
/// worker thread), applied with [`Document::apply_replace_plan`] in O(1).
pub struct ReplacePlan {
    version: u64,
    table_len: usize,
    count: u64,
    /// New buffers (ids `table_len..`): the replacement text, stored once
    /// and shared by every match unless regex captures are expanded. Add
    /// blocks in memory, possibly followed by a file-backed spill buffer.
    blocks: Vec<Buf>,
    /// Bytes of `blocks` held in memory.
    mem: u64,
    /// Lines left unchanged because they are not valid UTF-8.
    invalid_lines: u64,
    tree: Tree,
    /// The bytes of the planned-on content the plan changes (from the first
    /// changed byte to the last); `None`: possibly any (the whole content).
    /// Checked against the editable range guard.
    pub(crate) span: Option<Range<u64>>,
    /// Keeps the document from switching buffers (post-save remap) until the
    /// plan is applied or dropped; see [`Document::snapshot_for_replace`].
    _hold: Option<Arc<()>>,
}

impl ReplacePlan {
    /// Number of matches that will be replaced.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Document version the plan was computed for.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Lines a per-line rewrite left unchanged because they are not valid
    /// UTF-8 (see [`Snapshot::plan_map_lines_in`]).
    pub fn invalid_lines(&self) -> u64 {
        self.invalid_lines
    }
}

/// A text document backed by a memory-mapped file and a piece table.
///
/// All offsets are byte offsets into the UTF-8 content (excluding any BOM).
/// Read methods take `&self`; call [`poll`](Document::poll) regularly (e.g.
/// once per UI frame) to integrate background indexing, loading and saving.
/// `Document` is `Send + Sync`.
pub struct Document {
    path: Option<PathBuf>,
    table: Vec<Buf>,
    current: Vec<u8>,
    tree: Tree,
    main: Option<Arc<Original>>,
    hist: History,
    version: u64,
    encoding: Encoding,
    bom: bool,
    line_ending: LineEnding,
    shared_write: bool,
    /// Content comes from a local copy (network/removable volume).
    local_copy: bool,
    force_local: bool,
    stamp: Option<FileStamp>,
    load: Option<LoadJob>,
    load_error: Option<String>,
    save: Option<SaveJob>,
    remap: Option<PendingRemap>,
    /// Cloned into replace snapshots/plans; a pending remap waits while any
    /// clone is alive (it would invalidate their buffer ids).
    replace_hold: Arc<()>,
    last_known: LineCount,
    params: IndexParams,
    undo_limit: u64,
    undo_disk_limit: u64,
    /// Opened with [`OpenOptions::binary`] (kept by reload).
    binary: bool,
    /// A file this document takes over once loaded (deleted when nothing
    /// reads it any more): the staged copy of an interrupted in-place save.
    adopt_file: Option<PathBuf>,
    /// See [`Document::set_staged_save_hook`].
    staged_hook: Option<StagedSaveHook>,
    /// The original content (`main`) is exactly what the file at `path`
    /// held when it was read or last saved: set when the file is loaded,
    /// when a saved file is mapped and when the saved content becomes the
    /// original; cleared by a save until then. Edit deltas refer to it.
    base_is_file: bool,
    /// Recent edits, for [`changed_since`](Document::changed_since),
    /// [`edits_since`](Document::edits_since),
    /// [`map_offsets_since`](Document::map_offsets_since) and
    /// [`line_changes_since`](Document::line_changes_since).
    changes: ChangeLog,
    /// The editable range guard (narrowing): when set, every mutating API
    /// refuses edits that would change bytes outside it with
    /// [`EditError::OutsideEditable`]; the range follows every edit made
    /// (see [`set_editable_range`](Document::set_editable_range)).
    editable: Option<Range<u64>>,
}

impl Default for Document {
    fn default() -> Self {
        Document::new()
    }
}

/// An immutable, cheap (O(1)) copy of a document's content, usable from other
/// threads (`Send + Sync`) while the document keeps being edited.
#[derive(Clone)]
pub struct Snapshot {
    tree: Tree,
    table: Vec<Buf>,
    version: u64,
    hold: Option<Arc<()>>,
    /// Buffer id of the document's original file (edit deltas).
    main: Option<u32>,
}

impl Snapshot {
    pub(crate) fn view(&self) -> View<'_> {
        View {
            tree: &self.tree,
            bufs: Bufs {
                table: &self.table,
                current: &[],
            },
        }
    }

    pub fn len(&self) -> u64 {
        self.tree.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The document version this snapshot was taken at.
    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn chunks(&self, range: Range<u64>) -> Chunks<'_> {
        self.view().chunks(range)
    }

    pub fn bytes(&self, range: Range<u64>) -> Cow<'_, [u8]> {
        self.view().read(range)
    }

    pub fn text(&self, range: Range<u64>) -> Cow<'_, str> {
        lossy(self.view().read(range))
    }

    pub fn line_count(&self) -> LineCount {
        self.view().line_count()
    }

    pub fn find_next(&self, m: &Matcher, from: u64) -> Option<Range<u64>> {
        search::find_next(&self.view(), m, from)
    }

    pub fn find_prev(&self, m: &Matcher, before: u64) -> Option<Range<u64>> {
        search::find_prev(&self.view(), m, before)
    }

    /// Computes a "replace all" of `m` by `replacement` (see
    /// [`Document::replace_all`]) without touching the document, so it can
    /// run in a worker thread with progress (bytes scanned) and cancellation.
    /// Returns `None` if cancelled.
    pub fn plan_replace_all(
        &self,
        m: &Matcher,
        replacement: &str,
        cancel: Option<&AtomicBool>,
        progress: Option<&AtomicU64>,
    ) -> Option<ReplacePlan> {
        self.plan(m, replacement, cancel, progress, None)
    }

    /// [`plan_replace_all`](Snapshot::plan_replace_all) reporting both the
    /// bytes scanned and the phase (searching / applying) in `progress`.
    pub fn plan_replace_all_tracked(
        &self,
        m: &Matcher,
        replacement: &str,
        cancel: Option<&AtomicBool>,
        progress: &ReplaceProgress,
    ) -> Option<ReplacePlan> {
        let r = self.plan(
            m,
            replacement,
            cancel,
            Some(&progress.scanned),
            Some(&progress.phase),
        );
        progress.phase.store(2, Ordering::Release);
        r
    }

    /// Streams the matches straight into a bulk tree builder: unchanged runs
    /// of the old content become one piece each, every replacement piece
    /// points at the same copy of the replacement text (unless regex
    /// captures are expanded), and no list of matches is ever materialized.
    fn plan(
        &self,
        m: &Matcher,
        replacement: &str,
        cancel: Option<&AtomicBool>,
        progress: Option<&AtomicU64>,
        phase: Option<&AtomicU8>,
    ) -> Option<ReplacePlan> {
        let view = self.view();
        let table_len = self.table.len();
        let old_bufs = Bufs {
            table: &self.table,
            current: &[],
        };
        let expand = m.expands() && replacement.contains('$');
        let mut blocks: Vec<Vec<u8>> = Vec::new();
        let mut shared = Vec::new();
        if !expand && !replacement.is_empty() {
            blocks.push(replacement.as_bytes().to_vec());
            pieces_of_bytes(table_len as u32, 0, &blocks[0], &mut |p| shared.push(p));
        }
        // Unchanged runs cut at a match get their line-break counts from the
        // window the scan has in hand. With unbuffered reads each window is
        // also flushed into the new tree before the next one is read, so no
        // cut ever needs the bytes again: going back to the file for them
        // would page it into memory through the mapping, all of it when
        // matches are frequent. Nothing is flushed before the first match (a
        // scan without matches builds nothing).
        let flush = view.has_direct();
        let sp = RefCell::new(Splicer::new(&self.tree));
        let count = Cell::new(0u64);
        let changed = Cell::new(None::<(u64, u64)>);
        let mut scratch = Vec::new();
        let found = |f: Found| {
            changed.set(Some(
                changed.get().map_or((f.start, f.end), |(s, _)| (s, f.end)),
            ));
            let mut sp = sp.borrow_mut();
            sp.copy_to_with(f.start, &old_bufs, f.hay, f.hay_start);
            if expand {
                scratch.clear();
                let (s, e) = (
                    (f.start - f.hay_start) as usize,
                    (f.end - f.hay_start) as usize,
                );
                m.expand_into(f.hay, s, e, replacement.as_bytes(), &mut scratch);
                if !scratch.is_empty() {
                    if blocks
                        .last()
                        .is_none_or(|b| b.len() + scratch.len() > REPLACE_BLOCK)
                    {
                        blocks.push(Vec::with_capacity(REPLACE_BLOCK.max(scratch.len())));
                    }
                    let id = (table_len + blocks.len() - 1) as u32;
                    let b = blocks.last_mut().expect("block");
                    let start = b.len() as u64;
                    b.extend_from_slice(&scratch);
                    pieces_of_bytes(id, start, &scratch, &mut |p| sp.out.push(p));
                }
            } else {
                for p in &shared {
                    sp.out.push(*p);
                }
            }
            sp.skip_to(f.end);
            count.set(count.get() + 1);
            true
        };
        let window_done = |hay: &[u8], hay_start: u64, upto: u64| {
            if flush && count.get() > 0 {
                sp.borrow_mut()
                    .copy_to_with(upto, &old_bufs, hay, hay_start);
            }
        };
        scan_forward_windows(&view, m, 0, cancel, progress, found, window_done);
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return None;
        }
        if let Some(ph) = phase {
            ph.store(1, Ordering::Release);
        }
        let count = count.get();
        let tree = if count == 0 {
            Tree::default()
        } else {
            sp.into_inner().finish(self.tree.len(), &old_bufs)
        };
        let mem = blocks.iter().map(|b| b.len() as u64).sum();
        let blocks = blocks
            .into_iter()
            .map(|mut b| {
                b.shrink_to_fit();
                Buf::Add(Arc::new(b))
            })
            .collect();
        Some(ReplacePlan {
            version: self.version,
            table_len,
            count,
            blocks,
            mem,
            invalid_lines: 0,
            tree,
            span: changed.get().map(|(s, e)| s..e),
            _hold: self.hold.clone(),
        })
    }
}

/// What [`Snapshot::plan_map_lines`] does with one line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LineEdit {
    /// Leave the line untouched (it stays a reference into the old content).
    Keep,
    /// Remove the line together with its terminator.
    Delete,
    /// Replace the line's text (the original terminator is kept). May
    /// contain line breaks.
    Replace(String),
}

/// Splits `line` into its body and terminator (`\n`, `\r\n` or nothing).
fn split_terminator(line: &[u8]) -> (&[u8], &[u8]) {
    match line {
        [b @ .., b'\r', b'\n'] => (b, &line[b.len()..]),
        [b @ .., b'\n'] => (b, &line[b.len()..]),
        _ => (line, &[]),
    }
}

/// Streams the lines of `range` (which must start and end on line
/// boundaries) in bulk windows: `f(line_start, line_with_terminator, window,
/// window_start)` per line, `done(window, window_start, upto)` after each
/// window's lines. Returns false if cancelled or `f` returned false.
fn scan_lines(
    view: &View,
    range: Range<u64>,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    mut f: impl FnMut(u64, &[u8], &[u8], u64) -> bool,
    mut done: impl FnMut(&[u8], u64, u64),
) -> bool {
    let mut scratch = Scratch::new();
    let mut pos = range.start;
    let mut want = search::WINDOW;
    while pos < range.end {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return false;
        }
        let we = (pos + want).min(range.end);
        let hay = view.read_bulk(pos..we, &mut scratch);
        let cut = if we == range.end {
            hay.len()
        } else {
            match memchr::memrchr(b'\n', hay) {
                Some(i) => i + 1,
                None => {
                    // A line longer than the window: widen it.
                    want = want.saturating_mul(2);
                    continue;
                }
            }
        };
        if cut == 0 {
            return true;
        }
        let mut at = 0;
        while at < cut {
            let e = memchr::memchr(b'\n', &hay[at..cut]).map_or(cut, |i| at + i + 1);
            if !f(pos + at as u64, &hay[at..e], hay, pos) {
                return false;
            }
            at = e;
        }
        done(hay, pos, pos + cut as u64);
        pos += cut as u64;
        want = search::WINDOW;
        if let Some(p) = progress {
            p.store(pos - range.start, Ordering::Relaxed);
        }
    }
    true
}

impl Snapshot {
    /// Calls `f(start_offset, line_with_terminator)` for every line of
    /// `range` (which must lie on line boundaries), reading in bulk windows
    /// so memory stays bounded for any file size. Returns false if `f`
    /// stopped the walk or `cancel` fired.
    pub fn for_each_line(
        &self,
        range: Range<u64>,
        cancel: Option<&AtomicBool>,
        progress: Option<&AtomicU64>,
        mut f: impl FnMut(u64, &[u8]) -> bool,
    ) -> bool {
        let view = self.view();
        scan_lines(
            &view,
            range,
            cancel,
            progress,
            |s, l, _, _| f(s, l),
            |_, _, _| {},
        )
    }

    /// Computes a per-line rewrite of the whole document; see
    /// [`plan_map_lines_in`](Snapshot::plan_map_lines_in). Returns `None` if
    /// cancelled (or if spilling the output to a temp file failed).
    pub fn plan_map_lines(
        &self,
        cancel: Option<&AtomicBool>,
        progress: Option<&AtomicU64>,
        f: impl FnMut(&str) -> LineEdit,
    ) -> Option<ReplacePlan> {
        self.plan_map_lines_in(0..self.tree.len(), cancel, progress, f)
            .ok()
            .flatten()
    }

    /// Computes a per-line rewrite of `range` (normally on line boundaries;
    /// a range starting or ending inside a line hands `f` that part of it)
    /// without touching the document: lines for which `f` answers
    /// [`LineEdit::Keep`] stay references into the old content, so memory
    /// is proportional to what changes, and changed text beyond
    /// [`PLAN_SPILL`] bytes goes to a temp file. The plan is applied as one
    /// undo step with [`Document::apply_replace_plan`]; its `count` is the
    /// number of lines changed or deleted. Lines that are not valid UTF-8
    /// are kept as they are and counted in
    /// [`ReplacePlan::invalid_lines`]; `f` still sees them decoded lossily
    /// (its answer is ignored) so stateful rewriters keep their state in
    /// step. `progress` counts bytes from `range.start`. `Ok(None)` if
    /// cancelled.
    pub fn plan_map_lines_in(
        &self,
        range: Range<u64>,
        cancel: Option<&AtomicBool>,
        progress: Option<&AtomicU64>,
        mut f: impl FnMut(&str) -> LineEdit,
    ) -> io::Result<Option<ReplacePlan>> {
        let range = range.start.min(self.tree.len())..range.end.min(self.tree.len());
        let view = self.view();
        let table_len = self.table.len();
        let old_bufs = Bufs {
            table: &self.table,
            current: &[],
        };
        let flush = view.has_direct();
        let sp = RefCell::new(Splicer::new(&self.tree));
        let out = RefCell::new(PlanOut::new(table_len));
        let mut err: Option<io::Error> = None;
        let count = Cell::new(0u64);
        let changed = Cell::new(None::<(u64, u64)>);
        let mut invalid = 0u64;
        let mut scratch = Vec::new();
        let each = |start: u64, line: &[u8], hay: &[u8], hs: u64| {
            let (body, eol) = split_terminator(line);
            let edit = match std::str::from_utf8(body) {
                Ok(text) => f(text),
                Err(_) => {
                    invalid += 1;
                    let _ = f(&String::from_utf8_lossy(body));
                    return true;
                }
            };
            if edit == LineEdit::Keep {
                return true;
            }
            let end = start + line.len() as u64;
            changed.set(Some(changed.get().map_or((start, end), |(s, _)| (s, end))));
            let mut sp = sp.borrow_mut();
            sp.copy_to_with(start, &old_bufs, hay, hs);
            if let LineEdit::Replace(new) = edit {
                scratch.clear();
                scratch.extend_from_slice(new.as_bytes());
                scratch.extend_from_slice(eol);
                if let Err(e) = out.borrow_mut().push(&scratch, &mut |p| sp.out.push(p)) {
                    err = Some(e);
                    return false;
                }
            }
            sp.skip_to(start + line.len() as u64);
            count.set(count.get() + 1);
            true
        };
        let window_done = |hay: &[u8], hs: u64, upto: u64| {
            if flush && count.get() > 0 {
                sp.borrow_mut().copy_to_with(upto, &old_bufs, hay, hs);
            }
        };
        let finished = scan_lines(&view, range, cancel, progress, each, window_done);
        if let Some(e) = err {
            return Err(e);
        }
        if !finished {
            return Ok(None);
        }
        let count = count.get();
        let tree = if count == 0 {
            Tree::default()
        } else {
            sp.into_inner().finish(self.tree.len(), &old_bufs)
        };
        let (blocks, mem) = out.into_inner().finish()?;
        Ok(Some(ReplacePlan {
            version: self.version,
            table_len,
            count,
            blocks,
            mem,
            invalid_lines: invalid,
            tree,
            span: changed.get().map(|(s, e)| s..e),
            _hold: self.hold.clone(),
        }))
    }

    /// Computes the replacement of `range` by text produced by `fill`, which
    /// is handed an `emit` callback to call with consecutive pieces of the
    /// new text (e.g. the output of an external merge sort). The new text is
    /// held in memory in add blocks up to [`PLAN_SPILL`] bytes, the rest in
    /// a temp file; the rest of the document is shared with the old
    /// content. Apply with [`Document::apply_replace_plan`] (the plan's
    /// `count` is 1).
    pub fn plan_replace_stream(
        &self,
        range: Range<u64>,
        fill: impl FnOnce(&mut dyn FnMut(&[u8])) -> io::Result<()>,
    ) -> io::Result<ReplacePlan> {
        let table_len = self.table.len();
        let old_bufs = Bufs {
            table: &self.table,
            current: &[],
        };
        let mut sp = Splicer::new(&self.tree);
        sp.copy_to(range.start, &old_bufs);
        let mut out = PlanOut::new(table_len);
        let mut err: Option<io::Error> = None;
        {
            let mut emit = |bytes: &[u8]| {
                if err.is_none() {
                    if let Err(e) = out.push(bytes, &mut |p| sp.out.push(p)) {
                        err = Some(e);
                    }
                }
            };
            fill(&mut emit)?;
        }
        if let Some(e) = err {
            return Err(e);
        }
        sp.skip_to(range.end);
        let tree = sp.finish(self.tree.len(), &old_bufs);
        let (blocks, mem) = out.finish()?;
        Ok(ReplacePlan {
            version: self.version,
            table_len,
            count: 1,
            blocks,
            mem,
            invalid_lines: 0,
            tree,
            span: Some(range),
            _hold: self.hold.clone(),
        })
    }
}

impl Document {
    /// A new, empty, untitled document (UTF-8, CRLF).
    pub fn new() -> Document {
        Document::with_params(IndexParams::default())
    }

    fn with_params(params: IndexParams) -> Document {
        Document {
            path: None,
            table: Vec::new(),
            current: Vec::new(),
            tree: Tree::default(),
            main: None,
            hist: History::new(),
            version: 0,
            encoding: Encoding::Utf8,
            bom: false,
            line_ending: LineEnding::CrLf,
            shared_write: false,
            local_copy: false,
            force_local: false,
            stamp: None,
            load: None,
            load_error: None,
            save: None,
            remap: None,
            replace_hold: Arc::new(()),
            last_known: LineCount {
                known: 1,
                complete: true,
                estimated: 1,
            },
            params,
            undo_limit: DEFAULT_UNDO_LIMIT,
            undo_disk_limit: DEFAULT_UNDO_DISK_LIMIT,
            binary: false,
            adopt_file: None,
            staged_hook: None,
            base_is_file: false,
            changes: ChangeLog::default(),
            editable: None,
        }
    }

    /// An untitled in-memory document holding `text` (fully indexed).
    pub fn from_text(text: &str) -> Document {
        let mut d = Document::new();
        let (o, _) = Original::new(
            Arc::new(Source::from_vec(text.as_bytes().to_vec())),
            d.params,
            IndexMode::Sync,
        );
        d.install_main(o);
        d.last_known = d.line_count();
        d
    }

    /// Opens a file: maps it, detects its encoding and starts indexing in the
    /// background. Returns as soon as the first ~1 MiB is indexed, so the top
    /// of the file can be displayed immediately.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Document> {
        Document::open_with(path, &OpenOptions::default())
    }

    pub fn open_with(path: impl AsRef<Path>, opts: &OpenOptions) -> io::Result<Document> {
        let mut d = Document::new();
        d.force_local = opts.force_local_copy;
        d.params.read_mode = opts.read_mode;
        d.binary = opts.binary;
        d.load_path(path.as_ref(), opts.encoding)?;
        Ok(d)
    }

    /// Opens the staged copy of an in-place save that did not finish (the
    /// app crashed while overwriting `target`): the content is `staged`'s
    /// (read with `opts`, e.g. the encoding it was saved in), the document
    /// is modified and saves to `target`. It takes over `staged`, which is
    /// deleted once the document no longer reads from it.
    pub fn open_staged(
        staged: impl AsRef<Path>,
        target: impl AsRef<Path>,
        opts: &OpenOptions,
    ) -> io::Result<Document> {
        let mut d = Document::new();
        d.force_local = opts.force_local_copy;
        d.params.read_mode = opts.read_mode;
        d.binary = opts.binary;
        d.adopt_file = Some(staged.as_ref().to_path_buf());
        d.load_path(staged.as_ref(), opts.encoding)?;
        let target = target.as_ref();
        d.path = Some(target.to_path_buf());
        d.stamp = FileStamp::read(target);
        d.base_is_file = false;
        d.hist.saved = None;
        Ok(d)
    }

    /// Hands the loaded original over to `adopt_file` cleanup (see
    /// [`open_staged`](Document::open_staged)).
    fn adopt_main_file(&mut self) {
        if let (Some(p), Some(m)) = (self.adopt_file.take(), &self.main) {
            m.source.delete_on_drop(p);
        }
    }

    /// Sets the function called right before an in-place save starts
    /// overwriting its file (after the new content is fully staged), e.g.
    /// to record the staged file for crash recovery. If it fails, the save
    /// is cancelled and the file is left untouched.
    pub fn set_staged_save_hook(&mut self, hook: Option<StagedSaveHook>) {
        self.staged_hook = hook;
    }

    /// Replaces this document with `new` (e.g. the same file reopened as
    /// raw bytes or as text) the way [`reload`](Document::reload) does:
    /// the version sequence continues and an unknown change is logged, so
    /// anything holding versions of the old content sees a change.
    pub fn replace_with(&mut self, mut new: Document) {
        let mut changes = std::mem::take(&mut self.changes);
        changes.record_unknown();
        let version = self.version.max(new.version) + 1;
        changes.commit(version);
        new.changes = changes;
        new.version = version;
        let old = std::mem::replace(self, new);
        drop_in_background(old);
    }

    /// Largest character boundary `<= offset` (clamped to the content),
    /// looking at most 3 bytes back: in invalid UTF-8 (a run of stray
    /// continuation bytes) it may stop on a non-boundary.
    pub fn floor_char_boundary(&self, offset: u64) -> u64 {
        let v = self.view();
        v.floor_boundary(offset.min(v.len()), 0)
    }

    /// Smallest character boundary `>= offset` (clamped to the content),
    /// looking at most 3 bytes ahead (see
    /// [`floor_char_boundary`](Document::floor_char_boundary)).
    pub fn ceil_char_boundary(&self, offset: u64) -> u64 {
        let v = self.view();
        let len = v.len();
        let mut o = offset.min(len);
        for _ in 0..3 {
            if o >= len || v.is_char_boundary(o) {
                break;
            }
            o += 1;
        }
        o
    }

    /// Discards all changes and history and reopens the file from disk
    /// (e.g. after [`check_external_change`](Document::check_external_change)).
    /// Refused while a save is running.
    pub fn reload(&mut self) -> io::Result<()> {
        if self.is_saving() {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "No se puede recargar mientras se está guardando",
            ));
        }
        let path = self
            .path
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "document has no path"))?;
        self.load_path(&path, None)
    }

    fn load_path(&mut self, path: &Path, forced: Option<Encoding>) -> io::Result<()> {
        let (mut file, shared_write) = open_shared(path)?;
        // New content from disk: the narrowing does not carry over.
        self.editable = None;
        let meta = file.metadata()?;
        if meta.len() >= MAX_OFFSET {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "files of 1 TB or more are not supported",
            ));
        }
        let stamp = FileStamp::of(&meta, identify_file(&file));
        let local = self.force_local || needs_local_copy(path);
        let mut pending_copy = None;
        let source = if !local {
            let s = Source::map(file, Some(path.to_path_buf()), false)?;
            if shared_write {
                s.without_direct()
            } else {
                s
            }
        } else if meta.len() < LOCAL_MEMORY_LIMIT {
            let mut v = Vec::with_capacity(meta.len() as usize);
            file.read_to_end(&mut v)?;
            Source::from_vec(v)
        } else {
            // Only the head is needed to detect the encoding; the whole file
            // is copied in the background.
            let mut head = vec![0u8; crate::encoding::SNIFF_LEN];
            let mut n = 0;
            while n < head.len() {
                match file.read(&mut head[n..])? {
                    0 => break,
                    k => n += k,
                }
            }
            head.truncate(n);
            pending_copy = Some((file, meta.len()));
            Source::from_vec(head)
        };
        let binary = self.binary;
        let adopt_file = self.adopt_file.take();
        let staged_hook = self.staged_hook.take();
        let det = match forced {
            _ if binary => crate::encoding::Detected {
                encoding: Encoding::Utf8,
                bom: false,
                bom_len: 0,
            },
            Some(e) => detect_forced(e, source.bytes()),
            None => detect(source.bytes()),
        };
        let (params, undo_limit, undo_disk_limit, force_local) = (
            self.params,
            self.undo_limit,
            self.undo_disk_limit,
            self.force_local,
        );
        // A reload continues the version sequence (views holding versions
        // of the old content must see a change) and logs an unknown change.
        let version = self.version;
        let changes = std::mem::take(&mut self.changes);
        *self = Document::with_params(params);
        self.changes = changes;
        self.changes.record_unknown();
        self.version = version + 1;
        self.changes.commit(self.version);
        self.undo_limit = undo_limit;
        self.undo_disk_limit = undo_disk_limit;
        self.force_local = force_local;
        self.binary = binary;
        self.adopt_file = adopt_file;
        self.staged_hook = staged_hook;
        self.local_copy = local;
        self.path = Some(path.to_path_buf());
        self.encoding = det.encoding;
        self.bom = det.bom;
        self.shared_write = shared_write;
        self.stamp = Some(stamp);
        let len = source.bytes().len() as u64;
        if let Some((file, len)) = pending_copy {
            self.load = Some(LoadJob::spawn(LoadInput::Copy { file, len }, det, params));
        } else if det.encoding == Encoding::Utf8 {
            let (o, _) = Original::new(
                Arc::new(source.with_start(det.bom_len)),
                params,
                IndexMode::Background,
            );
            self.install_main(o);
            self.base_is_file = true;
            self.adopt_main_file();
        } else if len <= INLINE_TRANSCODE_LIMIT {
            let mut out = Vec::with_capacity(source.bytes().len() * 3 / 2);
            transcode_to_utf8(
                &source.bytes()[det.bom_len..],
                det.encoding,
                &mut out,
                None,
                None,
            )?;
            drop(source);
            let (o, _) = Original::new(Arc::new(Source::from_vec(out)), params, IndexMode::Sync);
            self.install_main(o);
            self.base_is_file = true;
            self.adopt_main_file();
        } else {
            self.load = Some(LoadJob::spawn(LoadInput::Ready(source), det, params));
        }
        self.last_known = self.line_count();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn from_bytes_manual(
        bytes: Vec<u8>,
        params: IndexParams,
    ) -> (Document, crate::index::IndexBuilder) {
        let mut d = Document::with_params(params);
        let (o, b) = Original::new(Arc::new(Source::from_vec(bytes)), params, IndexMode::Manual);
        d.install_main(o);
        (d, b.expect("manual builder"))
    }

    #[cfg(test)]
    pub(crate) fn from_bytes_params(bytes: Vec<u8>, params: IndexParams) -> Document {
        let mut d = Document::with_params(params);
        let (o, _) = Original::new(Arc::new(Source::from_vec(bytes)), params, IndexMode::Sync);
        d.install_main(o);
        d
    }

    /// Moves the growing add block into the frozen table (without copying
    /// it; spare capacity is released first when significant).
    fn freeze(&mut self) {
        if !self.current.is_empty() {
            let mut block = std::mem::take(&mut self.current);
            if block.capacity() - block.len() > block.len() / 4 {
                block.shrink_to_fit();
            }
            self.table.push(Buf::Add(Arc::new(block)));
        }
    }

    fn push_buf(&mut self, b: Buf) -> u32 {
        self.freeze();
        self.table.push(b);
        (self.table.len() - 1) as u32
    }

    fn install_main(&mut self, o: Arc<Original>) {
        let id = self.push_buf(Buf::Original(Arc::clone(&o)));
        let len = o.len();
        self.line_ending = LineEnding::detect(&o.bytes()[..len.min(64 << 10) as usize]);
        let bufs = Bufs {
            table: &self.table,
            current: &self.current,
        };
        let pieces: Vec<Piece> = (0..len)
            .step_by(MAX_PIECE as usize)
            .map(|s| bufs.make_piece_bulk(id, s, MAX_PIECE.min(len - s)))
            .collect();
        self.tree = Tree::from_pieces(&pieces);
        self.main = Some(o);
    }

    #[inline]
    pub(crate) fn view(&self) -> View<'_> {
        View {
            tree: &self.tree,
            bufs: Bufs {
                table: &self.table,
                current: &self.current,
            },
        }
    }

    fn refresh(&mut self) {
        if self.tree.summary().incomplete > 0 {
            let bufs = Bufs {
                table: &self.table,
                current: &self.current,
            };
            self.tree.refresh(&bufs);
        }
    }

    /// After an edit (not after undo/redo, which allocate nothing and must
    /// not drop the step they just moved).
    fn changed(&mut self) {
        self.version += 1;
        self.changes.commit(self.version);
        self.refresh();
        self.enforce_undo_limit();
        if self.hist.gc_pending {
            self.gc_buffers();
        }
    }

    /// Once the history exceeds the undo memory limit or the undo disk
    /// limit, drops redo steps, then the oldest undo steps, until what
    /// exceeded fits in 3/4 of its limit (so trimming and the buffer scan
    /// after it happen rarely). The newest step is always kept, even if it
    /// alone exceeds a limit.
    fn enforce_undo_limit(&mut self) {
        let over_mem = self.hist.total > self.undo_limit;
        let over_disk = self.hist.disk > self.undo_disk_limit;
        if !over_mem && !over_disk {
            return;
        }
        let mem_target = self.undo_limit - self.undo_limit / 4;
        let disk_target = self.undo_disk_limit - self.undo_disk_limit / 4;
        let over = |total: u64, disk: u64| {
            (over_mem && total > mem_target) || (over_disk && disk > disk_target)
        };
        let mut dropped = 0;
        let saved = self.hist.saved;
        let mut saved_lost = false;
        let mut gone = Vec::new();
        while over(self.hist.total, self.hist.disk) && !self.hist.redo.is_empty() {
            let g = self.hist.redo.remove(0);
            self.hist.total -= g.cost;
            self.hist.disk -= g.disk;
            saved_lost |= saved == Some(g.id);
            dropped += 1;
            gone.push(g);
        }
        let mut k = 0;
        let (mut total, mut disk) = (self.hist.total, self.hist.disk);
        while over(total, disk) && k + 1 < self.hist.undo.len() {
            total -= self.hist.undo[k].cost;
            disk -= self.hist.undo[k].disk;
            k += 1;
        }
        // The state before the oldest kept step is no longer reachable.
        saved_lost |= k > 0 && saved == Some(0);
        for g in self.hist.undo.drain(..k) {
            saved_lost |= saved == Some(g.id);
            gone.push(g);
        }
        if saved_lost {
            self.hist.saved = None;
        }
        self.hist.total = total;
        self.hist.disk = disk;
        dropped += k as u64;
        if dropped > 0 {
            self.hist.trimmed += dropped;
            drop_in_background(gone);
            self.gc_buffers();
        }
    }

    /// Releases buffers (add blocks, superseded originals) no longer
    /// referenced by the document or its history. Ids stay stable: released
    /// entries become empty blocks. Snapshots keep their own references.
    /// Nodes shared between versions are visited once.
    fn gc_buffers(&mut self) {
        self.hist.gc_pending = false;
        let mut used = vec![false; self.table.len()];
        let mut seen = HashSet::new();
        let mut mark = |p: &Piece| {
            if let Some(u) = used.get_mut(p.buf() as usize) {
                *u = true;
            }
        };
        self.tree.walk_unseen(&mut seen, &mut mark);
        for op in self
            .hist
            .undo
            .iter()
            .chain(&self.hist.redo)
            .flat_map(|g| &g.ops)
        {
            match op {
                Op::Insert { pieces, .. } | Op::Delete { pieces, .. } => {
                    pieces.iter().for_each(&mut mark)
                }
                Op::Swap(v) => {
                    v.before.walk_unseen(&mut seen, &mut mark);
                    if let Some(a) = &v.after {
                        a.walk_unseen(&mut seen, &mut mark);
                    }
                }
            }
        }
        let empty: Arc<Vec<u8>> = Arc::new(Vec::new());
        for (b, used) in self.table.iter_mut().zip(used) {
            if !used && !matches!(b, Buf::Add(a) if a.is_empty()) {
                *b = Buf::Add(Arc::clone(&empty));
            }
        }
    }

    /// Caps the memory used by undo/redo history: tree nodes and text that
    /// only the history keeps alive. When exceeded, the oldest steps are
    /// discarded and [`DocEvent::UndoTrimmed`] is reported by `poll`. Default
    /// [`DEFAULT_UNDO_LIMIT`] (200 MB).
    pub fn set_undo_limit(&mut self, bytes: u64) {
        self.undo_limit = bytes;
        self.enforce_undo_limit();
    }

    pub fn undo_limit(&self) -> u64 {
        self.undo_limit
    }

    /// Memory currently charged to the undo/redo history (approximate).
    pub fn undo_memory(&self) -> u64 {
        self.hist.total
    }

    /// Caps the temp-file (spill) bytes charged to undo/redo history: the
    /// output of huge transforms is written to temp files, and each step
    /// keeps its file alive. When exceeded, the oldest steps are discarded
    /// (same rules as [`set_undo_limit`](Document::set_undo_limit)) and the
    /// files nothing references any more are deleted. Default
    /// [`DEFAULT_UNDO_DISK_LIMIT`] (8 GB).
    pub fn set_undo_disk_limit(&mut self, bytes: u64) {
        self.undo_disk_limit = bytes;
        self.enforce_undo_limit();
    }

    pub fn undo_disk_limit(&self) -> u64 {
        self.undo_disk_limit
    }

    /// Temp-file bytes currently charged to the undo/redo history.
    pub fn undo_disk(&self) -> u64 {
        self.hist.disk
    }

    // ------------------------------------------------------------------
    // Background integration
    // ------------------------------------------------------------------

    /// Integrates background work (transcoding, indexing, saving, remapping).
    /// Cheap; call it once per UI frame. Returns what changed.
    pub fn poll(&mut self) -> Vec<DocEvent> {
        let mut ev = Vec::new();
        if let Some(res) = self.load.as_ref().and_then(|j| take_slot(&j.slot)) {
            self.load = None;
            match res {
                Ok(o) => {
                    self.install_main(o);
                    self.base_is_file = self.path.is_some();
                    self.adopt_main_file();
                    self.changes.record_unknown();
                    self.version += 1;
                    self.changes.commit(self.version);
                    ev.push(DocEvent::Loaded);
                }
                Err(e) => {
                    let msg = e.to_string();
                    self.load_error = Some(msg.clone());
                    ev.push(DocEvent::LoadFailed(msg));
                }
            }
        }
        self.refresh();
        let copied = self
            .save
            .as_ref()
            .and_then(|j| j.copy.as_ref())
            .and_then(|c| take_slot(&c.slot));
        if let Some(res) = copied {
            if let Some(job) = self.save.take() {
                let (target, options) = (job.target.clone(), job.opts.clone());
                ev.push(save_event(self.finish_copy(job, res), target, options));
            }
        } else if let Some(res) = self
            .save
            .as_ref()
            .filter(|j| j.copy.is_none())
            .and_then(|j| take_slot(&j.slot))
        {
            if let Some(job) = self.save.take() {
                let (target, options) = (job.target.clone(), job.opts.clone());
                match self.finish_save(job, res) {
                    Ok(None) => {} // copying in place in the background
                    Ok(Some(r)) => ev.push(DocEvent::Saved(r)),
                    Err(e) => ev.push(save_event(Err(e), target, options)),
                }
            }
        }
        // A replace plan in flight references the current buffer ids: switch
        // to the saved file only once it is applied or dropped.
        let plan_pending = Arc::strong_count(&self.replace_hold) > 1;
        if !plan_pending
            && self
                .remap
                .as_ref()
                .is_some_and(|r| r.original.index.is_done())
        {
            if let Some(r) = self.remap.take() {
                if r.version == self.version {
                    self.install_main(r.original);
                    self.base_is_file = true;
                    self.gc_buffers();
                    ev.push(DocEvent::Remapped);
                }
                // Otherwise the document was edited meanwhile: it keeps its
                // old original, which is no longer the file (edit deltas
                // are not possible until the next save or reload).
            }
        }
        if self.hist.trimmed > 0 {
            ev.push(DocEvent::UndoTrimmed {
                dropped: self.hist.trimmed,
            });
            self.hist.trimmed = 0;
        }
        let lc = self.line_count();
        if lc != self.last_known {
            ev.push(if lc.complete {
                DocEvent::IndexComplete
            } else {
                DocEvent::IndexProgress
            });
            self.last_known = lc;
        }
        ev
    }

    pub fn load_state(&self) -> LoadState {
        if let Some(e) = &self.load_error {
            return LoadState::Failed(e.clone());
        }
        if let Some(j) = &self.load {
            let copying = j.phase.load(Ordering::Relaxed) == 0;
            let total = if copying { j.copy_total } else { j.total };
            let p = if total == 0 {
                1.0
            } else {
                (j.progress.load(Ordering::Relaxed) as f64 / total as f64).min(1.0)
            };
            return if copying || self.encoding == Encoding::Utf8 {
                LoadState::Copying {
                    progress: if copying { p as f32 } else { 1.0 },
                }
            } else {
                LoadState::Transcoding { progress: p as f32 }
            };
        }
        if self.line_count().complete {
            LoadState::Ready
        } else {
            LoadState::Indexing {
                progress: self.main.as_ref().map_or(1.0, |o| o.index.progress()),
            }
        }
    }

    /// Fraction of the file indexed (1.0 when done).
    pub fn indexing_progress(&self) -> f32 {
        match self.load_state() {
            LoadState::Indexing { progress } => progress,
            LoadState::Transcoding { .. } | LoadState::Copying { .. } => 0.0,
            _ => 1.0,
        }
    }

    // ------------------------------------------------------------------
    // Metadata
    // ------------------------------------------------------------------

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Encoding the file was read in (and will be saved in by default).
    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    pub fn has_bom(&self) -> bool {
        self.bom
    }

    /// Changes the encoding/BOM used by subsequent saves.
    pub fn set_encoding(&mut self, encoding: Encoding, bom: bool) {
        self.encoding = encoding;
        self.bom = bom;
    }

    /// Dominant line terminator detected at open. Existing terminators are
    /// always preserved byte-for-byte; use [`newline`](Document::newline) when
    /// inserting a new line.
    pub fn line_ending(&self) -> LineEnding {
        self.line_ending
    }

    pub fn set_line_ending(&mut self, le: LineEnding) {
        self.line_ending = le;
    }

    pub fn newline(&self) -> &'static str {
        self.line_ending.as_str()
    }

    /// True if the file had to be opened granting write sharing because
    /// another process is writing it (e.g. a live log). Its in-place changes
    /// may then show through the mapping; appended data is not seen until
    /// [`reload`](Document::reload).
    pub fn shared_write(&self) -> bool {
        self.shared_write
    }

    /// Whether bulk passes over the file use unbuffered reads (it is larger
    /// than RAM comfortably holds, or [`ReadMode::Uncached`] was chosen).
    pub fn direct_reads(&self) -> bool {
        self.view().has_direct()
    }

    /// True if the file is on a network or removable volume (or
    /// [`OpenOptions::force_local_copy`] was set) and the document shows a
    /// local copy instead of mapping it. Saving still writes the real path.
    pub fn is_local_copy(&self) -> bool {
        self.local_copy
    }

    /// Makes the next load or [`reload`](Document::reload) read a local
    /// copy instead of mapping the file ([`OpenOptions::force_local_copy`]),
    /// so other programs can keep writing it (a followed log).
    pub fn set_force_local_copy(&mut self, on: bool) {
        self.force_local = on;
    }

    /// True if the file on disk changed (size, modification time or, for a
    /// replaced file, its identity) since it was opened or last saved by
    /// this document, or was removed.
    pub fn check_external_change(&self) -> bool {
        match (&self.path, &self.stamp) {
            (Some(p), Some(s)) => FileStamp::read(p).is_none_or(|now| now.differs(s)),
            _ => false,
        }
    }

    /// Size and modification time of the file as this document last read
    /// or saved it (what [`check_external_change`] compares against);
    /// `None` without a file. Recovery deltas must describe exactly this
    /// file, not whatever is on disk when they are written.
    ///
    /// [`check_external_change`]: Document::check_external_change
    pub fn file_stamp(&self) -> Option<(u64, Option<SystemTime>)> {
        self.path.as_ref()?;
        self.stamp.map(|s| (s.len, s.modified))
    }

    /// Incremented on every content change.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Opened as raw bytes ([`OpenOptions::binary`]).
    pub fn is_binary(&self) -> bool {
        self.binary
    }

    pub fn is_dirty(&self) -> bool {
        self.hist.saved != Some(self.hist.marker())
    }

    /// Marks the current content as saved (a plug-in saved it elsewhere,
    /// e.g. a temporary document) without writing anything.
    pub fn mark_clean(&mut self) {
        self.hist.saved = Some(self.hist.marker());
    }

    /// Marks the document as modified without changing its content.
    pub fn mark_dirty(&mut self) {
        self.hist.saved = None;
    }

    /// Number of pieces in the piece table (diagnostics).
    pub fn piece_count(&self) -> usize {
        self.tree.piece_count() as usize
    }

    // ------------------------------------------------------------------
    // Reading
    // ------------------------------------------------------------------

    /// Content length in bytes (UTF-8, without BOM).
    pub fn byte_len(&self) -> u64 {
        self.tree.len()
    }

    /// Lines known so far; `complete` once the index is finished.
    pub fn line_count(&self) -> LineCount {
        if self.load.is_some() {
            return LineCount {
                known: 1,
                complete: false,
                estimated: 1,
            };
        }
        let mut lc = self.view().line_count();
        if !lc.complete {
            if let Some(o) = &self.main {
                lc.estimated = lc.known.max(o.index.estimated_breaks() + 1);
            }
        }
        lc
    }

    /// Byte offset of the start of line `n` (0-based), if known.
    pub fn offset_of_line(&self, n: u64) -> Option<u64> {
        self.view().line_start(n)
    }

    /// Line containing byte `offset` (`offset <= byte_len()`), if indexed.
    pub fn line_of_offset(&self, offset: u64) -> Option<u64> {
        self.view().line_of_offset(offset)
    }

    /// Byte range of line `n` without its terminator.
    pub fn line_range(&self, n: u64) -> Option<Range<u64>> {
        self.view().line_range(n)
    }

    /// Length of line `n` in bytes, without terminator.
    pub fn line_len(&self, n: u64) -> Option<u64> {
        self.line_range(n).map(|r| r.end - r.start)
    }

    /// Text of line `n` without terminator, truncated to [`MAX_LINE_FETCH`]
    /// bytes. Borrowed when the line is valid UTF-8 inside a single piece.
    pub fn line(&self, n: u64) -> Option<Cow<'_, str>> {
        self.view().line_slice(n, 0, MAX_LINE_FETCH)
    }

    /// Up to `max_bytes` of line `n` starting `col_start` bytes into it
    /// (snapped back to UTF-8 boundaries). Works for multi-GB lines.
    pub fn line_slice(&self, n: u64, col_start: u64, max_bytes: u64) -> Option<Cow<'_, str>> {
        self.view().line_slice(n, col_start, max_bytes)
    }

    /// Number of virtual display segments of line `n` (1 unless the line is
    /// longer than [`DISPLAY_SEGMENT_BYTES`](crate::DISPLAY_SEGMENT_BYTES)).
    /// A UI can render each segment as its own row so a multi-GB line never
    /// has to be laid out at once; segments are never written to disk.
    pub fn display_segment_count(&self, n: u64) -> Option<u64> {
        self.view().display_segment_count(n)
    }

    /// Text of display segment `k` of line `n`; segments concatenate to the
    /// exact line.
    pub fn display_segment(&self, n: u64, k: u64) -> Option<Cow<'_, str>> {
        self.view().display_segment(n, k)
    }

    /// Raw bytes of `range` (clamped to the document).
    pub fn bytes(&self, range: Range<u64>) -> Cow<'_, [u8]> {
        self.view().read(range)
    }

    /// Text of `range`, invalid UTF-8 replaced by U+FFFD.
    pub fn text(&self, range: Range<u64>) -> Cow<'_, str> {
        lossy(self.view().read(range))
    }

    /// Zero-copy iteration over the slices that make up `range`.
    pub fn chunks(&self, range: Range<u64>) -> Chunks<'_> {
        self.view().chunks(range)
    }

    /// Whether `offset` is a valid edit position (not inside a UTF-8 sequence).
    pub fn is_char_boundary(&self, offset: u64) -> bool {
        self.view().is_char_boundary(offset)
    }

    /// O(1) immutable copy of the current content for background work.
    pub fn snapshot(&mut self) -> Snapshot {
        self.freeze();
        Snapshot {
            tree: self.tree.clone(),
            table: self.table.clone(),
            version: self.version,
            hold: None,
            main: self.main_buf(),
        }
    }

    /// A snapshot for [`Snapshot::plan_replace_all`] in a worker: until the
    /// resulting plan is applied or dropped, the post-save switch to the
    /// saved file (which renumbers buffers) is deferred, so the plan does not
    /// become [`EditError::Stale`] just because a save finished meanwhile.
    pub fn snapshot_for_replace(&mut self) -> Snapshot {
        let mut s = self.snapshot();
        s.hold = Some(Arc::clone(&self.replace_hold));
        s
    }

    // ------------------------------------------------------------------
    // Editing
    // ------------------------------------------------------------------

    fn check_editable(&self) -> Result<(), EditError> {
        if self.load.is_some() {
            Err(EditError::NotReady)
        } else {
            Ok(())
        }
    }

    fn check_range(&self, r: &Range<u64>) -> Result<(), EditError> {
        let v = self.view();
        if r.start > r.end || r.end > v.len() {
            return Err(EditError::OutOfBounds);
        }
        if !v.is_char_boundary(r.start) || !v.is_char_boundary(r.end) {
            return Err(EditError::NotCharBoundary);
        }
        Ok(())
    }

    /// The editable range guard (narrowing), if set: edits may only change
    /// bytes inside it (see [`set_editable_range`](Document::set_editable_range)).
    pub fn editable_range(&self) -> Option<Range<u64>> {
        self.editable.clone()
    }

    /// Sets (or, with `None`, removes) the editable range guard: from now
    /// on every mutating call — [`insert`](Document::insert),
    /// [`delete`](Document::delete), [`replace`](Document::replace),
    /// [`replace_bytes`](Document::replace_bytes),
    /// [`apply_edits`](Document::apply_edits) and
    /// [`apply_typing_edits`](Document::apply_typing_edits),
    /// [`replace_ranges`](Document::replace_ranges),
    /// [`replace_all`](Document::replace_all) and
    /// [`apply_replace_plan`](Document::apply_replace_plan) (transforms,
    /// line ending conversion), [`apply_edit_delta`](Document::apply_edit_delta),
    /// [`undo`](Document::undo) / [`redo`](Document::redo) — refuses a change
    /// to any byte outside `range` with [`EditError::OutsideEditable`]
    /// (undo and redo leave the history as it is).
    ///
    /// The range follows the edits: an insertion at its start or at its end
    /// EXTENDS it (pasting at the first column of the first line, Enter at
    /// the end of the last line); replacing the whole range keeps it around
    /// the new text. Reloading the file removes it. `range` is clamped to
    /// the content.
    pub fn set_editable_range(&mut self, range: Option<Range<u64>>) {
        let len = self.tree.len();
        self.editable = range.map(|r| {
            let s = r.start.min(len);
            s..r.end.clamp(s, len)
        });
    }

    /// `Err(OutsideEditable)` when changing `range` (current offsets) would
    /// touch bytes outside the editable range.
    pub fn check_editable_range(&self, range: &Range<u64>) -> Result<(), EditError> {
        self.guard(range)
    }

    fn guard(&self, r: &Range<u64>) -> Result<(), EditError> {
        match &self.editable {
            Some(g) if r.start < g.start || r.end > g.end || r.start > r.end => {
                Err(EditError::OutsideEditable)
            }
            _ => Ok(()),
        }
    }

    /// Moves the editable range through an edit just applied (start: stays
    /// before text inserted at it; end: goes after text inserted at it).
    fn guard_map(&mut self, span: EditSpan) {
        if let Some(g) = &mut self.editable {
            let s = span.map(g.start, false);
            let e = span.map(g.end, true);
            *g = s..e.max(s);
        }
    }

    /// Checks the steps of an undo (`inverse`) or redo group against the
    /// editable range, in the order they would be applied, without
    /// applying anything.
    fn guard_group(&self, g: &Group, inverse: bool) -> Result<(), EditError> {
        let Some(mut r) = self.editable.clone() else {
            return Ok(());
        };
        let mut check = |span: EditSpan| {
            if span.at < r.start || span.at + span.removed > r.end {
                return Err(EditError::OutsideEditable);
            }
            let s = span.map(r.start, false);
            let e = span.map(r.end, true);
            r = s..e.max(s);
            Ok(())
        };
        if inverse {
            for op in g.ops.iter().rev() {
                check(op_span(op, true))?;
            }
        } else {
            for op in &g.ops {
                check(op_span(op, false))?;
            }
        }
        Ok(())
    }

    /// Inserts `text` at byte offset `at`. Consecutive single-line inserts
    /// that extend each other are merged into one undo step.
    pub fn insert(&mut self, at: u64, text: &str) -> Result<(), EditError> {
        self.check_editable()?;
        self.check_range(&(at..at))?;
        self.guard(&(at..at))?;
        self.insert_raw(at, text.as_bytes());
        Ok(())
    }

    /// Inserts `text` at `at` (checked by the caller: editable, in bounds).
    fn insert_raw(&mut self, at: u64, text: &[u8]) {
        if text.is_empty() {
            return;
        }
        let typing = !text.contains(&b'\n') && !text.contains(&b'\r');
        if !self.current.is_empty() && self.current.len() + text.len() > ADD_CHUNK {
            self.freeze();
        }
        let cur = self.table.len() as u32;
        let start = self.current.len() as u64;
        let n = text.len() as u64;
        self.current.extend_from_slice(text);
        let bufs = Bufs {
            table: &self.table,
            current: &self.current,
        };
        let pieces = add_pieces(&bufs, cur, start, n);
        let pre = self.delta_pre(at, at);
        let bufs = Bufs {
            table: &self.table,
            current: &self.current,
        };
        // Node copies only happen while a snapshot shares the tree; they
        // belong to the snapshot, not to the history.
        if !(pieces.len() == 1 && self.tree.try_extend(at, &pieces[0]).is_some()) {
            self.tree.insert(at, &pieces, &bufs);
        }
        self.record_delta(pre, at, 0, n);
        let mut merged = false;
        if typing && self.hist.can_coalesce && self.hist.depth == 0 {
            let saved = self.hist.saved;
            if let Some(g) = self.hist.undo.last_mut() {
                if g.typing && saved != Some(g.id) && g.ops.len() == 1 {
                    if let Op::Insert {
                        at: gat,
                        len,
                        pieces: gp,
                    } = &mut g.ops[0]
                    {
                        if *gat + *len == at {
                            let mut cost = n;
                            for p in &pieces {
                                let joined = gp.last().and_then(|l| l.join(p, MAX_ADD_PIECE));
                                match (joined, gp.last_mut()) {
                                    (Some(j), Some(l)) => *l = j,
                                    _ => {
                                        gp.push(*p);
                                        cost += PIECE_COST;
                                    }
                                }
                            }
                            *len += n;
                            g.cost += cost;
                            self.hist.total += cost;
                            merged = true;
                        }
                    }
                }
            }
        }
        if !merged {
            let cost = OP_COST + n + PIECE_COST * pieces.len() as u64;
            self.hist
                .push(Op::Insert { at, len: n, pieces }, typing, cost, 0);
        }
        self.hist.can_coalesce = typing;
        self.changed();
    }

    /// Deletes the byte range.
    pub fn delete(&mut self, range: Range<u64>) -> Result<(), EditError> {
        self.check_editable()?;
        self.check_range(&range)?;
        self.guard(&range)?;
        self.delete_raw(range);
        Ok(())
    }

    /// Byte-level edit (hex view): replaces `range` with `bytes`, which need
    /// not be valid UTF-8 nor fall on character boundaries, as one undo step.
    pub fn replace_bytes(&mut self, range: Range<u64>, bytes: &[u8]) -> Result<(), EditError> {
        self.check_editable()?;
        if range.start > range.end || range.end > self.view().len() {
            return Err(EditError::OutOfBounds);
        }
        self.guard(&range)?;
        self.begin_undo_group();
        self.delete_raw(range.clone());
        self.insert_raw(range.start, bytes);
        self.end_undo_group();
        Ok(())
    }

    /// Deletes `range` (checked by the caller: editable, in bounds).
    fn delete_raw(&mut self, range: Range<u64>) {
        if range.is_empty() {
            return;
        }
        let (at, len) = (range.start, range.end - range.start);
        let pre = self.delta_pre(range.start, range.end);
        let bufs = Bufs {
            table: &self.table,
            current: &self.current,
        };
        match self
            .tree
            .range_pieces(range.start, range.end, &bufs, SWAP_PIECES)
        {
            Some(pieces) => {
                self.tree.remove(range.start, range.end, &bufs);
                let cost = OP_COST + PIECE_COST * pieces.len() as u64;
                self.hist
                    .push(Op::Delete { at, len, pieces }, false, cost, 0);
            }
            None => {
                // Huge delete: keep the old version instead of copying
                // millions of pieces; the cost is what only it keeps alive.
                let before = self.tree.clone();
                let cost = OP_COST + self.tree.remove(range.start, range.end, &bufs);
                let change = self.change_of(pre, at, len, 0);
                self.hist.push(
                    Op::Swap(Box::new(Versions {
                        before,
                        after: None,
                        changes: Some(Box::new([change])),
                        span: change.span,
                    })),
                    false,
                    cost,
                    0,
                );
            }
        }
        self.record_delta(pre, at, len, 0);
        self.hist.can_coalesce = false;
        self.changed();
    }

    /// Replaces `range` with `text` as a single undo step.
    pub fn replace(&mut self, range: Range<u64>, text: &str) -> Result<(), EditError> {
        self.check_editable()?;
        self.check_range(&range)?;
        self.guard(&range)?;
        self.begin_undo_group();
        let r = self
            .delete(range.clone())
            .and_then(|_| self.insert(range.start, text));
        self.end_undo_group();
        r
    }

    /// Starts an explicit undo group; nestable. Every edit until the matching
    /// [`end_undo_group`](Document::end_undo_group) is undone at once.
    pub fn begin_undo_group(&mut self) {
        if self.hist.depth == 0 {
            let g = self.hist.new_group(false);
            self.hist.undo.push(g);
            self.hist.can_coalesce = false;
        }
        self.hist.depth += 1;
    }

    pub fn end_undo_group(&mut self) {
        if self.hist.depth == 0 {
            return;
        }
        self.hist.depth -= 1;
        if self.hist.depth == 0 && self.hist.undo.last().is_some_and(|g| g.ops.is_empty()) {
            if let Some(g) = self.hist.undo.pop() {
                if self.hist.saved == Some(g.id) {
                    self.hist.saved = Some(self.hist.marker());
                }
            }
        }
    }

    /// Stops merging subsequent typing into the current undo step (call on
    /// cursor jumps, focus changes, etc.).
    pub fn break_undo_coalescing(&mut self) {
        self.hist.can_coalesce = false;
    }

    pub fn can_undo(&self) -> bool {
        self.hist.depth == 0 && !self.hist.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        self.hist.depth == 0 && !self.hist.redo.is_empty()
    }

    /// Drops the undo/redo history (also releases buffers only it referenced).
    pub fn clear_undo(&mut self) {
        let dirty = self.is_dirty();
        drop_in_background(std::mem::replace(&mut self.hist, History::new()));
        if dirty {
            self.hist.saved = None;
        }
        self.gc_buffers();
    }

    fn apply(&mut self, op: &mut Op, inverse: bool) -> Range<u64> {
        match (op, inverse) {
            (Op::Insert { at, len, pieces }, false) | (Op::Delete { at, len, pieces }, true) => {
                let pre = self.delta_pre(*at, *at);
                let bufs = Bufs {
                    table: &self.table,
                    current: &self.current,
                };
                self.tree.insert(*at, pieces, &bufs);
                self.record_delta(pre, *at, 0, *len);
                *at..*at + *len
            }
            (Op::Insert { at, len, .. }, true) | (Op::Delete { at, len, .. }, false) => {
                let pre = self.delta_pre(*at, *at + *len);
                let bufs = Bufs {
                    table: &self.table,
                    current: &self.current,
                };
                self.tree.remove(*at, *at + *len, &bufs);
                self.record_delta(pre, *at, *len, 0);
                *at..*at
            }
            (Op::Swap(v), true) => {
                self.guard_map(v.span.inverse());
                v.after = Some(std::mem::replace(&mut self.tree, v.before.clone()));
                // Undone: the inverse edits, last first.
                self.changes.record_batch(
                    v.changes
                        .as_ref()
                        .map(|cs| cs.iter().rev().map(Change::inverse).collect()),
                );
                0..0
            }
            (Op::Swap(v), false) => {
                self.guard_map(v.span);
                if let Some(a) = v.after.take() {
                    self.tree = a;
                }
                self.changes
                    .record_batch(v.changes.as_ref().map(|cs| cs.to_vec()));
                0..0
            }
        }
    }

    /// Line facts of the range `start..end` an edit is about to replace
    /// (`None` while those lines are not indexed): its first line, the line
    /// of `end`, whether `start` is a line start and whether `end` is.
    fn delta_pre(&self, start: u64, end: u64) -> Option<DeltaPre> {
        let v = self.view();
        let line = v.line_of_offset(start)?;
        let old_end = v.line_of_offset(end)?;
        Some(DeltaPre {
            line,
            old_end,
            at_line_start: v.line_start(line) == Some(start),
            end_at_line_start: end > start && v.line_start(old_end) == Some(end),
        })
    }

    /// The [`Change`] of an edit just applied: `removed` bytes at `at`
    /// replaced by `inserted` bytes, `pre` taken by
    /// [`delta_pre`](Self::delta_pre) before it.
    fn change_of(&self, pre: Option<DeltaPre>, at: u64, removed: u64, inserted: u64) -> Change {
        let lines = pre.and_then(|p| {
            let v = self.view();
            let new_end = v.line_of_offset(at + inserted)?;
            let new_end_at_start = v.line_start(new_end) == Some(at + inserted);
            Some(p.delta(removed, new_end, new_end_at_start))
        });
        Change {
            span: EditSpan::new(at, removed, inserted),
            lines,
        }
    }

    /// Logs an edit just applied (see [`change_of`](Self::change_of)).
    fn record_delta(&mut self, pre: Option<DeltaPre>, at: u64, removed: u64, inserted: u64) {
        let c = self.change_of(pre, at, removed, inserted);
        self.changes.record(c);
        self.guard_map(c.span);
    }

    /// The changes of a batch of edits about to be applied: `(range, new
    /// text)` on sorted, non-overlapping offsets of the current content.
    /// Listed last edit first, so each is in the offsets the previous ones
    /// leave (each edit is applied after every later one). `None` for
    /// batches too big to log (an unknown change).
    ///
    /// Line numbers are worked out from the bytes around each edit and its
    /// new text, so terminators joined or split at its ends (`\r` + `\n`)
    /// are counted exactly; an edit whose lines are not indexed yet has
    /// unknown lines.
    fn batch_changes(&self, edits: &[(Range<u64>, &[u8])]) -> Option<Vec<Change>> {
        if edits.len() > crate::change_log::MAX_BATCH {
            return None;
        }
        let v = self.view();
        // The byte right after each edit's range once every later edit is
        // applied (a later edit touching the range end replaces it).
        let mut next: Vec<Option<u8>> = vec![None; edits.len()];
        for i in (0..edits.len()).rev() {
            let end = edits[i].0.end;
            next[i] = match edits.get(i + 1) {
                Some((r2, t2)) if r2.start == end => t2.first().copied().or(next[i + 1]),
                _ => v.byte_at(end),
            };
        }
        let lines_of = |r: &Range<u64>, t: &[u8], n: Option<u8>| -> Option<LineDelta> {
            let prev = r.start.checked_sub(1).and_then(|p| v.byte_at(p));
            // Line starts in 0..r.start (exclusive of r.start itself).
            let base = match r.start.checked_sub(1) {
                Some(p) => v.line_of_offset(p)?,
                None => 0,
            };
            let first = if r.is_empty() { n } else { v.byte_at(r.start) };
            let start_break = r.start > 0 && starts_line(prev, first);
            let line = base + u64::from(start_break);
            let at_line_start = r.start == 0 || start_break;
            let (old_end, end_at_start) = if r.is_empty() {
                (line, false)
            } else {
                let last = v.byte_at(r.end - 1);
                let b = starts_line(last, n);
                (v.line_of_offset(r.end - 1)? + u64::from(b), b)
            };
            // The new text between the unchanged byte before it and `n`.
            let mut count = 0u64;
            let mut p = prev;
            let mut at = r.start;
            for &b in t {
                count += u64::from(at > 0 && starts_line(p, Some(b)));
                p = Some(b);
                at += 1;
            }
            let brk = at > 0 && starts_line(p, n);
            count += u64::from(brk);
            let pre = DeltaPre {
                line,
                old_end,
                at_line_start,
                end_at_line_start: end_at_start,
            };
            Some(pre.delta(r.end - r.start, base + count, brk))
        };
        Some(
            edits
                .iter()
                .enumerate()
                .rev()
                .map(|(i, (r, t))| Change {
                    span: EditSpan::new(r.start, r.end - r.start, t.len() as u64),
                    lines: lines_of(r, t, next[i]),
                })
                .collect(),
        )
    }

    /// Lowest byte offset whose content may differ from what it was at
    /// `version` (`None` if nothing changed since). Offsets before it hold
    /// the same bytes as then. Conservative: `Some(0)` when the changes
    /// since `version` are not all known (load, reload, replace all, too
    /// many versions ago). Used to invalidate caches of derived data
    /// (syntax highlighting checkpoints).
    pub fn changed_since(&self, version: u64) -> Option<u64> {
        self.changes.changed_since(version, self.version)
    }

    /// The edits made since `version`, in order (each in the offsets left
    /// by the previous ones): `Some(vec![])` if nothing changed, `None` when
    /// they are not all known (load, reload, replace all, too many versions
    /// ago). Used to keep track of changed lines.
    pub fn edits_since(&self, version: u64) -> Option<Vec<EditSpan>> {
        self.changes.edits_since(version, self.version)
    }

    /// Maps positions `(offset, after)` taken at document version `since`
    /// to the current content, through the edits made since then (see
    /// [`EditSpan::map`]). Returns false, leaving `offs` unchanged, when
    /// those edits are not known any more (too old, a bulk change, a
    /// reload): the caller should then just clamp its positions.
    pub fn map_offsets_since(&self, since: u64, offs: &mut [(u64, bool)]) -> bool {
        self.changes.map_offsets_since(since, self.version, offs)
    }

    /// How lines moved since `version` (an earlier [`version`](Document::version)
    /// of this document): the deltas of every edit since, in order, to
    /// replay with [`LineDelta::map_line`]. `None` when that is unknown
    /// (bulk replacements, too far behind, reloaded content): keep line
    /// numbers as they are then.
    pub fn line_changes_since(&self, version: u64) -> Option<Vec<LineDelta>> {
        self.changes.line_changes_since(version, self.version)
    }

    /// Whether the step [`undo`](Document::undo) would revert is a bulk
    /// operation ("replace all"): it has no single affected range, so the
    /// range it returns is meaningless for cursor placement.
    pub fn undo_is_bulk(&self) -> bool {
        self.hist
            .undo
            .last()
            .is_some_and(|g| g.ops.iter().any(|o| matches!(o, Op::Swap(_))))
    }

    /// Like [`undo_is_bulk`](Document::undo_is_bulk) for [`redo`](Document::redo).
    pub fn redo_is_bulk(&self) -> bool {
        self.hist
            .redo
            .last()
            .is_some_and(|g| g.ops.iter().any(|o| matches!(o, Op::Swap(_))))
    }

    /// Undoes the last step (O(1) for bulk steps such as "replace all").
    /// Returns the affected range (inserted text, or an empty range where
    /// text was removed) for cursor placement.
    pub fn undo(&mut self) -> Option<Range<u64>> {
        self.try_undo().ok().flatten()
    }

    /// [`undo`](Document::undo) telling why nothing was undone: a step that
    /// would change text outside the editable range is refused with
    /// [`EditError::OutsideEditable`] and stays the next step to undo
    /// (nothing is skipped or reordered). `Ok(None)`: nothing to undo.
    pub fn try_undo(&mut self) -> Result<Option<Range<u64>>, EditError> {
        if self.load.is_some() {
            return Err(EditError::NotReady);
        }
        if self.hist.depth > 0 {
            return Ok(None);
        }
        let Some(g) = self.hist.undo.last() else {
            return Ok(None);
        };
        self.guard_group(g, true)?;
        let Some(mut g) = self.hist.undo.pop() else {
            return Ok(None);
        };
        let mut r = None;
        for op in g.ops.iter_mut().rev() {
            r = Some(self.apply(op, true));
        }
        self.hist.redo.push(g);
        self.after_undo_redo();
        Ok(r)
    }

    /// Redoes the last undone step.
    pub fn redo(&mut self) -> Option<Range<u64>> {
        self.try_redo().ok().flatten()
    }

    /// [`redo`](Document::redo) telling why nothing was redone (see
    /// [`try_undo`](Document::try_undo)).
    pub fn try_redo(&mut self) -> Result<Option<Range<u64>>, EditError> {
        if self.load.is_some() {
            return Err(EditError::NotReady);
        }
        if self.hist.depth > 0 {
            return Ok(None);
        }
        let Some(g) = self.hist.redo.last() else {
            return Ok(None);
        };
        self.guard_group(g, false)?;
        let Some(mut g) = self.hist.redo.pop() else {
            return Ok(None);
        };
        let mut r = None;
        for op in g.ops.iter_mut() {
            r = Some(self.apply(op, false));
        }
        self.hist.undo.push(g);
        self.after_undo_redo();
        Ok(r)
    }

    /// Undo/redo allocate nothing worth trimming and must not drop the step
    /// they just moved (redo after undoing a step larger than the limit).
    fn after_undo_redo(&mut self) {
        self.hist.can_coalesce = false;
        self.version += 1;
        self.changes.commit(self.version);
        self.refresh();
    }

    // ------------------------------------------------------------------
    // Search
    // ------------------------------------------------------------------

    /// First match starting at or after `from`. Runs on the calling thread;
    /// for multi-GB documents prefer `snapshot().find_next` in a worker.
    pub fn find_next(&self, m: &Matcher, from: u64) -> Option<Range<u64>> {
        search::find_next(&self.view(), m, from)
    }

    /// Last match starting before `before`.
    pub fn find_prev(&self, m: &Matcher, before: u64) -> Option<Range<u64>> {
        search::find_prev(&self.view(), m, before)
    }

    /// Finds every match in a background thread, streaming results. At most
    /// `report_limit` match ranges are delivered (use
    /// [`MAX_HIGHLIGHT_MATCHES`](crate::MAX_HIGHLIGHT_MATCHES) for highlighting);
    /// the scan always continues to the end so [`FindAll::found`] is the
    /// total count.
    pub fn find_all(&mut self, m: &Matcher, report_limit: Option<u64>) -> FindAll {
        FindAll::spawn(self.snapshot(), m.clone(), report_limit)
    }

    /// Replaces every match with `replacement` as one undo step and returns
    /// the number of replacements. In regex mode `$1`, `${name}` expand to
    /// capture groups. The new piece tree is built bottom-up in
    /// O(pieces + matches), with every replacement sharing one copy of the
    /// replacement text. For huge documents run
    /// [`Snapshot::plan_replace_all`] in a worker and apply it with
    /// [`apply_replace_plan`](Document::apply_replace_plan).
    pub fn replace_all(&mut self, m: &Matcher, replacement: &str) -> Result<u64, EditError> {
        self.check_editable()?;
        let plan = self
            .snapshot()
            .plan_replace_all(m, replacement, None, None)
            .ok_or(EditError::Stale)?;
        self.apply_replace_plan(plan)
    }

    /// Applies a plan from [`Snapshot::plan_replace_all`] as one undo step,
    /// in O(1). Fails with [`EditError::Stale`] if the document changed since
    /// the snapshot was taken.
    pub fn apply_replace_plan(&mut self, plan: ReplacePlan) -> Result<u64, EditError> {
        self.check_editable()?;
        self.freeze();
        if plan.version != self.version || plan.table_len != self.table.len() {
            return Err(EditError::Stale);
        }
        if plan.count == 0 {
            return Ok(0);
        }
        // What the plan changes, in the current offsets (its tree is the
        // whole new content).
        let span = plan.span.clone().unwrap_or(0..self.tree.len());
        self.guard(&span)?;
        let removed = span.end - span.start;
        let inserted = (removed + plan.tree.len()).saturating_sub(self.tree.len());
        let span = EditSpan::new(span.start, removed, inserted);
        let ReplacePlan {
            blocks,
            mem,
            tree,
            count,
            ..
        } = plan;
        // Spilled text lives in a temp file, not in memory: it is charged to
        // the disk budget instead.
        let disk = blocks
            .iter()
            .map(|b| match b {
                Buf::Original(o) => o.len(),
                Buf::Add(_) => 0,
            })
            .sum();
        self.table.extend(blocks);
        // Replace all: an unknown change.
        self.swap_tree(tree, mem, disk, None, span);
        Ok(count)
    }

    /// Installs a bulk-built tree as one undo step. The new tree shares no
    /// node with the old one, which only the history keeps alive from now on.
    /// `changes`: its edits in order when known (see [`ChangeLog`]).
    fn swap_tree(
        &mut self,
        tree: Tree,
        text: u64,
        disk: u64,
        changes: Option<Vec<Change>>,
        span: EditSpan,
    ) {
        let changes = changes.filter(|c| c.len() <= crate::change_log::MAX_BATCH);
        self.changes.record_batch(changes.clone());
        self.guard_map(span);
        let before = std::mem::replace(&mut self.tree, tree);
        let logged = changes
            .as_ref()
            .map_or(0, |c| (c.len() * std::mem::size_of::<Change>()) as u64);
        let cost = OP_COST + before.mem_bytes() + text + logged;
        self.hist.push(
            Op::Swap(Box::new(Versions {
                before,
                after: None,
                changes: changes.map(Vec::into_boxed_slice),
                span,
            })),
            false,
            cost,
            disk,
        );
        self.hist.can_coalesce = false;
        self.changed();
    }

    /// Replaces each of the sorted, non-overlapping `ranges` (e.g. collected
    /// with [`find_all`](Document::find_all)) with `replacement`, as one undo
    /// step.
    pub fn replace_ranges(
        &mut self,
        ranges: &[Range<u64>],
        replacement: &str,
    ) -> Result<u64, EditError> {
        self.check_editable()?;
        let len = self.tree.len();
        let mut prev = 0;
        for r in ranges {
            if r.start < prev {
                return Err(EditError::InvalidRanges);
            }
            if r.start > r.end || r.end > len {
                return Err(EditError::OutOfBounds);
            }
            self.guard(r)?;
            prev = r.end;
        }
        if ranges.is_empty() {
            return Ok(0);
        }
        // Many ranges over a file read with unbuffered I/O: stream the
        // document in windows (read from disk) and check and cut at every
        // range with the bytes in hand, instead of reading around each one
        // through the mapping (which pages the file into memory) or with one
        // small unbuffered request per cut (slow).
        let streamed = self.view().has_direct() && ranges.len() as u64 >= len / search::WINDOW;
        if !streamed {
            for r in ranges {
                self.check_range(r)?;
            }
        }
        if !self.current.is_empty() && self.current.len() + replacement.len() > ADD_CHUNK {
            self.freeze();
        }
        let cur = self.table.len() as u32;
        let start = self.current.len() as u64;
        self.current.extend_from_slice(replacement.as_bytes());
        let bufs = Bufs {
            table: &self.table,
            current: &self.current,
        };
        let rep = add_pieces(&bufs, cur, start, replacement.len() as u64);
        let view = View {
            tree: &self.tree,
            bufs,
        };
        let mut sp = Splicer::new(&self.tree);
        let mut rest = ranges;
        let mut bad = false;
        if streamed {
            let mut scratch = Scratch::new();
            let mut ws = 0;
            'windows: while ws < len && !rest.is_empty() {
                ws = ws.max(sp.pos());
                let we = (ws + search::WINDOW).min(len);
                // One byte more, for the char boundary check at `we`.
                let hay = view.read_bulk(ws..(we + 1).min(len), &mut scratch);
                let boundary = |off: u64| match off.checked_sub(ws).map(|i| hay.get(i as usize)) {
                    _ if off == len => true,
                    Some(Some(&c)) => (c & 0xC0) != 0x80,
                    _ => view.is_char_boundary(off),
                };
                while let Some(r) = rest.first().filter(|r| r.start <= we) {
                    if !boundary(r.start) || !boundary(r.end) {
                        bad = true;
                        break 'windows;
                    }
                    sp.copy_to_with(r.start, &bufs, hay, ws);
                    for p in &rep {
                        sp.out.push(*p);
                    }
                    sp.skip_to(r.end);
                    rest = &rest[1..];
                }
                sp.copy_to_with(we, &bufs, hay, ws);
                ws = we;
            }
        }
        if bad {
            self.current.truncate(start as usize);
            return Err(EditError::NotCharBoundary);
        }
        for r in rest {
            sp.copy_to(r.start, &bufs);
            for p in &rep {
                sp.out.push(*p);
            }
            sp.skip_to(r.end);
        }
        let tree = sp.finish(self.tree.len(), &bufs);
        let n = replacement.len() as u64;
        let changes = if ranges.len() > crate::change_log::MAX_BATCH {
            None
        } else {
            let edits: Vec<(Range<u64>, &[u8])> = ranges
                .iter()
                .map(|r| (r.clone(), replacement.as_bytes()))
                .collect();
            self.batch_changes(&edits)
        };
        let span = covering_span(ranges.iter().map(|r| (r.clone(), n)));
        self.swap_tree(tree, n, 0, changes, span);
        Ok(ranges.len() as u64)
    }

    /// Applies a batch of edits (multiple cursors / selections) atomically,
    /// as ONE undo step. Each edit replaces its range with its text; ranges
    /// are offsets in the document *before* the batch and must be sorted and
    /// non-overlapping (touching is allowed: `2..2` then `2..4`).
    ///
    /// Small batches (or a document with many pieces relative to the batch)
    /// are applied as individual tree edits from the end backwards inside an
    /// undo group, O(k·log n). Large batches are spliced into a new tree in
    /// one pass, O(pieces + k), recorded as a version swap so that undo/redo
    /// stay O(1) however many cursors there were. Nothing changes on error.
    pub fn apply_edits<S: AsRef<str>>(
        &mut self,
        edits: &[(Range<u64>, S)],
    ) -> Result<(), EditError> {
        self.check_editable()?;
        let mut prev = 0;
        for (r, _) in edits {
            if r.start < prev {
                return Err(EditError::InvalidRanges);
            }
            self.check_range(r)?;
            self.guard(r)?;
            prev = r.end;
        }
        let edits: Vec<&(Range<u64>, S)> = edits
            .iter()
            .filter(|(r, t)| !r.is_empty() || !t.as_ref().is_empty())
            .collect();
        if edits.is_empty() {
            return Ok(());
        }
        let k = edits.len() as u64;
        if k <= BATCH_SEQUENTIAL || k * 32 <= self.tree.piece_count() {
            self.begin_undo_group();
            for (r, t) in edits.iter().rev().map(|e| (&e.0, e.1.as_ref())) {
                // Validated above; later edits never move earlier offsets.
                let res = if r.is_empty() {
                    self.insert(r.start, t)
                } else if t.is_empty() {
                    self.delete(r.clone())
                } else {
                    self.delete(r.clone()).and_then(|_| self.insert(r.start, t))
                };
                if let Err(e) = res {
                    debug_assert!(false, "validated batch edit failed: {e:?}");
                    self.end_undo_group();
                    return Err(e);
                }
            }
            self.end_undo_group();
            return Ok(());
        }
        let total: usize = edits.iter().map(|e| e.1.as_ref().len()).sum();
        // Logged last edit first (earlier edits keep their offsets and
        // line numbers while later ones are applied).
        let changes = if edits.len() > crate::change_log::MAX_BATCH {
            None
        } else {
            let list: Vec<(Range<u64>, &[u8])> = edits
                .iter()
                .map(|(r, t)| (r.clone(), t.as_ref().as_bytes()))
                .collect();
            self.batch_changes(&list)
        };
        if !self.current.is_empty() && self.current.len() + total > ADD_CHUNK {
            self.freeze();
        }
        let cur = self.table.len() as u32;
        let base = self.current.len() as u64;
        for e in &edits {
            self.current.extend_from_slice(e.1.as_ref().as_bytes());
        }
        let bufs = Bufs {
            table: &self.table,
            current: &self.current,
        };
        let mut sp = Splicer::new(&self.tree);
        let mut start = base;
        for e in &edits {
            let n = e.1.as_ref().len() as u64;
            sp.copy_to(e.0.start, &bufs);
            for p in add_pieces(&bufs, cur, start, n) {
                sp.out.push(p);
            }
            sp.skip_to(e.0.end);
            start += n;
        }
        let tree = sp.finish(self.tree.len(), &bufs);
        let span = covering_span(
            edits
                .iter()
                .map(|e| (e.0.clone(), e.1.as_ref().len() as u64)),
        );
        self.swap_tree(tree, total as u64, 0, changes, span);
        Ok(())
    }

    /// [`apply_edits`](Document::apply_edits) for typing at several carets:
    /// like typing at one caret, consecutive batches without line breaks
    /// form one undo step until
    /// [`break_undo_coalescing`](Document::break_undo_coalescing) (a typing
    /// pause, a caret move) or another kind of edit. The saved state always
    /// stays a step boundary.
    pub fn apply_typing_edits<S: AsRef<str>>(
        &mut self,
        edits: &[(Range<u64>, S)],
    ) -> Result<(), EditError> {
        let coalesce = self.hist.can_coalesce && self.hist.depth == 0;
        let before = self.hist.undo.len();
        let version = self.version;
        self.apply_edits(edits)?;
        if self.version == version || self.hist.undo.len() != before + 1 {
            // Nothing applied, or the history was trimmed meanwhile.
            return Ok(());
        }
        let typing = edits
            .iter()
            .all(|(_, t)| !t.as_ref().contains(['\n', '\r']));
        if coalesce && typing && before > 0 {
            let saved = self.hist.saved;
            let prev = &self.hist.undo[before - 1];
            if prev.typing && saved != Some(prev.id) {
                let g = self.hist.undo.pop().expect("new group");
                let prev = self.hist.undo.last_mut().expect("previous group");
                prev.ops.extend(g.ops);
                prev.cost += g.cost;
                prev.disk += g.disk;
            }
        }
        if let Some(g) = self.hist.undo.last_mut() {
            g.typing = typing;
        }
        self.hist.can_coalesce = typing;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Saving
    // ------------------------------------------------------------------

    /// Starts saving to the document's path in the background. Completion is
    /// reported by [`poll`](Document::poll) as [`DocEvent::Saved`] /
    /// [`DocEvent::SaveFailed`] / [`DocEvent::SaveConflict`]. Editing may
    /// continue meanwhile. Errors carrying a [`SaveConflict`] need the
    /// user's decision; retry with [`save_with`](Document::save_with).
    pub fn save(&mut self) -> io::Result<()> {
        self.save_with(SaveOptions::default())
    }

    /// [`save`](Document::save) with options (e.g. after the user confirmed
    /// a [`SaveConflict`]).
    pub fn save_with(&mut self, opts: SaveOptions) -> io::Result<()> {
        let p = self
            .path
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "document has no path"))?;
        self.start_save(p, opts, true).map(|_| ())
    }

    /// Starts saving to `path` in the background; on success the document
    /// adopts the new path and encoding.
    pub fn save_as(&mut self, path: impl AsRef<Path>, opts: SaveOptions) -> io::Result<()> {
        self.start_save(path.as_ref().to_path_buf(), opts, true)
            .map(|_| ())
    }

    /// Saves to the document's path, blocking until done.
    pub fn save_blocking(&mut self) -> io::Result<SaveReport> {
        self.save_blocking_with(SaveOptions::default())
    }

    /// Saves to the document's path with options, blocking until done.
    pub fn save_blocking_with(&mut self, opts: SaveOptions) -> io::Result<SaveReport> {
        let p = self
            .path
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "document has no path"))?;
        self.start_save(p, opts, false)
            .and_then(|r| r.ok_or_else(|| io::Error::other("no report")))
    }

    /// Saves to `path`, blocking until done.
    pub fn save_as_blocking(
        &mut self,
        path: impl AsRef<Path>,
        opts: SaveOptions,
    ) -> io::Result<SaveReport> {
        self.start_save(path.as_ref().to_path_buf(), opts, false)
            .and_then(|r| r.ok_or_else(|| io::Error::other("no report")))
    }

    /// Progress of a background save (0.0–1.0), or `None` if none is running.
    pub fn save_progress(&self) -> Option<f32> {
        self.save.as_ref().map(|j| {
            if j.total == 0 {
                1.0
            } else {
                (j.progress.load(Ordering::Relaxed) as f64 / j.total as f64) as f32
            }
        })
    }

    pub fn is_saving(&self) -> bool {
        self.save.is_some()
    }

    /// True when a file this document reads from (memory-mapped) was
    /// truncated or rewritten in place by another program since it was
    /// opened: the vanished part reads as NUL bytes, so saving would write
    /// them (saves are refused with [`SaveConflict::SourceDamaged`] unless
    /// [`SaveOptions::allow_damaged`] is set). Reload to see the new file.
    pub fn source_damaged(&self) -> bool {
        self.table
            .iter()
            .any(|b| matches!(b, Buf::Original(o) if o.source.damaged()))
    }

    /// Whether `target` is the file this document was opened from / last
    /// saved to.
    fn is_own_path(&self, target: &Path) -> bool {
        self.path.as_deref().is_some_and(|p| {
            p == target
                || matches!(
                    (fs::canonicalize(p), fs::canonicalize(target)),
                    (Ok(a), Ok(b)) if a == b
                )
        })
    }

    fn start_save(
        &mut self,
        target: PathBuf,
        opts: SaveOptions,
        background: bool,
    ) -> io::Result<Option<SaveReport>> {
        if self.save.is_some() {
            return Err(io::Error::other("a save is already in progress"));
        }
        if self.load.is_some() {
            return Err(io::Error::other("document is still loading"));
        }
        // Raw bytes are written back as they are: converting them as text
        // would lose every byte that is not valid UTF-8.
        if self.binary
            && (opts.encoding.unwrap_or(self.encoding) != Encoding::Utf8
                || opts.bom.unwrap_or(self.bom))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Un documento abierto como binario se guarda byte a byte: no se puede convertir a otra codificación ni añadir BOM",
            ));
        }
        // Through symbolic links: the link stays, its target is written.
        let real = resolve_save_target(&target)?;
        if !opts.allow_damaged && self.source_damaged() {
            return Err(SaveConflict::SourceDamaged.into_error());
        }
        if !opts.overwrite_changed && self.is_own_path(&target) && self.check_external_change() {
            return Err(SaveConflict::ExternalChange.into_error());
        }
        let old = fs::metadata(&real).ok().filter(|m| m.is_file());
        let in_place = opts.method == SaveMethod::InPlace && old.is_some();
        // In place needs to open the file for writing: find out now, before
        // anything is staged (on Windows our own mapping denies that until
        // the document switches to the staged copy, so only Unix checks).
        #[cfg(unix)]
        if in_place {
            if let Err(e) = fs::OpenOptions::new().write(true).open(&real) {
                return Err(io::Error::new(
                    e.kind(),
                    format!("No se puede escribir en «{}»: {e}", target.display()),
                ));
            }
        }
        if opts.method == SaveMethod::Auto && old.is_some() {
            if let Some(id) = identify(&real).filter(|id| id.links > 1) {
                return Err(SaveConflict::HardLinks(id.links).into_error());
            }
        }
        #[cfg(unix)]
        if let (Some(m), false) = (&old, in_place) {
            if let Some(e) = crate::source_unix::foreign_owner(m) {
                return Err(offer_in_place(&real, e.to_string()).unwrap_or(e));
            }
        }
        // The temp file is created here, not in the background, so that a
        // folder we cannot write to is reported right away (with the in-place
        // alternative when the file itself is writable).
        let dir = parent_dir(&real);
        let tmp = match TempFile::create_in(&dir, old.as_ref().map_or(0, preserved_attributes)) {
            Ok(t) => t,
            // In place only stages the content: any local folder will do.
            Err(e) if in_place => TempFile::create_in(&std::env::temp_dir(), 0).map_err(|_| e)?,
            Err(e) if folder_refused(&e) => {
                let why = format!(
                    "No se puede crear un archivo en la carpeta «{}» ({e})",
                    dir.display()
                );
                let offer = old
                    .as_ref()
                    .and_then(|_| offer_in_place(&real, why.clone()));
                return Err(offer.unwrap_or_else(|| {
                    io::Error::new(
                        e.kind(),
                        format!("{why}. Usa «Guardar como» en otra carpeta"),
                    )
                }));
            }
            Err(e) => return Err(e),
        };
        let encoding = opts.encoding.unwrap_or(self.encoding);
        let bom = opts.bom.unwrap_or(if encoding == self.encoding {
            self.bom
        } else {
            encoding.default_bom()
        });
        let snap = self.snapshot();
        // Typing after this point must start a new undo step so the saved
        // marker identifies exactly the saved content.
        self.hist.can_coalesce = false;
        let job = SaveJob {
            target,
            real: real.clone(),
            opts,
            encoding,
            bom,
            version: self.version,
            marker: self.hist.marker(),
            progress: Arc::new(AtomicU64::new(0)),
            total: snap.len(),
            in_place,
            background,
            slot: Arc::new(Mutex::new(None)),
            copy: None,
            backup_error: Arc::new(Mutex::new(None)),
        };
        let progress = Arc::clone(&job.progress);
        let backup = job
            .opts
            .backup
            .clone()
            .filter(|_| old.is_some())
            .map(|b| (real.clone(), b, Arc::clone(&job.backup_error)));
        let read_mode = self.params.read_mode;
        // Owner, permissions and attributes come from the replaced file; an
        // in-place save keeps the file itself, so the staged copy needs none.
        let replaced = (old.is_some() && !in_place).then_some(real);
        let work = move || {
            if let Some((from, to, err)) = &backup {
                if let Err(e) = copy_backup(from, to) {
                    put_slot(err, format!("«{}»: {e}", to.display()));
                }
            }
            write_temp(
                &snap,
                tmp,
                replaced.as_deref(),
                encoding,
                bom,
                read_mode,
                &progress,
            )
        };
        if background {
            let slot = Arc::clone(&job.slot);
            thread::Builder::new()
                .name("myedit-save".into())
                .spawn(move || put_slot(&slot, work()))?;
            self.save = Some(job);
            Ok(None)
        } else {
            let res = work();
            self.finish_save(job, res)
        }
    }

    fn maps_path(&self, target: &Path) -> bool {
        let Ok(t) = fs::canonicalize(target) else {
            return false;
        };
        self.table.iter().any(|b| match b {
            Buf::Original(o) => o
                .source
                .path()
                .and_then(|p| fs::canonicalize(p).ok())
                .is_some_and(|p| p == t),
            Buf::Add(_) => false,
        })
    }

    /// Second half of a save, once the content is in the temp file. `None`
    /// while an in-place save still copies it in the background.
    fn finish_save(
        &mut self,
        job: SaveJob,
        res: io::Result<(TempFile, u64)>,
    ) -> io::Result<Option<SaveReport>> {
        // The source may have shrunk while it was being written out: those
        // bytes went to the temp file as NULs (or the write failed). Nothing
        // is replaced then.
        let damaged = !job.opts.allow_damaged && self.source_damaged();
        let (tmp, unmappable) = match res {
            Err(_) if damaged => return Err(SaveConflict::SourceDamaged.into_error()),
            r => r?,
        };
        if damaged {
            return Err(SaveConflict::SourceDamaged.into_error());
        }
        if job.in_place {
            return self.start_copy_in_place(job, tmp, unmappable);
        }
        if let Err(e) = rename_with_retry(&tmp.path, &job.real) {
            // Causes the user can fix (read-only file, file open in another
            // program) are reported as they are; the document, its history
            // and its dirty state stay untouched.
            if let Some(blocker) = replace_blocker(&job.real) {
                return Err(blocker);
            }
            #[cfg(unix)]
            if let Some(c) = rename_needs_in_place(&e, &job.real) {
                return Err(c);
            }
            if !self.maps_path(&job.real) || !mapped_fallback_can_help(&e) {
                return Err(e);
            }
            return self
                .replace_mapped_fallback(tmp, &job, unmappable, e)
                .map(Some);
        }
        let _ = tmp.disarm();
        Ok(Some(self.adopt_saved(
            &job,
            job.marker,
            job.version,
            unmappable,
        )))
    }

    /// The file on disk now holds the content of history marker `marker`
    /// (document version `version`): adopt path, encoding and saved state,
    /// and map the new file in the background.
    fn adopt_saved(
        &mut self,
        job: &SaveJob,
        marker: u64,
        version: u64,
        unmappable: u64,
    ) -> SaveReport {
        let report = SaveReport {
            path: job.target.clone(),
            bytes_written: fs::metadata(&job.real).map(|m| m.len()).unwrap_or(0),
            encoding: job.encoding,
            unmappable_chars: unmappable,
            backup_error: take_slot(&job.backup_error),
        };
        self.path = Some(job.target.clone());
        self.encoding = job.encoding;
        self.bom = job.bom;
        self.hist.saved = Some(marker);
        self.stamp = FileStamp::read(&job.real);
        self.remap = None;
        // The original is the content as it was before this save: not the
        // file any more until the saved file is mapped (see `poll`).
        self.base_is_file = false;
        let local = self.force_local || needs_local_copy(&job.real);
        if job.encoding == Encoding::Utf8 && !local {
            // Map the new file and index it in the background; switch to it
            // once indexed if nothing was edited meanwhile (see `poll`).
            if let Ok((file, shared_write)) = open_shared(&job.real) {
                if let Ok(src) = Source::map(file, Some(job.real.clone()), false) {
                    let src = if shared_write {
                        src.without_direct()
                    } else {
                        src
                    };
                    let start = if job.bom {
                        Encoding::Utf8.bom().len()
                    } else {
                        0
                    };
                    let (o, _) = Original::new(
                        Arc::new(src.with_start(start)),
                        self.params,
                        IndexMode::Background,
                    );
                    self.remap = Some(PendingRemap {
                        original: o,
                        version,
                    });
                    self.shared_write = shared_write;
                }
            }
        }
        if local {
            // Never map a network/removable file; keep showing our copy.
            self.local_copy = true;
        }
        report
    }

    /// Makes the written temp file (UTF-8 content of the current version)
    /// the document's only buffer: every mapping of the old file is dropped,
    /// which necessarily drops the undo history that references it. The
    /// document stays dirty until the caller records a save. The temp file
    /// is deleted once nothing maps it any more (unless relocated).
    fn install_staged(&mut self, tmp: TempFile, bom: bool) -> io::Result<(Arc<Source>, PathBuf)> {
        // Build the replacement before touching any state; on error `tmp` is
        // deleted on drop and the document is unchanged.
        let (file, _) = open_shared(&tmp.path)?;
        let src = Source::map(file, Some(tmp.path.clone()), true)?;
        let start = if bom { Encoding::Utf8.bom().len() } else { 0 };
        let src = Arc::new(src.with_start(start));
        let (o, _) = Original::new(Arc::clone(&src), self.params, IndexMode::Background);
        // From here on the temp file belongs to `src`.
        let tmp_path = tmp.disarm();
        let line_ending = self.line_ending;
        self.tree = Tree::default();
        self.hist = History::new();
        self.table.clear();
        self.current.clear();
        self.main = None;
        self.remap = None;
        self.install_main(o);
        // The staged content is not the file (yet).
        self.base_is_file = false;
        self.line_ending = line_ending;
        self.hist.saved = None; // dirty until the file on disk matches
        self.version += 1;
        Ok((src, tmp_path))
    }

    /// In-place save, second stage: the content is in `tmp`; copy it into
    /// the existing file (its inode, hard links, owner and attributes stay).
    /// If the document maps that file, it first switches to the temp copy
    /// (dropping the undo history), since the copy overwrites what the
    /// mapping shows.
    fn start_copy_in_place(
        &mut self,
        mut job: SaveJob,
        tmp: TempFile,
        unmappable: u64,
    ) -> io::Result<Option<SaveReport>> {
        // Crash safety: the staged content is recorded (e.g. as a recovery
        // file) before the file starts being overwritten; if that fails,
        // nothing is overwritten.
        if let Some(hook) = self.staged_hook.as_mut() {
            let info = StagedSave {
                staged: tmp.path.clone(),
                target: job.real.clone(),
                encoding: job.encoding,
                bom: job.bom,
                line_ending: self.line_ending,
            };
            if let Err(e) = hook(&info) {
                return Err(io::Error::new(
                    e.kind(),
                    format!("No se ha guardado en el sitio: no se pudo preparar la recuperación ante un cierre inesperado ({e})"),
                ));
            }
        }
        // A pending switch to the file of an earlier save maps (on Windows:
        // locks) the file about to be overwritten; it is redone afterwards.
        self.remap = None;
        let (staged_path, staged, marker, version) = if self.maps_path(&job.real) {
            if self.version != job.version || job.encoding != Encoding::Utf8 {
                return Err(io::Error::other(
                    "No se puede guardar en el sitio: el documento cambió mientras se preparaba el guardado o no se guarda en UTF-8. Vuelve a guardar o usa «Guardar como»",
                ));
            }
            let (_src, path) = self.install_staged(tmp, job.bom)?;
            (path, None, self.hist.marker(), self.version)
        } else {
            (tmp.path.clone(), Some(tmp), job.marker, job.version)
        };
        job.total = fs::metadata(&staged_path).map_or(0, |m| m.len());
        job.progress.store(0, Ordering::Relaxed);
        let progress = Arc::clone(&job.progress);
        let real = job.real.clone();
        let copy = move || copy_in_place(&staged_path, &real, &progress);
        let slot = Arc::new(Mutex::new(None));
        let stage = CopyStage {
            slot: Arc::clone(&slot),
            marker,
            version,
            unmappable,
            _staged: staged,
        };
        if job.background {
            thread::Builder::new()
                .name("myedit-save-in-place".into())
                .spawn(move || put_slot(&slot, copy()))?;
            job.copy = Some(stage);
            self.save = Some(job);
            Ok(None)
        } else {
            let res = copy();
            job.copy = Some(stage);
            self.finish_copy(job, res).map(Some)
        }
    }

    fn finish_copy(&mut self, mut job: SaveJob, res: io::Result<u64>) -> io::Result<SaveReport> {
        let stage = job
            .copy
            .take()
            .ok_or_else(|| io::Error::other("no copy stage"))?;
        if let Err(e) = res {
            return Err(io::Error::new(
                e.kind(),
                format!(
                    "No se pudo escribir en «{}» ({e}); el archivo puede haber quedado incompleto. El contenido sigue en el editor: vuelve a guardar o usa «Guardar como»",
                    job.target.display()
                ),
            ));
        }
        // Without a staged copy of its own the document maps the staged
        // content, which is now exactly the file.
        let maps_staged = stage._staged.is_none();
        drop(stage._staged);
        let report = self.adopt_saved(&job, stage.marker, stage.version, stage.unmappable);
        if maps_staged && self.remap.is_none() && job.encoding == Encoding::Utf8 {
            self.base_is_file = true;
        }
        Ok(report)
    }

    /// The file being replaced is mapped by us and the filesystem refused to
    /// rename over it (no POSIX rename semantics, e.g. FAT32/exFAT or some
    /// network shares) although nobody else holds it. The replacement content
    /// (the written temp file) is mapped first; only then is every mapping of
    /// the target dropped (which necessarily drops the undo history that
    /// references it) and the rename retried. On any failure the document
    /// keeps the saved content, stays dirty and keeps pointing at the target.
    fn replace_mapped_fallback(
        &mut self,
        tmp: TempFile,
        job: &SaveJob,
        unmappable: u64,
        first: io::Error,
    ) -> io::Result<SaveReport> {
        if self.version != job.version || job.encoding != Encoding::Utf8 {
            return Err(io::Error::new(
                first.kind(),
                format!("cannot replace the open file ({first}); the filesystem does not allow replacing a mapped file"),
            ));
        }
        let (src, tmp_path) = self.install_staged(tmp, job.bom)?;
        self.path = Some(job.target.clone());
        rename_with_retry(&tmp_path, &job.real)?;
        src.relocate(job.real.clone());
        self.hist.saved = Some(self.hist.marker());
        self.stamp = FileStamp::read(&job.real);
        self.shared_write = false;
        // The original is the renamed staged file.
        self.base_is_file = true;
        Ok(SaveReport {
            path: job.target.clone(),
            bytes_written: fs::metadata(&job.real).map(|m| m.len()).unwrap_or(0),
            encoding: job.encoding,
            unmappable_chars: unmappable,
            backup_error: take_slot(&job.backup_error),
        })
    }
}

/// The event reporting the end of a background save.
fn save_event(r: io::Result<SaveReport>, target: PathBuf, options: SaveOptions) -> DocEvent {
    match r {
        Ok(rep) => DocEvent::Saved(rep),
        Err(e) => match SaveConflict::of(&e) {
            Some(c) => DocEvent::SaveConflict {
                target,
                options,
                conflict: c.clone(),
            },
            None => DocEvent::SaveFailed(e.to_string()),
        },
    }
}

/// Copies `from` (the file about to be replaced) to the backup `to`.
fn copy_backup(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(d) = to.parent() {
        fs::create_dir_all(d)?;
    }
    // Copied under a new name and renamed over the old backup: writing to
    // `to` directly would follow a link planted there.
    let mut n = 0u32;
    let tmp = loop {
        let mut name = to.as_os_str().to_os_string();
        name.push(format!(".{}-{n}.tmp", std::process::id()));
        let p = PathBuf::from(name);
        match fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(_) => break p,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 1000 => n += 1,
            Err(e) => return Err(e),
        }
    };
    let r = fs::copy(from, &tmp).and_then(|_| fs::rename(&tmp, to));
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

fn parent_dir(p: &Path) -> PathBuf {
    match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Creating a file in the folder was refused (no permission, read-only).
fn folder_refused(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    )
}

/// The in-place alternative, when the file itself can be written.
fn offer_in_place(target: &Path, why: String) -> Option<io::Error> {
    fs::OpenOptions::new()
        .write(true)
        .open(target)
        .ok()
        .map(|_| SaveConflict::NeedsInPlace(why).into_error())
}

/// Whether mapping the new content first and renaming again can solve a
/// failed rename over a file we map. On Unix only "busy text file" and
/// permission errors of filesystems without POSIX semantics (vfat-like)
/// qualify; on Windows a mapped target is the usual reason.
fn mapped_fallback_can_help(e: &io::Error) -> bool {
    #[cfg(unix)]
    {
        e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(libc::ETXTBSY)
    }
    #[cfg(not(unix))]
    {
        let _ = e;
        true
    }
}

/// A rename that can never work for this file (`EBUSY`: it is a mount
/// point, e.g. a single bind-mounted file; `EXDEV`: the temp file landed on
/// another filesystem): offer writing it in place instead.
#[cfg(unix)]
fn rename_needs_in_place(e: &io::Error, target: &Path) -> Option<io::Error> {
    let why = match e.raw_os_error()? {
        libc::EBUSY => "El archivo no se puede reemplazar: es un punto de montaje (p. ej. un archivo montado con bind)",
        libc::EXDEV => "El archivo no se puede reemplazar: está en otro sistema de archivos que la copia temporal",
        _ => return None,
    };
    offer_in_place(target, why.to_string())
}

/// Writes the snapshot into the temp file `tmp` (created by `start_save`)
/// and flushes it. When it replaces `replaced`, that file's owner,
/// permissions, attributes and creation time are applied only now, after
/// the data and before the flush: the temp file stays private (0600) while
/// it is written, a read-only mode cannot stop the unbuffered writer, and
/// the owner change cannot clear setuid/setgid bits set afterwards.
fn write_temp(
    snap: &Snapshot,
    tmp: TempFile,
    replaced: Option<&Path>,
    enc: Encoding,
    bom: bool,
    read_mode: ReadMode,
    progress: &AtomicU64,
) -> io::Result<(TempFile, u64)> {
    let mut tmp = tmp;
    // Before any content is written: a private file stays private.
    #[cfg(windows)]
    if let Some(target) = replaced {
        let _ = crate::source::copy_security(target, &tmp.path);
    }
    // Big saves are written with unbuffered I/O: gigabytes of dirty pages
    // in the system cache would evict every other program.
    let unbuffered = wants_direct(read_mode, snap.len(), memory_status());
    let unmappable = write_temp_with(&tmp, unbuffered, |mut w| {
        encode_stream(
            snap.view().bulk_chunks(0..snap.len()),
            enc,
            bom,
            &mut w,
            progress,
        )
    })?;
    if let Some(target) = replaced {
        if let Ok(m) = fs::metadata(target) {
            preserve_created(tmp.file(), &m)?;
            #[cfg(unix)]
            crate::source_unix::copy_xattrs(target, tmp.file());
        }
    }
    tmp.file().sync_all()?;
    tmp.close();
    Ok((tmp, unmappable))
}

/// The edit an undo step applies (`inverse`) or a redo step reapplies,
/// as one span covering all it changes.
fn op_span(op: &Op, inverse: bool) -> EditSpan {
    let span = match op {
        Op::Insert { at, len, .. } => EditSpan::new(*at, 0, *len),
        Op::Delete { at, len, .. } => EditSpan::new(*at, *len, 0),
        Op::Swap(v) => v.span,
    };
    if inverse {
        span.inverse()
    } else {
        span
    }
}

/// One span covering a batch of edits `(range, inserted length)` on sorted,
/// non-overlapping ranges of the content before the batch.
fn covering_span(edits: impl Iterator<Item = (Range<u64>, u64)>) -> EditSpan {
    let mut first = None;
    let mut last = 0;
    let mut delta: i128 = 0;
    for (r, n) in edits {
        first.get_or_insert(r.start);
        last = r.end;
        delta += i128::from(n) - i128::from(r.end - r.start);
    }
    let at = first.unwrap_or(0);
    let removed = last.saturating_sub(at);
    let inserted = (i128::from(removed) + delta).max(0) as u64;
    EditSpan::new(at, removed, inserted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::SearchQuery;

    #[test]
    fn chunks_join_pieces_contiguous_in_one_buffer() {
        let mut doc = Document::from_text("hello world, hello there");
        doc.delete(5..6).unwrap();
        doc.insert(5, " ").unwrap();
        doc.delete(11..12).unwrap();
        doc.undo();
        let pieces = doc.piece_count();
        let all: Vec<&[u8]> = doc.chunks(0..doc.byte_len()).collect();
        assert_eq!(all.concat(), b"hello world, hello there");
        // "hello" and "world, hello there" are both original-buffer pieces but
        // not adjacent there (the space comes from the add buffer).
        assert_eq!(all.len(), 3);
        assert!(
            pieces > 3,
            "{pieces} pieces: the test must exercise joining"
        );
        let tail: Vec<&[u8]> = doc.chunks(7..20).collect();
        assert_eq!(tail, [&b"orld, hello t"[..]]);
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            if n == 0 {
                0
            } else {
                self.next() % n
            }
        }
    }

    fn rand_text(rng: &mut Rng, max: u64) -> String {
        let alphabet = ['a', 'b', 'c', '\n', '\r', 'x', ' '];
        (0..rng.below(max + 1))
            .map(|_| alphabet[rng.below(alphabet.len() as u64) as usize])
            .collect()
    }

    fn model_starts(d: &[u8]) -> Vec<u64> {
        let mut v = vec![0];
        for i in 0..d.len() {
            if d[i] == b'\n' || (d[i] == b'\r' && d.get(i + 1) != Some(&b'\n')) {
                v.push(i as u64 + 1);
            }
        }
        v
    }

    fn model_line_of(starts: &[u64], off: u64) -> u64 {
        (starts.partition_point(|&s| s <= off) - 1) as u64
    }

    fn content(d: &Document) -> Vec<u8> {
        d.bytes(0..d.byte_len()).into_owned()
    }

    fn check(d: &Document, model: &[u8], rng: &mut Rng) {
        assert_eq!(d.byte_len(), model.len() as u64);
        assert_eq!(content(d), model);
        let starts = model_starts(model);
        let lc = d.line_count();
        assert!(lc.complete);
        assert_eq!(lc.known, starts.len() as u64);
        for (i, &s) in starts.iter().enumerate() {
            assert_eq!(
                d.offset_of_line(i as u64),
                Some(s),
                "line {i} of {:?}",
                String::from_utf8_lossy(model)
            );
        }
        assert_eq!(d.offset_of_line(starts.len() as u64), None);
        for _ in 0..20 {
            let off = rng.below(model.len() as u64 + 1);
            assert_eq!(
                d.line_of_offset(off),
                Some(model_line_of(&starts, off)),
                "offset {off}"
            );
        }
        let n = rng.below(starts.len() as u64);
        let r = d.line_range(n).unwrap();
        let s = starts[n as usize] as usize;
        let mut e = starts
            .get(n as usize + 1)
            .map_or(model.len(), |&x| x as usize);
        if e > s && starts.get(n as usize + 1).is_some() {
            e -= if model[e - 1] == b'\n' && e >= 2 && e - 2 >= s && model[e - 2] == b'\r' {
                2
            } else {
                1
            };
        }
        assert_eq!(r, s as u64..e as u64);
    }

    fn params() -> IndexParams {
        IndexParams {
            block: 16,
            lines_per_checkpoint: 4,
            sync_prefix: 0,
            publish_every: 32,
            segment: 48,
            threads: 3,
            read_mode: Default::default(),
        }
    }

    #[test]
    fn randomized_against_model() {
        for seed in 1..=12u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1));
            let init = rand_text(&mut rng, 300);
            let mut d = Document::from_bytes_params(init.clone().into_bytes(), params());
            let mut model = init.into_bytes();
            let mut history: Vec<Vec<u8>> = vec![model.clone()];
            let mut future: Vec<Vec<u8>> = Vec::new();
            // Invariant: history.len() == undo stack depth + 1.
            for _ in 0..400 {
                let before = d.hist.undo.len();
                let mut edited = false;
                match rng.below(10) {
                    0..=3 => {
                        let at = rng.below(model.len() as u64 + 1);
                        let t = rand_text(&mut rng, 8);
                        d.insert(at, &t).unwrap();
                        model.splice(at as usize..at as usize, t.bytes());
                        edited = true;
                    }
                    4..=6 => {
                        let a = rng.below(model.len() as u64 + 1);
                        let b = (a + rng.below(20)).min(model.len() as u64);
                        d.delete(a..b).unwrap();
                        model.drain(a as usize..b as usize);
                        edited = true;
                    }
                    7 => {
                        if d.undo().is_some() {
                            future.push(history.pop().unwrap());
                            model = history.last().unwrap().clone();
                        }
                    }
                    8 => {
                        if d.redo().is_some() {
                            model = future.pop().unwrap();
                            history.push(model.clone());
                        }
                    }
                    _ => {
                        d.break_undo_coalescing();
                        let snap = d.snapshot();
                        assert_eq!(snap.bytes(0..snap.len()), &model[..]);
                    }
                }
                if edited {
                    if d.hist.undo.len() > before {
                        history.push(model.clone());
                        future.clear();
                    } else {
                        // Coalesced into the previous step (or a no-op).
                        *history.last_mut().unwrap() = model.clone();
                    }
                }
                assert_eq!(history.len(), d.hist.undo.len() + 1);
                check(&d, &model, &mut rng);
            }
            // Undo everything back to the start.
            while d.undo().is_some() {}
            assert_eq!(content(&d), history[0]);
            assert!(!d.is_dirty());
        }
    }

    #[test]
    fn millions_of_pieces_stay_fast() {
        let mut d = Document::from_text(&"0123456789\n".repeat(10_000));
        let mut rng = Rng(7);
        for _ in 0..200_000 {
            let at = rng.below(d.byte_len());
            d.insert(at, "x").unwrap();
            d.break_undo_coalescing();
        }
        assert!(d.piece_count() > 150_000, "{}", d.piece_count());
        assert!(d.tree.depth() < 100, "treap depth {}", d.tree.depth());
        let n = d.line_count().known;
        assert_eq!(n, 10_001);
        let off = d.offset_of_line(5000).unwrap();
        assert_eq!(d.line_of_offset(off), Some(5000));
        let mut undone = 0;
        while d.undo().is_some() {
            undone += 1;
        }
        assert_eq!(undone, 200_000);
        assert_eq!(
            d.text(0..d.byte_len()),
            "0123456789
"
            .repeat(10_000)
        );
    }

    #[test]
    fn progressive_index_known_lines() {
        let mut text = Vec::new();
        for i in 0..400 {
            text.extend_from_slice(format!("L{i}\r\n").as_bytes());
        }
        let p = IndexParams {
            block: 32,
            lines_per_checkpoint: 4,
            sync_prefix: 0,
            publish_every: 32,
            segment: 64,
            threads: 3,
            read_mode: Default::default(),
        };
        let (mut d, mut b) = Document::from_bytes_manual(text.clone(), p);
        assert_eq!((d.line_count().known, d.line_count().complete), (1, false));
        assert_eq!(d.line(0).as_deref(), Some("L0"));
        b.run_until(200);
        d.poll();
        let lc = d.line_count();
        assert!(!lc.complete && lc.known > 10 && lc.known < 400, "{lc:?}");
        for n in 0..lc.known {
            assert_eq!(d.line(n).unwrap(), format!("L{n}"));
        }
        assert_eq!(d.line_of_offset(text.len() as u64 - 1), None);
        // Edit inside the indexed region while indexing is incomplete.
        d.insert(0, "new\n").unwrap();
        assert_eq!(d.line(0).as_deref(), Some("new"));
        assert_eq!(d.line(1).as_deref(), Some("L0"));
        // ...and inside the unindexed region.
        let late = d.byte_len() - 6;
        d.insert(late, "Z").unwrap();
        b.run_until(u64::MAX);
        let ev = d.poll();
        assert!(ev.contains(&DocEvent::IndexComplete));
        let lc = d.line_count();
        assert_eq!(
            lc,
            LineCount {
                known: 402,
                complete: true,
                estimated: 402
            }
        );
        assert_eq!(d.line(400).as_deref(), Some("ZL399"));
    }

    #[test]
    fn long_lines_and_slices() {
        let mut s = "é".repeat(1_500_000);
        s.push('\n');
        s.push_str("tail");
        let d = Document::from_text(&s);
        let first = d.line(0).unwrap();
        assert!(first.len() as u64 <= MAX_LINE_FETCH && first.chars().all(|c| c == 'é'));
        assert_eq!(d.line_len(0), Some(3_000_000));
        // Mid-character column snaps back.
        assert_eq!(d.line_slice(0, 3, 3).as_deref(), Some("é"));
        assert_eq!(d.line_slice(0, 2_999_998, 100).as_deref(), Some("é"));
        assert_eq!(d.line(1).as_deref(), Some("tail"));
        // A copy: a mapped file may change under borrowed text.
        assert!(matches!(d.line(1), Some(Cow::Owned(_))));
    }

    #[test]
    fn char_boundaries_rejected() {
        let mut d = Document::from_text("añb");
        assert_eq!(d.insert(2, "x"), Err(EditError::NotCharBoundary));
        assert_eq!(d.delete(1..2), Err(EditError::NotCharBoundary));
        assert_eq!(d.insert(9, "x"), Err(EditError::OutOfBounds));
        d.replace(1..3, "N").unwrap();
        assert_eq!(d.text(0..d.byte_len()), "aNb");
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), "añb");
    }

    #[test]
    fn typing_coalesces_into_one_undo_step() {
        let mut d = Document::from_text("hello");
        for (i, c) in " world".chars().enumerate() {
            d.insert(5 + i as u64, &c.to_string()).unwrap();
        }
        assert_eq!(d.piece_count(), 2);
        assert!(d.is_dirty());
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), "hello");
        assert!(!d.is_dirty());
        d.redo();
        assert_eq!(d.text(0..d.byte_len()), "hello world");
    }

    #[test]
    fn crlf_split_by_edits() {
        let mut d = Document::from_text("a\r\nb");
        assert_eq!(d.line_count().known, 2);
        d.insert(2, "X").unwrap(); // a\rX\nb -> 3 lines
        assert_eq!(d.line_count().known, 3);
        assert_eq!(d.line(1).as_deref(), Some("X"));
        d.delete(2..3).unwrap(); // rejoin CRLF
        assert_eq!(d.line_count().known, 2);
        assert_eq!(d.line(0).as_deref(), Some("a"));
        assert_eq!(d.line_of_offset(2), Some(0));
        assert_eq!(d.line_of_offset(3), Some(1));
    }

    #[test]
    fn search_across_pieces_and_windows() {
        let mut d = Document::from_text("xx needle yy");
        d.insert(5, "ee").unwrap(); // "xx neeeedle yy" splits pieces
        d.insert(0, "needle ").unwrap();
        let m = SearchQuery::plain("needle").compile().unwrap();
        assert_eq!(d.find_next(&m, 0), Some(0..6));
        assert_eq!(d.find_next(&m, 1), None);
        let m2 = SearchQuery::plain("NEEEE")
            .case_insensitive()
            .compile()
            .unwrap();
        assert_eq!(d.find_next(&m2, 0), Some(10..15));
        assert_eq!(d.find_prev(&m2, d.byte_len()), Some(10..15));
    }

    #[test]
    fn search_window_boundaries() {
        // Matches straddling every window boundary of a > 3-window document.
        let w = search::WINDOW as usize;
        let mut s = vec![b'.'; w * 3 + 100];
        let mut expect = Vec::new();
        for k in 1..=3 {
            for delta in [-7isize, -3, -1, 0, 3] {
                let p = (k * w) as isize + delta - 2;
                let p = p as usize;
                if expect.iter().any(|&q: &usize| q.abs_diff(p) < 6) {
                    continue;
                }
                s[p..p + 6].copy_from_slice(b"abc\ndf");
                expect.push(p);
            }
        }
        expect.sort();
        let mut d = Document::from_text(std::str::from_utf8(&s).unwrap());
        let m = SearchQuery::plain("abc\ndf").compile().unwrap();
        let fa = d.find_all(&m, None);
        let got: Vec<usize> = fa.wait().into_iter().map(|r| r.start as usize).collect();
        assert_eq!(got, expect);
        let re = SearchQuery::regex(r"(?m)^df.?").compile().unwrap();
        let got: Vec<usize> = d
            .find_all(&re, None)
            .wait()
            .into_iter()
            .map(|r| r.start as usize - 4)
            .collect();
        assert_eq!(got, expect);
        // Backward search finds them all too.
        let mut back = Vec::new();
        let mut pos = d.byte_len();
        while let Some(r) = d.find_prev(&m, pos) {
            back.push(r.start as usize);
            pos = r.start;
        }
        back.reverse();
        assert_eq!(back, expect);
        // Forward iteration matches too.
        let mut fwd = Vec::new();
        let mut pos = 0;
        while let Some(r) = d.find_next(&m, pos) {
            fwd.push(r.start as usize);
            pos = r.end;
        }
        assert_eq!(fwd, expect);
    }

    #[test]
    fn find_all_cancel_and_limit() {
        let mut d = Document::from_text(&"ab ".repeat(100_000));
        let m = SearchQuery::plain("ab").compile().unwrap();
        let fa = d.find_all(&m, Some(10));
        let found = {
            while !fa.is_finished() {
                std::thread::yield_now();
            }
            fa.found()
        };
        assert_eq!(found, 100_000, "counting continues past the report limit");
        assert_eq!(fa.wait().len(), 10);
        let fa = d.find_all(&m, None);
        fa.cancel();
        let n = fa.wait().len();
        assert!(n <= 100_000);
    }

    #[test]
    fn bulk_steps_are_flagged_for_undo_and_redo() {
        let mut d = Document::from_text("a-b\nc-d");
        assert!(!d.undo_is_bulk() && !d.redo_is_bulk());
        d.insert(0, "x").unwrap();
        assert!(!d.undo_is_bulk());
        d.replace_all(&SearchQuery::plain("-").compile().unwrap(), "+")
            .unwrap();
        assert!(d.undo_is_bulk());
        d.undo();
        assert!(d.redo_is_bulk() && !d.undo_is_bulk());
        d.redo();
        assert!(d.undo_is_bulk() && !d.redo_is_bulk());
    }

    #[test]
    fn replace_all_and_undo() {
        let mut d = Document::from_text("foo bar foo\nbaz foo");
        let m = SearchQuery::plain("foo").compile().unwrap();
        assert_eq!(d.replace_all(&m, "quux").unwrap(), 3);
        assert_eq!(d.text(0..d.byte_len()), "quux bar quux\nbaz quux");
        assert_eq!(d.line(1).as_deref(), Some("baz quux"));
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), "foo bar foo\nbaz foo");
        d.redo();
        assert_eq!(d.text(0..d.byte_len()), "quux bar quux\nbaz quux");
        let re = SearchQuery::regex(r"(\w+) (\w+)").compile().unwrap();
        assert_eq!(d.replace_all(&re, "$2 $1").unwrap(), 2);
        assert_eq!(d.text(0..d.byte_len()), "bar quux quux\nquux baz");
        let re = SearchQuery::regex(r"^").compile().unwrap();
        assert_eq!(d.replace_all(&re, "> ").unwrap(), 2);
        assert_eq!(d.text(0..d.byte_len()), "> bar quux quux\n> quux baz");
        assert_eq!(d.replace_ranges(&[0..2, 16..18], "").unwrap(), 2);
        assert_eq!(d.text(0..d.byte_len()), "bar quux quux\nquux baz");
        assert_eq!(
            d.replace_ranges(&[3..4, 0..1], ""),
            Err(EditError::InvalidRanges)
        );
    }

    #[test]
    fn display_segments_partition_long_lines() {
        use crate::view::DISPLAY_SEGMENT_BYTES as SEG;
        // Multi-byte characters straddle segment boundaries.
        let line = "aé日🎉".repeat(40_000);
        let d = Document::from_text(&format!("short\n{line}\nend"));
        assert_eq!(d.display_segment_count(0), Some(1));
        assert_eq!(d.display_segment(0, 0).as_deref(), Some("short"));
        assert_eq!(d.display_segment(0, 1), None);
        let n = d.display_segment_count(1).unwrap();
        assert_eq!(n, (line.len() as u64).div_ceil(SEG));
        let mut joined = String::new();
        for k in 0..n {
            let s = d.display_segment(1, k).unwrap();
            // Boundaries snap back by at most 3 bytes.
            assert!(s.len() as u64 <= SEG + 3);
            assert!(!s.contains('\u{FFFD}'));
            joined.push_str(&s);
        }
        assert_eq!(joined, line);
        assert_eq!(d.display_segment(1, n), None);
        let empty = Document::from_text("");
        assert_eq!(empty.display_segment_count(0), Some(1));
        assert_eq!(empty.display_segment(0, 0).as_deref(), Some(""));
    }

    #[test]
    fn undo_memory_limit_trims_oldest_and_releases_buffers() {
        let mut d = Document::from_text("base\n");
        d.set_undo_limit(10_000);
        let big = "x".repeat(3000);
        for i in 0..10 {
            let at = d.byte_len();
            d.insert(at, &big).unwrap();
            d.snapshot(); // freezes the add block, so each insert has its own
                          // Even steps delete everything they inserted, so once trimmed
                          // their add block is referenced by nothing and can be released.
            let del = if i % 2 == 0 { 3000 } else { 1000 };
            d.delete(at..at + del).unwrap();
            assert!(
                d.undo_memory() <= 10_000 || d.hist.undo.len() == 1,
                "step {i}"
            );
        }
        let ev = d.poll();
        let dropped: u64 = ev
            .iter()
            .filter_map(|e| {
                if let DocEvent::UndoTrimmed { dropped } = e {
                    Some(*dropped)
                } else {
                    None
                }
            })
            .sum();
        assert!(dropped > 0, "{ev:?}");
        let kept = d.hist.undo.len();
        assert_eq!(kept as u64 + dropped, 20);
        let content_before = d.text(0..d.byte_len()).into_owned();
        // Undo what is left; the document must stay consistent.
        let mut n = 0;
        while d.undo().is_some() {
            n += 1;
        }
        assert_eq!(n, kept);
        assert_ne!(d.text(0..d.byte_len()), content_before);
        assert!(d.is_dirty(), "the saved state is no longer reachable");
        // Blocks referenced by nothing were released.
        let released = d
            .table
            .iter()
            .filter(|b| matches!(b, Buf::Add(a) if a.is_empty()))
            .count();
        assert!(released > 0);
        // A single step larger than the limit is still kept (and undoable).
        let mut d = Document::from_text("");
        d.set_undo_limit(100);
        d.insert(0, &"y".repeat(1000)).unwrap();
        assert!(d.can_undo());
        d.undo();
        assert_eq!(d.byte_len(), 0);
    }

    #[test]
    fn line_count_estimate_while_indexing() {
        let text = "0123456789\n".repeat(1000);
        let p = IndexParams {
            block: 64,
            lines_per_checkpoint: 16,
            sync_prefix: 0,
            publish_every: 64,
            segment: 64,
            threads: 2,
            read_mode: Default::default(),
        };
        let (mut d, mut b) = Document::from_bytes_manual(text.into_bytes(), p);
        b.run_until(2000);
        d.poll();
        let lc = d.line_count();
        assert!(!lc.complete && lc.known < 300);
        assert!((950..=1050).contains(&lc.estimated), "{lc:?}");
        b.run_parallel();
        d.poll();
        assert_eq!(
            d.line_count(),
            LineCount {
                known: 1001,
                complete: true,
                estimated: 1001
            }
        );
    }

    fn temp_file(name: &str, content: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("myedit-unit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let p = d.join("f.txt");
        fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn mapped_fallback_replaces_file_after_rename_refused_once() {
        let p = temp_file("fallback-ok", "uno\ndos\n");
        let mut d = Document::open(&p).unwrap();
        d.insert(0, "cero\n").unwrap();
        crate::source::fault::fail_next_renames(1);
        let rep = d.save_blocking().unwrap();
        assert_eq!(rep.bytes_written, 13);
        assert_eq!(fs::read_to_string(&p).unwrap(), "cero\nuno\ndos\n");
        assert_eq!(d.text(0..d.byte_len()), "cero\nuno\ndos\n");
        assert!(!d.is_dirty());
        assert_eq!(d.path(), Some(p.as_path()));
        // The new mapping is recognised as the target for later saves.
        assert!(d.maps_path(&p));
        d.insert(0, "x").unwrap();
        d.save_blocking().unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "xcero\nuno\ndos\n");
        assert_eq!(
            fs::read_dir(p.parent().unwrap()).unwrap().count(),
            1,
            "no temp files left"
        );
        drop(d);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    /// Which failed renames the mapped fallback may retry, and which ask
    /// for an in-place save instead (bind-mounted file, other filesystem).
    #[cfg(unix)]
    #[test]
    fn rename_errors_route_to_fallback_or_in_place() {
        let err = io::Error::from_raw_os_error;
        assert!(mapped_fallback_can_help(&err(libc::EACCES)));
        assert!(mapped_fallback_can_help(&err(libc::EPERM)));
        assert!(mapped_fallback_can_help(&err(libc::ETXTBSY)));
        assert!(!mapped_fallback_can_help(&err(libc::EBUSY)));
        assert!(!mapped_fallback_can_help(&err(libc::EXDEV)));
        let p = temp_file("in-place-offer", "x\n");
        for code in [libc::EBUSY, libc::EXDEV] {
            let e = rename_needs_in_place(&err(code), &p).expect("offered");
            assert!(matches!(
                SaveConflict::of(&e),
                Some(SaveConflict::NeedsInPlace(_))
            ));
        }
        assert!(rename_needs_in_place(&err(libc::EACCES), &p).is_none());
        assert!(
            rename_needs_in_place(&err(libc::EBUSY), &p.with_extension("missing")).is_none(),
            "only for a file we can write"
        );
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    /// In place into a file the document maps: the document switches to
    /// the staged copy first, so what it shows never changes under it.
    #[test]
    fn in_place_save_of_the_mapped_file() {
        let p = temp_file("in-place-mapped", "uno\ndos\ntres\n");
        let mut d = Document::open(&p).unwrap();
        assert!(d.maps_path(&p));
        d.insert(0, "cero\n").unwrap();
        let opts = SaveOptions {
            method: SaveMethod::InPlace,
            ..Default::default()
        };
        d.save_blocking_with(opts.clone()).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "cero\nuno\ndos\ntres\n");
        assert_eq!(d.text(0..d.byte_len()), "cero\nuno\ndos\ntres\n");
        assert!(!d.is_dirty());
        assert!(
            !d.maps_path(&p),
            "reads from the staged copy until remapped"
        );
        let len = d.byte_len();
        d.delete(5..len).unwrap();
        d.save_blocking_with(opts).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "cero\n");
        assert_eq!(d.text(0..d.byte_len()), "cero\n");
        drop(d);
        assert_eq!(fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn mapped_fallback_failure_keeps_content_dirty_and_path() {
        let p = temp_file("fallback-fail", "uno\ndos\n");
        let mut d = Document::open(&p).unwrap();
        d.insert(0, "cero\n").unwrap();
        // The first rename and the fallback retry (with its own retry) fail.
        crate::source::fault::fail_next_renames(2);
        assert!(d.save_blocking().is_err());
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "uno\ndos\n",
            "file on disk untouched"
        );
        assert_eq!(d.text(0..d.byte_len()), "cero\nuno\ndos\n", "content kept");
        assert!(d.is_dirty());
        assert_eq!(d.path(), Some(p.as_path()));
        // A later save goes through and cleans up the temp copy.
        d.save_blocking().unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "cero\nuno\ndos\n");
        assert!(!d.is_dirty());
        drop(d);
        assert_eq!(
            fs::read_dir(p.parent().unwrap()).unwrap().count(),
            1,
            "no temp files left"
        );
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn replace_plan_in_background_applies_once() {
        let mut d = Document::from_text("a-b-c\nd-e");
        let m = SearchQuery::plain("-").compile().unwrap();
        let snap = d.snapshot();
        let plan = std::thread::spawn(move || snap.plan_replace_all(&m, "+", None, None))
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(plan.count(), 3);
        assert_eq!(d.apply_replace_plan(plan).unwrap(), 3);
        assert_eq!(d.text(0..d.byte_len()), "a+b+c\nd+e");
        assert_eq!(d.line(1).as_deref(), Some("d+e"));
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), "a-b-c\nd-e");
        // Regex expansion per match.
        let re = SearchQuery::regex(r"(\w)-").compile().unwrap();
        let plan = d
            .snapshot()
            .plan_replace_all(&re, "<$1>", None, None)
            .unwrap();
        d.apply_replace_plan(plan).unwrap();
        assert_eq!(d.text(0..d.byte_len()), "<a><b>c\n<d>e");
        // A plan for an older version is rejected.
        let plan = d.snapshot().plan_replace_all(&re, "", None, None).unwrap();
        d.insert(0, "z").unwrap();
        assert_eq!(d.apply_replace_plan(plan).err(), Some(EditError::Stale));
        // Cancelled planning returns None.
        let cancel = AtomicBool::new(true);
        assert!(d
            .snapshot()
            .plan_replace_all(&re, "", Some(&cancel), None)
            .is_none());
    }

    #[test]
    fn replace_all_shares_one_copy_and_redo_survives_undo_limit() {
        let mut d = Document::from_text(&"lorem ipsum\n".repeat(50_000));
        d.set_undo_limit(10_000);
        d.insert(0, "x").unwrap();
        let m = SearchQuery::plain("lorem").compile().unwrap();
        assert_eq!(d.replace_all(&m, "LOREM").unwrap(), 50_000);
        // Every replacement points at the same 5 bytes of one add buffer.
        let rep_buf = (d.table.len() - 1) as u32;
        let mut reps = std::collections::HashSet::new();
        let mut n = 0;
        d.tree.for_each_piece(|p| {
            if p.buf() == rep_buf {
                reps.insert((p.start(), p.len()));
                n += 1;
            }
        });
        assert_eq!((n, reps.len()), (50_000, 1));
        assert!(matches!(&d.table[rep_buf as usize], Buf::Add(b) if b.len() == 5));
        d.tree.check();
        // The old tree was tiny, so the step is cheap and nothing was dropped.
        assert!(d.undo_memory() < 10_000, "{}", d.undo_memory());
        assert!(d
            .poll()
            .iter()
            .all(|e| !matches!(e, DocEvent::UndoTrimmed { .. })));
        let replaced = d.text(0..d.byte_len()).into_owned();
        d.undo();
        assert_eq!(
            d.text(0..d.byte_len()),
            format!("x{}", "lorem ipsum\n".repeat(50_000))
        );
        assert!(
            d.can_redo(),
            "redo kept although the new tree is far larger than the limit"
        );
        d.redo();
        assert_eq!(d.text(0..d.byte_len()), replaced);
        assert_eq!(d.line(49_999).as_deref(), Some("LOREM ipsum"));
        // Both steps still undoable.
        d.undo();
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), "lorem ipsum\n".repeat(50_000));
        // A second replace all over the big tree charges that tree to the
        // history: older steps go, the newest is kept and still redoable.
        d.redo();
        d.redo();
        assert_eq!(d.replace_all(&m, "lorem").unwrap(), 0);
        let m2 = SearchQuery::plain("LOREM").compile().unwrap();
        assert_eq!(d.replace_all(&m2, "l").unwrap(), 50_000);
        assert!(d.undo_memory() > 10_000);
        let ev = d.poll();
        assert!(ev.contains(&DocEvent::UndoTrimmed { dropped: 2 }), "{ev:?}");
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), replaced);
        assert!(!d.can_undo());
        d.redo();
        assert_eq!(d.line(3).as_deref(), Some("l ipsum"));
    }

    #[test]
    fn undo_memory_counts_only_what_each_step_keeps_alive() {
        let mut d = Document::from_text(&"ab\n".repeat(200_000));
        let m = SearchQuery::plain("b").compile().unwrap();
        d.replace_all(&m, "c").unwrap();
        assert!(d.piece_count() >= 400_000);
        d.clear_undo();
        assert_eq!(d.undo_memory(), 0);
        // Typing in a huge tree costs the text plus one copied path, not the
        // tree.
        let mid = d.byte_len() / 2;
        for i in 0..100 {
            d.insert(mid + i, "z").unwrap();
        }
        assert_eq!(d.hist.undo.len(), 1, "typing coalesced");
        let typing = d.undo_memory();
        assert!((100..20_000).contains(&typing), "{typing}");
        // A non-coalesced edit copies one path again.
        d.insert(0, "\n").unwrap();
        let one = d.undo_memory() - typing;
        assert!((1..20_000).contains(&one), "{one}");
        // Deleting half the document keeps the removed pieces alive in the
        // history: charged by piece count.
        let before = d.undo_memory();
        let full = d.text(0..d.byte_len()).into_owned();
        d.delete(1..d.byte_len() / 2).unwrap();
        let del = d.undo_memory() - before;
        assert!(del > 200_000 * 10, "{del}");
        let deleted = d.text(0..d.byte_len()).into_owned();
        // Undo / redo do not change the accounting.
        let total = d.undo_memory();
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), full);
        d.undo();
        d.redo();
        d.redo();
        assert_eq!(d.text(0..d.byte_len()), deleted);
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), full);
        d.tree.check();
        d.redo();
        assert_eq!(d.undo_memory(), total);
        // A new edit after an undo drops the redo step and its cost.
        d.undo();
        d.insert(0, "q").unwrap();
        assert!(d.undo_memory() < total);
        d.tree.check();
    }

    #[test]
    fn huge_paste_freezes_add_buffer_in_chunks() {
        let mut d = Document::from_text("");
        d.insert(0, "abc").unwrap();
        let big = "y".repeat(ADD_CHUNK + 10);
        d.insert(3, &big).unwrap();
        // The small block was frozen first; the big text got its own exact
        // block.
        assert_eq!(d.table.len(), 2);
        assert_eq!(d.current.capacity(), big.len());
        d.insert(0, "k").unwrap();
        assert_eq!(d.table.len(), 3, "the full block was frozen");
        assert_eq!(d.byte_len(), 4 + big.len() as u64);
        assert_eq!(d.text(0..4), "kabc");
        let snap = d.snapshot();
        assert_eq!(snap.len(), d.byte_len());
    }

    #[test]
    fn tracked_replace_reports_phases() {
        let mut d = Document::from_text("a-b-c");
        let p = ReplaceProgress::new();
        assert_eq!(p.phase(), ReplacePhase::Searching);
        let m = SearchQuery::plain("-").compile().unwrap();
        let plan = d
            .snapshot()
            .plan_replace_all_tracked(&m, "+", None, &p)
            .unwrap();
        assert_eq!(p.phase(), ReplacePhase::Done);
        assert_eq!(p.scanned(), 5);
        d.apply_replace_plan(plan).unwrap();
        assert_eq!(d.text(0..5), "a+b+c");
    }

    #[test]
    fn batch_edits_are_one_undo_step() {
        // Small batch: sequential path.
        let mut d = Document::from_text(
            "ab
cd
ef",
        );
        d.insert(0, "x").unwrap();
        d.break_undo_coalescing();
        let edits = [(1..1, "1"), (2..3, ""), (4..4, "22"), (7..8, "Z")];
        d.apply_edits(&edits).unwrap();
        assert_eq!(
            d.text(0..d.byte_len()),
            "x1a
22cd
Zf"
        );
        assert!(!d.undo_is_bulk());
        d.undo();
        assert_eq!(
            d.text(0..d.byte_len()),
            "xab
cd
ef"
        );
        d.redo();
        assert_eq!(
            d.text(0..d.byte_len()),
            "x1a
22cd
Zf"
        );
        d.undo();
        d.undo();
        assert_eq!(
            d.text(0..d.byte_len()),
            "ab
cd
ef"
        );
        assert!(!d.can_undo());
        // Touching ranges and two inserts at one point keep their order.
        let mut d = Document::from_text("abcd");
        d.apply_edits(&[(1..1, "X"), (1..1, "Y"), (1..3, "-")])
            .unwrap();
        assert_eq!(d.text(0..d.byte_len()), "aXY-d");
        // Errors leave the document untouched.
        let mut d = Document::from_text("añb");
        assert_eq!(
            d.apply_edits(&[(2..2, "x")]),
            Err(EditError::NotCharBoundary)
        );
        assert_eq!(
            d.apply_edits(&[(3..3, "x"), (0..1, "")]),
            Err(EditError::InvalidRanges)
        );
        assert_eq!(d.apply_edits(&[(0..9, "")]), Err(EditError::OutOfBounds));
        assert_eq!(d.text(0..d.byte_len()), "añb");
        assert!(!d.can_undo());
    }

    #[test]
    fn large_batches_are_spliced_with_o1_undo() {
        let line = "valor = 1;
";
        let n = 5000u64;
        let text = line.repeat(n as usize);
        let mut d = Document::from_text(&text);
        let w = line.len() as u64;
        // Insert at every line start and replace every "1".
        let mut edits = Vec::new();
        for i in 0..n {
            edits.push((i * w..i * w, "// ".to_string()));
            edits.push((i * w + 8..i * w + 9, "22".to_string()));
        }
        d.apply_edits(&edits).unwrap();
        assert!(d.undo_is_bulk(), "spliced as one version swap");
        let expect = "// valor = 22;
"
        .repeat(n as usize);
        assert_eq!(d.byte_len(), expect.len() as u64);
        assert_eq!(d.text(0..d.byte_len()), expect);
        assert_eq!(d.line_count().known, n + 1);
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), text);
        assert!(!d.can_undo());
        d.redo();
        assert_eq!(d.text(0..d.byte_len()), expect);
        // Deleting everywhere.
        let dels: Vec<_> = (0..n).map(|i| (i * 15..i * 15 + 3, "")).collect();
        d.apply_edits(&dels).unwrap();
        assert_eq!(
            d.text(0..d.byte_len()),
            "valor = 22;
"
            .repeat(n as usize)
        );
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), expect);
    }

    #[test]
    fn send_sync() {
        fn check<T: Send + Sync>() {}
        check::<Document>();
        check::<Snapshot>();
        check::<Matcher>();
    }

    #[test]
    fn changed_since_reports_the_lowest_edited_offset() {
        let mut d = Document::from_text("hello world\nsecond line\nthird\n");
        let v0 = d.version();
        assert_eq!(d.changed_since(v0), None);
        d.insert(12, "X").unwrap();
        assert_eq!(d.changed_since(v0), Some(12));
        let v1 = d.version();
        d.delete(20..22).unwrap();
        assert_eq!(d.changed_since(v1), Some(20));
        assert_eq!(d.changed_since(v0), Some(12));
        d.replace(3..4, "L").unwrap();
        assert_eq!(d.changed_since(v0), Some(3));
        let v2 = d.version();
        d.undo().unwrap();
        assert_eq!(d.changed_since(v2), Some(3));
        let v3 = d.version();
        d.apply_edits(&[(25..25, "a"), (27..27, "b")]).unwrap();
        assert_eq!(d.changed_since(v3), Some(25));
        // Unknown history (too old) is conservative.
        for _ in 0..40_000 {
            d.insert(30, "z").unwrap();
        }
        assert_eq!(d.changed_since(v0), Some(0));
        let v4 = d.version();
        d.insert(31, "q").unwrap();
        assert_eq!(d.changed_since(v4), Some(31));
        // Replace all and reload are unknown changes.
        let v5 = d.version();
        d.replace_all(&crate::SearchQuery::plain("z").compile().unwrap(), "y")
            .unwrap();
        assert_eq!(d.changed_since(v5), Some(0));
        assert_eq!(d.edits_since(v5), None);
    }

    #[test]
    fn edits_since_lists_every_edit() {
        let span = EditSpan::new;
        let mut d = Document::from_text("0123456789\nabcdef\n");
        let v0 = d.version();
        assert_eq!(d.edits_since(v0), Some(vec![]));
        d.insert(2, "XY").unwrap();
        d.delete(13..15).unwrap();
        assert_eq!(d.edits_since(v0), Some(vec![span(2, 0, 2), span(13, 2, 0)]));
        let v1 = d.version();
        d.undo();
        assert_eq!(d.edits_since(v1), Some(vec![span(13, 0, 2)]));
        let v2 = d.version();
        d.apply_edits(&[(0..1, "a"), (5..5, "bb")]).unwrap();
        let e = d.edits_since(v2).unwrap();
        assert_eq!(
            e.iter()
                .map(|s| s.inserted as i64 - s.removed as i64)
                .sum::<i64>(),
            2
        );
        // Batches replaced in one pass list each range, last first.
        let v3 = d.version();
        d.replace_ranges(&[0..1, 3..4], "Q").unwrap();
        assert_eq!(d.edits_since(v3), Some(vec![span(3, 1, 1), span(0, 1, 1)]));
        // ... and so do their undo and redo.
        let v4 = d.version();
        d.undo();
        assert_eq!(d.edits_since(v4), Some(vec![span(0, 1, 1), span(3, 1, 1)]));
        let mut offs = [(5, false)];
        assert!(d.map_offsets_since(v0, &mut offs));
        assert_eq!(offs[0].0, 9, "after XY at 2 and bb at 5");
    }

    #[test]
    fn reload_continues_versions_as_an_unknown_change() {
        let dir = std::env::temp_dir().join(format!("myedit-reload-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.txt");
        std::fs::write(&p, "abc\ndef\n").unwrap();
        let mut d = Document::open(&p).unwrap();
        while d.load_state() != LoadState::Ready {
            d.poll();
        }
        d.insert(0, "x").unwrap();
        let v = d.version();
        d.reload().unwrap();
        while d.load_state() != LoadState::Ready {
            d.poll();
        }
        assert!(d.version() > v);
        assert_eq!(d.changed_since(v), Some(0));
        assert_eq!(d.line_changes_since(v), None);
        let mut offs = [(1, false)];
        assert!(!d.map_offsets_since(v, &mut offs));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Plans past the spill threshold keep their output in a temp file
    /// mapped as a buffer: same result, undo/redo and save work, and the
    /// file is deleted once nothing references it.
    #[test]
    fn plan_output_spills_to_a_temp_file() {
        let text: String = (0..20_000).map(|i| format!("línea {i} abc\n")).collect();
        let upper = text.to_uppercase();
        PLAN_SPILL_TEST.with(|c| c.set(Some(4096)));
        let mut d = Document::from_text(&text);
        let snap = d.snapshot();
        let plan = snap
            .plan_map_lines(None, None, |l| LineEdit::Replace(l.to_uppercase()))
            .unwrap();
        // The sort / stream path spills too.
        let snap2 = d.snapshot();
        let streamed = snap2
            .plan_replace_stream(0..snap2.len(), |emit| {
                for l in upper.split_inclusive('\n') {
                    emit(l.as_bytes());
                }
                Ok(())
            })
            .unwrap();
        PLAN_SPILL_TEST.with(|c| c.set(None));
        drop(snap);
        drop(snap2);
        let spill_paths = |plan: &ReplacePlan| -> Vec<PathBuf> {
            plan.blocks
                .iter()
                .filter_map(|b| match b {
                    Buf::Original(o) => o.source.path(),
                    Buf::Add(_) => None,
                })
                .collect()
        };
        let sp = spill_paths(&plan);
        assert_eq!(sp.len(), 1, "one spill file");
        assert!(plan.mem <= 4096, "{} bytes in memory", plan.mem);
        assert!(sp[0].exists());
        let sp2 = spill_paths(&streamed);
        assert_eq!(sp2.len(), 1);
        drop(streamed);
        assert!(!sp2[0].exists(), "unused spill file deleted");
        d.apply_replace_plan(plan).unwrap();
        assert_eq!(d.text(0..d.byte_len()), upper);
        assert_eq!(d.line_count().known, text.lines().count() as u64 + 1);
        // Interactive edits over spilled text.
        d.insert(3, "X").unwrap();
        d.delete(3..4).unwrap();
        assert_eq!(d.text(0..d.byte_len()), upper);
        d.undo();
        d.undo();
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), text);
        d.redo();
        assert_eq!(d.text(0..d.byte_len()), upper);
        let out = temp_file("spill", "").with_file_name("out.txt");
        d.save_as_blocking(&out, SaveOptions::default()).unwrap();
        assert_eq!(fs::read(&out).unwrap(), upper.as_bytes());
        drop(d);
        assert!(!sp[0].exists(), "spill file deleted with the document");
        let _ = fs::remove_dir_all(out.parent().unwrap());
    }

    /// A spilled plan over `d` (upper- or lower-cases every line), applied.
    /// Returns the spill file path.
    fn apply_spilled(d: &mut Document, upper: bool) -> PathBuf {
        PLAN_SPILL_TEST.with(|c| c.set(Some(4096)));
        let snap = d.snapshot();
        let plan = snap
            .plan_map_lines(None, None, |l| {
                LineEdit::Replace(if upper {
                    l.to_uppercase()
                } else {
                    l.to_lowercase()
                })
            })
            .unwrap();
        PLAN_SPILL_TEST.with(|c| c.set(None));
        drop(snap);
        let paths: Vec<PathBuf> = plan
            .blocks
            .iter()
            .filter_map(|b| match b {
                Buf::Original(o) => o.source.path(),
                Buf::Add(_) => None,
            })
            .collect();
        assert_eq!(paths.len(), 1, "one spill file");
        d.apply_replace_plan(plan).unwrap();
        paths[0].clone()
    }

    /// An edit after undoing a spilled transform discards the redo step,
    /// the only user of the spill file: the file is deleted right away, not
    /// when the document is closed or saved.
    #[test]
    fn discarded_redo_deletes_its_spill_file() {
        let text: String = (0..20_000).map(|i| format!("línea {i} abc\n")).collect();
        let mut d = Document::from_text(&text);
        let sp = apply_spilled(&mut d, true);
        assert!(d.undo_disk() > 0, "spill bytes charged to history");
        assert!(sp.exists());
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), text);
        assert!(sp.exists(), "still needed by redo");
        d.insert(0, "x").unwrap();
        assert!(!d.can_redo());
        assert!(!sp.exists(), "spill file deleted with the redo step");
        assert_eq!(d.undo_disk(), 0);
        assert_eq!(d.text(0..d.byte_len()), format!("x{text}"));
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), text);
        // Clearing the history releases spill files only it referenced.
        let sp = apply_spilled(&mut d, true);
        d.undo();
        assert!(sp.exists());
        d.clear_undo();
        assert!(!sp.exists(), "spill file deleted with the history");
        assert_eq!(d.text(0..d.byte_len()), text);
    }

    /// Spill files count against the undo disk budget: once over it, the
    /// oldest steps are dropped (newest always kept) and the files nothing
    /// references any more are deleted.
    #[test]
    fn undo_disk_budget_drops_oldest_spilled_steps() {
        let text: String = (0..20_000).map(|i| format!("línea {i} abc\n")).collect();
        let mut d = Document::from_text(&text);
        let s1 = apply_spilled(&mut d, true);
        let one = d.undo_disk();
        assert!(one > 100_000, "{one}");
        // Room for about two and a half spilled steps.
        d.set_undo_disk_limit(one * 5 / 2);
        let s2 = apply_spilled(&mut d, false);
        assert!(d.can_undo() && s1.exists() && s2.exists());
        assert_eq!(d.undo_disk(), 2 * one);
        let s3 = apply_spilled(&mut d, true);
        // 3 > 2.5 steps: trimmed to at most 3/4 of the budget (one step).
        assert!(d.undo_disk() <= one * 5 / 2 * 3 / 4, "{}", d.undo_disk());
        assert_eq!(d.undo_disk(), one);
        assert!(!s1.exists(), "oldest spill file deleted");
        assert!(s2.exists(), "still the base of the kept step");
        assert!(s3.exists(), "the current text");
        assert_eq!(d.text(0..d.byte_len()), text.to_uppercase());
        assert_eq!(
            d.poll()
                .iter()
                .filter(|e| matches!(e, DocEvent::UndoTrimmed { dropped: 2 }))
                .count(),
            1
        );
        assert!(d.undo().is_some());
        assert_eq!(d.text(0..d.byte_len()), text.to_lowercase());
        assert!(!d.can_undo());
        // The newest step is kept even if it alone exceeds the budget.
        d.redo();
        d.set_undo_disk_limit(1);
        assert!(d.can_undo());
        assert!(s2.exists() && s3.exists());
        drop(d);
        assert!(!s2.exists() && !s3.exists());
    }

    /// A per-line plan over a range touches only that range; lines that are
    /// not UTF-8 are kept and counted.
    #[test]
    fn plan_map_lines_in_a_range_keeps_invalid_lines() {
        let mut bytes = b"a\nb\n".to_vec();
        bytes.extend_from_slice(b"c\xff\nd\ne\n");
        let mut d = Document::from_bytes_params(bytes.clone(), IndexParams::default());
        let snap = d.snapshot();
        let progress = AtomicU64::new(0);
        let plan = snap
            .plan_map_lines_in(2..9, None, Some(&progress), |l| {
                LineEdit::Replace(l.to_uppercase())
            })
            .unwrap()
            .unwrap();
        assert_eq!(plan.invalid_lines(), 1);
        assert_eq!(progress.load(Ordering::Relaxed), 7);
        drop(snap);
        d.apply_replace_plan(plan).unwrap();
        let all: Vec<u8> = d.chunks(0..d.byte_len()).flat_map(|c| c.to_vec()).collect();
        assert_eq!(all, b"a\nB\nc\xff\nD\ne\n");
    }

    // ------------------------------------------------------------------
    // Editable range guard (narrowing)
    // ------------------------------------------------------------------

    /// "a\nbb\ncc\nd\n" narrowed to its lines "bb" and "cc" (2..7).
    fn guarded() -> Document {
        let mut d = Document::from_text("a\nbb\ncc\nd\n");
        d.set_editable_range(Some(2..7));
        d
    }

    #[test]
    fn guard_refuses_every_edit_outside_and_keeps_inside() {
        let out = Err(EditError::OutsideEditable);
        let mut d = guarded();
        assert_eq!(d.insert(1, "x"), out);
        assert_eq!(d.insert(8, "x"), out);
        assert_eq!(d.delete(1..3), out);
        assert_eq!(d.delete(6..8), out, "the last line's terminator is outside");
        assert_eq!(d.replace(0..2, "z"), out);
        assert_eq!(d.replace_bytes(7..8, b"\r"), out);
        assert_eq!(d.apply_edits(&[(3..3, "x"), (9..9, "y")]), out);
        assert_eq!(d.apply_typing_edits(&[(0..0, "x")]), out);
        assert_eq!(
            d.replace_ranges(&[(2..3), (8..9)], "Q"),
            Err(EditError::OutsideEditable)
        );
        let m = SearchQuery::plain("d").compile().unwrap();
        assert_eq!(d.replace_all(&m, "D"), Err(EditError::OutsideEditable));
        assert_eq!(
            d.convert_line_endings(LineEnding::CrLf),
            Err(EditError::OutsideEditable)
        );
        let delta = crate::EditDelta::from_text(b"todo nuevo");
        assert_eq!(d.apply_edit_delta(&delta), out);
        assert_eq!(content(&d), b"a\nbb\ncc\nd\n", "nothing changed");
        assert!(!d.is_dirty());
        // Inside: allowed, and the range follows.
        d.replace(3..4, "BBB").unwrap();
        assert_eq!(d.editable_range(), Some(2..9));
        assert_eq!(content(&d), b"a\nbBBB\ncc\nd\n");
    }

    #[test]
    fn replace_all_inside_the_range_is_allowed() {
        let mut d = guarded();
        let m = SearchQuery::plain("c").compile().unwrap();
        assert_eq!(d.replace_all(&m, "CC"), Ok(2));
        assert_eq!(content(&d), b"a\nbb\nCCCC\nd\n");
        assert_eq!(d.editable_range(), Some(2..9));
        // A replacement reaching outside is refused whole.
        let m = SearchQuery::plain("\n").compile().unwrap();
        assert_eq!(d.replace_all(&m, " "), Err(EditError::OutsideEditable));
        assert_eq!(content(&d), b"a\nbb\nCCCC\nd\n");
    }

    /// Enter at the end of the last line and a paste at the first column of
    /// the first line both extend the range (the new lines stay editable,
    /// the hidden lines around never change).
    #[test]
    fn insertions_at_either_edge_extend_the_range() {
        let mut d = guarded();
        d.insert(7, "\n").unwrap();
        assert_eq!(d.editable_range(), Some(2..8));
        assert_eq!(d.text(2..8), "bb\ncc\n");
        d.insert(8, "nueva").unwrap();
        assert_eq!(d.editable_range(), Some(2..13));
        let mut d = guarded();
        d.insert(2, "X\nY\n").unwrap();
        assert_eq!(d.editable_range(), Some(2..11));
        assert_eq!(d.text(2..11), "X\nY\nbb\ncc");
        assert_eq!(d.text(0..2), "a\n");
        assert_eq!(d.text(11..d.byte_len()), "\nd\n");
        // Typing at several carets at both edges.
        let mut d = guarded();
        d.apply_typing_edits(&[(2..2, "<"), (7..7, ">")]).unwrap();
        assert_eq!(d.editable_range(), Some(2..9));
        assert_eq!(d.text(2..9), "<bb\ncc>");
        // Replacing the whole range keeps it around the new text.
        let mut d = guarded();
        d.replace(2..7, "").unwrap();
        assert_eq!(d.editable_range(), Some(2..2));
        d.insert(2, "otra").unwrap();
        assert_eq!(d.editable_range(), Some(2..6));
        assert_eq!(content(&d), b"a\notra\nd\n");
    }

    /// Undo / redo of a step outside the range is refused, and the history
    /// is neither skipped nor reordered: once widened, the same step is
    /// undone.
    #[test]
    fn undo_and_redo_outside_are_refused_without_skipping() {
        let mut d = Document::from_text("a\nbb\ncc\nd\n");
        d.insert(0, "Z").unwrap(); // outside, before narrowing
        d.break_undo_coalescing();
        d.set_editable_range(Some(3..8));
        assert_eq!(d.text(3..8), "bb\ncc");
        d.insert(5, "!").unwrap(); // inside
        assert_eq!(d.try_undo(), Ok(Some(5..5)));
        assert_eq!(d.try_undo(), Err(EditError::OutsideEditable));
        assert_eq!(d.try_undo(), Err(EditError::OutsideEditable));
        assert_eq!(content(&d), b"Za\nbb\ncc\nd\n");
        assert!(d.can_undo());
        assert_eq!(d.try_redo(), Ok(Some(5..6)));
        assert_eq!(content(&d), b"Za\nbb!\ncc\nd\n");
        assert_eq!(d.editable_range(), Some(3..9));
        assert_eq!(d.try_undo(), Ok(Some(5..5)));
        d.set_editable_range(None);
        assert_eq!(d.try_undo(), Ok(Some(0..0)));
        assert_eq!(content(&d), b"a\nbb\ncc\nd\n");
        // Redo outside, narrowed again.
        d.set_editable_range(Some(2..7));
        assert_eq!(d.try_redo(), Err(EditError::OutsideEditable));
        assert_eq!(content(&d), b"a\nbb\ncc\nd\n");
        d.set_editable_range(None);
        assert_eq!(d.try_redo(), Ok(Some(0..1)));
    }

    /// A bulk step (replace all) made before narrowing is undone only if
    /// everything it changed is inside the range.
    #[test]
    fn bulk_undo_checks_the_whole_step() {
        let mut d = Document::from_text("x\nbb\nx\n");
        let m = SearchQuery::plain("x").compile().unwrap();
        d.replace_all(&m, "y").unwrap();
        d.set_editable_range(Some(2..4));
        assert_eq!(d.try_undo(), Err(EditError::OutsideEditable));
        assert_eq!(content(&d), b"y\nbb\ny\n");
        d.set_editable_range(Some(0..7));
        assert!(d.try_undo().is_ok());
        assert_eq!(content(&d), b"x\nbb\nx\n");
        assert_eq!(d.editable_range(), Some(0..7));
    }

    /// A plan computed before narrowing (a background job) is refused at
    /// apply time when it changes text outside the range.
    #[test]
    fn plans_applied_after_narrowing_are_checked() {
        let mut d = Document::from_text("uno\ndos\ntres\n");
        let snap = d.snapshot();
        let plan = snap
            .plan_map_lines(None, None, |l| LineEdit::Replace(l.to_uppercase()))
            .unwrap();
        let inside = snap
            .plan_map_lines_in(4..8, None, None, |l| LineEdit::Replace(l.to_uppercase()))
            .unwrap()
            .unwrap();
        drop(snap);
        d.set_editable_range(Some(4..7));
        assert_eq!(d.apply_replace_plan(plan), Err(EditError::OutsideEditable));
        assert_eq!(content(&d), b"uno\ndos\ntres\n");
        // A plan over the line "dos" with its terminator: the terminator is
        // rewritten as it was, but it is outside the range.
        assert_eq!(
            d.apply_replace_plan(inside),
            Err(EditError::OutsideEditable)
        );
        let snap = d.snapshot();
        let inside = snap
            .plan_map_lines_in(4..7, None, None, |l| LineEdit::Replace(l.to_uppercase()))
            .unwrap()
            .unwrap();
        drop(snap);
        assert_eq!(d.apply_replace_plan(inside), Ok(1));
        assert_eq!(content(&d), b"uno\nDOS\ntres\n");
        assert_eq!(d.editable_range(), Some(4..7));
    }

    #[test]
    fn reload_and_replacement_drop_the_range() {
        let mut d = guarded();
        d.replace_with(Document::from_text("otro"));
        assert_eq!(d.editable_range(), None);
        let mut d = guarded();
        d.set_editable_range(Some(5..100));
        assert_eq!(d.editable_range(), Some(5..10), "clamped");
    }

    /// Property: random edits through every mutating API, undo / redo and
    /// narrow / widen; while narrowed, the bytes outside the range never
    /// change and the range is exactly what lies between them.
    #[test]
    fn bytes_outside_the_range_never_change() {
        for seed in 1..=40u64 {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed.wrapping_mul(0x1234_5678_9abc));
            let mut d = Document::from_text(&rand_text(&mut rng, 200));
            // (prefix, suffix) frozen while narrowed.
            let mut frozen: Option<(Vec<u8>, Vec<u8>)> = None;
            for step in 0..600 {
                let len = d.byte_len();
                let a = rng.below(len + 1);
                let b = (a + rng.below(12)).min(len);
                let t = rand_text(&mut rng, 6);
                match rng.below(14) {
                    0 => {
                        let _ = d.insert(a, &t);
                    }
                    1 => {
                        let _ = d.delete(a..b);
                    }
                    2 => {
                        let _ = d.replace(a..b, &t);
                    }
                    3 => {
                        let _ = d.replace_bytes(a..b, t.as_bytes());
                    }
                    4 => {
                        let c = (b + rng.below(10)).min(len);
                        let e = (c + rng.below(5)).min(len);
                        let _ = d.apply_edits(&[(a..b, t.clone()), (c..e, "Q".into())]);
                    }
                    5 => {
                        let c = (b + rng.below(10)).min(len);
                        let _ = d.apply_typing_edits(&[(a..a, "k"), (c..c, "k")]);
                    }
                    6 => {
                        let c = (b + rng.below(10)).min(len);
                        let e = (c + rng.below(5)).min(len);
                        let _ = d.replace_ranges(&[a..b, c..e], "R");
                    }
                    7 | 8 => {
                        let _ = d.try_undo();
                    }
                    9 => {
                        let _ = d.try_redo();
                    }
                    10 => {
                        let q = if rng.below(2) == 0 { "x" } else { "\n" };
                        let m = SearchQuery::plain(q).compile().unwrap();
                        let _ = d.replace_all(&m, "x\n");
                    }
                    11 => {
                        let snap = d.snapshot();
                        let plan = snap
                            .plan_map_lines_in(a..b, None, None, |l| {
                                LineEdit::Replace(format!("<{l}>"))
                            })
                            .ok()
                            .flatten();
                        drop(snap);
                        if let Some(p) = plan {
                            let _ = d.apply_replace_plan(p);
                        }
                    }
                    12 => {
                        // Narrow or widen.
                        if frozen.is_some() && rng.below(3) == 0 {
                            d.set_editable_range(None);
                            frozen = None;
                        } else {
                            d.set_editable_range(Some(a..b));
                            let all = content(&d);
                            frozen = Some((all[..a as usize].to_vec(), all[b as usize..].to_vec()));
                        }
                    }
                    _ => {
                        let _ = d.convert_line_endings(LineEnding::Lf);
                    }
                }
                if let Some((pre, suf)) = &frozen {
                    let all = content(&d);
                    assert!(
                        all.starts_with(pre)
                            && all.ends_with(suf)
                            && all.len() >= pre.len() + suf.len(),
                        "seed {seed} step {step}: text outside the range changed"
                    );
                    assert_eq!(
                        d.editable_range(),
                        Some(pre.len() as u64..(all.len() - suf.len()) as u64),
                        "seed {seed} step {step}"
                    );
                }
            }
        }
    }
}
