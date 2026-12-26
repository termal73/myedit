//! The comparison result kept live while both documents are edited, and
//! the aligned rows of the side-by-side view.
//!
//! [`Diff::edit`] takes one line delta of either document (from its change
//! log): changed blocks after it shift, and the blocks it touches merge
//! with the edited lines into one *dirty* block, a conservative "changed"
//! region that is right to display at once. The caller then re-compares
//! just that region ([`Diff::dirty`] / [`Diff::resolve`]); the rest of the
//! result is never recomputed.

use std::ops::Range;

use crate::Hunk;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn other(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }
    pub fn index(self) -> usize {
        self as usize
    }
}

/// Changed blocks between two documents of `lines` lines each.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diff {
    hunks: Vec<Hunk>,
    dirty: Vec<bool>,
    lines: [u64; 2],
}

impl Diff {
    pub fn new(hunks: Vec<Hunk>, lines: [u64; 2]) -> Diff {
        let n = hunks.len();
        Diff {
            hunks,
            dirty: vec![false; n],
            lines,
        }
    }

    pub fn hunks(&self) -> &[Hunk] {
        &self.hunks
    }

    pub fn lines(&self, s: Side) -> u64 {
        self.lines[s.index()]
    }

    pub fn is_identical(&self) -> bool {
        self.hunks.is_empty()
    }

    /// Index of the block holding `line` of side `s`.
    pub fn hunk_at(&self, s: Side, line: u64) -> Option<usize> {
        let k = self.hunks.partition_point(|h| h.side(s).end <= line);
        self.hunks
            .get(k)
            .filter(|h| h.side(s).start <= line && line < h.side(s).end)
            .map(|_| k)
    }

    /// Changed lines of side `s` (in blocks).
    pub fn changed_lines(&self, s: Side) -> u64 {
        self.hunks
            .iter()
            .map(|h| h.side(s).end - h.side(s).start)
            .sum()
    }

    /// The line of the other side facing `line` of side `s`: the same
    /// offset into an equal stretch, the start of a changed block.
    pub fn other_line(&self, s: Side, line: u64) -> u64 {
        let o = s.other();
        let k = self.hunks.partition_point(|h| h.side(s).start <= line);
        if k == 0 {
            let lim = self
                .hunks
                .first()
                .map_or(self.lines[o.index()], |h| h.side(o).start);
            return line.min(lim);
        }
        let h = &self.hunks[k - 1];
        if line < h.side(s).end {
            return h.side(o).start + (line - h.side(s).start).min(h.side(o).end - h.side(o).start);
        }
        let lim = self
            .hunks
            .get(k)
            .map_or(self.lines[o.index()], |n| n.side(o).start);
        (h.side(o).end + (line - h.side(s).end)).min(lim)
    }

