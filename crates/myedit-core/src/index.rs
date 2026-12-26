//! Sparse line index over an immutable byte buffer, built in parallel in the
//! background and published progressively (top of the file first).
//!
//! Line terminators are `\n`, `\r\n` and a lone `\r`. A *line start* is the
//! position right after a terminator. `L(x)` denotes the number of line starts
//! `s` with `0 < s <= x`; the line containing byte `x` is therefore `L(x)`
//! unless `x` sits between the `\r` and `\n` of a CRLF pair.
//!
//! Two checkpoint tables are kept:
//! * `lines`  = `(line, offset)` pairs, one every `lines_per_checkpoint` (1024)
//!   lines of each scanned segment (≈16 MB for 1G lines);
//! * `blocks[i]` = `L((i + 1) * block)` for every `block` bytes (64 KiB), which
//!   bounds the scan length when lines are huge (a 2 GB single-line file).
//!
//! Any query therefore scans at most `min(1024 lines, 64 KiB)` with memchr.
//!
//! Building: the first `sync_prefix` bytes are scanned before `open` returns;
//! the rest is split into `segment`-sized pieces (4 MiB) scanned by a pool of
//! scoped threads (one per core, max 8). Results are merged in file order with
//! a running prefix sum of line counts and published every `publish_every`
//! bytes, so `L(x)` / `line_start(m)` work for the indexed prefix while the
//! rest is still being scanned. CRLF pairs split across segment boundaries are
//! handled because each worker peeks the byte after its range.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock};
use std::thread;

use memchr::{memchr, memchr2_iter, memchr_iter};

use crate::direct::{memory_status, wants_direct, AlignedBuf, ReadMode};
use crate::source::Source;

#[derive(Clone, Copy, Debug)]
pub(crate) struct IndexParams {
    /// Byte distance between block checkpoints.
    pub block: u64,
    /// Number of lines between line checkpoints.
    pub lines_per_checkpoint: u64,
    /// Bytes indexed synchronously before `open` returns (first screen).
    pub sync_prefix: u64,
    /// How many bytes are merged between publications.
    pub publish_every: u64,
    /// Unit of parallel work (rounded up to a multiple of `block`).
    pub segment: u64,
    /// Maximum worker threads (0 = number of cores, capped at 8).
    pub threads: usize,
    /// Whether bulk passes over a mapped file bypass the cache.
    pub read_mode: ReadMode,
}

impl Default for IndexParams {
    fn default() -> Self {
        IndexParams {
            block: 64 << 10,
            lines_per_checkpoint: 1024,
            sync_prefix: 1 << 20,
            publish_every: 32 << 20,
            segment: 4 << 20,
            threads: 0,
            read_mode: ReadMode::Auto,
        }
    }
}

/// Segment size of index passes using unbuffered reads (bigger requests
/// keep the disk busier than page faults need).
const DIRECT_SEGMENT: u64 = 16 << 20;

/// Whether the `\n`/`\r` byte at `p` terminates a line (a `\r` followed by a
/// `\n` does not: the `\n` does).
#[inline]
fn is_terminator(data: &[u8], p: usize) -> bool {
    data[p] == b'\n' || data.get(p + 1) != Some(&b'\n')
}

/// Counts terminators at positions `from..to`. Bytes after `to` are peeked to
/// classify a trailing `\r`, so passing a standalone slice with `to == len`
/// counts a final `\r` as a terminator.
pub(crate) fn count_terminators(data: &[u8], from: usize, to: usize) -> u64 {
    let s = &data[from..to];
    if memchr(b'\r', s).is_none() {
        memchr_iter(b'\n', s).count() as u64
    } else {
        memchr2_iter(b'\n', b'\r', s)
            .filter(|&i| is_terminator(data, from + i))
            .count() as u64
    }
}

/// Position right after the `need`-th terminator found at or after `from`
/// (`need >= 1`).
pub(crate) fn nth_terminator_end(data: &[u8], from: usize, need: u64) -> Option<usize> {
    let mut c = 0;
    for i in memchr2_iter(b'\n', b'\r', &data[from..]) {
        let p = from + i;
        if is_terminator(data, p) {
            c += 1;
            if c == need {
                return Some(p + 1);
            }
        }
    }
    None
}

