//! Read-only queries over a piece tree (shared by `Document` and `Snapshot`).

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use memchr::memchr2;

use crate::direct::{AlignedBuf, MAX_READ};
use crate::source::Source;
use crate::tree::{Bufs, Node, Piece, Pieces, Summary, Tree};

/// Bytes scanned forward for a line terminator before using the index.
const SHORT_LINE_SCAN: u64 = 4096;

/// Reads of at least this many bytes are bulk reads: with unbuffered reads
/// enabled they bypass the mapping (and the system cache). Smaller reads
/// (rendering, carets, previews) always use the mapping.
#[cfg(not(test))]
pub(crate) const DIRECT_MIN: u64 = 2 << 20;
#[cfg(test)]
pub(crate) const DIRECT_MIN: u64 = 1 << 10;

/// Inside a bulk read, runs of pieces of a buffer read with unbuffered I/O
/// with fewer bytes than this are copied from the mapping.
const CHUNK_DIRECT_MIN: usize = 64 << 10;

/// Nearby pieces of one buffer read with unbuffered I/O are read with a
/// single request covering them (and the gaps between them) when each gap
/// is at most `RUN_GAP` and the request at most `RUN_SPAN` bytes. After a
/// "replace all" with frequent matches the original buffer is split into
/// many small pieces: reading each through the mapping would fill RAM
/// again, reading each with its own request would be slow.
const RUN_GAP: u64 = 1 << 20;
const RUN_SPAN: u64 = 16 << 20;
/// Most pieces coalesced into one run.
const RUN_PARTS: usize = 1 << 16;

/// Pieces at least `RUN_SPAN` long are read on their own, in blocks of
/// this many bytes.
const BIG_BLOCK: usize = 8 << 20;

/// A slice of the document with the buffer id and offset it comes from.
type Part<'a> = (&'a [u8], u32, u64);

/// Test-only counters (per thread) of bulk-read bytes of buffers read with
/// unbuffered I/O: delivered from disk vs copied through the mapping.
#[cfg(test)]
pub(crate) mod stats {
    use std::cell::Cell;

    thread_local! {
        static MAPPED: Cell<u64> = const { Cell::new(0) };
        static DIRECT: Cell<u64> = const { Cell::new(0) };
    }

    /// Counted by [`super::touched`].
    pub(crate) fn mapped(n: usize) {
        super::touched(n as u64);
    }

    pub(crate) fn add_mapped(n: u64) {
        MAPPED.with(|c| c.set(c.get() + n));
    }

    pub(crate) fn direct(n: usize) {
        DIRECT.with(|c| c.set(c.get() + n as u64));
    }

    /// `(mapped, direct)` bytes since the last call.
    pub(crate) fn take() -> (u64, u64) {
        (MAPPED.with(|c| c.replace(0)), DIRECT.with(|c| c.replace(0)))
    }
}

#[cfg(not(test))]
mod stats {
    #[inline(always)]
    pub(crate) fn mapped(n: usize) {
        super::touched(n as u64);
    }
    #[inline(always)]
    pub(crate) fn direct(_n: usize) {}
}

/// Bytes of buffers read with unbuffered I/O that bulk passes and piece
/// bookkeeping read through the mapping anyway (fallbacks), process-wide.
static MAPPED_TOUCHED: AtomicU64 = AtomicU64::new(0);

/// Counts `n` bytes of a buffer read with unbuffered I/O that were read
/// through the mapping.
#[inline]
pub(crate) fn touched(n: u64) {
    if n > 0 {
        MAPPED_TOUCHED.fetch_add(n, Ordering::Relaxed);
        #[cfg(test)]
        stats::add_mapped(n);
    }
}

/// Instrumentation: total bytes of files read with unbuffered I/O that were
/// nevertheless read through the mapping by bulk passes or piece
/// bookkeeping (process-wide, monotonic). Memory tests check that a bulk
/// operation leaves it (almost) unchanged.
#[doc(hidden)]
pub fn mapped_bytes_touched() -> u64 {
    MAPPED_TOUCHED.load(Ordering::Relaxed)
}

/// A run of parts starting with a part of a direct buffer.
struct Run {
    /// Number of parts in the run.
    parts: usize,
    buf: u32,
    start: u64,
    end: u64,
    /// Whether the run is worth an unbuffered request.
    direct: bool,
}