    /// Lines `at..at + removed` of side `s` became `inserted` lines.
    pub fn edit(&mut self, s: Side, at: u64, removed: u64, inserted: u64) {
        let o = s.other();
        let end = at + removed;
        // Blocks touching the edited lines (adjacent ones included).
        let i = self.hunks.partition_point(|h| h.side(s).end < at);
        let j = self.hunks.partition_point(|h| h.side(s).start <= end);
        let (rs, re, os, oe);
        let gap_map = |hs: &[Hunk], prev: Option<usize>, p: u64, lim: u64| -> u64 {
            match prev {
                None => p.min(lim),
                Some(k) => (hs[k].side(o).end + p.saturating_sub(hs[k].side(s).end)).min(lim),
            }
        };
        let next_lim = |k: usize| {
            self.hunks
                .get(k)
                .map_or(self.lines[o.index()], |h| h.side(o).start)
        };
        if i < j {
            rs = at.min(self.hunks[i].side(s).start);
            re = end.max(self.hunks[j - 1].side(s).end);
            os = if self.hunks[i].side(s).start <= at {
                self.hunks[i].side(o).start
            } else {
                gap_map(
                    &self.hunks,
                    i.checked_sub(1),
                    at,
                    self.hunks[i].side(o).start,
                )
            };
            oe = if self.hunks[j - 1].side(s).end >= end {
                self.hunks[j - 1].side(o).end
            } else {
                gap_map(&self.hunks, Some(j - 1), end, next_lim(j))
            };
        } else {
            rs = at;
            re = end;
            os = gap_map(&self.hunks, i.checked_sub(1), at, next_lim(i));
            oe = gap_map(&self.hunks, i.checked_sub(1), end, next_lim(i)).max(os);
        }
        let delta = inserted as i64 - removed as i64;
        let mut h = Hunk {
            left: 0..0,
            right: 0..0,
        };
        *h.side_mut(s) = rs..(re as i64 + delta) as u64;
        *h.side_mut(o) = os..oe;
        self.hunks.splice(i..j, [h]);
        self.dirty.splice(i..j, [true]);
        for h in &mut self.hunks[i + 1..] {
            let r = h.side_mut(s);
            r.start = (r.start as i64 + delta) as u64;
            r.end = (r.end as i64 + delta) as u64;
        }
        let n = &mut self.lines[s.index()];
        *n = (*n as i64 + delta).max(1) as u64;
        self.normalize();
    }

    /// Merges blocks that touch on both sides.
    fn normalize(&mut self) {
        let mut out: Vec<Hunk> = Vec::with_capacity(self.hunks.len());
        let mut dirty: Vec<bool> = Vec::with_capacity(self.hunks.len());
        for (h, d) in self.hunks.drain(..).zip(self.dirty.drain(..)) {
            if let Some(l) = out.last_mut() {
                if h.left.start <= l.left.end && h.right.start <= l.right.end {
                    l.left.end = l.left.end.max(h.left.end);
                    l.right.end = l.right.end.max(h.right.end);
                    *dirty.last_mut().unwrap() |= d;
                    continue;
                }
            }
            out.push(h);
            dirty.push(d);
        }
        self.hunks = out;
        self.dirty = dirty;
    }

    /// The last block waiting to be re-compared.
    pub fn dirty(&self) -> Option<Hunk> {
        let k = self.dirty.iter().rposition(|&d| d)?;
        Some(self.hunks[k].clone())
    }

    /// Any block waiting to be re-compared.
    pub fn has_dirty(&self) -> bool {
        self.dirty.iter().any(|&d| d)
    }

    /// Replaces the dirty block `region` by the blocks found re-comparing
    /// its lines (absolute line numbers inside `region`).
    pub fn resolve(&mut self, region: &Hunk, found: Vec<Hunk>) {
        let Some(k) = self.hunks.iter().rposition(|h| h == region) else {
            return;
        };
        let n = found.len();
        self.hunks.splice(k..k + 1, found);
        self.dirty.splice(k..k + 1, std::iter::repeat_n(false, n));
        self.normalize();
    }

    /// Replaces everything (a whole new comparison).
    pub fn replace(&mut self, d: Diff) {
        *self = d;
    }
}

/// One run of filler rows: `count` rows before line `line` of the side;
/// `cum` filler rows come before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fill {
    line: u64,
    count: u64,
    cum: u64,
}

/// Aligned rows of a side-by-side view: every row shows a line or a
/// filler on each side, and equal lines face each other.
#[derive(Clone, Debug, Default)]
pub struct RowMap {
    fill: [Vec<Fill>; 2],
    /// First row of each block.
    hunk_rows: Vec<u64>,
    rows: u64,
    lines: [u64; 2],
}

