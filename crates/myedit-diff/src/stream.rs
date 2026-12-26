//! Streaming comparison of two sources with bounded memory.
//!
//! Each side is a [`LineStream`]: blocks of [`BLOCK`] bytes are hashed in
//! parallel (`source.rs`) and only the hashes not yet compared are kept.
//! Both streams advance in lockstep while their lines are equal (a slice
//! comparison of hashes). At a difference a window of `w` lines of each
//! side is diffed (`algo.rs`); the hunks up to the last run of at least
//! [`SYNC`] equal lines are committed and the lockstep resumes there. When
//! the window holds no such run it doubles, up to [`MAX_WINDOW`] lines; at
//! that size the window is committed as it is (a replaced block when
//! nothing matched): the coarse fallback that keeps memory bounded on
//! pathological inputs.
//!
//! Memory: at most about two blocks of hashes per side plus the window
//! diff, whatever the file sizes.

use std::ops::Range;

use crate::algo::{diff_seq, RelHunk};
use crate::source::{hash_range_par, line_start_after, Control, Source};
use crate::{DiffOptions, Hunk};

/// Bytes hashed per block of a stream.
pub const BLOCK: u64 = 32 << 20;
/// First window size (lines) at a difference.
const FIRST_WINDOW: usize = 256;
/// Largest window (lines per side).
pub const MAX_WINDOW: usize = 1 << 20;
/// Equal lines that confirm the two sides are back in step.
const SYNC: usize = 8;

struct LineStream<'a> {
    src: &'a dyn Source,
    opts: &'a DiffOptions,
    next_off: u64,
    done: bool,
    /// Line number of the next line to hash.
    next_line: u64,
    hashes: Vec<u64>,
    /// Line numbers of `hashes` (only when blank lines are skipped).
    lines: Vec<u64>,
    head: usize,
    /// Line number of `hashes[head]` (no blank skipping).
    base: u64,
    /// The line after the last consumed one.
    consumed_end: u64,
    threads: usize,
}

impl<'a> LineStream<'a> {
    fn new(src: &'a dyn Source, opts: &'a DiffOptions, threads: usize) -> Self {
        LineStream {
            src,
            opts,
            next_off: 0,
            done: false,
            next_line: 0,
            hashes: Vec::new(),
            lines: Vec::new(),
            head: 0,
            base: 0,
            consumed_end: 0,
            threads,
        }
    }

    fn avail(&self) -> usize {
        self.hashes.len() - self.head
    }

    fn slice(&self) -> &[u64] {
        &self.hashes[self.head..]
    }

    fn line_at(&self, k: usize) -> u64 {
        if self.opts.ignore_blank_lines {
            self.lines[self.head + k]
        } else {
            self.base + k as u64
        }
    }

    /// Line position of item boundary `k` (an insertion point).
    fn pos_at(&self, k: usize) -> u64 {
        if !self.opts.ignore_blank_lines {
            return self.base + k as u64;
        }
        if k == 0 {
            self.consumed_end
        } else {
            self.line_at(k - 1) + 1
        }
    }

    fn consume(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        if self.opts.ignore_blank_lines {
            self.consumed_end = self.lines[self.head + n - 1] + 1;
        }
        self.head += n;
        self.base += n as u64;
    }

    /// Hashes blocks until `want` lines are available or the source ends.
    fn fill(&mut self, want: usize, ctl: &Control) -> Option<()> {
        while self.avail() < want && !self.done {
            if self.head > 0 && self.head * 2 >= self.hashes.len() {
                self.hashes.drain(..self.head);
                if self.opts.ignore_blank_lines {
                    self.lines.drain(..self.head);
                }
                self.head = 0;
            }
            let len = self.src.len();
            let mut end = if len - self.next_off <= BLOCK {
                len
            } else {
                line_start_after(self.src, self.next_off + BLOCK)
            };
            if end <= self.next_off {
                end = len;
            }
            let last = end >= len;
            let h = hash_range_par(
                self.src,
                self.next_off..end,
                last,
                self.opts,
                ctl,
                self.threads,
            )?;
            if self.opts.ignore_blank_lines {
                for (i, (&x, &b)) in h.hashes.iter().zip(&h.blank).enumerate() {
                    if !b {
                        self.hashes.push(x);
                        self.lines.push(self.next_line + i as u64);
                    }
                }
            } else {
                self.hashes.extend_from_slice(&h.hashes);
            }
            self.next_line += h.hashes.len() as u64;
            self.next_off = end;
            self.done = last;
        }
        Some(())
    }
}

