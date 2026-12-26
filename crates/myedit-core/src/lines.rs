//! How edits move lines: the [`LineDelta`]s (recorded in the document's
//! change log, see `change_log.rs`) that line-based
//! state kept outside the document (bookmarks, folds, filtered views,
//! changed-line marks) replays to stay on the same text after edits and
//! undo/redo, without keeping per-line data in the document.
//!
//! Every primitive edit (insert, delete, each edit of a multi-caret batch
//! and each step of undo/redo) records one delta. "Replace all", batches of
//! more than 4096 edits and reloads record an *unknown* change; the
//! consumer then keeps its line numbers (clamped), which is right for the
//! common case of replacements that do not add or remove lines.

/// The effect of one edit on line numbers. The edit replaced the text from
/// line `line` (where it starts) to line `old_end` (where the removed text
/// ended) with text ending on line `new_end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineDelta {
    pub line: u64,
    pub old_end: u64,
    pub new_end: u64,
    /// The edit started at the very start of `line`: the whole line was
    /// replaced (or text was inserted before it), so what was on `old_end`
    /// continues on `new_end`.
    pub at_line_start: bool,
}

impl LineDelta {
    /// Where line `l` (numbered before the edit) is after it, or `None` if
    /// the edit removed it (merged into another line).
    pub fn map_line(&self, l: u64) -> Option<u64> {
        if l < self.line {
            Some(l)
        } else if l > self.old_end {
            Some(l - self.old_end + self.new_end)
        } else if self.at_line_start {
            (l == self.old_end).then_some(self.new_end)
        } else {
            (l == self.line).then_some(l)
        }
    }

    /// Lines added (positive) or removed by the edit.
    pub fn shift(&self) -> i64 {
        self.new_end as i64 - self.old_end as i64
    }

    /// The lines `line..=new_end` hold text written by the edit.
    pub fn touched(&self) -> std::ops::RangeInclusive<u64> {
        self.line..=self.new_end
    }
}

/// Line terminators in `text` (`\r\n` counts once).
#[cfg(test)]
pub(crate) fn count_breaks(text: &[u8]) -> u64 {
    let mut n = 0;
    let mut i = 0;
    while let Some(j) = memchr::memchr2(b'\n', b'\r', &text[i..]) {
        let t = i + j;
        n += 1;
        i = if text[t] == b'\r' && text.get(t + 1) == Some(&b'\n') {
            t + 2
        } else {
            t + 1
        };
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_mid_line_and_line_start() {
        // Delete from the middle of line 2 to the middle of line 4.
        let d = LineDelta {
            line: 2,
            old_end: 4,
            new_end: 2,
            at_line_start: false,
        };
        assert_eq!(d.map_line(1), Some(1));
        assert_eq!(d.map_line(2), Some(2));
        assert_eq!(d.map_line(3), None);
        assert_eq!(d.map_line(4), None);
        assert_eq!(d.map_line(9), Some(7));
        // Insert "x\n" at the start of line 2: it moves down.
        let d = LineDelta {
            line: 2,
            old_end: 2,
            new_end: 3,
            at_line_start: true,
        };
        assert_eq!(d.map_line(2), Some(3));
        assert_eq!(d.map_line(5), Some(6));
        assert_eq!(d.shift(), 1);
        // Delete whole line 2 (start of 2 to start of 3).
        let d = LineDelta {
            line: 2,
            old_end: 3,
            new_end: 2,
            at_line_start: true,
        };
        assert_eq!(d.map_line(2), None);
        assert_eq!(d.map_line(3), Some(2));
    }

    #[test]
    fn breaks() {
        assert_eq!(
            count_breaks(
                b"a
b
c

"
            ),
            4
        );
    }

    fn replay(doc: &crate::Document, since: u64, line: u64) -> Option<Option<u64>> {
        let ds = doc.line_changes_since(since)?;
        let mut l = Some(line);
        for d in ds {
            l = l.and_then(|l| d.map_line(l));
        }
        Some(l)
    }

    #[test]
    fn document_edits_and_undo_are_journaled() {
        let mut doc = crate::Document::from_text("a\nb\nc\nd\ne");
        let v0 = doc.version();
        // Two lines inserted before line 2 ("c").
        doc.insert(4, "x\ny\n").unwrap();
        assert_eq!(replay(&doc, v0, 2), Some(Some(4)));
        assert_eq!(replay(&doc, v0, 1), Some(Some(1)));
        let v1 = doc.version();
        // Delete line 0 entirely.
        doc.delete(0..2).unwrap();
        assert_eq!(replay(&doc, v1, 4), Some(Some(3)));
        assert_eq!(replay(&doc, v1, 0), Some(None));
        assert_eq!(replay(&doc, v0, 2), Some(Some(3)));
        let v2 = doc.version();
        doc.undo();
        doc.undo();
        assert_eq!(replay(&doc, v2, 3), Some(Some(2)));
        assert_eq!(replay(&doc, v0, 2), Some(Some(2)));
        doc.redo();
        assert_eq!(replay(&doc, v0, 2), Some(Some(4)));
        // Multi-cursor batches keep exact deltas.
        let mut doc = crate::Document::from_text(&"l\n".repeat(200));
        let v = doc.version();
        let edits: Vec<(std::ops::Range<u64>, &str)> =
            (0..100u64).map(|i| (i * 2..i * 2, "n\n")).collect();
        doc.apply_edits(&edits).unwrap();
        assert_eq!(replay(&doc, v, 199), Some(Some(299)));
        assert_eq!(replay(&doc, v, 1), Some(Some(3)));
        // ... and so do their undo and redo.
        let vb = doc.version();
        assert!(doc.undo_is_bulk());
        doc.undo();
        assert_eq!(replay(&doc, vb, 299), Some(Some(199)));
        assert_eq!(replay(&doc, v, 199), Some(Some(199)));
        assert_eq!(doc.edits_since(vb).map(|e| e.len()), Some(100));
        doc.redo();
        assert_eq!(replay(&doc, v, 199), Some(Some(299)));
        // Replace all is a bulk change: unknown.
        let v = doc.version();
        doc.replace_all(&crate::SearchQuery::plain("n").compile().unwrap(), "m")
            .unwrap();
        assert_eq!(replay(&doc, v, 5), None);
    }
}
