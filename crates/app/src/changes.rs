//! Changed lines: byte ranges edited since the document was opened and
//! since it was last saved, kept up to date from the document's edit log
//! ([`Document::edits_since`]) and drawn as bars in the gutter.

use std::ops::Range;

use myedit_core::{Document, EditSpan};

/// Ranges kept at most per set (closer ranges are merged beyond it, so
/// memory stays bounded however many edits there are).
const MAX_RANGES: usize = 50_000;

/// What a line has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineChange {
    /// Changed and not saved yet.
    Unsaved,
    /// Changed since the document was opened, and saved.
    Saved,
}

/// Changed ranges of one document (sorted, non-overlapping).
#[derive(Default, Debug)]
pub struct ChangeMarks {
    version: Option<u64>,
    /// Bumped whenever the marks change (caches of the scrollbar marks).
    generation: u64,
    pub since_open: Vec<Range<u64>>,
    pub unsaved: Vec<Range<u64>>,
}

impl ChangeMarks {
    /// Applies the edits made since the last call.
    pub fn update(&mut self, doc: &Document) {
        let v = doc.version();
        match self.version {
            Some(old) if old != v => match doc.edits_since(old) {
                Some(spans) => {
                    for s in spans {
                        apply(&mut self.since_open, s);
                        apply(&mut self.unsaved, s);
                    }
                }
                // Reloaded, or too many versions at once: start again.
                None => {
                    self.since_open.clear();
                    self.unsaved.clear();
                }
            },
            _ => {}
        }
        if self.version != Some(v) {
            self.generation += 1;
        }
        self.version = Some(v);
        if !doc.is_dirty() && !self.unsaved.is_empty() {
            self.unsaved.clear();
            self.generation += 1;
        }
    }

    /// Changes whenever the marks do (caches of the scrollbar marks).
    pub fn version(&self) -> u64 {
        self.generation
    }

    pub fn is_empty(&self) -> bool {
        self.since_open.is_empty() && self.unsaved.is_empty()
    }

    /// Whether a changed range touches the bytes `r` (scrollbar marks).
    pub fn any_in(&self, r: Range<u64>) -> bool {
        let end = r.end.max(r.start + 1);
        let hit = |v: &[Range<u64>]| {
            let i = v.partition_point(|c| c.end < r.start);
            v.get(i).is_some_and(|c| c.start < end)
        };
        hit(&self.since_open) || hit(&self.unsaved)
    }

    /// The change mark of a line: `line` is its start up to the next
    /// line's start (the document length for the last line).
    pub fn line(&self, line: Range<u64>, last: bool) -> Option<LineChange> {
        let end = if last { line.end + 1 } else { line.end };
        let hit = |v: &[Range<u64>]| {
            let i = v.partition_point(|r| r.end < line.start);
            v[i..]
                .iter()
                .take_while(|r| r.start < end)
                .any(|r| r.end > line.start || r.start == line.start)
        };
        if hit(&self.unsaved) {
            Some(LineChange::Unsaved)
        } else if hit(&self.since_open) {
            Some(LineChange::Saved)
        } else {
            None
        }
    }
}

/// Updates sorted ranges for one edit: ranges after it move, ranges it
/// touches merge with the new text (a deletion leaves an empty range).
fn apply(v: &mut Vec<Range<u64>>, s: EditSpan) {
    let end = s.at + s.removed;
    let shift = |x: u64| x - s.removed + s.inserted;
    let mut out = Vec::with_capacity(v.len() + 1);
    let mut m = s.at..s.at + s.inserted;
    let mut placed = false;
    for r in v.drain(..) {
        if r.end < s.at {
            out.push(r);
        } else if r.start > end {
            if !placed {
                out.push(m.clone());
                placed = true;
            }
            out.push(shift(r.start)..shift(r.end));
        } else {
            m.start = m.start.min(r.start);
            let re = if r.end > end {
                shift(r.end)
            } else {
                s.at + s.inserted
            };
            m.end = m.end.max(re);
        }
    }
    if !placed {
        out.push(m);
    }
    if out.len() > MAX_RANGES {
        // Merge pairs: coarser but bounded.
        out = out
            .chunks(2)
            .map(|c| c[0].start..c[c.len() - 1].end)
            .collect();
    }
    *v = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_follow_edits() {
        let mut v = Vec::new();
        let sp = |at, removed, inserted| EditSpan {
            at,
            removed,
            inserted,
        };
        apply(&mut v, sp(10, 0, 3));
        assert_eq!(v, vec![10..13]);
        apply(&mut v, sp(0, 0, 2)); // before: shifts
        assert_eq!(v, vec![0..2, 12..15]);
        apply(&mut v, sp(13, 0, 1)); // inside: grows
        assert_eq!(v, vec![0..2, 12..16]);
        apply(&mut v, sp(20, 4, 0)); // deletion after: empty range
        assert_eq!(v, vec![0..2, 12..16, 20..20]);
        apply(&mut v, sp(1, 15, 0)); // deletion over two ranges: merged
        assert_eq!(v, vec![0..1, 5..5]);
    }

    #[test]
    fn lines_are_marked_until_saved() {
        let mut doc = Document::from_text("uno\ndos\ntres\ncuatro\n");
        let mut m = ChangeMarks::default();
        m.update(&doc);
        doc.insert(5, "X").unwrap(); // line 1
        let at = doc.offset_of_line(3).unwrap();
        doc.delete(at..at + 2).unwrap(); // line 3
        m.update(&doc);
        let line = |doc: &Document, l: u64| {
            let r = doc.line_range(l).unwrap();
            r.start..doc.offset_of_line(l + 1).unwrap_or(doc.byte_len())
        };
        let mark = |m: &ChangeMarks, doc: &Document, l: u64| m.line(line(doc, l), false);
        assert_eq!(mark(&m, &doc, 0), None);
        assert_eq!(mark(&m, &doc, 1), Some(LineChange::Unsaved));
        assert_eq!(mark(&m, &doc, 2), None);
        assert_eq!(mark(&m, &doc, 3), Some(LineChange::Unsaved));
        // Undo back to the opened state: not dirty -> no unsaved marks,
        // the lines stay marked as changed since opening.
        doc.undo();
        doc.undo();
        m.update(&doc);
        assert!(!doc.is_dirty());
        assert_eq!(mark(&m, &doc, 1), Some(LineChange::Saved));
    }
}