/// Plans the run starting at `parts[0]` (a part of a direct buffer shorter
/// than `RUN_SPAN`): following parts of the same buffer in increasing order
/// within `RUN_GAP` of each other, with parts of non-direct buffers between
/// them (edit buffers, copied as they are), while the request and the
/// output stay within `RUN_SPAN`.
fn plan_run(bufs: &Bufs, parts: &[Part]) -> Run {
    let (c, buf, start) = parts[0];
    let mut end = start + c.len() as u64;
    let (mut useful, mut out) = (c.len(), c.len() as u64);
    let mut n = 1;
    let mut last = 1;
    while n < parts.len().min(RUN_PARTS) {
        let (cj, bj, sj) = parts[n];
        let lj = cj.len() as u64;
        if out + lj > RUN_SPAN {
            break;
        }
        if bufs.direct(bj).is_none() {
            out += lj;
            n += 1;
            continue;
        }
        if bj != buf || sj < end || sj - end > RUN_GAP || sj + lj - start > RUN_SPAN {
            break;
        }
        end = sj + lj;
        useful += cj.len();
        out += lj;
        n += 1;
        last = n;
    }
    // Trailing edit-buffer parts are left for the next run.
    Run {
        parts: last,
        buf,
        start,
        end,
        direct: useful >= CHUNK_DIRECT_MIN,
    }
}

/// Appends the bytes of `parts[..run.parts]` to `out`.
fn copy_run(bufs: &Bufs, parts: &[Part], run: &Run, out: &mut Vec<u8>, aligned: &mut AlignedBuf) {
    let src = bufs.direct(run.buf).filter(|_| run.direct);
    let got = src.and_then(|s| {
        s.read_direct(run.start, (run.end - run.start) as usize, aligned)
            .ok()
    });
    for &(c, b, s) in &parts[..run.parts] {
        match got {
            Some(g) if b == run.buf => {
                let o = (s - run.start) as usize;
                out.extend_from_slice(&g[o..o + c.len()]);
                stats::direct(c.len());
            }
            _ => {
                if b == run.buf {
                    stats::mapped(c.len());
                }
                out.extend_from_slice(c);
            }
        }
    }
}

/// Appends a piece of a direct buffer (at least `RUN_SPAN` bytes) to `out`,
/// read in blocks (from the mapping where a read fails).
fn copy_big(src: &Source, (c, _, start): Part, out: &mut Vec<u8>, aligned: &mut AlignedBuf) {
    let mut off = 0usize;
    while off < c.len() {
        let n = (c.len() - off).min(BIG_BLOCK);
        match src.read_direct(start + off as u64, n, aligned) {
            Ok(b) => {
                out.extend_from_slice(b);
                stats::direct(n);
            }
            Err(_) => {
                out.extend_from_slice(&c[off..off + n]);
                stats::mapped(n);
            }
        }
        off += n;
    }
}

/// Appends the bytes of `parts` to `out` for a bulk pass (see
/// [`View::read_bulk`]).
fn copy_parts(bufs: &Bufs, parts: &[Part], out: &mut Vec<u8>, aligned: &mut AlignedBuf) {
    let mut i = 0;
    while i < parts.len() {
        let p = parts[i];
        match bufs.direct(p.1) {
            None => {
                out.extend_from_slice(p.0);
                i += 1;
            }
            Some(src) if p.0.len() as u64 >= RUN_SPAN => {
                copy_big(src, p, out, aligned);
                i += 1;
            }
            Some(_) => {
                let run = plan_run(bufs, &parts[i..]);
                copy_run(bufs, &parts[i..], &run, out, aligned);
                i += run.parts;
            }
        }
    }
}

/// Reusable buffers for [`View::read_bulk`].
#[derive(Default)]
pub(crate) struct Scratch {
    pub(crate) vec: Vec<u8>,
    aligned: AlignedBuf,
}

impl Scratch {
    pub(crate) fn new() -> Scratch {
        Scratch::default()
    }
}

thread_local! {
    /// Per-thread reusable scratch (bounded by `TLS_KEEP` between uses).
    static TLS_SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::new());
}

/// Bytes each thread-local scratch buffer may keep after use: long-lived
/// threads (the UI) must not hold big bulk-read buffers.
const TLS_KEEP: usize = 4 << 20;

/// Runs `f` with this thread's reusable scratch buffers.
pub(crate) fn with_scratch<R>(f: impl FnOnce(&mut Scratch) -> R) -> R {
    TLS_SCRATCH.with(|s| match s.try_borrow_mut() {
        Ok(mut s) => {
            let r = f(&mut s);
            if s.vec.capacity() > TLS_KEEP {
                s.vec = Vec::new();
            }
            s.aligned.shrink_to(TLS_KEEP);
            r
        }
        Err(_) => f(&mut Scratch::new()),
    })
}