fn common_prefix(a: &[u64], b: &[u64]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 8 <= n && a[i..i + 8] == b[i..i + 8] {
        i += 8;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

/// The result of comparing two whole sources.
pub(crate) struct Streamed {
    pub hunks: Vec<Hunk>,
    pub lines: [u64; 2],
    pub windows: u64,
    pub coarse: u64,
}

pub(crate) fn diff_streams(
    a: &dyn Source,
    b: &dyn Source,
    opts: &DiffOptions,
    ctl: &Control,
    threads: usize,
) -> Option<Streamed> {
    // Each side gets half the threads; both are hashed one block at a time.
    let mut sa = LineStream::new(a, opts, threads);
    let mut sb = LineStream::new(b, opts, threads);
    let mut out = Streamed {
        hunks: Vec::new(),
        lines: [0, 0],
        windows: 0,
        coarse: 0,
    };
    let push = |out: &mut Streamed, h: Hunk| {
        if let Some(l) = out.hunks.last_mut() {
            if h.left.start <= l.left.end && h.right.start <= l.right.end {
                l.left.end = l.left.end.max(h.left.end);
                l.right.end = l.right.end.max(h.right.end);
                return;
            }
        }
        out.hunks.push(h);
    };
    loop {
        // Lockstep over equal lines.
        loop {
            if ctl.cancelled() {
                return None;
            }
            sa.fill(1, ctl)?;
            sb.fill(1, ctl)?;
            let n = common_prefix(sa.slice(), sb.slice());
            sa.consume(n);
            sb.consume(n);
            if sa.avail() > 0 && sb.avail() > 0 {
                break;
            }
            if (sa.avail() == 0 && sa.done) || (sb.avail() == 0 && sb.done) {
                sa.fill(1, ctl)?;
                sb.fill(1, ctl)?;
                break;
            }
        }
        if sa.avail() == 0 && sa.done && sb.avail() == 0 && sb.done {
            break;
        }
        // A difference: diff growing windows until the sides are back in
        // step (or the window is as large as allowed).
        let mut w = FIRST_WINDOW;
        loop {
            if ctl.cancelled() {
                return None;
            }
            sa.fill(w, ctl)?;
            sb.fill(w, ctl)?;
            let wa = sa.avail().min(w);
            let wb = sb.avail().min(w);
            let a_end = sa.done && wa == sa.avail();
            let b_end = sb.done && wb == sb.avail();
            let rel = diff_seq(&sa.slice()[..wa], &sb.slice()[..wb]);
            out.windows += 1;
            let at_end = a_end && b_end;
            let cut = if at_end {
                Some((rel.len(), wa, wb))
            } else {
                cut_point(&rel, wa, wb, SYNC)
            };
            let cut = match cut {
                Some(c) => Some(c),
                None if w >= MAX_WINDOW => {
                    out.coarse += 1;
                    Some(cut_point(&rel, wa, wb, 1).unwrap_or((rel.len(), wa, wb)))
                }
                None => None,
            };
            if let Some((nh, ca, cb)) = cut {
                for h in &rel[..nh] {
                    let left = range_of(&sa, &h.a);
                    let right = range_of(&sb, &h.b);
                    push(&mut out, Hunk { left, right });
                }
                sa.consume(ca);
                sb.consume(cb);
                break;
            }
            w *= 2;
        }
    }
    out.lines = [sa.next_line, sb.next_line];
    Some(out)
}

fn range_of(s: &LineStream, r: &Range<usize>) -> Range<u64> {
    if r.is_empty() {
        let p = s.pos_at(r.start);
        p..p
    } else {
        s.line_at(r.start)..s.line_at(r.end - 1) + 1
    }
}

/// Where to cut a window diff: after the hunks preceding the last run of
/// at least `min` equal lines that ends before the window end (the run
/// after the last hunk counts when it is long enough). Returns (hunks to
/// commit, lines of a and of b to consume).
fn cut_point(rel: &[RelHunk], wa: usize, wb: usize, min: usize) -> Option<(usize, usize, usize)> {
    let last = rel.last()?;
    let trailing = wa - last.a.end;
    debug_assert_eq!(trailing, wb - last.b.end);
    if trailing >= min {
        return Some((rel.len(), last.a.end, last.b.end));
    }
    for k in (1..rel.len()).rev() {
        let gap = rel[k].a.start - rel[k - 1].a.end;
        if gap >= min {
            return Some((k, rel[k - 1].a.end, rel[k - 1].b.end));
        }
    }
    None
}
