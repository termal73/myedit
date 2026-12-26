//! Hidden lines of one editor: folded regions, the line filter and the
//! narrowed range, combined into the editor's [`Projection`].
//!
//! Folds and the filter follow edits through
//! [`Document::line_changes_since`] (lines added or removed above a fold or
//! inside the filtered view keep their place); bulk replacements keep the
//! line numbers. The narrowed lines are not tracked here: they are derived
//! at every [`LineView::sync`] from the document's editable range
//! ([`Document::editable_range`]), which the document itself maps through
//! every edit, so every pane of a tab shows the same narrowing.

use std::collections::BTreeMap;
use std::ops::Range;

use myedit_core::{Document, LineDelta};

use crate::folding::{self, FoldKind, FoldPass, FoldRange};
use crate::linefilter::FilterJob;
use crate::projection::{LineSet, Projection};

/// What to do once the whole-document fold pass is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldIntent {
    All,
    Level(u16),
    Header(u64),
    /// Only compute the regions (outline panel).
    Outline,
}

#[derive(Default)]
pub struct LineView {
    /// The combined visible lines (read by the painter, scrolling...).
    pub proj: Projection,
    /// Folded regions: header line → last hidden line.
    folded: BTreeMap<u64, u64>,
    pub kind: Option<FoldKind>,
    /// Every region of the document (whole-document pass) and the version
    /// it was computed for.
    all: Option<(u64, Vec<FoldRange>)>,
    pub pass: Option<(FoldPass, FoldIntent)>,
    pub filter: Option<FilterJob>,
    /// Narrowed lines (`start..end`); the rest is hidden and locked.
    /// Derived from the document's editable range at every
    /// [`sync`](LineView::sync) (see [`narrowed_lines`]); read only.
    pub narrow: Option<Range<u64>>,
    /// Document version the layers are numbered for.
    seen: Option<u64>,
    /// Message for the status bar (taken by the editor).
    pub notice: Option<String>,
    dirty: bool,
}

impl LineView {
    pub fn is_active(&self) -> bool {
        !self.folded.is_empty() || self.filter.is_some() || self.narrow.is_some()
    }

    pub fn folded_count(&self) -> usize {
        self.folded.len()
    }

    pub fn is_folded(&self, header: u64) -> bool {
        self.folded.contains_key(&header)
    }

    /// The fold kind for `doc` (detected once).
    pub fn kind(&mut self, doc: &Document) -> FoldKind {
        *self.kind.get_or_insert_with(|| {
            let head = doc.bytes(0..doc.byte_len().min(64 << 10));
            FoldKind::detect(doc.path(), &head)
        })
    }

    /// Follows the edits made since the last call and rebuilds the
    /// projection if needed. Call once per frame before drawing.
    pub fn sync(&mut self, doc: &Document) {
        let v = doc.version();
        match self.seen {
            None => self.seen = Some(v),
            Some(s) if s != v => {
                let lines = doc.line_count().known;
                match doc.line_changes_since(s) {
                    Some(ds) => {
                        for d in &ds {
                            self.apply_delta(d);
                        }
                    }
                    None => self.clamp(lines),
                }
                self.seen = Some(v);
            }
            _ => {}
        }
        if let Some(f) = &mut self.filter {
            if f.poll() {
                // Results computed on an older version: edits since are
                // replayed on the part already published.
                self.dirty = true;
            }
        }
        // The narrowing is the document's (shared by every pane).
        let narrow = match doc.editable_range() {
            None => None,
            // Lines not indexed yet: what was shown so far.
            Some(_) => narrowed_lines(doc).or_else(|| self.narrow.clone()),
        };
        if narrow != self.narrow {
            self.narrow = narrow;
            self.dirty = true;
        }
        if self.dirty {
            self.rebuild(doc.line_count().known);
        }
    }

    fn apply_delta(&mut self, d: &LineDelta) {
        let structural = d.line != d.old_end || d.line != d.new_end;
        if !structural {
            return;
        }
        // Folds.
        let old = std::mem::take(&mut self.folded);
        for (h, e) in old {
            let Some(nh) = d.map_line(h) else { continue };
            // The end line merged away: the region ends where the edit's
            // text ends.
            let ne = d.map_line(e).unwrap_or(d.new_end);
            if ne > nh {
                self.folded.insert(nh, ne);
            }
        }
        // Filter result: removed lines go, inserted lines are shown. A
        // filter still running is numbered for the old text: it stops.
        if let Some(f) = &mut self.filter {
            if !f.done {
                f.cancel();
                self.notice = Some(
                    "El filtro se ha detenido porque el documento cambió; vuelve a filtrar".into(),
                );
            }
            let (at, removed, inserted) = if d.at_line_start {
                (d.line, d.old_end - d.line, d.new_end - d.line)
            } else {
                (d.line + 1, d.old_end - d.line, d.new_end - d.line)
            };
            if at <= f.visible.len() {
                f.visible.splice(at, removed, inserted, true);
            }
        }
        self.all = None;
        self.dirty = true;
    }