/// Very long lines are presented to the UI as virtual display segments of
/// this many bytes (snapped back to UTF-8 boundaries). Segments exist only
/// for display: nothing is inserted into the text or written on save.
pub const DISPLAY_SEGMENT_BYTES: u64 = 32 << 10;

/// Number of lines currently known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineCount {
    /// Lines whose start offset is known. Final once `complete` is true.
    pub known: u64,
    /// False while the background line index is still running.
    pub complete: bool,
    /// Estimated final line count (extrapolated from the indexed prefix),
    /// for sizing scrollbars while indexing; equals `known` once complete.
    pub estimated: u64,
}

/// Iterator over the byte slices making up a range of the document, in order.
/// Slices borrow directly from the mapped file or the edit buffers; pieces
/// that are contiguous in the same buffer (a big file is split into
/// `MAX_PIECE` pieces) come out as one slice, so scans over them never copy.
pub struct Chunks<'a> {
    pieces: Pieces<'a>,
    peeked: Option<&'a Piece>,
    bufs: Bufs<'a>,
    skip: u64,
    remaining: u64,
    /// Buffer id and start offset of the last returned slice.
    origin: (u32, u64),
}

impl Chunks<'_> {
    /// Buffer id and offset in it of the slice last returned by `next`.
    pub(crate) fn origin(&self) -> (u32, u64) {
        self.origin
    }
}

impl<'a> Iterator for Chunks<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.remaining == 0 {
            return None;
        }
        let piece = self.peeked.take().or_else(|| self.pieces.next())?;
        let (buf, start) = (piece.buf(), piece.start() + self.skip);
        let mut end = piece.start() + piece.len();
        self.skip = 0;
        while end - start < self.remaining {
            match self.pieces.next() {
                Some(p) if p.buf() == buf && p.start() == end => end += p.len(),
                p => {
                    self.peeked = p;
                    break;
                }
            }
        }
        let take = (end - start).min(self.remaining);
        self.remaining -= take;
        self.origin = (buf, start);
        Some(&self.bufs.bytes(buf)[start as usize..(start + take) as usize])
    }
}

/// Like [`Chunks`], for bulk passes (saving): slices of a file read with
/// unbuffered I/O come from disk (owned): big pieces in blocks of
/// `BIG_BLOCK` bytes, nearby small ones coalesced into runs (with the edit
/// text between them) of at most `RUN_SPAN` bytes.
pub(crate) struct BulkChunks<'a> {
    bufs: Bufs<'a>,
    it: Chunks<'a>,
    /// Parts taken from `it` and not yet returned.
    ahead: VecDeque<Part<'a>>,
    /// Bytes of the parts in `ahead`.
    ahead_bytes: u64,
    /// Parts at the front of `ahead` to return as they are (borrowed).
    plain: usize,
    /// A big piece being returned in blocks, and the offset reached.
    big: Option<Part<'a>>,
    off: usize,
    aligned: AlignedBuf,
}

impl<'a> BulkChunks<'a> {
    /// Fills `ahead` with enough parts to plan a run (or until the end).
    fn fill(&mut self) {
        while self.ahead_bytes <= RUN_SPAN && self.ahead.len() < RUN_PARTS {
            let Some(c) = self.it.next() else { break };
            let (b, s) = self.it.origin();
            self.ahead_bytes += c.len() as u64;
            self.ahead.push_back((c, b, s));
        }
    }

    fn pop(&mut self) -> Option<Part<'a>> {
        let p = self.ahead.pop_front()?;
        self.ahead_bytes -= p.0.len() as u64;
        Some(p)
    }
}

impl<'a> Iterator for BulkChunks<'a> {
    type Item = Cow<'a, [u8]>;