/// Scans `data[s..e]`, counting terminators into `lines` and recording a
/// `(lines, line_start)` checkpoint every `lcp` lines.
fn scan_block(
    data: &[u8],
    s: usize,
    e: usize,
    lines: &mut u64,
    lcp: u64,
    cps: &mut Vec<(u64, u64)>,
) {
    let chunk = &data[s..e];
    if memchr(b'\r', chunk).is_none() {
        for i in memchr_iter(b'\n', chunk) {
            *lines += 1;
            if lines.is_multiple_of(lcp) {
                cps.push((*lines, (s + i + 1) as u64));
            }
        }
    } else {
        for i in memchr2_iter(b'\n', b'\r', chunk) {
            if is_terminator(data, s + i) {
                *lines += 1;
                if lines.is_multiple_of(lcp) {
                    cps.push((*lines, (s + i + 1) as u64));
                }
            }
        }
    }
}

/// Result of scanning one segment, with line numbers relative to its start.
struct Segment {
    end: u64,
    lines: u64,
    cps: Vec<(u64, u64)>,
    blocks: Vec<u64>,
}

fn scan_segment(data: &[u8], s: u64, e: u64, p: &IndexParams) -> Segment {
    let mut seg = Segment {
        end: e,
        lines: 0,
        cps: Vec::new(),
        blocks: Vec::new(),
    };
    let mut b = s;
    while b < e {
        let be = (b + p.block).min(e);
        scan_block(
            data,
            b as usize,
            be as usize,
            &mut seg.lines,
            p.lines_per_checkpoint,
            &mut seg.cps,
        );
        seg.blocks.push(seg.lines);
        b = be;
    }
    seg
}

struct Checkpoints {
    lines: Vec<(u64, u64)>,
    blocks: Vec<u64>,
}

pub(crate) struct LineIndex {
    cps: RwLock<Checkpoints>,
    scanned: AtomicU64,
    /// `L(scanned)`, for line-count estimates while indexing.
    lines_scanned: AtomicU64,
    done: AtomicBool,
    cancel: AtomicBool,
    params: IndexParams,
    len: u64,
}

impl LineIndex {
    fn new(len: u64, params: IndexParams) -> LineIndex {
        LineIndex {
            cps: RwLock::new(Checkpoints {
                lines: vec![(0, 0)],
                blocks: Vec::new(),
            }),
            scanned: AtomicU64::new(0),
            lines_scanned: AtomicU64::new(0),
            done: AtomicBool::new(len == 0),
            cancel: AtomicBool::new(false),
            params,
            len,
        }
    }

    /// Bytes `0..scanned()` are indexed (always `len` once done).
    #[inline]
    pub(crate) fn scanned(&self) -> u64 {
        if self.is_done() {
            self.len
        } else {
            self.scanned.load(Ordering::Acquire)
        }
    }

    #[inline]
    pub(crate) fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub(crate) fn progress(&self) -> f32 {
        if self.len == 0 {
            1.0
        } else {
            (self.scanned() as f64 / self.len as f64) as f32
        }
    }

