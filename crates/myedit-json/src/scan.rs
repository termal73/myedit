//! Structural scanning: where the records are, and parallel record
//! iteration that delivers results in file order.
//!
//! The file is cut into [`CHUNK`]-sized chunks. For arrays, two parallel
//! passes compute the scanner state at every chunk start:
//!
//! 1. **Quote parity.** In valid JSON a backslash only appears inside a
//!    string, so whether a `"` is escaped is a local property (odd number of
//!    backslashes right before it). Each chunk counts its unescaped quotes;
//!    a prefix XOR tells whether each chunk starts inside a string.
//! 2. **Depth.** Knowing the string state, each chunk computes its bracket
//!    depth delta; a prefix sum gives the depth at each chunk start.
//!
//! With that state any chunk can be scanned on its own. A record belongs to
//! the chunk where the separator before it (the container's `[` or a comma at
//! the container depth) lies; the last record of a chunk is followed past
//! the chunk end.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Condvar, Mutex};
use std::time::Duration;

use memchr::{memchr, memchr2, memmem, memrchr};

use std::sync::Arc;

use crate::csv::CsvLayout;
use crate::detect::{is_ws, skip_bom, Mode};
use crate::sql::SqlLayout;
use crate::Source;

/// Unit of parallel work.
pub const CHUNK: u64 = 4 << 20;
/// Bytes read when following a record past its chunk.
const EXTEND: u64 = 1 << 20;
/// Bytes examined at a time to find the record container of a single document.
const HEAD: u64 = 4 << 20;
/// Largest document handled as one record (no array of records found):
/// above this the panel refuses instead of copying and parsing it all on
/// one thread. Also how far the container search streams.
pub const MAX_SINGLE_RECORD: u64 = 256 << 20;
/// Chunks a worker may run ahead of the in-order delivery, per thread.
const AHEAD_PER_THREAD: usize = 4;

const C_QUOTE: u8 = 1;
const C_OPEN: u8 = 2;
const C_CLOSE: u8 = 3;
const C_COMMA: u8 = 4;

static CLASS: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'"' as usize] = C_QUOTE;
    t[b'[' as usize] = C_OPEN;
    t[b'{' as usize] = C_OPEN;
    t[b']' as usize] = C_CLOSE;
    t[b'}' as usize] = C_CLOSE;
    t[b',' as usize] = C_COMMA;
    t
};

/// Cancellation flag and progress counters shared with a background job.
#[derive(Debug, Default)]
pub struct Control {
    pub cancel: AtomicBool,
    pub done: AtomicU64,
    pub total: AtomicU64,
}

impl Control {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Fraction done (0..=1) of the current stage.
    pub fn progress(&self) -> f32 {
        let t = self.total.load(Ordering::Relaxed);
        if t == 0 {
            return 0.0;
        }
        (self.done.load(Ordering::Relaxed) as f64 / t as f64).min(1.0) as f32
    }

    pub(crate) fn reset(&self, total: u64) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }
}

/// The array whose elements are the records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Container {
    /// Offset of its `[`.
    pub open: u64,
    /// Bracket depth inside it (1 for a top-level array).
    pub depth: u32,
    /// Object keys leading to it from the root (empty for a top-level array).
    pub path: Vec<String>,
}

impl Container {
    /// The container as a query path, e.g. `.data.items[]`.
    pub fn display(&self) -> String {
        let p = crate::query::Path(
            self.path
                .iter()
                .map(|k| crate::query::Seg::Key(k.clone()))
                .collect(),
        );
        let s = p.to_string();
        if s == "." {
            ".[]".to_string()
        } else {
            format!("{s}[]")
        }
    }
}