    fn next(&mut self) -> Option<Cow<'a, [u8]>> {
        loop {
            if let Some((c, buf, start)) = self.big {
                let off = self.off;
                let n = (c.len() - off).min(BIG_BLOCK);
                self.off += n;
                if self.off >= c.len() {
                    self.big = None;
                }
                let src = self.bufs.direct(buf)?;
                return Some(
                    match src.read_direct(start + off as u64, n, &mut self.aligned) {
                        Ok(b) => {
                            stats::direct(n);
                            Cow::Owned(b.to_vec())
                        }
                        Err(_) => {
                            stats::mapped(n);
                            Cow::Borrowed(&c[off..off + n])
                        }
                    },
                );
            }
            if self.plain == 0 {
                self.fill();
            }
            let p = self.pop()?;
            if self.plain > 0 {
                self.plain -= 1;
                if self.bufs.direct(p.1).is_some() {
                    stats::mapped(p.0.len());
                }
                return Some(Cow::Borrowed(p.0));
            }
            if self.bufs.direct(p.1).is_none() {
                return Some(Cow::Borrowed(p.0));
            }
            if p.0.len() as u64 >= RUN_SPAN {
                self.big = Some(p);
                self.off = 0;
                continue;
            }
            self.ahead.push_front(p);
            self.ahead_bytes += p.0.len() as u64;
            let parts = self.ahead.make_contiguous();
            let run = plan_run(&self.bufs, parts);
            if !run.direct {
                self.plain = run.parts;
                continue;
            }
            let size = parts[..run.parts].iter().map(|p| p.0.len()).sum();
            let mut out = Vec::with_capacity(size);
            copy_run(&self.bufs, parts, &run, &mut out, &mut self.aligned);
            for _ in 0..run.parts {
                self.pop();
            }
            return Some(Cow::Owned(out));
        }
    }
}