    /// Estimated total number of line breaks, extrapolated from the indexed
    /// prefix (exact once done).
    pub(crate) fn estimated_breaks(&self) -> u64 {
        let s = self.scanned.load(Ordering::Acquire);
        let l = self.lines_scanned.load(Ordering::Acquire);
        if self.is_done() || s == 0 {
            l
        } else {
            (l as f64 * self.len as f64 / s as f64) as u64
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// `L(x)`; requires `x <= scanned()`.
    pub(crate) fn starts_upto(&self, data: &[u8], x: u64) -> u64 {
        if x == 0 {
            return 0;
        }
        let (base, lines) = self.checkpoint(x);
        lines + count_terminators(data, base as usize, x as usize)
    }

    /// The closest checkpoint `(base, L(base))` with `base <= x` (at most
    /// one block before `x`); requires `x <= scanned()`.
    fn checkpoint(&self, x: u64) -> (u64, u64) {
        if x == 0 {
            return (0, 0);
        }
        debug_assert!(x <= self.scanned());
        let d = self.cps.read().unwrap_or_else(|e| e.into_inner());
        let bi = (x / self.params.block) as usize;
        let (mut base, mut lines) = if bi == 0 {
            (0, 0)
        } else {
            (bi as u64 * self.params.block, d.blocks[bi - 1])
        };
        let (cl, co) = d.lines[d.lines.partition_point(|&(_, o)| o <= x) - 1];
        if co > base {
            base = co;
            lines = cl;
        }
        (base, lines)
    }

    /// Byte offset of the start of line `m`; requires `m` to lie in the
    /// indexed region.
    pub(crate) fn line_start(&self, data: &[u8], m: u64) -> Option<u64> {
        if m == 0 {
            return Some(0);
        }
        let (base, lines) = {
            let d = self.cps.read().unwrap_or_else(|e| e.into_inner());
            let (mut lines, mut base) = d.lines[d.lines.partition_point(|&(l, _)| l <= m) - 1];
            let j = d.blocks.partition_point(|&c| c < m);
            if j > 0 {
                let off = j as u64 * self.params.block;
                if off <= self.len && off > base {
                    base = off;
                    lines = d.blocks[j - 1];
                }
            }
            (base, lines)
        };
        if lines == m {
            return Some(base);
        }
        nth_terminator_end(data, base as usize, m - lines).map(|p| p as u64)
    }
}

/// Incremental index builder: sequential for the first screen, then parallel
/// in the background.
pub(crate) struct IndexBuilder {
    index: Arc<LineIndex>,
    source: Arc<Source>,
    pos: u64,
    lines: u64,
    pending_lines: Vec<(u64, u64)>,
    pending_blocks: Vec<u64>,
}

static HELD: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Background indexing waits for [`release_index`] (half a second at most):
/// its threads would delay the first frame of the window.
pub fn hold_index() {
    *HELD.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
}

pub fn release_index() {
    *HELD.0.lock().unwrap_or_else(|e| e.into_inner()) = false;
    HELD.1.notify_all();
}

fn wait_for_release() {
    let held = HELD.0.lock().unwrap_or_else(|e| e.into_inner());
    drop(
        HELD.1
            .wait_timeout_while(held, std::time::Duration::from_millis(500), |h| *h),
    );
}

impl IndexBuilder {
    fn new(index: Arc<LineIndex>, source: Arc<Source>) -> IndexBuilder {
        IndexBuilder {
            index,
            source,
            pos: 0,
            lines: 0,
            pending_lines: Vec::new(),
            pending_blocks: Vec::new(),
        }
    }

    /// Sequentially indexes whole blocks until at least `limit` bytes are
    /// scanned (or EOF). Returns `false` if cancelled.
    pub(crate) fn run_until(&mut self, limit: u64) -> bool {
        let source = Arc::clone(&self.source);
        let data = source.bytes();
        let len = data.len() as u64;
        let p = self.index.params;
        let mut since_publish = 0;
        while self.pos < limit.min(len) {
            if self.index.cancelled() {
                return false;
            }
            let s = self.pos as usize;
            let e = (self.pos + p.block).min(len) as usize;
            scan_block(
                data,
                s,
                e,
                &mut self.lines,
                p.lines_per_checkpoint,
                &mut self.pending_lines,
            );
            self.pending_blocks.push(self.lines);
            self.pos = e as u64;
            since_publish += (e - s) as u64;
            if since_publish >= p.publish_every {
                self.publish();
                since_publish = 0;
            }
        }
        self.publish();
        true
    }

    /// Indexes the rest of the buffer with a pool of scoped worker threads,
    /// merging segment results in order.
    pub(crate) fn run_parallel(&mut self) {
        let source = Arc::clone(&self.source);
        let data = source.bytes();
        let len = data.len() as u64;
        let p = self.index.params;
        let direct = source.has_direct();
        // Unbuffered reads want bigger requests in flight than page faults.
        let segment = if direct {
            p.segment.max(DIRECT_SEGMENT)
        } else {
            p.segment
        };
        let seg_len = segment.div_ceil(p.block).max(1) * p.block;
        let remaining = len.saturating_sub(self.pos);
        let nseg = remaining.div_ceil(seg_len) as usize;
        let cores = thread::available_parallelism().map_or(1, |n| n.get());
        let threads = if p.threads == 0 {
            cores.min(8)
        } else {
            p.threads
        }
        .min(nseg);
        if threads <= 1 {
            self.run_until(u64::MAX);
            return;
        }
        let start = self.pos;
        let src = &*source;
        let next = AtomicUsize::new(0);
        let index_arc = Arc::clone(&self.index);
        let index = &*index_arc;
        thread::scope(|sc| {
            let (tx, rx) = mpsc::channel::<(usize, Segment)>();
            for _ in 0..threads {
                let tx = tx.clone();
                let next = &next;
                sc.spawn(move || {
                    let mut buf = AlignedBuf::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= nseg || index.cancelled() {
                            break;
                        }
                        let s = start + i as u64 * seg_len;
                        let e = (s + seg_len).min(len);
                        // Unbuffered: read the segment plus the byte after it
                        // (to classify a final CR) and scan it locally.
                        // One already in memory is scanned there.
                        let n = (e - s + 1).min(len - s) as usize;
                        let local = if direct && src.cached(s, n).is_none() {
                            src.read_direct(s, n, &mut buf).ok()
                        } else {
                            None
                        };
                        let seg = match local {
                            Some(local) => {
                                let mut seg = scan_segment(local, 0, e - s, &p);
                                for c in &mut seg.cps {
                                    c.1 += s;
                                }
                                seg.end = e;
                                seg
                            }
                            None => scan_segment(data, s, e, &p),
                        };
                        if tx.send((i, seg)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            let mut ready = BTreeMap::new();
            let mut want = 0usize;
            let mut since_publish = 0u64;
            for (i, seg) in rx {
                ready.insert(i, seg);
                while let Some(seg) = ready.remove(&want) {
                    let base = self.lines;
                    self.pending_lines
                        .extend(seg.cps.iter().map(|&(l, o)| (base + l, o)));
                    self.pending_blocks
                        .extend(seg.blocks.iter().map(|&b| base + b));
                    self.lines += seg.lines;
                    since_publish += seg.end - self.pos;
                    self.pos = seg.end;
                    want += 1;
                    if since_publish >= p.publish_every {
                        self.publish();
                        since_publish = 0;
                    }
                }
            }
        });
        self.publish();
    }

    fn publish(&mut self) {
        {
            let mut d = self.index.cps.write().unwrap_or_else(|e| e.into_inner());
            d.lines.append(&mut self.pending_lines);
            d.blocks.append(&mut self.pending_blocks);
        }
        self.index
            .lines_scanned
            .store(self.lines, Ordering::Release);
        self.index.scanned.store(self.pos, Ordering::Release);
        if self.pos >= self.index.len {
            self.index.done.store(true, Ordering::Release);
        }
    }

    /// Continues in a background thread (or synchronously if no thread can be
    /// created). Must be called right after `run_until`, so nothing is pending.
    fn spawn(self) {
        let (index, source, pos, lines) = (
            Arc::clone(&self.index),
            Arc::clone(&self.source),
            self.pos,
            self.lines,
        );
        let mut b = self;
        let spawned = thread::Builder::new()
            .name("myedit-index".into())
            .spawn(move || {
                wait_for_release();
                b.run_parallel()
            });
        if spawned.is_err() {
            let mut b = IndexBuilder {
                index,
                source,
                pos,
                lines,
                pending_lines: Vec::new(),
                pending_blocks: Vec::new(),
            };
            b.run_until(u64::MAX);
        }
    }
}

/// How an [`Original`]'s index is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IndexMode {
    /// Fully (in parallel), before returning.
    Sync,
    /// First `sync_prefix` bytes now, the rest in a background thread.
    Background,
    /// Not at all; the caller drives the returned builder (tests).
    #[cfg_attr(not(test), allow(dead_code))]
    Manual,
}

/// An immutable original buffer (the mapped file, or a transcoded copy) plus
/// its line index.
pub(crate) struct Original {
    pub(crate) source: Arc<Source>,
    pub(crate) index: Arc<LineIndex>,
}

impl Original {
    pub(crate) fn new(
        source: Arc<Source>,
        params: IndexParams,
        mode: IndexMode,
    ) -> (Arc<Original>, Option<IndexBuilder>) {
        let len = source.bytes().len() as u64;
        if wants_direct(params.read_mode, len, memory_status()) {
            source.enable_direct();
            if params.read_mode == ReadMode::Auto {
                source.set_adaptive();
            }
        }
        let index = Arc::new(LineIndex::new(len, params));
        let mut b = IndexBuilder::new(Arc::clone(&index), Arc::clone(&source));
        let builder = match mode {
            IndexMode::Sync => {
                b.run_parallel();
                None
            }
            IndexMode::Background => {
                b.run_until(params.sync_prefix);
                if !index.is_done() {
                    b.spawn();
                }
                None
            }
            IndexMode::Manual => Some(b),
        };
        (Arc::new(Original { source, index }), builder)
    }

    #[inline]
    pub(crate) fn bytes(&self) -> &[u8] {
        self.source.bytes()
    }

    pub(crate) fn len(&self) -> u64 {
        self.bytes().len() as u64
    }

    /// Standalone break count of `a..b` (a trailing `\r` counts as a break),
    /// whether it is exact, and the first-is-LF / last-is-CR flags. While the
    /// range is not fully indexed the count covers only the indexed prefix
    /// and both flags are conservative.
    pub(crate) fn range_breaks(&self, a: u64, b: u64) -> (u64, bool, bool, bool) {
        let data = self.bytes();
        let s = self.index.scanned();
        let (au, bu) = (a as usize, b as usize);
        if b <= s {
            // Saturating throughout: with `shared_write` another process may
            // change bytes under the mapping after they were indexed.
            let mut br = self
                .index
                .starts_upto(data, b)
                .saturating_sub(self.index.starts_upto(data, a));
            let last_cr = data[bu - 1] == b'\r';
            if last_cr && data.get(bu) == Some(&b'\n') {
                br += 1;
            }
            (br, true, data[au] == b'\n', last_cr)
        } else if a < s {
            let br = self
                .index
                .starts_upto(data, s)
                .saturating_sub(self.index.starts_upto(data, a));
            (br, false, data[au] == b'\n', false)
        } else {
            (0, false, false, false)
        }
    }

    /// [`range_breaks`](Original::range_breaks) for bulk passes over a
    /// buffer read with unbuffered I/O, never touching the mapping: ranges
    /// up to `small` bytes are read and counted whole (always exact), longer
    /// ones use the line index plus unbuffered reads of only their edges.
    /// `None` if unbuffered reads are off or a read fails.
    pub(crate) fn range_breaks_direct(
        &self,
        a: u64,
        b: u64,
        small: u64,
    ) -> Option<(u64, bool, bool, bool)> {
        if !self.source.has_direct() || a >= b {
            return None;
        }
        if b - a <= small {
            return self.with_direct(a, b, |s| {
                (
                    count_terminators(s, 0, s.len()),
                    true,
                    s[0] == b'\n',
                    s[s.len() - 1] == b'\r',
                )
            });
        }
        let s = self.index.scanned();
        if a >= s {
            return Some((0, false, false, false));
        }
        let len = self.len();
        // `L(x)`, the byte before `x` and the byte at `x`.
        let edge = |x: u64| {
            let (base, lines) = self.index.checkpoint(x);
            let lo = base.min(x.saturating_sub(1));
            let hi = (x + 1).min(len);
            self.with_direct(lo, hi, |d| {
                let off = (x - lo) as usize;
                let n = lines + count_terminators(d, (base - lo) as usize, off);
                let prev = if x > lo { d[off - 1] } else { 0 };
                (n, prev, d.get(off).copied())
            })
        };
        let (la, _, at_a) = edge(a)?;
        let first_lf = at_a == Some(b'\n');
        if b <= s {
            let (lb, prev_b, at_b) = edge(b)?;
            let mut br = lb.saturating_sub(la);
            let last_cr = prev_b == b'\r';
            if last_cr && at_b == Some(b'\n') {
                br += 1;
            }
            Some((br, true, first_lf, last_cr))
        } else {
            let (ls, _, _) = edge(s)?;
            Some((ls.saturating_sub(la), false, first_lf, false))
        }
    }

    /// Runs `f` on `bytes()[a..b]` read with unbuffered I/O (into a small
    /// per-thread buffer).
    fn with_direct<R>(&self, a: u64, b: u64, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        thread_local! {
            static EDGE: RefCell<AlignedBuf> = const { RefCell::new(AlignedBuf::new()) };
        }
        EDGE.with(|cell| {
            let mut owned;
            let mut guard = cell.try_borrow_mut();
            let buf = match guard.as_deref_mut() {
                Ok(b) => b,
                Err(_) => {
                    owned = AlignedBuf::new();
                    &mut owned
                }
            };
            let r = match self.source.read_direct(a, (b - a) as usize, buf) {
                Ok(s) => Some(f(s)),
                Err(_) => None,
            };
            buf.shrink_to(1 << 20);
            r
        })
    }

    /// Offset (relative to `a`) right after the `need`-th standalone break of
    /// `a..b`. `exact_breaks` is the piece's break count when it is complete
    /// (saves one index lookup).
    pub(crate) fn kth_break_end(
        &self,
        a: u64,
        b: u64,
        need: u64,
        exact_breaks: Option<u64>,
    ) -> u64 {
        let data = self.bytes();
        let la = self.index.starts_upto(data, a);
        let avail = match exact_breaks {
            Some(br) => br.saturating_sub(u64::from(
                data[b as usize - 1] == b'\r' && data.get(b as usize) == Some(&b'\n'),
            )),
            None => {
                let lim = b.min(self.index.scanned());
                if lim > a {
                    self.index.starts_upto(data, lim).saturating_sub(la)
                } else {
                    0
                }
            }
        };
        if need <= avail {
            self.index
                .line_start(data, la + need)
                .map_or(b - a, |p| p.saturating_sub(a).min(b - a))
        } else {
            b - a
        }
    }
}

impl Drop for Original {
    fn drop(&mut self) {
        self.index.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive_starts(data: &[u8]) -> Vec<u64> {
        let mut v = vec![0];
        for i in 0..data.len() {
            if data[i] == b'\n' || (data[i] == b'\r' && data.get(i + 1) != Some(&b'\n')) {
                v.push(i as u64 + 1);
            }
        }
        v
    }

    fn params(block: u64, lcp: u64, segment: u64) -> IndexParams {
        IndexParams {
            block,
            lines_per_checkpoint: lcp,
            sync_prefix: 0,
            publish_every: 5,
            segment,
            threads: 4,
            read_mode: Default::default(),
        }
    }

    fn check(data: &[u8], params: IndexParams) {
        let (o, _) = Original::new(
            Arc::new(Source::from_vec(data.to_vec())),
            params,
            IndexMode::Sync,
        );
        assert!(o.index.is_done());
        let starts = naive_starts(data);
        for (m, &s) in starts.iter().enumerate() {
            assert_eq!(
                o.index.line_start(data, m as u64),
                Some(s),
                "line_start({m}) in {data:?} {params:?}"
            );
        }
        assert_eq!(o.index.line_start(data, starts.len() as u64), None);
        for x in 0..=data.len() as u64 {
            let expect = starts.iter().filter(|&&s| s > 0 && s <= x).count() as u64;
            assert_eq!(
                o.index.starts_upto(data, x),
                expect,
                "L({x}) in {data:?} {params:?}"
            );
        }
        assert_eq!(o.index.estimated_breaks(), starts.len() as u64 - 1);
    }

    #[test]
    fn crlf_cr_edge_cases() {
        for d in [
            &b""[..],
            b"\n",
            b"\r",
            b"\r\n",
            b"\n\r",
            b"\r\r\n\n",
            b"a\rb\nc\r\nd",
            b"abc",
            b"abc\r",
            b"\r\n\r\n\r\n\r\n\r\n\r\n",
            b"\r\r\r\r\r\r\r\r\r\r\r",
            b"x\r\ny\rz\n\n\r\r\nw",
        ] {
            check(d, params(7, 3, 7));
            check(d, params(2, 3, 2));
            check(d, IndexParams::default());
        }
    }

    #[test]
    fn chunk_and_segment_boundaries_every_alignment() {
        // CRLF pairs straddling every possible block and segment boundary,
        // scanned sequentially and by the parallel segment workers.
        for pad in 0..20 {
            let mut d = vec![b'a'; pad];
            d.extend_from_slice(b"\r\nxx\r\r\n\nabc\rdef\r\n");
            d.extend(std::iter::repeat_n(b'z', pad));
            d.extend_from_slice(b"\r");
            for block in [1, 2, 3, 4, 7, 16] {
                for segment in [block, block * 2, block * 3, 1 << 20] {
                    check(&d, params(block, 2, segment));
                }
            }
        }
    }

    #[test]
    fn parallel_matches_sequential_on_larger_input() {
        let mut d = Vec::new();
        let mut x = 12345u64;
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            d.push(b"ab\n\r "[(x % 5) as usize]);
        }
        let p = IndexParams {
            segment: 4096,
            block: 512,
            threads: 8,
            ..IndexParams::default()
        };
        let (o, _) = Original::new(Arc::new(Source::from_vec(d.clone())), p, IndexMode::Sync);
        let starts = naive_starts(&d);
        for (m, &s) in starts.iter().enumerate().step_by(7) {
            assert_eq!(o.index.line_start(&d, m as u64), Some(s));
        }
        for x in (0..=d.len() as u64).step_by(97) {
            let expect = starts.partition_point(|&s| s <= x) as u64 - 1;
            assert_eq!(o.index.starts_upto(&d, x), expect);
        }
    }

    #[test]
    fn progressive_publication() {
        let mut d = Vec::new();
        for i in 0..500 {
            d.extend_from_slice(format!("line {i}\r\n").as_bytes());
        }
        let p = IndexParams {
            publish_every: 64,
            ..params(64, 8, 128)
        };
        let (o, b) = Original::new(Arc::new(Source::from_vec(d.clone())), p, IndexMode::Manual);
        let mut b = b.unwrap();
        assert_eq!(o.index.scanned(), 0);
        b.run_until(1000);
        let s = o.index.scanned();
        assert!((1000..1100).contains(&s) && !o.index.is_done());
        let starts = naive_starts(&d);
        let known = o.index.starts_upto(&d, s);
        for m in 0..=known {
            assert_eq!(o.index.line_start(&d, m), Some(starts[m as usize]));
        }
        let est = o.index.estimated_breaks();
        assert!((450..550).contains(&est), "estimate {est}");
        b.run_parallel();
        assert!(o.index.is_done());
        assert_eq!(o.index.starts_upto(&d, d.len() as u64), 500);
        assert_eq!(o.index.estimated_breaks(), 500);
    }

    #[test]
    fn huge_single_line_uses_block_checkpoints() {
        let mut d = vec![b'x'; 1 << 20];
        d.push(b'\n');
        d.extend(vec![b'y'; 1 << 20]);
        let (o, _) = Original::new(
            Arc::new(Source::from_vec(d.clone())),
            IndexParams::default(),
            IndexMode::Sync,
        );
        assert_eq!(o.index.line_start(&d, 1), Some((1 << 20) + 1));
        assert_eq!(o.index.starts_upto(&d, d.len() as u64), 1);
        assert_eq!(o.index.starts_upto(&d, 1 << 20), 0);
    }
}