    /// After an unknown change: keep line numbers inside the document.
    fn clamp(&mut self, lines: u64) {
        let last = lines.saturating_sub(1);
        self.folded = std::mem::take(&mut self.folded)
            .into_iter()
            .filter(|&(h, _)| h < last)
            .map(|(h, e)| (h, e.min(last)))
            .collect();
        if let Some(f) = &mut self.filter {
            if f.visible.len() > lines && f.done {
                f.visible.truncate(lines);
            } else if f.visible.len() < lines && f.done {
                let n = lines - f.visible.len();
                f.visible.extend(n, true);
            }
        }
        self.all = None;
        self.dirty = true;
    }

    /// Rebuilds the projection from the layers.
    pub fn rebuild(&mut self, lines: u64) {
        self.dirty = false;
        if !self.is_active() {
            if !self.proj.is_identity() {
                self.proj.replace(Projection::identity());
            }
            return;
        }
        let (mut set, tail) = match &self.filter {
            Some(f) => {
                let mut s = f.visible.clone();
                if f.done && s.len() < lines {
                    s.extend(lines - s.len(), true);
                }
                (s, false)
            }
            None => (LineSet::new(lines, true), true),
        };
        let mut tail = tail;
        if let Some(n) = &self.narrow {
            if set.len() < lines {
                set.extend(lines - set.len(), tail);
            }
            set.set_range(0..n.start, false);
            let len = set.len();
            set.set_range(n.end..len, false);
            tail = false;
        }
        for (&h, &e) in &self.folded {
            if e + 1 > set.len() {
                let n = e + 1 - set.len();
                set.extend(n, tail);
            }
            set.set_range(h + 1..e + 1, false);
        }
        self.proj.replace(Projection::from_visible(set, tail));
    }

    // ------------------------------------------------------------------
    // Folding
    // ------------------------------------------------------------------

    /// Folds region `header..=end`.
    pub fn fold(&mut self, header: u64, end: u64) {
        if end > header {
            self.folded.insert(header, end);
            self.dirty = true;
        }
    }

    pub fn unfold(&mut self, header: u64) -> bool {
        let r = self.folded.remove(&header).is_some();
        self.dirty |= r;
        r
    }

    pub fn unfold_all(&mut self) -> usize {
        let n = self.folded.len();
        self.folded.clear();
        self.dirty |= n > 0;
        n
    }

    /// Folded region hiding `line`, outermost first.
    pub fn folds_hiding(&self, line: u64) -> Vec<u64> {
        self.folded
            .range(..line)
            .filter(|(&h, &e)| line > h && line <= e)
            .map(|(&h, _)| h)
            .collect()
    }

    /// Unfolds every region hiding `line`; true if any was.
    pub fn reveal(&mut self, line: u64) -> bool {
        let hs = self.folds_hiding(line);
        for h in &hs {
            self.folded.remove(h);
        }
        if !hs.is_empty() {
            self.dirty = true;
        }
        !hs.is_empty()
    }

    /// Folded headers (with their ends) in `lines`.
    pub fn folded_in(&self, lines: Range<u64>) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.folded.range(lines).map(|(&h, &e)| (h, e))
    }

    /// Every region, when known for this document version.
    pub fn all_regions(&self, doc: &Document) -> Option<&[FoldRange]> {
        self.all
            .as_ref()
            .filter(|(v, _)| *v == doc.version())
            .map(|(_, a)| a.as_slice())
    }

    pub fn set_all_regions(&mut self, version: u64, all: Vec<FoldRange>) {
        self.all = Some((version, all));
    }

    /// Computes every region on this thread for small documents.
    pub fn ensure_all_sync(&mut self, doc: &Document) -> bool {
        self.ensure_all_upto(doc, folding::SYNC_ALL)
    }

    /// Like [`LineView::ensure_all_sync`] for documents up to `limit` bytes.
    pub fn ensure_all_upto(&mut self, doc: &Document, limit: u64) -> bool {
        if self.all_regions(doc).is_some() {
            return true;
        }
        if doc.byte_len() > limit {
            return false;
        }
        let kind = self.kind(doc);
        let all = folding::all_regions(doc, kind);
        self.all = Some((doc.version(), all));
        true
    }

    /// Folds every region (`level` None) or those of one level.
    pub fn fold_regions(&mut self, level: Option<u16>) -> usize {
        let Some((_, all)) = &self.all else { return 0 };
        let mut n = 0;
        for r in all {
            if level.is_none_or(|l| r.level == l) {
                self.folded.insert(r.start, r.end);
                n += 1;
            }
        }
        self.dirty |= n > 0;
        n
    }

    pub fn set_filter(&mut self, f: Option<FilterJob>) {
        if let Some(old) = &mut self.filter {
            old.cancel();
        }
        self.filter = f;
        self.dirty = true;
    }
}