/// The text is always a copy: the bytes of a mapped file can change under a
/// `str` when another program writes it.
pub(crate) fn lossy(b: Cow<'_, [u8]>) -> Cow<'_, str> {
    Cow::Owned(match String::from_utf8(b.into_owned()) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

#[derive(Clone, Copy)]
pub(crate) struct View<'a> {
    pub tree: &'a Tree,
    pub bufs: Bufs<'a>,
}

impl<'a> View<'a> {
    #[inline]
    pub(crate) fn summary(&self) -> Summary {
        self.tree.summary()
    }

    #[inline]
    pub(crate) fn len(&self) -> u64 {
        self.summary().bytes
    }

    pub(crate) fn chunks(&self, range: Range<u64>) -> Chunks<'a> {
        let len = self.len();
        let end = range.end.min(len);
        let start = range.start.min(end);
        let (pieces, skip) = self.tree.pieces_from(start);
        Chunks {
            pieces,
            peeked: None,
            bufs: self.bufs,
            skip,
            remaining: end - start,
            origin: (0, 0),
        }
    }

    /// [`chunks`](View::chunks) for a bulk sequential pass (see
    /// [`BulkChunks`]).
    pub(crate) fn bulk_chunks(&self, range: Range<u64>) -> BulkChunks<'a> {
        BulkChunks {
            bufs: self.bufs,
            it: self.chunks(range),
            ahead: VecDeque::new(),
            ahead_bytes: 0,
            plain: 0,
            big: None,
            off: 0,
            aligned: AlignedBuf::new(),
        }
    }

    /// Whether bulk reads of this view may bypass the mapping.
    pub(crate) fn has_direct(&self) -> bool {
        self.bufs.any_direct()
    }

    /// Bytes of `range` for a bulk pass. Pieces of a file read with
    /// unbuffered I/O are read from disk into `scratch` (never through the
    /// mapping; nearby small pieces are coalesced into one request);
    /// everything else is borrowed when contiguous or copied into
    /// `scratch`. Falls back to the mapping if a direct read fails.
    pub(crate) fn read_bulk<'s>(&self, range: Range<u64>, scratch: &'s mut Scratch) -> &'s [u8]
    where
        'a: 's,
    {
        let mut it = self.chunks(range);
        let total = it.remaining as usize;
        let Some(first) = it.next() else {
            return &[];
        };
        let (buf, start) = it.origin();
        if first.len() == total {
            if let Some(src) = self.bufs.direct(buf) {
                if (CHUNK_DIRECT_MIN..=MAX_READ).contains(&total) {
                    if src.cached(start, total).is_some() {
                        return first;
                    }
                    if let Ok(b) = src.read_direct(start, total, &mut scratch.aligned) {
                        stats::direct(total);
                        return b;
                    }
                }
                stats::mapped(total);
            }
            return first;
        }
        let Scratch { vec, aligned } = scratch;
        vec.clear();
        vec.reserve(total);
        self.append_bulk(first, it, vec, aligned);
        vec
    }

    /// Appends `first` (just returned by `it`) and the rest of `it` to
    /// `out` for a bulk pass.
    fn append_bulk(
        &self,
        first: &'a [u8],
        mut it: Chunks<'a>,
        out: &mut Vec<u8>,
        aligned: &mut AlignedBuf,
    ) {
        let (b, s) = it.origin();
        let mut parts: Vec<Part<'a>> = vec![(first, b, s)];
        while let Some(c) = it.next() {
            let (b, s) = it.origin();
            parts.push((c, b, s));
        }
        copy_parts(&self.bufs, &parts, out, aligned);
    }

    /// Bytes of `range`, borrowed when they lie in a single piece. Large
    /// reads of a file read with unbuffered I/O come from disk (owned),
    /// read straight into the result.
    pub(crate) fn read(&self, range: Range<u64>) -> Cow<'a, [u8]> {
        let len = range.end.min(self.len()).saturating_sub(range.start);
        if len >= DIRECT_MIN && self.has_direct() {
            let mut out = Vec::with_capacity(len as usize);
            let mut it = self.chunks(range);
            if let Some(first) = it.next() {
                with_scratch(|s| self.append_bulk(first, it, &mut out, &mut s.aligned));
            }
            return Cow::Owned(out);
        }
        let mut it = self.chunks(range);
        let total = it.remaining;
        match it.next() {
            None => Cow::Borrowed(&[]),
            Some(first) if first.len() as u64 == total => Cow::Borrowed(first),
            Some(first) => {
                let mut v = Vec::with_capacity(total as usize);
                v.extend_from_slice(first);
                for c in it {
                    v.extend_from_slice(c);
                }
                Cow::Owned(v)
            }
        }
    }

    #[inline]
    pub(crate) fn byte_at(&self, off: u64) -> Option<u8> {
        self.chunks(off..off + 1).next().map(|c| c[0])
    }

    pub(crate) fn is_char_boundary(&self, off: u64) -> bool {
        match self.byte_at(off) {
            None => off == self.len(),
            Some(b) => (b & 0xC0) != 0x80,
        }
    }

    /// Largest char boundary `<= off` and `>= min` (at most 3 steps back).
    pub(crate) fn floor_boundary(&self, off: u64, min: u64) -> u64 {
        let mut o = off;
        for _ in 0..3 {
            if o <= min || self.is_char_boundary(o) {
                break;
            }
            o -= 1;
        }
        o
    }

    fn root(&self) -> Option<&'a Node> {
        self.tree.root.as_ref().map(|c| &*c.node)
    }

    /// Summary of the prefix `0..off`.
    pub(crate) fn prefix_summary(&self, mut off: u64) -> Summary {
        let mut acc = Summary::default();
        let mut node = self.root();
        while let Some(n) = node {
            match n {
                Node::Inner(cs) => {
                    node = None;
                    for c in cs {
                        if off <= c.sum.bytes {
                            node = Some(&c.node);
                            break;
                        }
                        acc = acc.combine(c.sum);
                        off -= c.sum.bytes;
                    }
                }
                Node::Leaf(ps) => {
                    for p in ps {
                        if off <= p.len() {
                            return acc.combine(self.bufs.prefix_summary(p, off));
                        }
                        acc = acc.combine(Summary::of(p));
                        off -= p.len();
                    }
                    return acc;
                }
            }
        }
        acc
    }

    /// Summary up to and including the first incomplete piece.
    fn known_summary(&self) -> Summary {
        let total = self.summary();
        if total.incomplete == 0 {
            return total;
        }
        let mut acc = Summary::default();
        let mut node = self.root();
        while let Some(n) = node {
            match n {
                Node::Inner(cs) => {
                    node = None;
                    for c in cs {
                        if c.sum.incomplete > 0 {
                            node = Some(&c.node);
                            break;
                        }
                        acc = acc.combine(c.sum);
                    }
                }
                Node::Leaf(ps) => {
                    for p in ps {
                        acc = acc.combine(Summary::of(p));
                        if !p.complete() {
                            return acc;
                        }
                    }
                    return acc;
                }
            }
        }
        acc
    }

    pub(crate) fn line_count(&self) -> LineCount {
        let total = self.summary();
        if total.incomplete == 0 {
            let known = total.breaks + 1;
            LineCount {
                known,
                complete: true,
                estimated: known,
            }
        } else {
            let known = self.known_summary().breaks + 1;
            LineCount {
                known,
                complete: false,
                estimated: known,
            }
        }
    }

    /// Smallest `p` such that the prefix `0..p` contains `n` standalone breaks.
    fn find_break(&self, n: u64) -> Option<u64> {
        let mut node = self.root()?;
        let mut acc = Summary::default();
        let mut base = 0;
        loop {
            match node {
                Node::Inner(cs) => {
                    let mut next = None;
                    for c in cs {
                        let with = acc.combine(c.sum);
                        if with.breaks >= n {
                            next = Some(&*c.node);
                            break;
                        }
                        acc = with;
                        base += c.sum.bytes;
                    }
                    node = next?;
                }
                Node::Leaf(ps) => {
                    for p in ps {
                        let s = Summary::of(p);
                        let with = acc.combine(s);
                        if with.breaks >= n {
                            let junction = u64::from(acc.last_cr && s.first_lf);
                            let need = n - acc.breaks + junction;
                            return Some(base + self.bufs.kth_break_end(p, need));
                        }
                        acc = with;
                        base += p.len();
                    }
                    return None;
                }
            }
        }
    }

    fn line_start_known(&self, n: u64) -> Option<u64> {
        if n == 0 {
            return Some(0);
        }
        let p = self.find_break(n)?;
        if p > 0 && self.byte_at(p - 1) == Some(b'\r') && self.byte_at(p) == Some(b'\n') {
            Some(p + 1)
        } else {
            Some(p)
        }
    }

    pub(crate) fn line_start(&self, n: u64) -> Option<u64> {
        if n >= self.line_count().known {
            return None;
        }
        self.line_start_known(n)
    }

    pub(crate) fn line_of_offset(&self, off: u64) -> Option<u64> {
        if off > self.len() {
            return None;
        }
        let s = self.prefix_summary(off);
        if s.incomplete > 0 {
            return None;
        }
        let inside_crlf = s.last_cr && self.byte_at(off) == Some(b'\n');
        Some(s.breaks.saturating_sub(u64::from(inside_crlf)))
    }

    fn terminator_len_before(&self, p: u64) -> u64 {
        if p == 0 {
            return 0;
        }
        match self.byte_at(p - 1) {
            Some(b'\n') if p >= 2 && self.byte_at(p - 2) == Some(b'\r') => 2,
            Some(b'\n') | Some(b'\r') => 1,
            _ => 0,
        }
    }

    /// Offset of the first `\n`/`\r` in `start..start + limit`.
    fn find_terminator(&self, start: u64, limit: u64) -> Option<u64> {
        let mut pos = start;
        for c in self.chunks(start..start.saturating_add(limit)) {
            if let Some(i) = memchr2(b'\n', b'\r', c) {
                return Some(pos + i as u64);
            }
            pos += c.len() as u64;
        }
        None
    }

    fn scan_line_end(&self, start: u64) -> u64 {
        self.find_terminator(start, u64::MAX)
            .unwrap_or_else(|| self.len())
    }

    /// Byte range of line `n`, excluding its terminator.
    pub(crate) fn line_range(&self, n: u64) -> Option<Range<u64>> {
        let lc = self.line_count();
        if n >= lc.known {
            return None;
        }
        let start = self.line_start_known(n)?;
        let end = if n + 1 < lc.known {
            // The terminator is usually near: a short memchr beats an index
            // lookup; fall back to the index for very long lines.
            match self.find_terminator(start, SHORT_LINE_SCAN) {
                Some(e) => e,
                None => {
                    let next = self.line_start_known(n + 1)?;
                    next - self.terminator_len_before(next)
                }
            }
        } else if lc.complete {
            self.len()
        } else {
            self.scan_line_end(start)
        };
        Some(start..end.max(start))
    }

    /// Number of display segments of line `n` (at least 1).
    pub(crate) fn display_segment_count(&self, n: u64) -> Option<u64> {
        let r = self.line_range(n)?;
        Some((r.end - r.start).div_ceil(DISPLAY_SEGMENT_BYTES).max(1))
    }

    /// Display segment `k` of line `n`. Segments partition the line exactly:
    /// each boundary `k * DISPLAY_SEGMENT_BYTES` is snapped back to a UTF-8
    /// boundary the same way for the segment ending and the one starting there.
    pub(crate) fn display_segment(&self, n: u64, k: u64) -> Option<Cow<'a, str>> {
        let r = self.line_range(n)?;
        let at = |i: u64| {
            let off = r
                .start
                .saturating_add(i.saturating_mul(DISPLAY_SEGMENT_BYTES))
                .min(r.end);
            self.floor_boundary(off, r.start)
        };
        if k > 0 && r.start + k * DISPLAY_SEGMENT_BYTES >= r.end {
            return None;
        }
        Some(lossy(self.read(at(k)..at(k + 1))))
    }

    /// Up to `max_bytes` of line `n` starting `col` bytes into it, snapped to
    /// UTF-8 boundaries.
    pub(crate) fn line_slice(&self, n: u64, col: u64, max_bytes: u64) -> Option<Cow<'a, str>> {
        let r = self.line_range(n)?;
        let s = self.floor_boundary(r.start.saturating_add(col).min(r.end), r.start);
        let e = self.floor_boundary(s.saturating_add(max_bytes).min(r.end), s);
        Some(lossy(self.read(s..e)))
    }
}

