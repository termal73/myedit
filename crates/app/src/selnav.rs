//! Selection and cursor commands (0.7.0, EmEditor parity): select the word
//! or the line, selection modes driven by the cursor keys (F8 style),
//! dropping the first or last of several selections, carets at the start or
//! end of the selected lines, swapping the ends of a selection, inverting
//! it, logical home / end / up / down while word wrap is on, and the top /
//! bottom row of the window.
//!
//! Child module of `editor`: everything works on the selections and the
//! rows already known to the view (O(selections) or O(visible rows); line
//! ranges come from the line index, the text is never read whole).

use std::ops::Range;

use myedit_core::Document;

use super::multisel::{Sel, Selections, MAX_CURSORS};
use super::{Editor, EditorOutput};
use crate::scroll::{next_row, row_of_offset, step_rows};
use crate::text::{self, SegLayout};

/// A selection mode: while it is on, the cursor keys extend the selection
/// (EmEditor's F8 / Ctrl+Shift+F8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelMode {
    /// Normal (stream) selection.
    Stream,
    /// Column selection.
    Box,
}

impl SelMode {
    pub fn label(self) -> &'static str {
        match self {
            SelMode::Stream => "Modo de selección",
            SelMode::Box => "Modo de selección en columna",
        }
    }
}

/// Byte range of whole lines `first..=last` (terminator of `last`
/// included), if indexed.
fn lines_range(doc: &Document, first: u64, last: u64) -> Option<Range<u64>> {
    let a = doc.offset_of_line(first)?;
    let b = doc
        .offset_of_line(last + 1)
        .unwrap_or_else(|| doc.byte_len());
    Some(a..b)
}

/// First and last line touched by `s` (a selection ending at the start of
/// a line does not take that line).
fn sel_lines(doc: &Document, s: &Sel) -> Option<(u64, u64)> {
    let l0 = doc.line_of_offset(s.start())?;
    let mut l1 = doc.line_of_offset(s.end())?;
    if l1 > l0 && doc.offset_of_line(l1) == Some(s.end()) {
        l1 -= 1;
    }
    Some((l0, l1))
}

impl Editor {
    /// Replaces the selections (sorted and merged) and scrolls to the
    /// primary one; ends a column selection and the occurrence search.
    fn replace_sels(&mut self, doc: &mut Document, list: Vec<Sel>, primary: usize) {
        self.sels = Selections::from_vec(list, primary);
        self.boxsel = None;
        self.occ = None;
        self.reveal = true;
        doc.break_undo_coalescing();
    }

    /// The narrowed region, or the whole document.
    fn bounds(&self, doc: &Document) -> Range<u64> {
        self.narrowed_bytes(doc).unwrap_or(0..doc.byte_len())
    }

    /// "Seleccionar palabra": every selection becomes the word at its
    /// caret (a caret between words keeps its place).
    pub fn select_word(&mut self, doc: &mut Document) {
        let list = self
            .sels
            .as_slice()
            .iter()
            .map(|s| {
                let w = text::word_at(doc, s.head);
                if w.is_empty() {
                    *s
                } else {
                    Sel::new(w.start, w.end)
                }
            })
            .collect();
        let p = self.sels.primary_index();
        self.replace_sels(doc, list, p);
    }

    /// "Seleccionar línea": every selection grows to its whole lines
    /// (terminators included); one that already is whole lines takes the
    /// next line too, so repeating it selects line after line.
    pub fn select_line(&mut self, doc: &mut Document) {
        let b = self.bounds(doc);
        let list = self
            .sels
            .as_slice()
            .iter()
            .map(|s| {
                let Some((l0, l1)) = sel_lines(doc, s) else {
                    return *s;
                };
                let Some(mut r) = lines_range(doc, l0, l1) else {
                    return *s;
                };
                if !s.is_empty() && s.range() == r {
                    if let Some(more) = lines_range(doc, l0, l1 + 1) {
                        r = more;
                    }
                }
                Sel::new(r.start.max(b.start), r.end.min(b.end))
            })
            .collect();
        let p = self.sels.primary_index();
        self.replace_sels(doc, list, p);
    }

    /// Turns a selection mode on (or off when it is the one on). Returns
    /// the status message.
    pub fn toggle_sel_mode(&mut self, mode: SelMode) -> String {
        if self.sel_mode == Some(mode) {
            self.sel_mode = None;
            return format!("{}: desactivado", mode.label());
        }
        if mode == SelMode::Box && self.wrap_on {
            return super::multisel::NO_BOX_WITH_WRAP.into();
        }
        self.sel_mode = Some(mode);
        format!(
            "{}: las teclas del cursor amplían la selección (Esc para terminar)",
            mode.label()
        )
    }

