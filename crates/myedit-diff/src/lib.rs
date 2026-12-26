//! # myedit-diff
//!
//! File comparison for **My Edit**: line diff of two documents of any size
//! plus word/character differences inside changed lines.
//!
//! * [`diff_sources`]: two whole [`Source`]s (document snapshots, byte
//!   slices). Lines are hashed in parallel with the [`DiffOptions`]
//!   applied and compared as hashes in a bounded-memory stream (see
//!   `stream.rs`): equal stretches are skipped in lockstep, differences are
//!   solved in windows with patience anchoring (unique lines) and Myers'
//!   algorithm, with a coarse block fallback for pathological inputs. Runs
//!   in the caller's thread; cancel and progress go through [`Control`].
//! * [`diff_bytes`]: a small region (re-comparing what an edit touched).
//! * [`Diff`]: the result (changed blocks, [`Hunk`]s, in line numbers),
//!   kept up to date incrementally by [`Diff::edit`] with the line deltas
//!   of the documents' change logs, and [`RowMap`]: the aligned rows of a
//!   side-by-side view (filler rows facing insertions and deletions).
//! * [`inline_diff`]: changed byte ranges inside a pair of lines.
//! * [`report`]: unified diff text and an HTML report.

#![cfg_attr(test, allow(clippy::single_range_in_vec_init))]

mod algo;
mod align;
mod hash;
mod inline;
pub mod report;
mod source;
mod stream;

use std::ops::Range;

pub use align::{Diff, RowMap, Side};
pub use hash::hash_line;
pub use inline::{inline_diff, MAX_INLINE};
pub use source::{split_lines, strip_eol, Control, Source};
pub use stream::{BLOCK, MAX_WINDOW};

/// How whitespace counts when comparing lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Whitespace {
    /// Every space counts.
    #[default]
    Exact,
    /// Spaces and tabs are ignored entirely.
    All,
    /// Spaces at the start and end of the line are ignored.
    LeadingTrailing,
    /// Runs of spaces compare equal to one space; trailing ones are ignored.
    Amount,
}

/// Comparison options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DiffOptions {
    pub ignore_case: bool,
    pub whitespace: Whitespace,
    /// `\r\n`, `\n`, `\r` and a missing terminator compare equal.
    pub ignore_eol: bool,
    /// Lines that are empty or only whitespace are left out of the
    /// comparison (they never make a difference on their own).
    pub ignore_blank_lines: bool,
    /// Line comments (from this marker to the end of the line, outside
    /// double-quoted strings) are left out; a line that is only a comment
    /// counts as blank.
    pub ignore_comments: Option<CommentMarker>,
}

/// A line-comment marker (`//`, `#`, `--`...), at most 4 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CommentMarker {
    bytes: [u8; 4],
    len: u8,
}

impl CommentMarker {
    /// `None` for an empty marker or one longer than 4 bytes.
    pub fn new(s: &str) -> Option<CommentMarker> {
        let b = s.as_bytes();
        if b.is_empty() || b.len() > 4 {
            return None;
        }
        let mut bytes = [0; 4];
        bytes[..b.len()].copy_from_slice(b);
        Some(CommentMarker {
            bytes,
            len: b.len() as u8,
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

/// A changed block: lines `left` of the left side were replaced by lines
/// `right` of the right side (either may be empty: an insertion or a
/// deletion). `dirty`: an edit touched it and it waits to be re-compared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub left: Range<u64>,
    pub right: Range<u64>,
}

impl Hunk {
    pub fn side(&self, s: Side) -> &Range<u64> {
        match s {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }
    fn side_mut(&mut self, s: Side) -> &mut Range<u64> {
        match s {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }
    /// Aligned rows the block takes.
    pub fn rows(&self) -> u64 {
        (self.left.end - self.left.start).max(self.right.end - self.right.start)
    }
}

/// Statistics of a whole comparison.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStats {
    /// Windows diffed (differences found by the lockstep scan).
    pub windows: u64,
    /// Windows committed by the coarse fallback.
    pub coarse: u64,
}

fn threads() -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(32)
}

/// Compares two whole sources. `None` if cancelled.
pub fn diff_sources(
    left: &dyn Source,
    right: &dyn Source,
    opts: &DiffOptions,
    ctl: &Control,
) -> Option<(Diff, DiffStats)> {
    let s = stream::diff_streams(left, right, opts, ctl, threads())?;
    Some((
        Diff::new(s.hunks, s.lines),
        DiffStats {
            windows: s.windows,
            coarse: s.coarse,
        },
    ))
}

/// Compares two texts in memory (`left`, `right` are whole lines; with
/// `eof` the side's text runs to the end of its document, so the text
/// after its last terminator is a line). Returns hunks in line numbers
/// relative to the two texts.
pub fn diff_bytes(
    left: &[u8],
    left_eof: bool,
    right: &[u8],
    right_eof: bool,
    opts: &DiffOptions,
) -> Vec<Hunk> {
    let ctl = Control::default();
    let side = |t: &[u8], eof: bool| {
        let h = source::hash_range(&t, 0..t.len() as u64, eof, opts, &ctl).expect("not cancelled");
        let mut keys = Vec::with_capacity(h.hashes.len());
        let mut lines = Vec::with_capacity(h.hashes.len());
        for (i, &x) in h.hashes.iter().enumerate() {
            if opts.ignore_blank_lines && h.blank[i] {
                continue;
            }
            keys.push(x);
            lines.push(i as u64);
        }
        (keys, lines, h.hashes.len() as u64)
    };
    let (ka, la, na) = side(left, left_eof);
    let (kb, lb, nb) = side(right, right_eof);
    let _ = (na, nb);
    let map = |lines: &[u64], r: &Range<usize>| -> Range<u64> {
        if r.is_empty() {
            let p = if r.start == 0 {
                0
            } else {
                lines[r.start - 1] + 1
            };
            p..p
        } else {
            lines[r.start]..lines[r.end - 1] + 1
        }
    };
    algo::diff_seq(&ka, &kb)
        .iter()
        .map(|h| Hunk {
            left: map(&la, &h.a),
            right: map(&lb, &h.b),
        })
        .collect()
}

#[cfg(test)]
mod tests;