#[cfg(all(test, any(windows, target_os = "linux")))]
mod tests {
    use super::*;
    use crate::{Document, OpenOptions, ReadMode, SearchQuery};
    use std::time::{Duration, Instant};

    fn open(p: &std::path::Path, read_mode: ReadMode) -> Document {
        let opts = OpenOptions {
            read_mode,
            ..OpenOptions::default()
        };
        let mut d = Document::open_with(p, &opts).unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        while !d.line_count().complete {
            d.poll();
            assert!(Instant::now() < deadline, "indexing timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        d
    }

    /// After a "replace all" with frequent matches the original buffer is
    /// cut into thousands of pieces far below `CHUNK_DIRECT_MIN`: bulk reads
    /// must still come from disk (coalesced), not through the mapping, and
    /// give exactly the mapped bytes.
    #[test]
    fn small_pieces_of_an_uncached_file_are_read_in_runs() {
        let p = std::env::temp_dir().join(format!("myedit-view-runs-{}", std::process::id()));
        let mut data = Vec::with_capacity(25 << 20);
        let mut i = 0u64;
        while data.len() < 24 << 20 {
            if i.is_multiple_of(97) {
                data.extend_from_slice(b"MARK ");
            }
            data.extend_from_slice(format!("row {i:08} lorem ipsum dolor\n").as_bytes());
            i += 1;
        }
        std::fs::write(&p, &data).unwrap();
        let m = SearchQuery::plain("MARK").compile().unwrap();
        let mut a = open(&p, ReadMode::Cached);
        let mut b = open(&p, ReadMode::Uncached);
        assert!(b.direct_reads());
        let na = a.replace_all(&m, "#").unwrap();
        assert_eq!(b.replace_all(&m, "#").unwrap(), na);
        assert!(na > 5000, "{na} edits");
        assert!(b.piece_count() > 10_000);
        let reference = a.bytes(0..a.byte_len()).into_owned();
        let (sa, sb) = (a.snapshot(), b.snapshot());
        let (va, vb) = (sa.view(), sb.view());
        let len = vb.len();
        assert_eq!(va.len(), len);

        stats::take();
        let mut scratch = Scratch::new();
        let mut at = 0;
        while at < len {
            let e = (at + (8 << 20) + 12_345).min(len);
            let got = vb.read_bulk(at..e, &mut scratch);
            assert!(
                got == &reference[at as usize..e as usize],
                "read_bulk {at}..{e}"
            );
            at = e;
        }
        let (mapped, direct) = stats::take();
        assert_eq!(
            direct + mapped,
            len - na,
            "every original byte counted once"
        );
        assert!(
            mapped < 256 << 10,
            "read_bulk: {mapped} mapped, {direct} direct"
        );

        let mut all = Vec::with_capacity(len as usize);
        for c in vb.bulk_chunks(0..len) {
            all.extend_from_slice(&c);
        }
        assert!(all == reference, "bulk_chunks");
        let (mapped, direct) = stats::take();
        assert_eq!(direct + mapped, len - na);
        assert!(
            mapped < 64 << 10,
            "bulk_chunks: {mapped} mapped, {direct} direct"
        );

        let r = 1000..len - 999;
        assert!(vb.read(r.clone()) == va.read(r.clone()), "read");
        let (mapped, _) = stats::take();
        assert!(mapped < 256 << 10, "read: {mapped} mapped");
        // The thread-local scratch does not keep big buffers.
        TLS_SCRATCH.with(|s| {
            let s = s.borrow();
            assert!(s.vec.capacity() <= TLS_KEEP && s.aligned.capacity() <= TLS_KEEP);
        });
        drop((sa, sb, a, b));
        let _ = std::fs::remove_file(&p);
    }

    /// Break counts of ranges of an uncached file computed from the line
    /// index plus unbuffered reads of the edges agree with the mapped ones.
    #[test]
    fn direct_range_breaks_match_mapped() {
        use crate::tree::Buf;
        let p = std::env::temp_dir().join(format!("myedit-view-rb-{}", std::process::id()));
        let mut data = Vec::new();
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        while data.len() < 3 << 20 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            data.push(b"ab\r\n\r\n x"[(x % 8) as usize]);
        }
        std::fs::write(&p, &data).unwrap();
        let d = open(&p, ReadMode::Uncached);
        let v = d.view();
        let o = v
            .bufs
            .table
            .iter()
            .find_map(|b| match b {
                Buf::Original(o) => Some(o.clone()),
                _ => None,
            })
            .unwrap();
        let len = data.len() as u64;
        let mut cases = vec![(0, len), (0, 1), (len - 1, len), (65_535, 65_537 + 200_000)];
        for i in 0..400u64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let a = x % len;
            let l = 1 + (x >> 20) % [10, 70_000, 1 << 20, 3 << 20][(i % 4) as usize];
            cases.push((a, (a + l).min(len)));
        }
        for (a, b) in cases {
            if a >= b {
                continue;
            }
            let want = o.range_breaks(a, b);
            assert_eq!(
                o.range_breaks_direct(a, b, 64 << 10),
                Some(want),
                "{a}..{b}"
            );
            assert_eq!(o.range_breaks_direct(a, b, 0), Some(want), "{a}..{b} edges");
        }
        drop(o);
        drop(d);
        let _ = std::fs::remove_file(&p);
    }

