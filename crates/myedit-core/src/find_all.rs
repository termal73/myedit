//! Parallel, streaming "find all".
//!
//! The snapshot is split into chunks (4–16 MiB). Worker threads (one per
//! core) take chunks in file order and scan each one with its own clone of
//! the matcher, counting line terminators as they go, so every match carries
//! its chunk-relative line number without any `line_of_offset` call. An
//! ordered merger publishes chunk results in file order as soon as the
//! prefix is complete (results fill top-down), turning chunk-relative lines
//! into absolute ones with a prefix sum of per-chunk terminator counts.
//!
//! Matches crossing a chunk edge: each chunk only reports matches *starting*
//! inside it (the scan window extends past its end, like the sequential
//! scan), so nothing is reported twice. When the last match published so far
//! ends past the start of the next chunk, that chunk's own results may
//! differ from a sequential scan (overlapping candidates); the merger then
//! rescans from the end of that match until it re-synchronises with the
//! chunk's results (an identical match), so the output is exactly the
//! sequential non-overlapping match sequence.
//!
//! Storage is compact: one block per chunk with `u32` chunk-relative
//! offsets and line deltas and a single length for fixed-length (literal)
//! queries: 8 bytes per match for literals, 12 for regexes. Previews are
//! built by the workers only for the first matches; the UI asks for the
//! visible rows' previews lazily with [`FindAll::preview`].

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use memchr::memrchr2;

use crate::document::Snapshot;
use crate::fastscan::{count_terms, find_terminator};
use crate::search::{scan_forward, threads, window_bytes, Matcher};
use crate::view::{Scratch, View};

/// Default cap on stored matches (`Document::find_all(m, Some(DEFAULT_RESULT_CAP))`);
/// about 400–600 MB of results at most. Counting continues past the cap.
pub const DEFAULT_RESULT_CAP: u64 = 50_000_000;
/// Maximum length of a [`Preview`] (bytes of document text).
pub const PREVIEW_BYTES: usize = 200;
/// Bytes of the line kept before the match in a preview.
const PREVIEW_BEFORE: usize = 60;
/// Matches with a preview built eagerly by the workers.
const EAGER_PREVIEWS: u64 = 1000;
const EAGER_PER_CHUNK: usize = 64;
const MIN_CHUNK: u64 = 4 << 20;
const MAX_CHUNK: u64 = 16 << 20;

/// One match of a [`FindAll`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub start: u64,
    pub len: u64,
    /// 0-based line of `start`.
    pub line: u64,
}

impl SearchHit {
    pub fn range(&self) -> Range<u64> {
        self.start..self.start + self.len
    }
}

/// The line text around a match, clipped to at most [`PREVIEW_BYTES`] bytes
/// on UTF-8 boundaries (`…` marks clipped ends).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub text: String,
    /// Byte range of the match inside `text` (clipped to the line).
    pub highlight: Range<usize>,
}

/// Builds the preview of `s..e`.
pub(crate) fn preview(view: &View, s: u64, e: u64) -> Preview {
    let len = view.len();
    let ws = s.saturating_sub(PREVIEW_BEFORE as u64 + 64);
    let we = s
        .saturating_add(PREVIEW_BYTES as u64 + 4)
        .max(e.min(s + PREVIEW_BYTES as u64))
        .min(len);
    let bytes = view.read(ws..we);
    let rs = (s - ws) as usize;
    let mut a = memrchr2(b'\n', b'\r', &bytes[..rs]).map_or(0, |i| i + 1);
    let mut left_clip = a == 0 && ws > 0;
    let line_end = find_terminator(&bytes[rs..]).map(|i| rs + i);
    let mut b = line_end.unwrap_or(bytes.len());
    let mut right_clip = line_end.is_none() && we < len;
    if rs - a > PREVIEW_BEFORE {
        a = rs - PREVIEW_BEFORE;
        while a < rs && bytes[a] & 0xC0 == 0x80 {
            a += 1;
        }
        left_clip = true;
    }
    if b - a > PREVIEW_BYTES {
        b = a + PREVIEW_BYTES;
        while b > rs && b < bytes.len() && bytes[b] & 0xC0 == 0x80 {
            b -= 1;
        }
        right_clip = true;
    }
    let he = ((e - ws) as usize).clamp(rs, b.max(rs));
    let pre = String::from_utf8_lossy(&bytes[a..rs]);
    let mid = String::from_utf8_lossy(&bytes[rs..he]);
    let post = String::from_utf8_lossy(&bytes[he..b.max(he)]);
    let mut text = String::with_capacity(b - a + 8);
    if left_clip {
        text.push('…');
    }
    text.push_str(&pre);
    let h0 = text.len();
    text.push_str(&mid);
    let h1 = text.len();
    text.push_str(&post);
    if right_clip {
        text.push('…');
    }
    Preview {
        text,
        highlight: h0..h1,
    }
}

enum Lens {
    Uniform(u32),
    Each(Vec<u32>),
}

/// The matches of one chunk.
struct Block {
    /// Global index of the first entry.
    first: u64,
    base_off: u64,
    base_line: u64,
    offs: Vec<u32>,
    lines: Vec<u32>,
    lens: Lens,
}

impl Block {
    fn hit(&self, k: usize) -> SearchHit {
        let len = match &self.lens {
            Lens::Uniform(n) => *n,
            Lens::Each(v) => v[k],
        };
        SearchHit {
            start: self.base_off + u64::from(self.offs[k]),
            len: u64::from(len),
            line: self.base_line + u64::from(self.lines[k]),
        }
    }