/// Where the records of a file are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordKind {
    /// One record per non-blank line.
    Lines,
    /// The elements of an array.
    Array(Container),
    /// The whole document is one record.
    Single,
    /// The rows of a CSV / TSV file (header excluded).
    Csv(Arc<CsvLayout>),
    /// The rows of one table of a SQL dump (`INSERT` tuples and `COPY`
    /// lines); the `usize` is the selected table.
    Sql(Arc<SqlLayout>, usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScanState {
    in_str: bool,
    esc: bool,
    depth: i64,
}

/// Record layout of a file, computed once per snapshot and shared by the
/// schema inference and every filter run.
#[derive(Clone, Debug)]
pub struct Layout {
    pub mode: Mode,
    pub kind: RecordKind,
    pub(crate) len: u64,
    /// Bytes per chunk ([`CHUNK`]; smaller in tests).
    pub(crate) chunk: u64,
    /// Scanner state at each chunk start (arrays only).
    pub(crate) starts: Vec<ScanState>,
    /// Chunks that may contain records.
    pub(crate) chunks: Range<usize>,
    /// Line number (0-based) at the start of `chunks.start`.
    pub(crate) first_line: u64,
}

/// One record found by the scanner.
pub(crate) struct RecordRef<'a> {
    /// Offset of its first byte (whitespace trimmed).
    pub start: u64,
    pub bytes: &'a [u8],
    /// Line breaks between the chunk start and `start`.
    pub rel_line: u64,
    /// Format-specific tag (SQL: statement column set and row syntax).
    pub meta: u32,
}

pub(crate) fn chunk_count_of(len: u64, chunk: u64) -> usize {
    len.div_ceil(chunk) as usize
}

pub(crate) fn chunk_range_of(len: u64, chunk: u64, k: usize) -> Range<u64> {
    let s = k as u64 * chunk;
    s..(s + chunk).min(len)
}

fn chunk_count(len: u64) -> usize {
    chunk_count_of(len, CHUNK)
}

fn chunk_range(len: u64, k: usize) -> Range<u64> {
    chunk_range_of(len, CHUNK, k)
}

pub(crate) fn count_nl(b: &[u8]) -> u64 {
    b.iter().filter(|&&c| c == b'\n').count() as u64
}

pub(crate) fn threads_for(n: usize) -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(n)
        .max(1)
}

/// Runs `f(k)` for `k in 0..n` on all cores. `None` if cancelled.
pub(crate) fn par_map<T: Send>(
    n: usize,
    ctl: &Control,
    f: impl Fn(usize) -> T + Sync,
) -> Option<Vec<T>> {
    let next = AtomicUsize::new(0);
    let out: Vec<Mutex<Option<T>>> = (0..n).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..threads_for(n) {
            s.spawn(|| loop {
                let k = next.fetch_add(1, Ordering::Relaxed);
                if k >= n || ctl.cancelled() {
                    break;
                }
                let v = f(k);
                *out[k].lock().unwrap() = Some(v);
            });
        }
    });
    if ctl.cancelled() {
        return None;
    }
    out.into_iter().map(|m| m.into_inner().unwrap()).collect()
}

/// Number of consecutive backslashes right before `pos` (`buf` starts at
/// `base`; earlier bytes are read from `src` when needed).
fn backslashes_before<S: Source + ?Sized>(src: &S, buf: &[u8], base: u64, pos: u64) -> u64 {
    let mut n = 0;
    let mut i = (pos - base) as usize;
    while i > 0 && buf[i - 1] == b'\\' {
        n += 1;
        i -= 1;
    }
    if i > 0 {
        return n;
    }
    let mut at = base;
    while at > 0 {
        let from = at.saturating_sub(4096);
        let w = src.read(from..at);
        match w.iter().rposition(|&c| c != b'\\') {
            Some(j) => return n + (w.len() - j - 1) as u64,
            None => n += w.len() as u64,
        }
        at = from;
    }
    n
}

/// Advances `i` over `buf` until a separator (comma at depth `cd`) or the
/// close of the container (depth falls below `cd`). Returns its index.
#[inline]
fn next_event(buf: &[u8], i: &mut usize, st: &mut ScanState, cd: i64) -> Option<(usize, bool)> {
    let n = buf.len();
    let mut p = *i;
    while p < n {
        if st.in_str {
            if st.esc {
                st.esc = false;
                p += 1;
                continue;
            }
            match memchr2(b'"', b'\\', &buf[p..]) {
                None => {
                    p = n;
                    break;
                }
                Some(j) => {
                    if buf[p + j] == b'"' {
                        st.in_str = false;
                    } else {
                        st.esc = true;
                    }
                    p += j + 1;
                }
            }
            continue;
        }
        let c = CLASS[buf[p] as usize];
        p += 1;
        match c {
            0 => {}
            C_QUOTE => st.in_str = true,
            C_OPEN => st.depth += 1,
            C_CLOSE => {
                st.depth -= 1;
                if st.depth < cd {
                    *i = p;
                    return Some((p - 1, true));
                }
            }
            _ => {
                if st.depth == cd {
                    *i = p;
                    return Some((p - 1, false));
                }
            }
        }
    }
    *i = p;
    None
}