    /// The selection mode that is on.
    pub fn sel_mode(&self) -> Option<SelMode> {
        self.sel_mode
    }

    /// Ends the selection mode; true if one was on.
    pub fn end_sel_mode(&mut self) -> bool {
        self.sel_mode.take().is_some()
    }

    /// "Quitar la primera / la última selección" (several selections): the
    /// topmost or bottommost one goes away.
    pub fn drop_edge_selection(
        &mut self,
        doc: &mut Document,
        last: bool,
    ) -> Result<(), &'static str> {
        let n = self.sels.len();
        if n < 2 {
            return Err("Solo hay una selección");
        }
        let gone = if last { n - 1 } else { 0 };
        let mut list = self.sels.as_slice().to_vec();
        list.remove(gone);
        let p = self.sels.primary_index();
        let primary = match p.cmp(&gone) {
            std::cmp::Ordering::Less => p,
            std::cmp::Ordering::Greater => p - 1,
            // The primary went away: the nearest one is primary now.
            std::cmp::Ordering::Equal => {
                if last {
                    list.len() - 1
                } else {
                    0
                }
            }
        };
        self.replace_sels(doc, list, primary);
        Ok(())
    }

    /// "Cursores al inicio / al final de las líneas seleccionadas": one
    /// caret at the start (or end) of every line the selections touch, up
    /// to [`MAX_CURSORS`]. Returns a message when capped.
    pub fn carets_at_line_edges(&mut self, doc: &mut Document, end: bool) -> Option<String> {
        let mut list: Vec<Sel> = Vec::new();
        let mut capped = false;
        'sels: for s in self.sels.as_slice() {
            let Some((l0, l1)) = sel_lines(doc, s) else {
                continue;
            };
            for line in l0..=l1 {
                if list.len() >= MAX_CURSORS {
                    capped = true;
                    break 'sels;
                }
                if let Some(r) = doc.line_range(line) {
                    list.push(Sel::caret(if end { r.end } else { r.start }));
                }
            }
        }
        if list.is_empty() {
            return Some("Las líneas seleccionadas aún se están indexando".into());
        }
        let n = list.len();
        self.replace_sels(doc, list, 0);
        capped.then(|| {
            format!(
                "Se han creado {} cursores (el máximo); el resto de líneas quedan sin cursor",
                crate::format::num(n as u64)
            )
        })
    }

    /// "Intercambiar los extremos de la selección": the caret goes to the
    /// other end of every selection.
    pub fn swap_selection_ends(&mut self, doc: &mut Document) -> Result<(), &'static str> {
        if self.selected_bytes() == 0 {
            return Err("No hay nada seleccionado");
        }
        for s in self.sels.iter_mut() {
            std::mem::swap(&mut s.anchor, &mut s.head);
            s.px = None;
        }
        self.boxsel = None;
        self.reveal = true;
        doc.break_undo_coalescing();
        Ok(())
    }

    /// "Invertir la selección": selects everything that was not selected
    /// (inside the narrowed region when narrowed). With nothing selected,
    /// selects everything.
    pub fn invert_selection(&mut self, doc: &mut Document) -> Result<(), &'static str> {
        let b = self.bounds(doc);
        let ranges: Vec<Range<u64>> = self
            .sels
            .as_slice()
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| s.range())
            .collect();
        let gaps = invert_ranges(&ranges, b.clone());
        if ranges.is_empty() {
            self.replace_sels(doc, vec![Sel::new(b.start, b.end)], 0);
            return Ok(());
        }
        if gaps.is_empty() {
            return Err("La selección ya lo abarca todo");
        }
        let list = gaps.into_iter().map(|r| Sel::new(r.start, r.end)).collect();
        self.replace_sels(doc, list, 0);
        Ok(())
    }

    /// Logical Home (smart: first non-blank, then column 0) of the whole
    /// line, ignoring word wrap.
    pub fn logical_home(&mut self, doc: &mut Document, extend: bool) {
        self.home(doc, extend, None);
    }

    /// Logical End: the end of the whole line, ignoring word wrap.
    pub fn logical_end(&mut self, doc: &mut Document, extend: bool) {
        self.end(doc, extend, None);
    }

    /// Logical line up / down: by whole lines, ignoring word wrap.
    pub fn logical_line(&mut self, doc: &mut Document, n: i64, extend: bool) {
        let lines = doc.line_count().known.max(1);
        self.move_vertical(doc, n, extend, lines, None);
    }

    /// The caret to the first (or last) fully visible row of the window,
    /// at the same column (one selection; the anchor stays with `extend`).
    pub fn window_edge(&mut self, doc: &mut Document, bottom: bool, extend: bool) {
        let wrap = self.wrap_cols;
        let lines = doc.line_count().known.max(1);
        let proj = &self.lines.proj;
        let mut top = self.top;
        if self.top_px > 0.0 {
            top = next_row(doc, proj, top, lines, wrap).unwrap_or(top);
        }
        let target = if bottom {
            let rows = self.page_rows.max(1) as i64 - 1 - i64::from(self.top_px > 0.0);
            step_rows(doc, proj, top, rows.max(0), lines, wrap)
        } else {
            top
        };
        let head = self.caret();
        let x = row_of_offset(doc, proj, head, wrap)
            .and_then(|cur| {
                SegLayout::build(doc, cur.line, cur.seg, wrap).map(|l| {
                    self.sels
                        .primary()
                        .px
                        .unwrap_or(l.x_in_row(cur.sub, head) as f32)
                })
            })
            .unwrap_or(0.0);
        let Some(off) = SegLayout::build(doc, target.line, target.seg, wrap)
            .map(|l| l.offset_at_x(target.sub, x))
        else {
            return;
        };
        let anchor = if extend { self.anchor() } else { off };
        let mut s = Sel::new(anchor, off);
        s.px = Some(x);
        self.set_single(s);
        self.reveal = true;
        doc.break_undo_coalescing();
    }

    /// Cursor keys while a selection mode is on: column mode extends the
    /// column selection; true if the key was handled here.
    pub(super) fn sel_mode_key(
        &mut self,
        doc: &mut Document,
        key: eframe::egui::Key,
        out: &mut EditorOutput,
    ) -> bool {
        use eframe::egui::Key;
        if self.sel_mode != Some(SelMode::Box) {
            return false;
        }
        let (dl, dc) = match key {
            Key::ArrowUp => (-1, 0),
            Key::ArrowDown => (1, 0),
            Key::ArrowLeft => (0, -1),
            Key::ArrowRight => (0, 1),
            _ => return false,
        };
        self.box_extend(doc, dl, dc, out);
        true
    }
}

