//! Editor hooks used by code intelligence (`crate::code`): decorations
//! (diagnostic squiggles, snippet placeholders) painted with the text, the
//! caret and hover positions on screen for popups, and edits applied as one
//! undo step with explicit selections afterwards (completion, snippets,
//! formatting, rename).
//!
//! Child module of `editor`, so the view keeps a single small field
//! ([`CodeView`]) and two calls in `show` / `paint`.

use std::ops::Range;

use eframe::egui::{pos2, vec2, Color32, Painter, Pos2, Rect, Stroke};
use myedit_core::Document;

use super::multisel::{Sel, Selections};
use super::{edit_error_text, Editor, EditorOutput, VisRow};
use crate::text::SegLayout;

/// What a decoration marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoKind {
    Error,
    Warning,
    Info,
    Hint,
    /// A snippet tab stop waiting to be filled.
    Placeholder,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Decoration {
    pub range: Range<u64>,
    pub kind: DecoKind,
}

/// Per-editor state of the hooks.
#[derive(Default)]
pub struct CodeView {
    /// Sorted by start.
    decorations: Vec<Decoration>,
    caret_rect: Option<Rect>,
    hover: Option<(u64, Pos2)>,
    text_rect: Option<Rect>,
}

/// Where `off` ends up after `edits` (sorted, non-overlapping) are applied:
/// offsets inside a replaced range go to the end of its new text.
pub fn map_offset(edits: &[(Range<u64>, String)], off: u64) -> u64 {
    let mut delta: i64 = 0;
    for (r, t) in edits {
        if r.end <= off && !(r.is_empty() && r.start == off) {
            delta += t.len() as i64 - (r.end - r.start) as i64;
        } else if r.start < off {
            return (r.start as i64 + delta) as u64 + t.len() as u64;
        } else {
            break;
        }
    }
    (off as i64 + delta).max(0) as u64
}

/// Sorts `edits` and checks that they do not overlap.
pub fn normalize_edits(mut edits: Vec<(Range<u64>, String)>) -> Option<Vec<(Range<u64>, String)>> {
    edits.sort_by_key(|e| (e.0.start, e.0.end));
    for w in edits.windows(2) {
        if w[1].0.start < w[0].0.end {
            return None;
        }
    }
    Some(edits)
}

impl Editor {
    /// Replaces the decorations (diagnostics, placeholders) of this view.
    pub fn set_decorations(&mut self, mut d: Vec<Decoration>) {
        d.sort_by_key(|x| (x.range.start, x.range.end));
        self.code.decorations = d;
    }

    pub fn decorations(&self) -> &[Decoration] {
        &self.code.decorations
    }

    /// Screen rectangle of the primary caret (last frame), for popups.
    pub fn caret_screen_rect(&self) -> Option<Rect> {
        self.code.caret_rect
    }

    /// Document offset under the mouse pointer and the pointer position,
    /// when it is over the text (last frame).
    pub fn hovered_offset(&self) -> Option<(u64, Pos2)> {
        self.code.hover
    }

    /// Carets (heads) of every selection, sorted, and the primary index.
    pub fn carets(&self) -> (Vec<u64>, usize) {
        let s = self.sels.as_slice().iter().map(|s| s.head).collect();
        (s, self.sels.primary_index())
    }

    /// Applies `edits` (any order, non-overlapping) as one undo step and
    /// then selects `select` (`anchor..head` each, offsets after the
    /// edits; empty keeps the carets where the edits move them).
    pub fn apply_code_edits(
        &mut self,
        doc: &mut Document,
        edits: Vec<(Range<u64>, String)>,
        select: Option<(Vec<Range<u64>>, usize)>,
        out: &mut EditorOutput,
    ) -> bool {
        if self.blocked(out) {
            return false;
        }
        let Some(edits) = normalize_edits(edits) else {
            out.message = Some("Las ediciones se solapan; no se han aplicado".into());
            return false;
        };
        if edits.is_empty() {
            return false;
        }
        let len = doc.byte_len();
        if edits.iter().any(|(r, _)| {
            r.end > len || !doc.is_char_boundary(r.start) || !doc.is_char_boundary(r.end)
        }) {
            out.message =
                Some("Las ediciones no coinciden con el documento; no se han aplicado".into());
            return false;
        }
        let (primary_off, primary_anchor) = (self.caret(), self.anchor());
        doc.break_undo_coalescing();
        let res = doc.apply_edits(&edits);
        doc.break_undo_coalescing();
        if let Err(e) = res {
            out.message = Some(edit_error_text(e));
            return false;
        }
        match select {
            Some((list, primary)) if !list.is_empty() => {
                let len = doc.byte_len();
                let sels = list
                    .iter()
                    .map(|r| Sel::new(r.start.min(len), r.end.min(len)))
                    .collect();
                self.sels = Selections::from_vec(sels, primary);
            }
            _ => {
                let h = map_offset(&edits, primary_off);
                let a = map_offset(&edits, primary_anchor);
                let others: Vec<Sel> = self
                    .sels
                    .as_slice()
                    .iter()
                    .map(|s| Sel::new(map_offset(&edits, s.anchor), map_offset(&edits, s.head)))
                    .collect();
                let p = self.sels.primary_index();
                self.sels = Selections::from_vec(others, p);
                if self.sels.len() == 1 {
                    self.sels = Selections::single(Sel::new(a, h));
                }
            }
        }
        self.sels.clamp(doc.byte_len());
        self.boxsel = None;
        self.occ = None;
        self.reveal = true;
        out.edited = true;
        true
    }

