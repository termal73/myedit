//! "Resultados de búsqueda": the bottom panel listing every match of a
//! "Buscar todas" while it is being found. The list is virtualised (only the
//! visible rows are built, previews are fetched lazily for them) and has its
//! own scrollbar mapped on u64 row indices, so tens of millions of results
//! scroll smoothly.

use std::collections::HashMap;
use std::ops::Range;
use std::time::Instant;

use eframe::egui::{
    self, pos2, text::LayoutJob, vec2, Align, Align2, Button, Color32, EventFilter, FontId, Id,
    Key, Layout, Rect, RichText, Sense, Stroke, TextFormat, Ui,
};
use myedit_core::{Document, FindAll, Preview};

use crate::find::Search;
use crate::format;

/// Highlights painted at most in the visible part of the editor.
pub const MAX_VISIBLE_HIGHLIGHTS: usize = 4000;
const SCROLLBAR_W: f32 = 12.0;
const PREVIEW_CACHE: usize = 4096;

/// What the panel asks the application to do.
pub enum ResultsAction {
    /// Select this range in the editor (and scroll to it).
    Jump(Range<u64>),
    /// Run the same search again (results are out of date).
    Rerun(Search),
    /// Drop the results (and their highlights).
    Clear,
    /// Hide the panel.
    Hide,
}

/// The results of one "Buscar todas" of a tab.
pub struct SearchResults {
    pub fa: FindAll,
    pub search: Search,
    /// The document changed since: offsets may be wrong.
    pub stale: bool,
    pub selected: Option<u64>,
    started: Instant,
    /// First visible row.
    top: u64,
    /// Sub-row wheel scrolling remainder.
    scroll_rem: f32,
    /// Keep the selected row visible on the next frame.
    reveal: bool,
    previews: HashMap<u64, Preview>,
    bar_grab: Option<f32>,
}

impl SearchResults {
    pub fn new(fa: FindAll, search: Search) -> SearchResults {
        SearchResults {
            fa,
            search,
            stale: false,
            selected: None,
            started: Instant::now(),
            top: 0,
            scroll_rem: 0.0,
            reveal: false,
            previews: HashMap::new(),
            bar_grab: None,
        }
    }