    fn end_index(&self) -> u64 {
        self.first + self.offs.len() as u64
    }

    fn truncate(&mut self, n: usize) {
        self.offs.truncate(n);
        self.lines.truncate(n);
        if let Lens::Each(v) = &mut self.lens {
            v.truncate(n);
        }
    }

    fn bytes(&self) -> usize {
        self.offs.capacity() * 4
            + self.lines.capacity() * 4
            + if let Lens::Each(v) = &self.lens {
                v.capacity() * 4
            } else {
                0
            }
    }
}

/// Compact, append-only list of matches in document order.
#[derive(Default)]
struct Store {
    blocks: Vec<Block>,
    len: u64,
    bytes: usize,
}

impl Store {
    /// Appends the stored part of a chunk that had `count` matches in all;
    /// true once the cap is reached (some matches were not stored).
    fn push(&mut self, mut b: Block, count: u64, cap: u64) -> bool {
        let room = cap.saturating_sub(self.len);
        let full = count > room || (b.offs.len() as u64) < count;
        if b.offs.len() as u64 > room {
            b.truncate(room as usize);
        }
        if !b.offs.is_empty() {
            b.first = self.len;
            self.len += b.offs.len() as u64;
            b.offs.shrink_to_fit();
            b.lines.shrink_to_fit();
            self.bytes += b.bytes();
            self.blocks.push(b);
        }
        full
    }

    fn get(&self, i: u64) -> Option<SearchHit> {
        let bi = self.blocks.partition_point(|b| b.end_index() <= i);
        let b = self.blocks.get(bi)?;
        Some(b.hit((i - b.first) as usize))
    }

    /// Index of the first match starting at or after `off`.
    fn index_at_or_after(&self, off: u64) -> u64 {
        let bi = self
            .blocks
            .partition_point(|b| b.base_off + u64::from(*b.offs.last().unwrap_or(&0)) < off);
        let Some(b) = self.blocks.get(bi) else {
            return self.len;
        };
        let rel = off.saturating_sub(b.base_off);
        let k = if rel > u64::from(u32::MAX) {
            b.offs.len()
        } else {
            b.offs.partition_point(|&o| u64::from(o) < rel)
        };
        b.first + k as u64
    }
}

/// Results of one chunk, as produced by a worker. Only the first matches
/// that can still fit under the cap are stored (`offs`/`lines`/`lens`); the
/// rest are only counted, so a worker's memory is bounded by the cap.
struct ChunkOut {
    idx: usize,
    cs: u64,
    ce: u64,
    offs: Vec<u32>,
    lines: Vec<u32>,
    /// Per-match lengths; empty for fixed-length matchers (see `flen`).
    lens: Vec<u32>,
    /// Length of every match of a fixed-length matcher.
    flen: u32,
    /// Matches in the chunk, stored or not.
    count: u64,
    /// Line of `cs` from the document's line index, when already indexed.
    line_base: Option<u64>,
    /// Terminators in `cs..ce`, counted only when the index cannot give the
    /// line of `ce` (the next chunk's base).
    breaks: Option<u64>,
    /// Next search position after the last match (absolute).
    next_at: u64,
    previews: Vec<Preview>,
    /// Entries taken from the shared budget (returned when published).
    held: u64,
    /// Matches found by this scan (for tests: re-scan cost).
    visited: u64,
}

impl ChunkOut {
    fn len_at(&self, k: usize) -> u32 {
        self.lens.get(k).copied().unwrap_or(self.flen)
    }
}

struct Shared {
    store: Mutex<Store>,
    /// Matches in the store (mirror of `store.len` readable without the lock).
    stored: AtomicU64,
    /// Matches stored by workers in chunks not yet published. Workers take
    /// room from `cap - stored - held` in blocks, so all chunks in flight
    /// together never hold more than the cap (a dense regex used to let
    /// every worker fill a whole cap before the merger caught up).
    held: AtomicU64,
    previews: Mutex<HashMap<u64, Preview>>,
    cancel: AtomicBool,
    done: AtomicBool,
    truncated: AtomicBool,
    found: AtomicU64,
    scanned: AtomicU64,
    /// Bytes of the document whose matches are published (file-order prefix).
    published: AtomicU64,
    elapsed_us: AtomicU64,
    /// Matches found again by the merger's re-scans (cost measure).
    rescanned: AtomicU64,
}

/// Entries a worker takes from the shared budget at a time.
const BUDGET_BLOCK: u64 = 1 << 16;

/// How many matches a chunk scan may store.
#[derive(Clone, Copy)]
enum Room<'a> {
    /// A fixed number (the merger re-scanning a chunk).
    Fixed(u64),
    /// Taken on demand from the shared budget, `threads` workers sharing
    /// it: a request gets at most an even share of what is left, so a small
    /// cap is spread over the chunks in flight instead of going whole to
    /// whichever chunk asks first (the merger would then re-scan the
    /// earlier chunks serially).
    Budget {
        cap: u64,
        sh: &'a Shared,
        threads: u64,
    },
}

