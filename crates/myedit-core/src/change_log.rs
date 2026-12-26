//! The document's change log: ONE bounded journal of recent edits that
//! every consumer of "what changed since version N" reads.
//!
//! Each primitive edit (insert, delete, every edit of a multi-caret batch,
//! every step replayed by undo/redo) records one [`Change`]: its byte span
//! ([`EditSpan`]) plus, when the lines around it were indexed, its effect on
//! line numbers ([`LineDelta`]). Changes whose shape is not known — "replace
//! all", huge batches, reload, the end of a background load — are recorded
//! as *unknown*. Entries are tagged with the document version they produced.
//!
//! The three views of the log ([`crate::Document::changed_since`],
//! [`crate::Document::edits_since`] / [`crate::Document::map_offsets_since`]
//! and [`crate::Document::line_changes_since`]) are thin readers of it:
//!
//! * `changed_since`: lowest offset touched (`Some(0)` if anything unknown),
//!   for syntax highlighting checkpoints;
//! * `edits_since` / `map_offsets_since`: the byte spans in order, for
//!   changed-line marks and for carets of other panes on the same document;
//! * `line_changes_since`: the line deltas in order, for bookmarks, folds,
//!   filters and narrowing.
//!
//! Versions that changed no content (a save that renumbers buffers) record
//! nothing and read as "no change".

use std::collections::VecDeque;

use crate::lines::LineDelta;

/// Entries kept; a consumer further behind reads "unknown".
const MAX_ENTRIES: usize = 1 << 15;

/// Batches with more edits than this are recorded as one unknown change
/// (so that one huge multi-caret batch does not flush the whole log).
pub(crate) const MAX_BATCH: usize = 4096;

/// One edit: `removed` bytes at `at` were replaced by `inserted` bytes.
/// Within a list of spans, each one is in the offsets left by the previous.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditSpan {
    pub at: u64,
    pub removed: u64,
    pub inserted: u64,
}

impl EditSpan {
    pub fn new(at: u64, removed: u64, inserted: u64) -> EditSpan {
        EditSpan {
            at,
            removed,
            inserted,
        }
    }

    /// Where `off` is after this edit: before the edit it stays; after the
    /// removed bytes it shifts; inside them it moves to the end of the
    /// inserted text. Exactly at an insertion point it stays before the new
    /// text, or goes after it with `after` (the start of a selection, which
    /// should not grow by text typed just before it).
    pub fn map(&self, off: u64, after: bool) -> u64 {
        if off == self.at && self.removed == 0 && after {
            off + self.inserted
        } else if off <= self.at {
            off
        } else if off >= self.at + self.removed {
            off - self.removed + self.inserted
        } else {
            self.at + self.inserted
        }
    }

    /// The edit that undoes this one.
    pub fn inverse(&self) -> EditSpan {
        EditSpan::new(self.at, self.inserted, self.removed)
    }
}

/// One recorded edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub span: EditSpan,
    /// `None` when the lines around the edit were not indexed yet.
    pub lines: Option<LineDelta>,
}

impl Change {
    /// The change that undoes this one.
    pub fn inverse(&self) -> Change {
        Change {
            span: self.span.inverse(),
            lines: self.lines.map(|d| LineDelta {
                line: d.line,
                old_end: d.new_end,
                new_end: d.old_end,
                at_line_start: d.at_line_start,
            }),
        }
    }
}

#[derive(Default)]
pub(crate) struct ChangeLog {
    /// `(version produced, change)`; `None` is an unknown change.
    entries: VecDeque<(u64, Option<Change>)>,
    /// Recorded since the last version bump.
    pending: Vec<Option<Change>>,
    /// Versions before this one may have lost entries.
    floor: u64,
}

impl ChangeLog {
    pub fn record(&mut self, c: Change) {
        self.pending.push(Some(c));
    }

    pub fn record_unknown(&mut self) {
        self.pending.push(None);
    }

    /// Records a batch (in application order); `None` or too many edits
    /// record one unknown change.
    pub fn record_batch(&mut self, cs: Option<Vec<Change>>) {
        match cs {
            Some(cs) if cs.len() <= MAX_BATCH => self.pending.extend(cs.into_iter().map(Some)),
            _ => self.record_unknown(),
        }
    }

    /// Tags what was recorded since the last call with `version`.
    pub fn commit(&mut self, version: u64) {
        for c in self.pending.drain(..) {
            self.entries.push_back((version, c));
        }
        while self.entries.len() > MAX_ENTRIES {
            if let Some((v, _)) = self.entries.pop_front() {
                // Part of `v` is gone: only versions from `v` on are whole.
                self.floor = self.floor.max(v);
            }
        }
    }

    /// The changes from version `since` to `current`, in order; `None` when
    /// the log does not reach back that far.
    fn since(&self, since: u64, current: u64) -> Option<impl Iterator<Item = &Option<Change>>> {
        if since < self.floor || since > current {
            return None;
        }
        let first = self.entries.partition_point(|e| e.0 <= since);
        Some(self.entries.range(first..).map(|e| &e.1))
    }