    /// Up to [`MAX_VISIBLE_HIGHLIGHTS`] match ranges in the visible part of
    /// the editor (none when stale: the offsets no longer apply).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn visible_highlights(&self, doc: &Document, top: (u64, u64, usize)) -> Vec<Range<u64>> {
        if self.stale {
            return Vec::new();
        }
        let (line, seg, page) = top;
        let len = doc.byte_len();
        let Some(ls) = doc.offset_of_line(line) else {
            return Vec::new();
        };
        let start = ls
            .saturating_add(seg.saturating_mul(myedit_core::DISPLAY_SEGMENT_BYTES))
            .min(len);
        let end = doc
            .offset_of_line(line + page as u64 + 2)
            .unwrap_or(len)
            .max(start);
        self.fa.ranges_in(
            start.saturating_sub(1)..end.saturating_add(1),
            MAX_VISIBLE_HIGHLIGHTS,
        )
    }

    /// Index of the result to go to with F8 (`forward`) / Shift+F8 from the
    /// selected result, or from the caret when none is selected.
    pub fn step(&mut self, caret: u64, forward: bool) -> Option<Range<u64>> {
        let n = self.fa.len();
        if n == 0 {
            return None;
        }
        let i = match (self.selected, forward) {
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
            (None, true) => self.fa.index_at_or_after(caret.saturating_add(1)) % n,
            (None, false) => (self.fa.index_at_or_after(caret) + n - 1) % n,
        };
        self.select(i)
    }

    /// Whether [`SearchResults::step`] from `caret` would go around the
    /// document end (to continue in another tab instead).
    pub fn would_wrap(&self, caret: u64, forward: bool) -> bool {
        let n = self.fa.len();
        if n == 0 {
            return true;
        }
        match (self.selected, forward) {
            (Some(i), true) => i + 1 == n,
            (Some(i), false) => i == 0,
            (None, true) => self.fa.index_at_or_after(caret.saturating_add(1)) >= n,
            (None, false) => self.fa.index_at_or_after(caret) == 0,
        }
    }

    /// Selects the first (or last) result.
    pub fn select_edge(&mut self, last: bool) -> Option<Range<u64>> {
        let n = self.fa.len();
        if n == 0 {
            return None;
        }
        self.select(if last { n - 1 } else { 0 })
    }

    fn select(&mut self, i: u64) -> Option<Range<u64>> {
        let h = self.fa.hit(i)?;
        self.selected = Some(i);
        self.reveal = true;
        Some(h.range())
    }

    fn preview(&mut self, i: u64) -> Option<Preview> {
        if let Some(p) = self.previews.get(&i) {
            return Some(p.clone());
        }
        let p = self.fa.preview(i)?;
        if self.previews.len() >= PREVIEW_CACHE {
            self.previews.clear();
        }
        self.previews.insert(i, p.clone());
        Some(p)
    }

    /// Short summary for the find bar.
    pub fn summary(&self) -> String {
        let n = format::num(self.fa.found());
        if self.fa.is_finished() {
            format!("{n} coincidencias")
        } else {
            format!("{:.0} % — {n} coincidencias", self.fa.progress() * 100.0)
        }
    }

    fn speed_text(&self) -> String {
        let secs = self
            .fa
            .elapsed()
            .map_or_else(|| self.started.elapsed().as_secs_f64(), |d| d.as_secs_f64())
            .max(1e-3);
        let gbs = self.fa.bytes_scanned() as f64 / secs / 1e9;
        format!("{gbs:.1} GB/s · {secs:.2} s")
    }

    /// Draws the panel contents.
    pub fn show(&mut self, ui: &mut Ui) -> Option<ResultsAction> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Resultados de búsqueda").strong());
            ui.label(RichText::new(format!("«{}»", clip(&self.search.query, 60))).monospace());
            let fa = &self.fa;
            let found = fa.found();
            if fa.is_finished() {
                let what = if fa.is_cancelled() { "Cancelada" } else { "Terminada" };
                ui.label(format!("{} coincidencias · {what} · {}", format::num(found), self.speed_text()));
            } else {
                ui.add(egui::ProgressBar::new(fa.progress()).desired_width(140.0).show_percentage());
                ui.label(format!("{} coincidencias · {}", format::num(found), self.speed_text()));
                if ui.button("Cancelar").clicked() {
                    fa.cancel();
                }
            }
            if fa.is_truncated() {
                ui.label(RichText::new(format!("(se guardan las primeras {})", format::num(fa.limit()))).weak())
                    .on_hover_text("Se siguen contando todas, pero solo se listan y resaltan las primeras para no agotar la memoria.");
            }
            if self.stale {
                ui.label(RichText::new("Desactualizada: el documento ha cambiado").color(Color32::from_rgb(220, 150, 0)));
                if ui.button("Volver a buscar").clicked() {
                    action = Some(ResultsAction::Rerun(self.search.clone()));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(Button::new("×").frame(false)).on_hover_text("Ocultar el panel (Ver → Resultados de búsqueda)").clicked() {
                    action = Some(ResultsAction::Hide);
                }
                if ui.button("Limpiar").on_hover_text("Borra los resultados y los resaltados").clicked() {
                    action = Some(ResultsAction::Clear);
                }
            });
        });
        ui.separator();
        if let Some(a) = self.list(ui) {
            action = Some(a);
        }
        action
    }

    fn list(&mut self, ui: &mut Ui) -> Option<ResultsAction> {
        let id = Id::unique("myedit-results-list");
        let font = FontId::monospace(ui.style().text_styles[&egui::TextStyle::Monospace].size);
        let row_h = ui.fonts_mut(|f| f.row_height(&font)) + 4.0;
        let (rect, resp) =
            ui.allocate_exact_size(ui.available_size().max(vec2(50.0, row_h)), Sense::click());
        let n = self.fa.len();
        let rows = ((rect.height() / row_h).floor() as u64).max(1);
        let max_top = n.saturating_sub(rows);
        let mut action = None;

        // Keyboard.
        if resp.clicked() {
            resp.request_focus();
        }
        if resp.has_focus() {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    resp.id,
                    EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        tab: false,
                        escape: false,
                    },
                )
            });
            let (mut delta, mut enter) = (0i64, false);
            ui.input(|i| {
                for (k, d) in [
                    (Key::ArrowDown, 1),
                    (Key::ArrowUp, -1),
                    (Key::PageDown, rows as i64 - 1),
                    (Key::PageUp, -(rows as i64 - 1)),
                ] {
                    if i.key_pressed(k) {
                        delta += d;
                    }
                }
                if i.key_pressed(Key::Home) {
                    delta = i64::MIN / 2;
                }
                if i.key_pressed(Key::End) {
                    delta = i64::MAX / 2;
                }
                enter = i.key_pressed(Key::Enter);
            });
            if delta != 0 && n > 0 {
                let cur = self.selected.unwrap_or(self.top) as i64;
                let i = cur.saturating_add(delta).clamp(0, n as i64 - 1) as u64;
                if let Some(r) = self.select(i) {
                    action = Some(ResultsAction::Jump(r));
                }
            }
            if enter {
                if let Some(r) = self.selected.and_then(|i| self.fa.hit(i)) {
                    action = Some(ResultsAction::Jump(r.range()));
                }
            }
        }

        // Wheel.
        if ui.rect_contains_pointer(rect) {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy != 0.0 {
                self.scroll_rem -= dy / row_h;
                let whole = self.scroll_rem.trunc();
                self.scroll_rem -= whole;
                self.top = (self.top as i64 + whole as i64).clamp(0, max_top as i64) as u64;
            }
        }
        if std::mem::take(&mut self.reveal) {
            if let Some(s) = self.selected {
                if s < self.top {
                    self.top = s;
                } else if s >= self.top + rows {
                    self.top = s + 1 - rows;
                }
            }
        }
        self.top = self.top.min(max_top);

        // Scrollbar (u64 rows ↔ f64 fraction).
        let bar = Rect::from_min_max(pos2(rect.right() - SCROLLBAR_W, rect.top()), rect.max);
        let list = Rect::from_min_max(rect.min, pos2(bar.left() - 2.0, rect.bottom()));
        if n > rows {
            let bresp = ui.interact(bar, id.with("bar"), Sense::click_and_drag());
            let frac = rows as f64 / n as f64;
            let thumb_h = ((frac * bar.height() as f64) as f32).clamp(20.0, bar.height());
            let span = (bar.height() - thumb_h).max(1.0);
            let pos = self.top as f64 / max_top.max(1) as f64;
            let thumb = Rect::from_min_size(
                pos2(bar.left(), bar.top() + pos as f32 * span),
                vec2(SCROLLBAR_W, thumb_h),
            );
            if let Some(p) = bresp.interact_pointer_pos() {
                let grab = *self.bar_grab.get_or_insert(if thumb.contains(p) {
                    p.y - thumb.top()
                } else {
                    thumb_h / 2.0
                });
                let f = ((p.y - grab - bar.top()) / span).clamp(0.0, 1.0) as f64;
                self.top = (f * max_top as f64).round() as u64;
            } else {
                self.bar_grab = None;
            }
            let vis = ui.visuals();
            ui.painter().rect_filled(bar, 3.0, vis.extreme_bg_color);
            let col = if bresp.dragged() || bresp.hovered() {
                vis.widgets.hovered.bg_fill
            } else {
                vis.widgets.inactive.bg_fill
            };
            ui.painter().rect_filled(thumb.shrink(1.0), 3.0, col);
        }

        // Rows.
        let painter = ui.painter_at(list);
        let vis = ui.visuals().clone();
        if n == 0 {
            let msg = if self.fa.is_finished() {
                "No se ha encontrado"
            } else {
                "Buscando…"
            };
            painter.text(
                list.min + vec2(8.0, 4.0),
                Align2::LEFT_TOP,
                msg,
                font.clone(),
                vis.weak_text_color(),
            );
            return action;
        }
        let hits = self.fa.hits(self.top..(self.top + rows + 1).min(n));
        let max_line = hits.last().map_or(1, |h| h.line + 1);
        let gutter = (format::num(max_line).chars().count() as f32 + 1.0)
            * ui.fonts_mut(|f| f.glyph_width(&font, '0'))
            + 8.0;
        let hl_bg = if vis.dark_mode {
            Color32::from_rgba_unmultiplied(255, 170, 0, 90)
        } else {
            Color32::from_rgba_unmultiplied(255, 190, 0, 140)
        };
        let hover = ui
            .input(|i| i.pointer.hover_pos())
            .filter(|p| list.contains(*p));
        let clicked = resp.clicked() || resp.double_clicked();
        let text_col = if self.stale {
            vis.weak_text_color()
        } else {
            vis.text_color()
        };
        for (k, h) in hits.iter().enumerate() {
            let i = self.top + k as u64;
            let y = list.top() + k as f32 * row_h;
            let row = Rect::from_min_size(pos2(list.left(), y), vec2(list.width(), row_h));
            let hovered = hover.is_some_and(|p| row.contains(p));
            if clicked && hovered {
                self.selected = Some(i);
                action = Some(ResultsAction::Jump(h.range()));
            }
            if self.selected == Some(i) {
                painter.rect_filled(row, 0.0, vis.selection.bg_fill);
            } else if hovered {
                painter.rect_filled(row, 0.0, vis.widgets.hovered.weak_bg_fill);
            }
            painter.text(
                pos2(list.left() + gutter - 8.0, y + 2.0),
                Align2::RIGHT_TOP,
                format::num(h.line + 1),
                font.clone(),
                vis.weak_text_color(),
            );
            let Some(p) = self.preview(i) else { continue };
            let mut job = LayoutJob::default();
            let normal = TextFormat {
                font_id: font.clone(),
                color: text_col,
                ..Default::default()
            };
            let strong = TextFormat {
                font_id: font.clone(),
                color: text_col,
                background: hl_bg,
                ..Default::default()
            };
            let clean = |s: &str| s.replace(['\t', '\u{0}'], " ");
            let hl = p.highlight.clone();
            job.append(&clean(&p.text[..hl.start]), 0.0, normal.clone());
            job.append(&clean(&p.text[hl.clone()]), 0.0, strong);
            job.append(&clean(&p.text[hl.end..]), 0.0, normal);
            job.wrap.max_rows = 1;
            let galley = painter.layout_job(job);
            painter.galley(pos2(list.left() + gutter, y + 2.0), galley, text_col);
        }
        painter.line_segment(
            [
                pos2(list.left() + gutter - 4.0, list.top()),
                pos2(list.left() + gutter - 4.0, list.bottom()),
            ],
            Stroke::new(1.0, vis.widgets.noninteractive.bg_stroke.color),
        );
        action
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results(text: &str, q: &str) -> (Document, SearchResults) {
        let mut doc = Document::from_text(text);
        let search = Search {
            query: q.into(),
            match_case: true,
            ..Search::default()
        };
        let fa = doc.find_all(
            &search.matcher().unwrap(),
            Some(crate::panel_settings::find_all_cap()),
        );
        let r = SearchResults::new(fa, search);
        while !r.fa.is_finished() {
            std::thread::yield_now();
        }
        (doc, r)
    }

    #[test]
    fn f8_steps_through_results_and_wraps() {
        let (_doc, mut r) = results("ab ab\nab", "ab");
        assert_eq!(r.step(2, true), Some(3..5), "first result after the caret");
        assert_eq!(r.step(0, true), Some(6..8));
        assert_eq!(r.step(0, true), Some(0..2), "wraps around");
        assert_eq!(r.step(0, false), Some(6..8));
        r.selected = None;
        assert_eq!(r.step(3, false), Some(0..2), "last result before the caret");
    }

    #[test]
    fn highlights_only_visible_and_not_when_stale() {
        let text = "x ab\n".repeat(1000);
        let (doc, mut r) = results(&text, "ab");
        let hl = r.visible_highlights(&doc, (10, 0, 5));
        assert_eq!(hl.first(), Some(&(52..54)));
        assert!(hl.len() >= 7 && hl.len() <= 9, "{}", hl.len());
        r.stale = true;
        assert!(r.visible_highlights(&doc, (10, 0, 5)).is_empty());
        assert_eq!(r.summary(), "1.000 coincidencias");
    }
}