/// The parts of `bounds` not covered by `ranges` (sorted, non-overlapping).
pub fn invert_ranges(ranges: &[Range<u64>], bounds: Range<u64>) -> Vec<Range<u64>> {
    let mut out = Vec::new();
    let mut cur = bounds.start;
    for r in ranges {
        let (s, e) = (r.start.max(bounds.start), r.end.min(bounds.end));
        if s > cur {
            out.push(cur..s);
        }
        cur = cur.max(e);
    }
    if cur < bounds.end {
        out.push(cur..bounds.end);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed_with(doc: &mut Document, sels: &[(u64, u64)], primary: usize) -> Editor {
        let mut ed = Editor::default();
        let list: Vec<Range<u64>> = sels.iter().map(|&(a, h)| a..h).collect();
        ed.set_selection_ranges(doc, &list, primary);
        ed
    }

    fn ranges(ed: &Editor) -> Vec<(u64, u64)> {
        ed.selection_ranges()
            .0
            .iter()
            .map(|r| (r.start, r.end))
            .collect()
    }

    #[test]
    fn select_word_and_line() {
        let mut doc = Document::from_text("uno dos\ntres cuatro\ncinco\n");
        let mut ed = ed_with(&mut doc, &[(5, 5), (14, 14)], 0);
        ed.select_word(&mut doc);
        assert_eq!(ranges(&ed), [(4, 7), (13, 19)]);
        let mut ed = ed_with(&mut doc, &[(2, 2)], 0);
        ed.select_line(&mut doc);
        assert_eq!(ranges(&ed), [(0, 8)]);
        ed.select_line(&mut doc);
        assert_eq!(ranges(&ed), [(0, 20)], "repeating takes the next line");
        // A selection ending at a line start keeps to its lines.
        let mut ed = ed_with(&mut doc, &[(9, 20)], 0);
        ed.select_line(&mut doc);
        assert_eq!(ranges(&ed), [(8, 20)]);
    }

    #[test]
    fn drop_first_and_last_selection() {
        let mut doc = Document::from_text("a\nb\nc\nd\n");
        let mut ed = ed_with(&mut doc, &[(0, 1), (2, 3), (4, 5)], 2);
        ed.drop_edge_selection(&mut doc, false).unwrap();
        assert_eq!(ranges(&ed), [(2, 3), (4, 5)]);
        assert_eq!(ed.caret(), 5, "primary kept");
        ed.drop_edge_selection(&mut doc, true).unwrap();
        assert_eq!(ranges(&ed), [(2, 3)]);
        assert!(ed.drop_edge_selection(&mut doc, true).is_err());
    }

    #[test]
    fn carets_at_starts_and_ends_of_selected_lines() {
        let mut doc = Document::from_text("ab\ncde\nf\ngh\n");
        let mut ed = ed_with(&mut doc, &[(1, 9)], 0);
        assert!(ed.carets_at_line_edges(&mut doc, false).is_none());
        assert_eq!(ranges(&ed), [(0, 0), (3, 3), (7, 7)]);
        let mut ed = ed_with(&mut doc, &[(1, 8)], 0);
        ed.carets_at_line_edges(&mut doc, true);
        assert_eq!(ranges(&ed), [(2, 2), (6, 6), (8, 8)]);
        assert_eq!(ed.selection_count(), 3);
    }

    #[test]
    fn swap_and_invert() {
        let mut doc = Document::from_text("0123456789");
        let mut ed = ed_with(&mut doc, &[(2, 4)], 0);
        ed.swap_selection_ends(&mut doc).unwrap();
        assert_eq!(ed.selection_ranges().0, vec![Range { start: 4, end: 2 }]);
        assert_eq!(ed.caret(), 2);
        let mut ed = ed_with(&mut doc, &[(2, 4), (6, 7)], 0);
        ed.invert_selection(&mut doc).unwrap();
        assert_eq!(ranges(&ed), [(0, 2), (4, 6), (7, 10)]);
        ed.invert_selection(&mut doc).unwrap();
        assert_eq!(ranges(&ed), [(2, 4), (6, 7)], "inverting twice");
        let mut ed = ed_with(&mut doc, &[(3, 3)], 0);
        ed.invert_selection(&mut doc).unwrap();
        assert_eq!(ranges(&ed), [(0, 10)], "nothing selected: everything");
        let mut ed = ed_with(&mut doc, &[(0, 10)], 0);
        assert!(ed.invert_selection(&mut doc).is_err());
        assert!(Editor::default().swap_selection_ends(&mut doc).is_err());
        assert_eq!(
            invert_ranges(std::slice::from_ref(&(0..3)), 0..3),
            Vec::<Range<u64>>::new()
        );
        assert_eq!(invert_ranges(&[], 2..5), vec![2..5]);
    }

    #[test]
    fn logical_moves_ignore_wrap() {
        // One long line wrapped at 10 columns, then a short one.
        let long = "abcdefghij".repeat(3);
        let mut doc = Document::from_text(&format!("  {long}\nzz\n"));
        let mut ed = ed_with(&mut doc, &[(15, 15)], 0);
        ed.wrap_cols = Some(10);
        ed.logical_end(&mut doc, false);
        assert_eq!(ed.caret(), 32, "end of the whole line");
        ed.logical_home(&mut doc, true);
        assert_eq!(ed.caret(), 2, "smart home: first non-blank");
        assert_eq!(ed.anchor(), 32);
        ed.logical_line(&mut doc, 1, false);
        assert_eq!(doc.line_of_offset(ed.caret()), Some(1), "next whole line");
        ed.logical_line(&mut doc, -1, false);
        assert_eq!(doc.line_of_offset(ed.caret()), Some(0));
    }

    #[test]
    fn window_top_and_bottom() {
        let text: String = (0..100).map(|i| format!("línea {i:03}\n")).collect();
        let mut doc = Document::from_text(&text);
        let mut ed = ed_with(&mut doc, &[(0, 0)], 0);
        ed.page_rows = 10;
        ed.set_scroll_pos(20, 0.0);
        let line = |ed: &Editor, doc: &Document| doc.line_of_offset(ed.caret()).unwrap();
        ed.window_edge(&mut doc, false, false);
        assert_eq!(line(&ed, &doc), 20);
        ed.window_edge(&mut doc, true, true);
        assert_eq!(line(&ed, &doc), 29);
        assert_eq!(doc.line_of_offset(ed.anchor()), Some(20), "extended");
    }

    #[test]
    fn selection_modes_toggle() {
        let mut ed = Editor::default();
        assert!(ed.toggle_sel_mode(SelMode::Stream).contains("amplían"));
        assert_eq!(ed.sel_mode(), Some(SelMode::Stream));
        ed.toggle_sel_mode(SelMode::Box);
        assert_eq!(ed.sel_mode(), Some(SelMode::Box));
        ed.toggle_sel_mode(SelMode::Box);
        assert_eq!(ed.sel_mode(), None);
        ed.wrap_on = true;
        ed.toggle_sel_mode(SelMode::Box);
        assert_eq!(ed.sel_mode(), None, "no column mode with word wrap");
        ed.toggle_sel_mode(SelMode::Stream);
        assert!(ed.end_sel_mode());
        assert!(!ed.end_sel_mode());
    }
}