/// Longest key kept verbatim while looking for the container (longer keys
/// are truncated; they are never record containers in practice).
const MAX_KEY: usize = 4096;

struct Frame {
    arr: bool,
    open: u64,
    key: Option<String>,
    pending: Option<String>,
}

/// Streaming search for the record container of a single document: fed
/// block by block, so documents whose container starts (or whose first
/// array closes) past the first block are still split into records, with
/// memory bounded by the nesting depth and [`MAX_KEY`].
struct ContainerScan {
    /// Absolute offset of the next byte fed.
    pos: u64,
    /// Seen the first non-blank byte (the document is an object).
    started: bool,
    /// The document is not an object or an array: no container.
    none: bool,
    top_array: Option<Container>,
    stack: Vec<Frame>,
    in_str: bool,
    esc: bool,
    cur: Vec<u8>,
    last_str: Option<Vec<u8>>,
    best: Option<(u64, Container)>,
    /// The root object closed (or the input is malformed): nothing more to learn.
    done: bool,
}

impl ContainerScan {
    fn new() -> ContainerScan {
        ContainerScan {
            pos: 0,
            started: false,
            none: false,
            top_array: None,
            stack: Vec::new(),
            in_str: false,
            esc: false,
            cur: Vec::new(),
            last_str: None,
            best: None,
            done: false,
        }
    }