impl Room<'_> {
    /// Takes up to `want` more entries; returns how many were granted.
    fn take(&self, want: u64) -> u64 {
        let Room::Budget { cap, sh, threads } = *self else {
            return 0;
        };
        // Acquire pairs with the merger's Release on `held`/`stored`: the
        // budget it hands back is seen together with the stored matches.
        let mut held = sh.held.load(Ordering::Acquire);
        loop {
            let free = cap
                .saturating_sub(sh.stored.load(Ordering::Acquire))
                .saturating_sub(held);
            let g = want.min(free).min((free / threads.max(1)).max(1));
            if g == 0 {
                return 0;
            }
            match sh
                .held
                .compare_exchange_weak(held, held + g, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return g,
                Err(h) => held = h,
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Chunking of a parallel scan (tests use tiny chunks).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Params {
    pub chunk: u64,
    pub threads: usize,
    /// Take chunk line bases from the line index when available (tests
    /// disable it to exercise counting).
    pub use_index: bool,
}

impl Params {
    fn for_len(len: u64) -> Params {
        let threads = threads();
        let chunk = (len / (threads as u64 * 16)).clamp(MIN_CHUNK, MAX_CHUNK);
        Params {
            chunk,
            threads,
            use_index: true,
        }
    }
}

/// Handle to a background "find all": matches are found on all cores and
/// published in document order while the scan runs. Drop or
/// [`cancel`](FindAll::cancel) to stop early.
pub struct FindAll {
    shared: Arc<Shared>,
    snapshot: Snapshot,
    total: u64,
    version: u64,
    cap: u64,
    cursor: AtomicU64,
    handle: Option<JoinHandle<()>>,
}

impl FindAll {
    pub(crate) fn spawn(snapshot: Snapshot, m: Matcher, report_limit: Option<u64>) -> FindAll {
        let p = Params::for_len(snapshot.len());
        FindAll::spawn_with(snapshot, m, report_limit, p)
    }

    pub(crate) fn spawn_with(
        snapshot: Snapshot,
        m: Matcher,
        report_limit: Option<u64>,
        p: Params,
    ) -> FindAll {
        let shared = Arc::new(Shared {
            store: Mutex::new(Store::default()),
            stored: AtomicU64::new(0),
            held: AtomicU64::new(0),
            previews: Mutex::new(HashMap::new()),
            cancel: AtomicBool::new(false),
            done: AtomicBool::new(false),
            truncated: AtomicBool::new(false),
            found: AtomicU64::new(0),
            scanned: AtomicU64::new(0),
            published: AtomicU64::new(0),
            elapsed_us: AtomicU64::new(0),
            rescanned: AtomicU64::new(0),
        });
        let cap = report_limit.unwrap_or(u64::MAX);
        let (sh, snap) = (Arc::clone(&shared), snapshot.clone());
        let run = move || {
            let t0 = Instant::now();
            run_scan(&snap, &m, cap, p, &sh);
            sh.elapsed_us
                .store(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
            sh.done.store(true, Ordering::Release);
        };
        let handle = match thread::Builder::new()
            .name("myedit-find-all".into())
            .spawn(run)
        {
            Ok(h) => Some(h),
            Err(_) => {
                shared.done.store(true, Ordering::Release);
                None
            }
        };
        FindAll {
            total: snapshot.len(),
            version: snapshot.version(),
            snapshot,
            shared,
            cap,
            cursor: AtomicU64::new(0),
            handle,
        }
    }

    /// Matches stored so far (published in document order). At most the
    /// report limit; see [`found`](FindAll::found) for the total count.
    pub fn len(&self) -> u64 {
        lock(&self.shared.store).len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Match `i` (0-based, document order).
    pub fn hit(&self, i: u64) -> Option<SearchHit> {
        lock(&self.shared.store).get(i)
    }

    /// Matches `range` (indices), e.g. the visible rows of a result list.
    pub fn hits(&self, range: Range<u64>) -> Vec<SearchHit> {
        let st = lock(&self.shared.store);
        range
            .take_while(|&i| i < st.len)
            .filter_map(|i| st.get(i))
            .collect()
    }

    /// Index of the first stored match starting at or after `offset`
    /// (`len()` if none).
    pub fn index_at_or_after(&self, offset: u64) -> u64 {
        lock(&self.shared.store).index_at_or_after(offset)
    }

    /// Up to `max` stored match ranges intersecting `bytes` (for
    /// highlighting the visible part of the document).
    pub fn ranges_in(&self, bytes: Range<u64>, max: usize) -> Vec<Range<u64>> {
        let st = lock(&self.shared.store);
        let mut i = st.index_at_or_after(bytes.start).saturating_sub(1);
        let mut out = Vec::new();
        while out.len() < max {
            let Some(h) = st.get(i) else { break };
            if h.start >= bytes.end && !(h.start == bytes.end && h.len == 0) {
                break;
            }
            if h.start + h.len > bytes.start || h.start >= bytes.start {
                out.push(h.range());
            }
            i += 1;
        }
        out
    }

    /// Preview of match `i` (built lazily from the snapshot unless the
    /// worker already produced it).
    pub fn preview(&self, i: u64) -> Option<Preview> {
        if let Some(p) = lock(&self.shared.previews).get(&i) {
            return Some(p.clone());
        }
        let h = self.hit(i)?;
        Some(preview(&self.snapshot.view(), h.start, h.start + h.len))
    }

    /// Drains the matches published since the previous call, in document
    /// order (compatibility API; prefer [`hits`](FindAll::hits)).
    pub fn poll_matches(&self) -> Vec<Range<u64>> {
        let st = lock(&self.shared.store);
        let from = self.cursor.load(Ordering::Relaxed);
        let out: Vec<Range<u64>> = (from..st.len)
            .filter_map(|i| st.get(i))
            .map(|h| h.range())
            .collect();
        self.cursor.store(st.len, Ordering::Relaxed);
        out
    }

    /// Fraction of the document scanned, 0.0–1.0.
    pub fn progress(&self) -> f32 {
        if self.total == 0 || self.is_finished() {
            1.0
        } else {
            (self.shared.scanned.load(Ordering::Relaxed) as f64 / self.total as f64).min(1.0) as f32
        }
    }

    /// Bytes scanned so far.
    pub fn bytes_scanned(&self) -> u64 {
        if self.is_finished() && !self.shared.cancel.load(Ordering::Relaxed) {
            self.total
        } else {
            self.shared.scanned.load(Ordering::Relaxed).min(self.total)
        }
    }

    /// Bytes of the document (from the start) whose matches are all
    /// published.
    pub fn bytes_published(&self) -> u64 {
        self.shared.published.load(Ordering::Relaxed)
    }

    /// Scan duration once finished.
    pub fn elapsed(&self) -> Option<Duration> {
        self.is_finished()
            .then(|| Duration::from_micros(self.shared.elapsed_us.load(Ordering::Relaxed)))
    }

    /// Matches found so far (published prefix), including ones beyond the
    /// report limit.
    pub fn found(&self) -> u64 {
        self.shared.found.load(Ordering::Relaxed)
    }

    /// True when more matches were found than the report limit allows to
    /// store.
    pub fn is_truncated(&self) -> bool {
        self.shared.truncated.load(Ordering::Relaxed)
    }

    /// The report limit (maximum stored matches).
    pub fn limit(&self) -> u64 {
        self.cap
    }

    /// Approximate memory used by the stored results, in bytes.
    pub fn memory_bytes(&self) -> usize {
        lock(&self.shared.store).bytes
    }

    /// True once the scan ended (finished or was cancelled).
    pub fn is_finished(&self) -> bool {
        self.shared.done.load(Ordering::Acquire)
    }

    /// True if [`cancel`](FindAll::cancel) was called.
    pub fn is_cancelled(&self) -> bool {
        self.shared.cancel.load(Ordering::Relaxed)
    }

    /// Requests the scan to stop as soon as possible.
    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
    }

    /// [`Document::version`](crate::Document::version) the search ran on;
    /// offsets are stale if the document changed since.
    pub fn doc_version(&self) -> u64 {
        self.version
    }

    /// Blocks until the scan ends.
    pub fn join(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    /// Blocks until the scan ends and returns all stored matches not yet
    /// drained by [`poll_matches`](FindAll::poll_matches).
    pub fn wait(mut self) -> Vec<Range<u64>> {
        self.join();
        self.poll_matches()
    }
}

impl Drop for FindAll {
    fn drop(&mut self) {
        self.cancel();
        self.join();
    }
}

/// Scans one chunk, storing the matches `room` allows (and `want_previews`
/// eager previews) and counting the rest. `None` if cancelled. With `prev`
/// (an earlier scan of the same chunk that stored fewer matches) the scan
/// keeps its stored matches and resumes after the last one, so a re-scan
/// with more room only scans the rest of the chunk.
#[allow(clippy::too_many_arguments)]
fn scan_chunk(
    view: &View,
    m: &Matcher,
    idx: usize,
    cs: u64,
    ce: u64,
    use_index: bool,
    room: Room,
    want_previews: usize,
    scratch: &mut Scratch,
    cancel: &AtomicBool,
    prev: Option<ChunkOut>,
) -> Option<ChunkOut> {
    let len = view.len();
    let ws = cs.saturating_sub(m.context());
    let we = ce.saturating_add(m.overlap()).min(len);
    let commit = if ce >= len { u64::MAX } else { ce };
    let hay = window_bytes(view, ws..we, scratch);
    let base = (cs - ws) as usize;
    let mut at = base;
    let mut line_pos = base;
    let mut lines_so_far = 0u64;
    let (mut granted, mut exhausted) = match room {
        Room::Fixed(n) => (usize::try_from(n).unwrap_or(usize::MAX), true),
        Room::Budget { .. } => (0, false),
    };
    let fixed = m.fixed_len();
    let (mut offs, mut lines, mut lens) = (Vec::new(), Vec::new(), Vec::new());
    let mut previews = Vec::new();
    let mut next_at = cs;
    let mut count = 0u64;
    let mut flen = 0u32;
    // What the earlier scan already established for the whole chunk (it
    // does not depend on how many matches are stored).
    let known = prev
        .as_ref()
        .map(|p| (p.count, p.next_at, p.breaks, p.line_base, p.flen));
    let mut visited = 0u64;
    if let Some(p) = prev.filter(|p| !p.offs.is_empty()) {
        let k = p.offs.len() - 1;
        let s = base + p.offs[k] as usize;
        let e = s + p.len_at(k) as usize;
        at = if e > s { e } else { e + 1 };
        line_pos = s;
        lines_so_far = u64::from(p.lines[k]);
        count = p.offs.len() as u64;
        flen = p.flen;
        next_at = ws + at as u64;
        (offs, lines, lens) = (p.offs, p.lines, p.lens);
    }
    while at <= hay.len() {
        if known.is_some() && offs.len() >= granted {
            // Resumed re-scan: the room is filled, the rest is known.
            break;
        }
        let Some((s, e)) = m.find_at(hay, at) else {
            break;
        };
        if ws + s as u64 >= commit {
            break;
        }
        visited += 1;
        if offs.len() == granted && !exhausted {
            match room.take(BUDGET_BLOCK) {
                0 => exhausted = true,
                g => granted += g as usize,
            }
        }
        if offs.len() < granted {
            lines_so_far += count_terms(hay, line_pos, s);
            line_pos = s;
            offs.push((s - base) as u32);
            lines.push(lines_so_far as u32);
            if !fixed {
                lens.push((e - s) as u32);
            }
            if previews.len() < want_previews {
                previews.push(preview(view, ws + s as u64, ws + e as u64));
            }
        }
        if count == 0 {
            flen = (e - s) as u32;
        }
        count += 1;
        at = if e > s { e } else { e + 1 };
        next_at = ws + at as u64;
        if count.is_multiple_of(65536) && cancel.load(Ordering::Relaxed) {
            if let Room::Budget { sh, .. } = room {
                sh.held.fetch_sub(granted as u64, Ordering::Release);
            }
            return None;
        }
    }
    // Give back what was taken but not used.
    let held = match room {
        Room::Budget { sh, .. } => {
            sh.held
                .fetch_sub((granted - offs.len()) as u64, Ordering::Release);
            offs.len() as u64
        }
        Room::Fixed(_) => 0,
    };
    // Chunk line bases come from the line index (O(log n)) when it covers
    // them; otherwise the whole chunk is counted for the merger's prefix sum.
    let line_base = if use_index {
        view.line_of_offset(cs)
    } else {
        None
    };
    let breaks = match if use_index {
        view.line_of_offset(ce)
    } else {
        None
    } {
        Some(_) => None,
        None => Some(lines_so_far + count_terms(hay, line_pos, (ce.min(len) - ws) as usize)),
    };
    let (count, next_at, breaks, line_base, flen) = match known {
        Some(k) => k,
        None => (count, next_at, breaks, line_base, flen),
    };
    Some(ChunkOut {
        idx,
        cs,
        ce,
        offs,
        lines,
        lens,
        flen,
        count,
        line_base,
        breaks,
        next_at,
        previews,
        held,
        visited,
    })
}

/// Line terminators in `a..b` of the view (peeking at `b`).
fn view_terms(view: &View, a: u64, b: u64) -> u64 {
    let mut scratch = Scratch::new();
    let hay = window_bytes(view, a..(b + 1).min(view.len()), &mut scratch);
    count_terms(hay, 0, (b - a) as usize)
}

fn to_block(c: ChunkOut, base_line: u64) -> Block {
    let lens = match c.lens.first() {
        None => Lens::Uniform(c.flen),
        Some(&n) if c.lens.iter().all(|&l| l == n) => Lens::Uniform(n),
        _ => Lens::Each(c.lens),
    };
    Block {
        first: 0,
        base_off: c.cs,
        base_line,
        offs: c.offs,
        lines: c.lines,
        lens,
    }
}

/// Re-synchronises chunk `c` with the sequential scan when the previous
/// published match ended at `resume > c.cs`. At most `room` matches stay
/// stored; the rest are counted.
fn fixup(view: &View, m: &Matcher, resume: u64, room: u64, mut c: ChunkOut) -> ChunkOut {
    let len = view.len();
    let commit = if c.ce >= len { u64::MAX } else { c.ce };
    let room = usize::try_from(room).unwrap_or(usize::MAX);
    let mut pre: Vec<(u64, u64)> = Vec::new();
    let mut pre_count = 0u64;
    let mut last = None;
    let mut sync = None;
    scan_forward(view, m, resume, None, None, |f| {
        if f.start >= commit {
            return false;
        }
        let rel = (f.start - c.cs) as u32;
        if let Ok(k) = c.offs.binary_search(&rel) {
            if u64::from(c.len_at(k)) == f.end - f.start {
                sync = Some(k);
                return false;
            }
        }
        if pre.len() < room {
            pre.push((f.start, f.end));
        }
        if pre_count == 0 && c.count == 0 {
            c.flen = (f.end - f.start) as u32;
        }
        pre_count += 1;
        last = Some((f.start, f.end));
        true
    });
    let fixed = m.fixed_len();
    let (mut offs, mut lines, mut lens) = (Vec::new(), Vec::new(), Vec::new());
    for &(s, e) in &pre {
        offs.push((s - c.cs) as u32);
        lines.push(view_terms(view, c.cs, s) as u32);
        if !fixed {
            lens.push((e - s) as u32);
        }
    }
    let next_at = match (sync, last) {
        (Some(_), _) => c.next_at,
        (None, Some((s, e))) => {
            if e > s {
                e
            } else {
                e + 1
            }
        }
        (None, None) => resume,
    };
    // The chunk's own matches from the sync point on follow the rescanned
    // ones; without a sync point the rescan covered the whole chunk.
    let (keep, tail) = match sync {
        Some(k) => (k, c.count - k as u64),
        None => (c.offs.len(), 0),
    };
    // Only append when every rescanned match was stored (no gap).
    if pre_count == pre.len() as u64 {
        offs.extend_from_slice(&c.offs[keep..]);
        lines.extend_from_slice(&c.lines[keep..]);
        if !fixed {
            lens.extend_from_slice(&c.lens[keep..]);
        }
    }
    c.count = pre_count + tail;
    c.offs = offs;
    c.lines = lines;
    c.lens = lens;
    c.next_at = next_at;
    c.previews.clear();
    c
}

fn run_scan(snap: &Snapshot, m: &Matcher, cap: u64, p: Params, sh: &Shared) {
    let view = snap.view();
    let len = view.len();
    let chunk = p.chunk.max(1);
    let nchunks = len.div_ceil(chunk).max(1) as usize;
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel::<ChunkOut>();
    thread::scope(|s| {
        for _ in 0..p.threads.clamp(1, nchunks) {
            let tx = tx.clone();
            let m = m.clone();
            let next = &next;
            let view = &view;
            s.spawn(move || {
                let mut scratch = Scratch::new();
                loop {
                    if sh.cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= nchunks {
                        break;
                    }
                    let cs = idx as u64 * chunk;
                    let ce = (cs + chunk).min(len);
                    // Skip eager previews once enough are published.
                    let want_previews = if sh.found.load(Ordering::Relaxed) >= EAGER_PREVIEWS {
                        0
                    } else {
                        EAGER_PER_CHUNK
                    };
                    let Some(out) = scan_chunk(
                        view,
                        &m,
                        idx,
                        cs,
                        ce,
                        p.use_index,
                        Room::Budget {
                            cap,
                            sh,
                            threads: p.threads.max(1) as u64,
                        },
                        want_previews,
                        &mut scratch,
                        &sh.cancel,
                        None,
                    ) else {
                        break;
                    };
                    sh.scanned.fetch_add(ce - cs, Ordering::Relaxed);
                    if tx.send(out).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        // Ordered merger.
        let mut pending: BTreeMap<usize, ChunkOut> = BTreeMap::new();
        let mut merge_scratch = Scratch::new();
        let mut want = 0usize;
        let mut base_line = 0u64;
        let mut resume = 0u64;
        let mut full = false;
        for out in rx.iter() {
            pending.insert(out.idx, out);
            while let Some(mut c) = pending.remove(&want) {
                if sh.cancel.load(Ordering::Relaxed) {
                    return;
                }
                // The chunk's entries move from `held` to the store below.
                let held = c.held;
                // Later chunks took the budget first (or `fixup` will drop
                // stored matches that start before `resume`): re-scan this
                // one with the room the store really has, so the stored
                // matches stay the first ones in document order.
                let room = cap.saturating_sub(sh.stored.load(Ordering::Relaxed));
                let below = |c: &ChunkOut| {
                    c.offs
                        .iter()
                        .take_while(|&&o| c.cs + u64::from(o) < resume)
                        .count() as u64
                };
                let short = |c: &ChunkOut| {
                    let b = below(c);
                    (c.offs.len() as u64 - b) < (c.count - b).min(room)
                };
                if !full && short(&c) {
                    let previews = std::mem::take(&mut c.previews);
                    let mut r = room;
                    loop {
                        // Resumes after the matches the chunk already stored.
                        let Some(out) = scan_chunk(
                            &view,
                            m,
                            c.idx,
                            c.cs,
                            c.ce,
                            p.use_index,
                            Room::Fixed(r),
                            0,
                            &mut merge_scratch,
                            &sh.cancel,
                            Some(c),
                        ) else {
                            return;
                        };
                        sh.rescanned.fetch_add(out.visited, Ordering::Relaxed);
                        let b = below(&out);
                        if short(&out) && r < room + b {
                            r = room + b;
                            c = out;
                            continue;
                        }
                        c = out;
                        break;
                    }
                    c.previews = previews;
                }
                if resume > c.cs {
                    c = fixup(
                        &view,
                        m,
                        resume,
                        cap.saturating_sub(sh.stored.load(Ordering::Relaxed)),
                        c,
                    );
                }
                if c.count > 0 {
                    resume = c.next_at;
                }
                let n = c.count;
                let first = sh.found.load(Ordering::Relaxed);
                let (ce, breaks) = (c.ce, c.breaks);
                if let Some(b) = c.line_base {
                    base_line = b;
                }
                if !full {
                    let previews = std::mem::take(&mut c.previews);
                    if first < EAGER_PREVIEWS && !previews.is_empty() {
                        let mut pv = lock(&sh.previews);
                        for (k, pr) in previews.into_iter().enumerate() {
                            if first + (k as u64) < EAGER_PREVIEWS.min(cap) {
                                pv.insert(first + k as u64, pr);
                            }
                        }
                    }
                    let block = to_block(c, base_line);
                    let mut st = lock(&sh.store);
                    full = st.push(block, n, cap);
                    sh.stored.store(st.len, Ordering::Release);
                    drop(st);
                    if full {
                        sh.truncated.store(true, Ordering::Relaxed);
                    }
                }
                sh.found.fetch_add(n, Ordering::Relaxed);
                sh.held.fetch_sub(held, Ordering::Release);
                sh.published.store(ce, Ordering::Relaxed);
                // Without a count, the next chunk has an indexed base.
                base_line += breaks.unwrap_or(0);
                want += 1;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::SearchQuery;
    use crate::Document;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    /// Small caps used to make the merger re-scan whole chunks serially.
    /// Re-scans now resume after the chunk's stored matches and stop once
    /// the room is filled: they find no more matches than they store.
    #[test]
    fn small_caps_rescan_only_what_they_store() {
        let mut d = Document::from_text(&"ab ".repeat(200_000));
        let m = SearchQuery::plain("ab").compile().unwrap();
        let want = reference(&mut d, &m);
        for cap in [1u64, 10, 100, 1000, 5000, 50_000] {
            for (chunk, threads) in [(4096, 8), (999, 4), (65_536, 12)] {
                let mut fa = FindAll::spawn_with(
                    d.snapshot(),
                    m.clone(),
                    Some(cap),
                    Params {
                        chunk,
                        threads,
                        use_index: true,
                    },
                );
                fa.join();
                assert_eq!(fa.found(), want.len() as u64);
                assert_eq!(fa.len(), cap);
                assert_eq!(fa.hits(0..cap), want[..cap as usize], "cap {cap}");
                let re = fa.shared.rescanned.load(Ordering::Relaxed);
                assert!(re <= cap, "cap {cap} chunk {chunk}: {re} re-scanned");
            }
        }
    }

    /// Sequential reference: matches and their lines via `line_of_offset`.
    fn reference(d: &mut Document, m: &Matcher) -> Vec<SearchHit> {
        let mut out = Vec::new();
        let snap = d.snapshot();
        scan_forward(&snap.view(), m, 0, None, None, |f| {
            out.push(SearchHit {
                start: f.start,
                len: f.end - f.start,
                line: 0,
            });
            true
        });
        for h in &mut out {
            h.line = d.line_of_offset(h.start).unwrap();
        }
        out
    }

    fn parallel(d: &mut Document, m: &Matcher, chunk: u64, threads: usize) -> Vec<SearchHit> {
        let mut out = None;
        for use_index in [true, false] {
            let mut fa = FindAll::spawn_with(
                d.snapshot(),
                m.clone(),
                None,
                Params {
                    chunk,
                    threads,
                    use_index,
                },
            );
            fa.join();
            assert_eq!(fa.found(), fa.len());
            let hits = fa.hits(0..fa.len());
            if let Some(prev) = &out {
                assert_eq!(
                    &hits, prev,
                    "line bases from the index and from counting agree"
                );
            }
            out = Some(hits);
        }
        out.unwrap_or_default()
    }

    fn check(text: &str, queries: &[SearchQuery]) {
        let mut d = Document::from_text(text);
        for q in queries {
            let m = q.compile().unwrap();
            let want = reference(&mut d, &m);
            for (chunk, threads) in [(1, 3), (3, 4), (7, 2), (64, 8), (1000, 3), (1 << 20, 1)] {
                let got = parallel(&mut d, &m, chunk, threads);
                assert_eq!(got, want, "query {q:?} chunk {chunk} threads {threads}");
            }
        }
    }

    #[test]
    fn chunk_edges_literal_regex_case_and_utf8() {
        let text = "aaaa ab aaa\r\nñandú ÑANDÚ x\rabab\nabababab año\r\n\r\nAbA aBa\nÉcole école\n";
        check(
            text,
            &[
                SearchQuery::plain("aa"),
                SearchQuery::plain("ab"),
                SearchQuery::plain("aba"),
                SearchQuery::plain("ñandú"),
                SearchQuery::plain("ñandú").case_insensitive(),
                SearchQuery::plain("école").case_insensitive(),
                SearchQuery::plain("ABA").case_insensitive(),
                SearchQuery::plain("\r\n"),
                SearchQuery::plain("ab").whole_word(),
                SearchQuery::plain("aba").case_insensitive().whole_word(),
                SearchQuery::regex(r"a+"),
                SearchQuery::regex(r"(ab)+"),
                SearchQuery::regex(r"^\w+"),
                SearchQuery::regex(r"\w+$"),
                SearchQuery::regex(r"a*"),
                SearchQuery::regex(r"[^\n]*\n"),
                SearchQuery::regex(r"ñ\w+").case_insensitive(),
                SearchQuery::regex(r"ab").whole_word(),
                SearchQuery::regex(r"\s+"),
            ],
        );
    }

    #[test]
    fn random_data_matches_sequential_reference() {
        let mut rng = Rng(0xdead_beef_1234_5678);
        let alphabet = ["a", "b", "A", "ab", " ", "\n", "\r", "\r\n", "é", "ñ", "x_"];
        for round in 0..6 {
            let n = 200 + rng.below(3000) as usize;
            let mut s = String::new();
            for _ in 0..n {
                s.push_str(alphabet[rng.below(alphabet.len() as u64) as usize]);
            }
            let mut d = Document::from_text(&s);
            for q in [
                SearchQuery::plain("ab"),
                SearchQuery::plain("a").case_insensitive(),
                SearchQuery::plain("Ab").case_insensitive().whole_word(),
                SearchQuery::plain("é"),
                SearchQuery::regex(r"a+b?"),
                SearchQuery::regex(r"(?:\r\n|\n|\r)+"),
                SearchQuery::regex(r"^.").case_insensitive(),
                SearchQuery::regex(r"b\w*").whole_word(),
            ] {
                let m = q.compile().unwrap();
                let want = reference(&mut d, &m);
                for chunk in [1 + rng.below(50), 64, 333] {
                    let got = parallel(&mut d, &m, chunk, 1 + rng.below(6) as usize);
                    assert_eq!(got, want, "round {round} query {q:?} chunk {chunk}");
                }
            }
        }
    }

    #[test]
    fn edited_document_spanning_pieces() {
        let mut d = Document::from_text(&"line ab\n".repeat(500));
        for i in 0..50u64 {
            d.insert(i * 37 + 3, if i % 2 == 0 { "ab\r" } else { "a" })
                .unwrap();
        }
        for q in [
            SearchQuery::plain("ab"),
            SearchQuery::regex(r"a\w*"),
            SearchQuery::plain("AB").case_insensitive(),
        ] {
            let m = q.compile().unwrap();
            let want = reference(&mut d, &m);
            for chunk in [5, 100, 4096] {
                assert_eq!(parallel(&mut d, &m, chunk, 4), want);
            }
        }
    }

    #[test]
    fn streamed_results_are_ordered_and_capped() {
        let mut d = Document::from_text(&"xx ab yy\n".repeat(20_000));
        let m = SearchQuery::plain("ab").compile().unwrap();
        let fa = FindAll::spawn_with(
            d.snapshot(),
            m.clone(),
            Some(1234),
            Params {
                chunk: 1000,
                threads: 6,
                use_index: false,
            },
        );
        let mut seen: Vec<Range<u64>> = Vec::new();
        loop {
            let fin = fa.is_finished();
            seen.extend(fa.poll_matches());
            if fin {
                break;
            }
            std::thread::yield_now();
        }
        assert_eq!(fa.found(), 20_000);
        assert!(fa.is_truncated());
        assert_eq!(seen.len(), 1234);
        assert!(
            seen.windows(2).all(|w| w[0].end <= w[1].start),
            "document order"
        );
        assert_eq!(seen[0], 3..5);
        assert_eq!(
            fa.hit(1233).unwrap(),
            SearchHit {
                start: 1233 * 9 + 3,
                len: 2,
                line: 1233
            }
        );
        assert_eq!(fa.index_at_or_after(10), 1);
        assert_eq!(fa.ranges_in(0..20, 10), vec![3..5, 12..14]);
        assert_eq!(
            fa.preview(1).unwrap(),
            Preview {
                text: "xx ab yy".into(),
                highlight: 3..5
            }
        );
        assert_eq!(fa.preview(1200).unwrap().text, "xx ab yy");
    }

    #[test]
    fn capped_scans_store_the_first_matches_and_count_the_rest() {
        let mut rng = Rng(0x1234_5678_9abc_def0);
        let alphabet = ["a", "b", "ab", " ", "\n", "é"];
        let mut s = String::new();
        for _ in 0..4000 {
            s.push_str(alphabet[rng.below(alphabet.len() as u64) as usize]);
        }
        let mut d = Document::from_text(&s);
        for q in [
            SearchQuery::plain("a"),
            SearchQuery::plain("ab"),
            SearchQuery::regex(r"a+b?"),
            SearchQuery::regex(r"[ab]+"),
        ] {
            let m = q.compile().unwrap();
            let want = reference(&mut d, &m);
            for cap in [
                0u64,
                1,
                5,
                17,
                100,
                want.len() as u64 - 1,
                want.len() as u64,
                u64::MAX,
            ] {
                for (chunk, threads) in [(7, 4), (64, 3), (333, 8), (1 << 20, 2)] {
                    let mut fa = FindAll::spawn_with(
                        d.snapshot(),
                        m.clone(),
                        Some(cap),
                        Params {
                            chunk,
                            threads,
                            use_index: chunk % 2 == 0,
                        },
                    );
                    fa.join();
                    let n = cap.min(want.len() as u64);
                    assert_eq!(
                        fa.found(),
                        want.len() as u64,
                        "{q:?} cap {cap} chunk {chunk}"
                    );
                    assert_eq!(fa.len(), n, "{q:?} cap {cap} chunk {chunk}");
                    assert_eq!(
                        fa.is_truncated(),
                        (want.len() as u64) > cap,
                        "{q:?} cap {cap} chunk {chunk}"
                    );
                    assert_eq!(
                        fa.hits(0..n),
                        want[..n as usize],
                        "{q:?} cap {cap} chunk {chunk}"
                    );
                }
            }
        }
    }

    #[test]
    fn cancel_stops_early() {
        let mut d = Document::from_text(&"ab ".repeat(400_000));
        let m = SearchQuery::plain("ab").compile().unwrap();
        let mut fa = FindAll::spawn_with(
            d.snapshot(),
            m,
            None,
            Params {
                chunk: 64,
                threads: 2,
                use_index: true,
            },
        );
        fa.cancel();
        fa.join();
        assert!(fa.is_finished() && fa.is_cancelled());
        assert!(fa.found() <= 400_000);
        assert!(fa
            .hits(0..fa.len())
            .windows(2)
            .all(|w| w[0].start < w[1].start));
    }

    #[test]
    fn previews_are_clipped_on_utf8_boundaries() {
        let long = format!("{}MATCH{}", "é".repeat(100), "ñ".repeat(200));
        let mut d = Document::from_text(&format!("first\n{long}\nlast"));
        let m = SearchQuery::plain("MATCH").compile().unwrap();
        let mut fa = FindAll::spawn_with(
            d.snapshot(),
            m,
            None,
            Params {
                chunk: 50,
                threads: 3,
                use_index: true,
            },
        );
        fa.join();
        let p = fa.preview(0).unwrap();
        assert_eq!(&p.text[p.highlight.clone()], "MATCH");
        assert!(p.text.starts_with('…') && p.text.ends_with('…'));
        assert!(p.text.len() <= PREVIEW_BYTES + 6);
        let snap = d.snapshot();
        let view = snap.view();
        let p = preview(&view, 0, 3);
        assert_eq!(
            p,
            Preview {
                text: "first".into(),
                highlight: 0..3
            }
        );
        // A match spanning lines is highlighted up to the end of its line.
        let p = preview(&view, 3, 8);
        assert_eq!(
            p,
            Preview {
                text: "first".into(),
                highlight: 3..5
            }
        );
    }
}