impl RowMap {
    pub fn new(d: &Diff) -> RowMap {
        let mut m = RowMap {
            lines: d.lines,
            ..RowMap::default()
        };
        let add = |m: &mut RowMap, s: usize, line: u64, count: u64| {
            if count == 0 {
                return;
            }
            let v = &mut m.fill[s];
            match v.last_mut() {
                Some(l) if l.line == line => l.count += count,
                _ => {
                    let cum = v.last().map_or(0, |l| l.cum + l.count);
                    v.push(Fill { line, count, cum });
                }
            }
        };
        let (mut pa, mut pb, mut row) = (0u64, 0u64, 0u64);
        for h in d.hunks() {
            let (l, r) = (clamp(&h.left, d.lines[0]), clamp(&h.right, d.lines[1]));
            let (gl, gr) = (l.start.saturating_sub(pa), r.start.saturating_sub(pb));
            if gl < gr {
                add(&mut m, 0, l.start, gr - gl);
            } else if gr < gl {
                add(&mut m, 1, r.start, gl - gr);
            }
            row += gl.max(gr);
            m.hunk_rows.push(row);
            let (nl, nr) = (l.end - l.start, r.end - r.start);
            if nl < nr {
                add(&mut m, 0, l.end, nr - nl);
            } else if nr < nl {
                add(&mut m, 1, r.end, nl - nr);
            }
            row += nl.max(nr);
            pa = l.end;
            pb = r.end;
        }
        let (gl, gr) = (d.lines[0].saturating_sub(pa), d.lines[1].saturating_sub(pb));
        if gl < gr {
            add(&mut m, 0, d.lines[0], gr - gl);
        } else if gr < gl {
            add(&mut m, 1, d.lines[1], gl - gr);
        }
        m.rows = row + gl.max(gr);
        m
    }

    pub fn total_rows(&self) -> u64 {
        self.rows
    }

    pub fn lines(&self, s: Side) -> u64 {
        self.lines[s.index()]
    }

    /// Filler rows right above `line` of side `s`.
    pub fn fillers_before(&self, s: Side, line: u64) -> u64 {
        let v = &self.fill[s.index()];
        let k = v.partition_point(|f| f.line < line);
        v.get(k).filter(|f| f.line == line).map_or(0, |f| f.count)
    }

    /// Row of `line` of side `s`.
    pub fn row_of_line(&self, s: Side, line: u64) -> u64 {
        let v = &self.fill[s.index()];
        let k = v.partition_point(|f| f.line <= line);
        line + if k == 0 {
            0
        } else {
            v[k - 1].cum + v[k - 1].count
        }
    }

    /// What row `row` shows on side `s`: `(line, lead)` with `lead` filler
    /// rows from `row` down to `line` (0: the row shows `line` itself).
    pub fn pos_of_row(&self, s: Side, row: u64) -> (u64, u64) {
        let v = &self.fill[s.index()];
        let k = v.partition_point(|f| f.line + f.cum <= row);
        if k == 0 {
            return (row, 0);
        }
        let f = v[k - 1];
        let start = f.line + f.cum;
        if row < start + f.count {
            (f.line, f.count - (row - start))
        } else {
            (row - f.cum - f.count, 0)
        }
    }

    /// First row of every block.
    pub fn hunk_rows(&self) -> &[u64] {
        &self.hunk_rows
    }

    /// First block starting after `row`, or the last one before it.
    pub fn next_hunk(&self, row: u64) -> Option<usize> {
        let k = self.hunk_rows.partition_point(|&r| r <= row);
        (k < self.hunk_rows.len()).then_some(k)
    }

    pub fn prev_hunk(&self, row: u64) -> Option<usize> {
        let k = self.hunk_rows.partition_point(|&r| r < row);
        k.checked_sub(1)
    }
}

fn clamp(r: &Range<u64>, n: u64) -> Range<u64> {
    let s = r.start.min(n);
    s..r.end.min(n).max(s)
}

impl Diff {
    /// [`Diff::edit`] for one line delta of a document's change log.
    pub fn apply_line_delta(&mut self, s: Side, d: &myedit_core::LineDelta) {
        let removed = d.old_end + 1 - d.line;
        let inserted = d.new_end + 1 - d.line;
        self.edit(s, d.line, removed, inserted);
    }
}