    fn feed(&mut self, block: &[u8]) {
        let base = self.pos;
        self.pos += block.len() as u64;
        if self.done {
            return;
        }
        let mut i = 0;
        if !self.started {
            if base == 0 {
                i = skip_bom(block);
            }
            let Some(p) = block[i..].iter().position(|&c| !is_ws(c)) else {
                return;
            };
            i += p;
            self.started = true;
            match block[i] {
                b'[' => {
                    self.top_array = Some(Container {
                        open: base + i as u64,
                        depth: 1,
                        path: Vec::new(),
                    })
                }
                b'{' => {}
                _ => self.none = true,
            }
            if self.top_array.is_some() || self.none {
                self.done = true;
                return;
            }
        }
        let n = block.len();
        while i < n {
            if self.in_str {
                // Inside a string: copy up to the closing quote.
                let rest = &block[i..];
                if self.esc {
                    self.esc = false;
                    self.push_str_byte(rest[0]);
                    i += 1;
                    continue;
                }
                match memchr2(b'"', b'\\', rest) {
                    None => {
                        self.push_str_bytes(rest);
                        i = n;
                    }
                    Some(k) if rest[k] == b'\\' => {
                        self.push_str_bytes(&rest[..=k]);
                        self.esc = true;
                        i += k + 1;
                    }
                    Some(k) => {
                        self.push_str_bytes(&rest[..=k]);
                        self.in_str = false;
                        self.last_str = Some(std::mem::take(&mut self.cur));
                        i += k + 1;
                    }
                }
                continue;
            }
            match block[i] {
                b'"' => {
                    self.in_str = true;
                    self.cur.clear();
                    self.cur.push(b'"');
                }
                b':' => {
                    if let (Some(top), Some(r)) = (self.stack.last_mut(), self.last_str.as_ref()) {
                        if !top.arr {
                            top.pending =
                                Some(serde_json::from_slice::<String>(r).unwrap_or_else(|_| {
                                    String::from_utf8_lossy(
                                        r.get(1..r.len().saturating_sub(1)).unwrap_or_default(),
                                    )
                                    .into_owned()
                                }));
                        }
                    }
                }
                b',' => {
                    if let Some(top) = self.stack.last_mut() {
                        top.pending = None;
                    }
                }
                b'[' | b'{' => {
                    let key =
                        self.stack
                            .last_mut()
                            .and_then(|t| if t.arr { None } else { t.pending.take() });
                    self.stack.push(Frame {
                        arr: block[i] == b'[',
                        open: base + i as u64,
                        key,
                        pending: None,
                    });
                }
                b']' | b'}' => {
                    let Some(f) = self.stack.pop() else {
                        self.done = true;
                        return;
                    };
                    let st = &self.stack;
                    if f.arr
                        && !st.is_empty()
                        && st.iter().all(|s| !s.arr)
                        && st.iter().skip(1).all(|s| s.key.is_some())
                    {
                        if let Some(k) = &f.key {
                            let size = base + i as u64 + 1 - f.open;
                            if self.best.as_ref().is_none_or(|(b, _)| size > *b) {
                                let mut path: Vec<String> = st
                                    .iter()
                                    .skip(1)
                                    .map(|s| s.key.clone().unwrap_or_default())
                                    .collect();
                                path.push(k.clone());
                                let depth = st.len() as u32 + 1;
                                self.best = Some((
                                    size,
                                    Container {
                                        open: f.open,
                                        depth,
                                        path,
                                    },
                                ));
                            }
                        }
                    }
                    if self.stack.is_empty() {
                        self.done = true;
                        return;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn push_str_byte(&mut self, b: u8) {
        if self.cur.len() < MAX_KEY {
            self.cur.push(b);
        }
    }

    fn push_str_bytes(&mut self, b: &[u8]) {
        let room = MAX_KEY.saturating_sub(self.cur.len());
        self.cur.extend_from_slice(&b[..b.len().min(room)]);
    }

    /// The container chosen so far. With `complete == false` the document
    /// goes on, and the outermost array still open is preferred.
    fn result(&self, complete: bool) -> Option<Container> {
        if let Some(c) = &self.top_array {
            return Some(c.clone());
        }
        if self.none {
            return None;
        }
        if !self.done && !complete {
            let st = &self.stack;
            if let Some(idx) = st.iter().position(|f| f.arr) {
                if idx > 0 && st[1..idx].iter().all(|f| f.key.is_some()) && st[idx].key.is_some() {
                    let path = st[1..=idx]
                        .iter()
                        .map(|f| f.key.clone().unwrap_or_default())
                        .collect();
                    return Some(Container {
                        open: st[idx].open,
                        depth: idx as u32 + 1,
                        path,
                    });
                }
            }
        }
        self.best.as_ref().map(|(_, c)| c.clone())
    }
}

/// The container chosen from the first bytes of a document.
#[cfg(test)]
fn find_container(head: &[u8], complete: bool) -> Option<Container> {
    let mut s = ContainerScan::new();
    s.feed(head);
    s.result(complete)
}

/// Streams `src` from the start, block by block, until the record container
/// is known: the first block that yields one (the same choice as looking at
/// that much of the file at once), the end of the root object, or `limit`
/// bytes. `Err(())` if cancelled.
fn find_container_streaming<S: Source + ?Sized>(
    src: &S,
    limit: u64,
    ctl: &Control,
) -> Result<Option<Container>, ()> {
    let len = src.len();
    let end = len.min(limit.max(HEAD));
    let mut s = ContainerScan::new();
    let mut at = 0;
    while at < end {
        if ctl.cancelled() {
            return Err(());
        }
        let to = (at + HEAD).min(end);
        s.feed(&src.read(at..to));
        at = to;
        let complete = at >= len;
        if let Some(c) = s.result(complete) {
            return Ok(Some(c));
        }
        if s.done || s.none {
            break;
        }
    }
    Ok(s.result(at >= len))
}

impl Layout {
    /// The document is one record larger than [`MAX_SINGLE_RECORD`]: it is
    /// not parsed (no records are produced).
    pub fn single_too_big(&self) -> bool {
        matches!(self.kind, RecordKind::Single) && self.len > MAX_SINGLE_RECORD
    }

    /// Size of the document in bytes.
    pub fn byte_len(&self) -> u64 {
        self.len
    }

    /// Finds the records of `src`. For arrays this scans the whole file
    /// twice, in parallel (memory-bound, ~GB/s). `None` if cancelled.
    pub fn build<S: Source + ?Sized>(src: &S, mode: Mode, ctl: &Control) -> Option<Layout> {
        let len = src.len();
        let n = chunk_count(len);
        let lines = Layout {
            mode,
            kind: RecordKind::Lines,
            len,
            chunk: CHUNK,
            starts: Vec::new(),
            chunks: 0..n,
            first_line: 0,
        };
        if mode == Mode::Lines {
            return Some(lines);
        }
        let single = Layout {
            kind: RecordKind::Single,
            chunks: 0..n.min(1),
            ..lines
        };
        let Some(c) = find_container_streaming(src, MAX_SINGLE_RECORD, ctl).ok()? else {
            return Some(single);
        };

        // Pass 1: unescaped quote parity, line breaks, escape at chunk start.
        ctl.reset(len * 2);
        let p1 = par_map(n, ctl, |k| {
            let r = chunk_range(len, k);
            let buf = src.read(r.clone());
            let mut odd = false;
            for q in memchr::memchr_iter(b'"', &buf) {
                if backslashes_before(src, &buf, r.start, r.start + q as u64).is_multiple_of(2) {
                    odd = !odd;
                }
            }
            let esc = r.start > 0 && backslashes_before(src, &buf, r.start, r.start) % 2 == 1;
            ctl.done.fetch_add(buf.len() as u64, Ordering::Relaxed);
            (odd, esc, count_nl(&buf))
        })?;
        let mut in_str = false;
        let str_starts: Vec<bool> = p1
            .iter()
            .map(|&(odd, _, _)| {
                let s = in_str;
                in_str ^= odd;
                s
            })
            .collect();

        // Pass 2: depth delta and minimum depth per chunk.
        let p2 = par_map(n, ctl, |k| {
            let buf = src.read(chunk_range(len, k));
            let mut st = ScanState {
                in_str: str_starts[k],
                esc: str_starts[k] && p1[k].1,
                depth: 0,
            };
            let (delta, min) = depth_min(&buf, &mut st);
            ctl.done.fetch_add(buf.len() as u64, Ordering::Relaxed);
            (delta, min)
        })?;
        let mut depth = 0i64;
        let mut starts = Vec::with_capacity(n);
        for k in 0..n {
            starts.push(ScanState {
                in_str: str_starts[k],
                esc: str_starts[k] && p1[k].1,
                depth,
            });
            depth += p2[k].0;
        }
        let open_chunk = (c.open / CHUNK) as usize;
        let cd = c.depth as i64;
        // The container closes in the first chunk (after its opening) whose
        // depth dips below the container depth.
        let mut end = n;
        for k in open_chunk + 1..n {
            if starts[k].depth < cd || starts[k].depth + p2[k].1 < cd {
                end = if starts[k].depth < cd { k } else { k + 1 };
                break;
            }
        }
        let first_line = p1[..open_chunk].iter().map(|p| p.2).sum();
        Some(Layout {
            mode,
            kind: RecordKind::Array(c),
            len,
            chunk: CHUNK,
            starts,
            chunks: open_chunk..end,
            first_line,
        })
    }

    /// Total bytes of the file this layout was built for.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes covered by the chunks that hold records.
    pub(crate) fn work_bytes(&self) -> u64 {
        if self.chunks.is_empty() {
            return 0;
        }
        let s = self.chunks.start as u64 * self.chunk;
        let e = (self.chunks.end as u64 * self.chunk).min(self.len);
        e.saturating_sub(s)
    }

    /// Calls `f` for each record owned by chunk `k`; returns the line breaks
    /// inside the chunk. `hint`: in JSON Lines, only lines containing it are
    /// reported (records without it are skipped without being split).
    pub(crate) fn chunk_records<S: Source + ?Sized>(
        &self,
        src: &S,
        k: usize,
        hint: Option<&memmem::Finder<'_>>,
        f: &mut dyn FnMut(RecordRef<'_>),
    ) -> u64 {
        match &self.kind {
            RecordKind::Lines => self.chunk_lines(src, k, hint, f),
            RecordKind::Array(c) => self.chunk_array(src, k, c, f),
            RecordKind::Csv(c) => crate::csv::chunk_rows(self, c, src, k, f),
            RecordKind::Sql(s, t) => crate::sql::chunk_rows(self, s, *t, src, k, f),
            RecordKind::Single if self.single_too_big() => 0,
            RecordKind::Single => {
                let all = src.read(0..self.len);
                let off = skip_bom(&all);
                let (s, t) = crate::detect::trim(&all[off..]);
                if !t.is_empty() {
                    let start = (off + s) as u64;
                    f(RecordRef {
                        start,
                        bytes: t,
                        rel_line: count_nl(&all[..off + s]),
                        meta: 0,
                    });
                }
                0
            }
        }
    }

    fn chunk_lines<S: Source + ?Sized>(
        &self,
        src: &S,
        k: usize,
        hint: Option<&memmem::Finder<'_>>,
        f: &mut dyn FnMut(RecordRef<'_>),
    ) -> u64 {
        let r = chunk_range(self.len, k);
        let (cs, ce) = (r.start, r.end);
        let buf = src.read(r);
        let nl = count_nl(&buf);
        // An escaped key or value (`"n\u0061me"`) does not contain the
        // literal verbatim: chunks with a backslash are split normally.
        let hint = hint.filter(|_| memchr(b'\\', &buf).is_none());
        let mut off = if cs == 0 || src.read(cs - 1..cs).first() == Some(&b'\n') {
            0
        } else {
            match memchr(b'\n', &buf) {
                Some(j) => j + 1,
                None => return nl,
            }
        };
        let mut rel = if off > 0 { 1 } else { 0 };
        let mut emit = |start: u64, line: &[u8], rel: u64| {
            let mut line = line;
            let mut start = start;
            if start == 0 {
                let b = skip_bom(line);
                line = &line[b..];
                start += b as u64;
            }
            let (s, t) = crate::detect::trim(line);
            if !t.is_empty() {
                f(RecordRef {
                    start: start + s as u64,
                    bytes: t,
                    rel_line: rel,
                    meta: 0,
                });
            }
        };
        if let Some(finder) = hint {
            // Only complete lines inside the chunk are searched; the last
            // (possibly continuing) line is handled normally below.
            let last = memrchr(b'\n', &buf).map_or(0, |j| j + 1).max(off);
            let region_end = last;
            let mut counted = off;
            let mut pos = off;
            while pos < region_end {
                let Some(h) = finder.find(&buf[pos..region_end]) else {
                    break;
                };
                let hit = pos + h;
                let ls = memrchr(b'\n', &buf[..hit]).map_or(0, |j| j + 1).max(off);
                let le = memchr(b'\n', &buf[hit..region_end]).map_or(region_end, |j| hit + j);
                rel += count_nl(&buf[counted..ls]);
                counted = ls;
                emit(cs + ls as u64, &buf[ls..le], rel);
                pos = le + 1;
            }
            rel += count_nl(&buf[counted..region_end]);
            off = region_end;
        }
        while (off as u64) < ce - cs {
            match memchr(b'\n', &buf[off..]) {
                Some(j) => {
                    if hint.is_none() {
                        emit(cs + off as u64, &buf[off..off + j], rel);
                    }
                    rel += 1;
                    off += j + 1;
                }
                None => {
                    // The line continues past the chunk.
                    let start = cs + off as u64;
                    let mut end = ce;
                    while end < self.len {
                        let w = src.read(end..(end + EXTEND).min(self.len));
                        match memchr(b'\n', &w) {
                            Some(j) => {
                                end += j as u64;
                                break;
                            }
                            None => end += w.len() as u64,
                        }
                    }
                    let line = if end == ce {
                        Cow::Borrowed(&buf[off..])
                    } else {
                        src.read(start..end)
                    };
                    if hint
                        .is_none_or(|h| h.find(&line).is_some() || memchr(b'\\', &line).is_some())
                    {
                        emit(start, &line, rel);
                    }
                    break;
                }
            }
        }
        nl
    }

    fn chunk_array<S: Source + ?Sized>(
        &self,
        src: &S,
        k: usize,
        c: &Container,
        f: &mut dyn FnMut(RecordRef<'_>),
    ) -> u64 {
        let r = chunk_range(self.len, k);
        let (cs, ce) = (r.start, r.end);
        let buf = src.read(r);
        let nl = count_nl(&buf);
        let cd = c.depth as i64;
        let (mut st, mut i, mut sep) = if (cs..ce).contains(&c.open) {
            (
                ScanState {
                    in_str: false,
                    esc: false,
                    depth: cd,
                },
                (c.open - cs) as usize + 1,
                Some(c.open),
            )
        } else if c.open < cs {
            let st = self.starts[k];
            if st.depth < cd {
                return nl;
            }
            (st, 0, None)
        } else {
            return nl;
        };
        let mut counted = 0usize;
        let mut rel = 0u64;
        let mut emit = |a: u64, bytes: &[u8], rel_at_a: u64| {
            let (s, t) = crate::detect::trim(bytes);
            if !t.is_empty() {
                f(RecordRef {
                    start: a + s as u64,
                    bytes: t,
                    rel_line: rel_at_a + count_nl(&bytes[..s]),
                    meta: 0,
                });
            }
        };
        while let Some((j, close)) = next_event(&buf, &mut i, &mut st, cd) {
            if let Some(s) = sep {
                let a = s + 1;
                let ai = (a - cs) as usize;
                rel += count_nl(&buf[counted..ai]);
                counted = ai;
                emit(a, &buf[ai..j], rel);
            }
            if close {
                return nl;
            }
            sep = Some(cs + j as u64);
        }
        let Some(s) = sep else { return nl };
        // Follow the last record past the chunk end.
        let a = s + 1;
        let mut pos = ce;
        let mut end = self.len;
        while pos < self.len {
            let w = src.read(pos..(pos + EXTEND).min(self.len));
            let mut wi = 0;
            if let Some((j, _)) = next_event(&w, &mut wi, &mut st, cd) {
                end = pos + j as u64;
                break;
            }
            pos += w.len() as u64;
        }
        let ai = ((a - cs) as usize).min(buf.len());
        rel += count_nl(&buf[counted..ai]);
        let bytes = src.read(a..end);
        emit(a, &bytes, rel);
        nl
    }

    /// Runs `each` on every record, in parallel over chunks, and hands the
    /// per-chunk results to `sink` **in file order** together with the line
    /// number at the start of that chunk. Returns false if cancelled.
    pub(crate) fn drive<S, A, I, E, K>(
        &self,
        src: &S,
        ctl: &Control,
        hint: Option<&memmem::Finder<'_>>,
        init: I,
        each: E,
        mut sink: K,
    ) -> bool
    where
        S: Source + ?Sized,
        A: Send,
        I: Fn() -> A + Sync,
        E: Fn(&mut A, &RecordRef<'_>) + Sync,
        K: FnMut(A, u64),
    {
        let range = self.chunks.clone();
        ctl.reset(self.work_bytes());
        if range.is_empty() {
            return !ctl.cancelled();
        }
        let threads = threads_for(range.len());
        let ahead = threads * AHEAD_PER_THREAD;
        let next = AtomicUsize::new(range.start);
        let gate = (Mutex::new(range.start), Condvar::new());
        let (tx, rx) = mpsc::channel::<(usize, u64, A)>();
        std::thread::scope(|s| {
            for _ in 0..threads {
                let tx = tx.clone();
                let (next, gate, init, each, range) = (&next, &gate, &init, &each, range.clone());
                s.spawn(move || loop {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    if k >= range.end || ctl.cancelled() {
                        break;
                    }
                    {
                        let mut d = gate.0.lock().unwrap();
                        while k >= *d + ahead && !ctl.cancelled() {
                            d = gate.1.wait_timeout(d, Duration::from_millis(50)).unwrap().0;
                        }
                    }
                    if ctl.cancelled() {
                        break;
                    }
                    let mut acc = init();
                    let nl = self.chunk_records(src, k, hint, &mut |r| each(&mut acc, &r));
                    ctl.done.fetch_add(
                        chunk_range_of(self.len, self.chunk, k).end - k as u64 * self.chunk,
                        Ordering::Relaxed,
                    );
                    if tx.send((k, nl, acc)).is_err() {
                        break;
                    }
                });
            }
            drop(tx);
            let mut pending = BTreeMap::new();
            let mut want = range.start;
            let mut line = self.first_line;
            for (k, nl, acc) in rx {
                if ctl.cancelled() {
                    continue;
                }
                pending.insert(k, (nl, acc));
                while let Some((nl, acc)) = pending.remove(&want) {
                    sink(acc, line);
                    line += nl;
                    want += 1;
                }
                *gate.0.lock().unwrap() = want;
                gate.1.notify_all();
            }
        });
        !ctl.cancelled()
    }
}

/// Depth delta and minimum relative depth (closes can dip below the start).
fn depth_min(buf: &[u8], st: &mut ScanState) -> (i64, i64) {
    let start = st.depth;
    let mut min = 0i64;
    let mut i = 0;
    let n = buf.len();
    while i < n {
        if st.in_str {
            if st.esc {
                st.esc = false;
                i += 1;
                continue;
            }
            match memchr2(b'"', b'\\', &buf[i..]) {
                None => break,
                Some(j) => {
                    if buf[i + j] == b'"' {
                        st.in_str = false;
                    } else {
                        st.esc = true;
                    }
                    i += j + 1;
                }
            }
            continue;
        }
        match CLASS[buf[i] as usize] {
            C_QUOTE => st.in_str = true,
            C_OPEN => st.depth += 1,
            C_CLOSE => {
                st.depth -= 1;
                min = min.min(st.depth - start);
            }
            _ => {}
        }
        i += 1;
    }
    (st.depth - start, min)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_choice() {
        let c = find_container(b"[1,2]", true).unwrap();
        assert_eq!((c.open, c.depth, c.path.len()), (0, 1, 0));
        let c = find_container(
            br#"{"meta":{"n":[1]},"items":[{"a":1},{"a":2},{"a":3}]}"#,
            true,
        )
        .unwrap();
        assert_eq!(c.path, vec!["items".to_string()]);
        assert_eq!(c.depth, 2);
        let c = find_container(br#"{"a":{"b":{"rows":[{"x":1},{"x""#, false).unwrap();
        assert_eq!(
            c.path,
            vec!["a".to_string(), "b".to_string(), "rows".to_string()]
        );
        assert_eq!(c.depth, 4);
        assert_eq!(c.display(), ".a.b.rows[]");
        assert!(find_container(br#"{"a":1}"#, true).is_none());
        assert!(find_container(b"42", true).is_none());
        let c = find_container(br#"{"k\"q":[1,2]}"#, true).unwrap();
        assert_eq!(c.path, vec!["k\"q".to_string()]);
    }

    /// `{"meta":{...big...},"rows":[...]}`: the container starts far past
    /// the first block.
    fn late_container(meta_bytes: usize) -> Vec<u8> {
        let mut s = String::from("{\"meta\":{");
        let mut i = 0;
        while s.len() < meta_bytes {
            s.push_str(&format!("\"k{i}\":\"v [{{x}}] \\\" {i}\","));
            i += 1;
        }
        s.push_str("\"end\":0},\"rows\":[");
        for i in 0..1000 {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("{{\"id\":{i}}}"));
        }
        s.push_str("]}");
        s.into_bytes()
    }

    #[test]
    fn container_found_past_the_first_block() {
        let data = late_container(3 * HEAD as usize);
        let ctl = Control::default();
        let c = find_container_streaming(&data, MAX_SINGLE_RECORD, &ctl)
            .unwrap()
            .unwrap();
        assert_eq!(c.path, vec!["rows".to_string()]);
        assert_eq!(c.depth, 2);
        assert_eq!(&data[c.open as usize..c.open as usize + 2], b"[{");
        // Same choice as looking at the whole document at once.
        assert_eq!(Some(c), find_container(&data, true));
        let layout = Layout::build(&data, Mode::Document, &ctl).unwrap();
        assert!(matches!(layout.kind, RecordKind::Array(_)));
        let mut n = 0;
        layout.drive(&data, &ctl, None, || 0u64, |a, _| *a += 1, |a, _| n += a);
        assert_eq!(n, 1000);
        // Streaming in blocks equals one pass, whatever the block edges cut.
        for split in [1usize, 7, 4095, 65_537] {
            let mut s = ContainerScan::new();
            for part in data.chunks(split) {
                s.feed(part);
            }
            assert_eq!(s.result(true), find_container(&data, true), "split {split}");
        }
    }

    #[test]
    fn huge_single_records_are_refused_not_parsed() {
        // An object without any array, larger than the limit.
        let mut s = String::from("{");
        let mut i = 0;
        while (s.len() as u64) <= MAX_SINGLE_RECORD {
            s.push_str(&format!("\"key{i}\":\"{}\",", "x".repeat(1000)));
            i += 1;
        }
        s.push_str("\"z\":0}");
        let data = s.into_bytes();
        let ctl = Control::default();
        let layout = Layout::build(&data, Mode::Document, &ctl).unwrap();
        assert!(matches!(layout.kind, RecordKind::Single));
        assert!(layout.single_too_big());
        let mut n = 0;
        layout.drive(&data, &ctl, None, || 0u64, |a, _| *a += 1, |a, _| n += a);
        assert_eq!(n, 0, "never parsed");
        // A small single document is still one record.
        let small = br#"{"a":{"b":1}}"#.to_vec();
        let layout = Layout::build(&small, Mode::Document, &ctl).unwrap();
        assert!(!layout.single_too_big());
        let mut n = 0;
        layout.drive(&small, &ctl, None, || 0u64, |a, _| *a += 1, |a, _| n += a);
        assert_eq!(n, 1);
    }
}