    pub fn changed_since(&self, since: u64, current: u64) -> Option<u64> {
        if since > current {
            // A version this document never had (e.g. another document's,
            // before the tab's document was replaced): anything may differ.
            return Some(0);
        }
        if since == current {
            return None;
        }
        let Some(mut it) = self.since(since, current) else {
            return Some(0);
        };
        it.try_fold(None::<u64>, |m, c| {
            c.map(|c| Some(m.map_or(c.span.at, |m| m.min(c.span.at))))
        })
        .unwrap_or(Some(0))
    }

    pub fn edits_since(&self, since: u64, current: u64) -> Option<Vec<EditSpan>> {
        if since > current {
            return None;
        }
        if since == current {
            return Some(Vec::new());
        }
        self.since(since, current)?
            .map(|c| c.map(|c| c.span))
            .collect()
    }

    pub fn line_changes_since(&self, since: u64, current: u64) -> Option<Vec<LineDelta>> {
        if since > current {
            return None;
        }
        if since == current {
            return Some(Vec::new());
        }
        self.since(since, current)?
            .map(|c| c.and_then(|c| c.lines))
            .collect()
    }

    pub fn map_offsets_since(&self, since: u64, current: u64, offs: &mut [(u64, bool)]) -> bool {
        if since > current {
            // A version this document never had (another document's).
            return false;
        }
        let Some(spans) = self.edits_since(since, current) else {
            return false;
        };
        for s in spans {
            for (o, after) in offs.iter_mut() {
                *o = s.map(*o, *after);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(at: u64, removed: u64, inserted: u64) -> Change {
        Change {
            span: EditSpan::new(at, removed, inserted),
            lines: Some(LineDelta {
                line: 0,
                old_end: 0,
                new_end: 1,
                at_line_start: false,
            }),
        }
    }

    #[test]
    fn readers_agree_and_unknown_is_conservative() {
        let mut j = ChangeLog::default();
        j.record(ch(5, 0, 2));
        j.commit(1);
        j.record(ch(3, 1, 0));
        j.record(ch(9, 0, 1));
        j.commit(2);
        assert_eq!(j.edits_since(0, 2).map(|v| v.len()), Some(3));
        assert_eq!(j.line_changes_since(1, 2).map(|v| v.len()), Some(2));
        assert_eq!(j.changed_since(0, 2), Some(3));
        assert_eq!(j.changed_since(1, 2), Some(3));
        assert_eq!(j.changed_since(2, 2), None);
        let mut offs = [(6, false), (5, true)];
        assert!(j.map_offsets_since(0, 2, &mut offs));
        // 6 -> 8 (insert at 5) -> 7 (delete at 3) -> 7 (insert at 9).
        assert_eq!(offs, [(7, false), (6, true)]);
        // A version without content change reads as no change.
        j.commit(3);
        assert_eq!(j.changed_since(2, 3), None);
        assert_eq!(j.edits_since(2, 3), Some(vec![]));
        j.record_unknown();
        j.commit(4);
        assert_eq!(j.edits_since(2, 4), None);
        assert_eq!(j.line_changes_since(0, 4), None);
        assert_eq!(j.changed_since(3, 4), Some(0));
        assert!(!j.map_offsets_since(0, 4, &mut offs));
        // Lines unknown, spans known.
        j.record(Change {
            span: EditSpan::new(1, 0, 1),
            lines: None,
        });
        j.commit(5);
        assert_eq!(j.edits_since(4, 5).map(|v| v.len()), Some(1));
        assert_eq!(j.line_changes_since(4, 5), None);
    }

    #[test]
    fn bounded_with_exact_floor() {
        let mut j = ChangeLog::default();
        for v in 1..=(MAX_ENTRIES as u64 + 10) {
            j.record(ch(0, 0, 1));
            j.commit(v);
        }
        assert!(j.entries.len() <= MAX_ENTRIES);
        assert_eq!(j.edits_since(0, MAX_ENTRIES as u64 + 10), None);
        assert_eq!(j.changed_since(0, MAX_ENTRIES as u64 + 10), Some(0));
        assert_eq!(
            j.edits_since(MAX_ENTRIES as u64, MAX_ENTRIES as u64 + 10)
                .map(|v| v.len()),
            Some(10)
        );
        // Oversized batches are one unknown change.
        j.record_batch(Some(vec![ch(0, 0, 1); MAX_BATCH + 1]));
        j.commit(MAX_ENTRIES as u64 + 11);
        assert_eq!(
            j.edits_since(MAX_ENTRIES as u64 + 10, MAX_ENTRIES as u64 + 11),
            None
        );
    }

    #[test]
    fn future_versions_are_unknown() {
        let mut j = ChangeLog::default();
        j.record(ch(0, 0, 1));
        j.commit(1);
        // A version newer than the document's (another document's) is not
        // "no change".
        assert_eq!(j.changed_since(5, 1), Some(0));
        assert_eq!(j.edits_since(5, 1), None);
        assert_eq!(j.line_changes_since(5, 1), None);
        let mut offs = [(3, false)];
        assert!(!j.map_offsets_since(5, 1, &mut offs));
    }

    #[test]
    fn inverse_round_trips() {
        let c = ch(4, 2, 7);
        assert_eq!(c.inverse().inverse(), c);
        assert_eq!(c.inverse().span, EditSpan::new(4, 7, 2));
    }
}