    /// Called by `show` once the final rows are known.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_code_view(
        &mut self,
        doc: &Document,
        rows: &[VisRow],
        layouts: &[SegLayout],
        text: Rect,
        row_h: f32,
        char_w: f32,
        pointer: Option<Pos2>,
    ) {
        self.code.text_rect = Some(text);
        self.code.caret_rect = self.caret_rect(rows, layouts, text, row_h, char_w);
        self.code.hover = pointer.filter(|p| text.contains(*p)).and_then(|p| {
            let last = rows.last()?;
            if p.y > last.y + row_h {
                return None;
            }
            Some((self.hit(doc, rows, layouts, p, text, row_h, char_w), p))
        });
    }

    /// Paints the decorations that touch the row `rs..re`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_decorations(
        &self,
        p: &Painter,
        dark: bool,
        rs: u64,
        re: u64,
        col_x: &dyn Fn(u64) -> f32,
        char_w: f32,
        y: f32,
        row_h: f32,
    ) {
        let d = &self.code.decorations;
        if d.is_empty() {
            return;
        }
        let first = d.partition_point(|x| x.range.end < rs);
        for x in &d[first..] {
            if x.range.start > re {
                break;
            }
            if x.range.end < rs {
                continue;
            }
            let a = col_x(x.range.start.max(rs));
            let mut b = col_x(x.range.end.min(re));
            if b - a < char_w * 0.5 {
                // Empty or zero-width ranges still get a visible mark.
                b = a + char_w.max(4.0);
            }
            match x.kind {
                DecoKind::Placeholder => {
                    let c = if dark {
                        Color32::from_rgba_unmultiplied(120, 170, 255, 160)
                    } else {
                        Color32::from_rgba_unmultiplied(40, 90, 200, 160)
                    };
                    p.rect_stroke(
                        Rect::from_min_max(pos2(a - 1.0, y), pos2(b + 1.0, y + row_h)),
                        2.0,
                        Stroke::new(1.0, c),
                        eframe::egui::StrokeKind::Inside,
                    );
                }
                kind => {
                    let c = match (kind, dark) {
                        (DecoKind::Error, true) => Color32::from_rgb(240, 90, 90),
                        (DecoKind::Error, false) => Color32::from_rgb(210, 30, 30),
                        (DecoKind::Warning, true) => Color32::from_rgb(230, 190, 60),
                        (DecoKind::Warning, false) => Color32::from_rgb(190, 130, 0),
                        (DecoKind::Info, true) => Color32::from_rgb(100, 170, 255),
                        (DecoKind::Info, false) => Color32::from_rgb(30, 100, 210),
                        _ => Color32::from_gray(140),
                    };
                    if kind == DecoKind::Hint {
                        // Dotted underline.
                        let mut x0 = a;
                        while x0 < b {
                            p.rect_filled(
                                Rect::from_min_size(pos2(x0, y + row_h - 2.0), vec2(1.5, 1.5)),
                                0.0,
                                c,
                            );
                            x0 += 3.0;
                        }
                        continue;
                    }
                    // Squiggle.
                    let base = y + row_h - 1.5;
                    let step = 2.0;
                    let mut pts = Vec::new();
                    let mut x0 = a;
                    let mut up = true;
                    while x0 <= b {
                        pts.push(pos2(x0, if up { base - 2.0 } else { base }));
                        up = !up;
                        x0 += step;
                    }
                    if pts.len() >= 2 {
                        p.line(pts, Stroke::new(1.0, c));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(a: u64, b: u64, t: &str) -> (Range<u64>, String) {
        (a..b, t.to_string())
    }

    #[test]
    fn offsets_follow_edits() {
        let edits = vec![e(2, 4, "xyz"), e(10, 10, "--"), e(20, 25, "")];
        assert_eq!(map_offset(&edits, 0), 0);
        assert_eq!(map_offset(&edits, 2), 2);
        assert_eq!(map_offset(&edits, 3), 5, "inside a replaced range");
        assert_eq!(map_offset(&edits, 4), 5);
        assert_eq!(
            map_offset(&edits, 10),
            11,
            "an insertion at the offset stays after it"
        );
        assert_eq!(map_offset(&edits, 11), 14);
        assert_eq!(map_offset(&edits, 30), 28);
        assert!(normalize_edits(vec![e(5, 9, "a"), e(1, 2, "b")]).is_some());
        assert!(normalize_edits(vec![e(1, 5, "a"), e(4, 6, "b")]).is_none());
    }

    #[test]
    fn code_edits_are_one_undo_step_and_select() {
        let mut doc = Document::from_text("uno dos tres");
        let mut ed = Editor::default();
        ed.set_caret(&mut doc, 4, false);
        let mut out = EditorOutput::default();
        assert!(ed.apply_code_edits(
            &mut doc,
            vec![e(8, 12, "TRES"), e(0, 3, "UNO")],
            Some((vec![0..3, 8..12], 1)),
            &mut out
        ));
        assert!(out.edited);
        assert_eq!(doc.text(0..doc.byte_len()), "UNO dos TRES");
        assert_eq!(ed.selection_ranges(), (vec![0..3, 8..12], 1));
        doc.undo();
        assert_eq!(doc.text(0..doc.byte_len()), "uno dos tres");
        // Without explicit selections the caret follows the text.
        let mut ed = Editor::default();
        ed.set_caret(&mut doc, 6, false);
        ed.apply_code_edits(&mut doc, vec![e(0, 0, "¡")], None, &mut out);
        assert_eq!(ed.caret(), 8);
        // Overlaps are refused.
        let mut out = EditorOutput::default();
        assert!(!ed.apply_code_edits(&mut doc, vec![e(0, 4, "a"), e(2, 5, "b")], None, &mut out));
        assert!(out.message.is_some());
    }
}