/// The lines of `doc`'s editable range (its narrowing): from the line of
/// its start to the line of its end, both included (an insertion at the end
/// of the last line, e.g. Enter, extends the range and shows the new line).
/// `None` when not narrowed or not indexed that far yet.
pub fn narrowed_lines(doc: &Document) -> Option<Range<u64>> {
    let r = doc.editable_range()?;
    let a = doc.line_of_offset(r.start)?;
    let b = doc.line_of_offset(r.end)?;
    Some(a..b.max(a) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_follow_edits_and_undo() {
        let mut doc = Document::from_text("a {\n  b\n  c\n}\nd {\n  e\n}\n");
        let mut v = LineView::default();
        v.sync(&doc);
        v.fold(4, 5);
        v.sync(&doc);
        assert!(!v.proj.is_visible(5));
        assert_eq!(v.proj.visible_lines(doc.line_count().known), 7);
        // Two lines inserted at the top: the fold moves down.
        doc.insert(0, "x\ny\n").unwrap();
        v.sync(&doc);
        assert!(v.is_folded(6));
        assert!(!v.proj.is_visible(7));
        assert!(v.proj.is_visible(5));
        doc.undo();
        v.sync(&doc);
        assert!(v.is_folded(4));
        assert!(!v.proj.is_visible(5));
        // Revealing a hidden line unfolds.
        assert!(v.reveal(5));
        v.sync(&doc);
        assert!(v.proj.is_identity());
    }

    /// A tab's document replaced by a shorter one (reopened as binary /
    /// text): folds and narrowing past its end are dropped, never kept.
    #[test]
    fn replaced_document_clamps_folds_and_narrowing() {
        let text: String = (0..200).map(|i| format!("l{i}\n")).collect();
        let mut doc = Document::from_text(&text);
        for _ in 0..30 {
            doc.insert(0, "x").unwrap();
        }
        let mut v = LineView::default();
        v.sync(&doc);
        v.fold(150, 180);
        let (s, e) = (
            doc.offset_of_line(100).unwrap(),
            doc.offset_of_line(190).unwrap(),
        );
        doc.set_editable_range(Some(s..e - 1));
        v.sync(&doc);
        assert_eq!(v.narrow, Some(100..190));
        doc.replace_with(Document::from_text("a\nb\nc\n"));
        v.sync(&doc);
        let lines = doc.line_count().known;
        assert!(v
            .folded_in(0..u64::MAX)
            .all(|(h, e)| h < lines && e < lines));
        assert!(v.narrow.is_none(), "a replaced document is not narrowed");
        assert!(v.proj.visible_lines(lines) <= lines);
    }

    #[test]
    fn fold_all_levels_and_narrow() {
        let mut doc = Document::from_text("a {\n  b {\n    c\n  }\n}\nz\n");
        let mut v = LineView::default();
        assert!(v.ensure_all_sync(&doc));
        assert_eq!(v.fold_regions(Some(2)), 1);
        v.sync(&doc);
        assert!(!v.proj.is_visible(2));
        assert!(v.proj.is_visible(1));
        v.fold_regions(None);
        v.sync(&doc);
        assert_eq!(v.proj.visible_lines(7), 4);
        v.unfold_all();
        // Lines 1 and 2 ("  b {", "    c").
        let (s, e) = (
            doc.offset_of_line(1).unwrap(),
            doc.line_range(2).unwrap().end,
        );
        doc.set_editable_range(Some(s..e));
        v.sync(&doc);
        assert_eq!(v.proj.line_of_row(0), Some(1));
        assert_eq!(v.proj.visible_lines(7), 2);
        assert!(!v.proj.is_visible(0));
        doc.set_editable_range(None);
        v.sync(&doc);
        assert!(v.proj.is_identity());
    }
}