    /// Every piece's cached stats agree with its bytes.
    fn check_piece_stats(v: &View) {
        let mut n = 0u64;
        for p in v.tree.pieces_from(0).0 {
            let bytes = v.bufs.piece_bytes(p);
            let exact = Piece::of_bytes(p.buf(), p.start(), bytes);
            assert!(p.complete(), "piece {p:?} complete");
            assert_eq!(
                (p.breaks(), p.first_lf(), p.last_cr()),
                (exact.breaks(), exact.first_lf(), exact.last_cr()),
                "piece {p:?}"
            );
            n += 1;
        }
        assert!(n > 0);
    }

    /// "Replace all" (and `replace_ranges` with find-all results) with a
    /// match every ~1 KB on a file read with unbuffered I/O: the new pieces
    /// get their line-break counts from the bytes the scan reads from disk,
    /// never through the mapping (which paged the whole file in), and the
    /// result is identical to the cached path.
    #[test]
    fn frequent_replace_all_of_an_uncached_file_stays_off_the_mapping() {
        let p = std::env::temp_dir().join(format!("myedit-view-repl-{}", std::process::id()));
        let mut data = Vec::with_capacity(41 << 20);
        let mut i = 0u64;
        while data.len() < 40 << 20 {
            if i.is_multiple_of(29) {
                data.extend_from_slice(b"MARK ");
            }
            let eol: &[u8] = match i % 7 {
                0 => b"\r\n",
                1 => b"\r",
                _ => b"\n",
            };
            data.extend_from_slice(format!("row {i:08} lorem ipsum dolor").as_bytes());
            data.extend_from_slice(eol);
            i += 1;
        }
        std::fs::write(&p, &data).unwrap();
        for (pat, rep) in [("MARK", "#"), ("\r\nrow", "\nROW"), ("\rrow", "")] {
            let m = SearchQuery::plain(pat).compile().unwrap();
            let mut a = open(&p, ReadMode::Cached);
            let mut b = open(&p, ReadMode::Uncached);
            let mut c = open(&p, ReadMode::Uncached);
            assert!(b.direct_reads() && c.direct_reads());
            let na = a.replace_all(&m, rep).unwrap();
            assert!(na > 5000, "{na} matches of {pat:?}");

            stats::take();
            let plan = b.snapshot().plan_replace_all(&m, rep, None, None).unwrap();
            let (mapped, direct) = stats::take();
            assert!(direct >= data.len() as u64, "{direct} direct");
            assert!(mapped < 64 << 10, "plan {pat:?}: {mapped} bytes mapped");
            assert_eq!(b.apply_replace_plan(plan).unwrap(), na);

            let hits = {
                let mut fa = c.find_all(&m, None);
                fa.join();
                fa.hits(0..fa.len())
                    .into_iter()
                    .map(|h| h.range())
                    .collect::<Vec<_>>()
            };
            stats::take();
            assert_eq!(c.replace_ranges(&hits, rep).unwrap(), na);
            let (mapped, _) = stats::take();
            assert!(
                mapped < 64 << 10,
                "replace_ranges {pat:?}: {mapped} bytes mapped"
            );

            let reference = a.bytes(0..a.byte_len()).into_owned();
            let lines = a.line_count().known;
            for d in [&b, &c] {
                assert_eq!(d.line_count(), a.line_count(), "{pat:?}");
                assert!(d.bytes(0..d.byte_len()) == reference, "{pat:?}");
                check_piece_stats(&d.view());
                for n in [0, 1, 777, lines / 2, lines - 1] {
                    assert_eq!(d.line(n), a.line(n), "{pat:?} line {n}");
                }
            }
            drop((a, b, c));
        }
        let _ = std::fs::remove_file(&p);
    }
}
