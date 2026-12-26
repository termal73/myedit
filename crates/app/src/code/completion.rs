//! The completion popup (Ctrl+Space or while typing): items from the
//! language server, snippets and words of the open documents, filtered
//! with the fuzzy matcher as the word grows. Keyboard: Up/Down/PageUp/
//! PageDown choose, Enter or Tab accept, Esc closes.

use std::ops::Range;

use eframe::egui::{self, Align2, Color32, Context, Id, Key, Modifiers, Pos2, RichText};
use myedit_core::Document;

use crate::fuzzy;

/// Longest word prefix looked at before the caret.
const MAX_PREFIX: u64 = 256;
/// Rows shown at once.
const VISIBLE: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Lsp,
    Snippet,
    Word,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub label: String,
    pub kind: String,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub filter: String,
    pub sort: String,
    /// Text (or snippet body) to insert.
    pub insert: String,
    pub snippet: bool,
    /// Start of the replaced range (document offset), when the server gave
    /// one; the range always ends at the caret.
    pub replace_start: Option<u64>,
    pub additional: Vec<(Range<u64>, String)>,
    pub source: Source,
    pub preselect: bool,
}

pub struct Popup {
    pub tab: u64,
    /// Start of the word being completed at the primary caret.
    pub start: u64,
    pub items: Vec<Item>,
    pub shown: Vec<usize>,
    pub sel: usize,
    /// The server's list is incomplete: ask again as the word grows.
    pub incomplete: bool,
    /// A server answer is on its way.
    pub waiting: bool,
    scroll_to_sel: bool,
}

pub enum Action {
    Accept(usize),
    Close,
}

pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Start of the word that ends at `caret`.
pub fn word_start(doc: &Document, caret: u64) -> u64 {
    let line_start = doc
        .line_of_offset(caret)
        .and_then(|l| doc.offset_of_line(l))
        .unwrap_or(0);
    let mut from = caret.saturating_sub(MAX_PREFIX).max(line_start);
    while from < caret && !doc.is_char_boundary(from) {
        from += 1;
    }
    let t = doc.text(from..caret);
    let mut start = caret;
    for c in t.chars().rev() {
        if !is_word_char(c) {
            break;
        }
        start -= c.len_utf8() as u64;
    }
    start
}

/// The character just before `caret`.
pub fn char_before(doc: &Document, caret: u64) -> Option<char> {
    let from = caret.saturating_sub(4);
    let mut f = from;
    while f < caret && !doc.is_char_boundary(f) {
        f += 1;
    }
    doc.text(f..caret).chars().next_back()
}

impl Popup {
    pub fn new(tab: u64, start: u64) -> Popup {
        Popup {
            tab,
            start,
            items: Vec::new(),
            shown: Vec::new(),
            sel: 0,
            incomplete: false,
            waiting: false,
            scroll_to_sel: true,
        }
    }

    /// Replaces the items of `source` (keeps the others).
    pub fn set_items(&mut self, source: Source, items: Vec<Item>) {
        self.items.retain(|i| i.source != source);
        self.items.extend(items);
    }

    /// Filters and sorts for `prefix` (typed text since `start`).
    pub fn refilter(&mut self, prefix: &str) {
        let mut v: Vec<(i32, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, it)| {
                if prefix.is_empty() {
                    return Some((0, i));
                }
                fuzzy::score_str(prefix, &it.filter)
                    .or_else(|| fuzzy::score_str(prefix, &it.label))
                    .map(|s| (s, i))
            })
            .collect();
        // Words that are exactly the prefix are pointless.
        v.retain(|(_, i)| {
            !(self.items[*i].source == Source::Word && self.items[*i].label == prefix)
        });
        let src_rank = |s: Source| match s {
            Source::Lsp => 0,
            Source::Snippet => 1,
            Source::Word => 2,
        };
        v.sort_by(|a, b| {
            let (x, y) = (&self.items[a.1], &self.items[b.1]);
            b.0.cmp(&a.0)
                .then(src_rank(x.source).cmp(&src_rank(y.source)))
                .then(x.sort.cmp(&y.sort))
                .then(x.label.cmp(&y.label))
        });
        let prev = self.shown.get(self.sel).copied();
        self.shown = v.into_iter().map(|x| x.1).collect();
        self.sel = prev
            .and_then(|p| self.shown.iter().position(|&i| i == p))
            .or_else(|| {
                prefix
                    .is_empty()
                    .then(|| self.shown.iter().position(|&i| self.items[i].preselect))
                    .flatten()
            })
            .unwrap_or(0);
        self.scroll_to_sel = true;
    }

    pub fn selected(&self) -> Option<&Item> {
        self.shown.get(self.sel).map(|&i| &self.items[i])
    }

    /// Consumes the navigation keys (before the editor sees them).
    pub fn handle_keys(&mut self, ctx: &Context) -> Option<Action> {
        let mut act = None;
        ctx.input_mut(|i| {
            let n = self.shown.len();
            if i.consume_key(Modifiers::NONE, Key::Escape) {
                act = Some(Action::Close);
                return;
            }
            if n == 0 {
                return;
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                self.sel = (self.sel + 1) % n;
                self.scroll_to_sel = true;
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                self.sel = (self.sel + n - 1) % n;
                self.scroll_to_sel = true;
            }
            if i.consume_key(Modifiers::NONE, Key::PageDown) {
                self.sel = (self.sel + VISIBLE).min(n - 1);
                self.scroll_to_sel = true;
            }
            if i.consume_key(Modifiers::NONE, Key::PageUp) {
                self.sel = self.sel.saturating_sub(VISIBLE);
                self.scroll_to_sel = true;
            }
            if i.consume_key(Modifiers::NONE, Key::Enter)
                || i.consume_key(Modifiers::NONE, Key::Tab)
            {
                act = Some(Action::Accept(self.sel));
            }
        });
        act
    }

    /// Draws the popup below `caret` (screen rectangle of the caret).
    pub fn show(&mut self, ctx: &Context, caret: egui::Rect, font_size: f32) -> Option<Action> {
        if self.shown.is_empty() && !self.waiting {
            return None;
        }
        let mut act = None;
        let pos = Pos2::new(caret.left(), caret.bottom() + 2.0);
        let mono = egui::FontId::monospace((font_size * 0.95).max(9.0));
        egui::Area::new(Id::unique("code-completion"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .pivot(Align2::LEFT_TOP)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_max_width(560.0);
                    if self.shown.is_empty() {
                        ui.label(RichText::new("Buscando sugerencias…").weak());
                        return;
                    }
                    ui.horizontal_top(|ui| {
                        egui::ScrollArea::vertical()
                            .max_height(VISIBLE as f32 * (font_size + 6.0))
                            .min_scrolled_width(260.0)
                            .show(ui, |ui| {
                                for (row, &i) in self.shown.iter().enumerate() {
                                    let it = &self.items[i];
                                    let selected = row == self.sel;
                                    let label = RichText::new(&it.label).font(mono.clone());
                                    let r = ui
                                        .horizontal(|ui| {
                                            let r = ui.selectable_label(selected, label);
                                            if !it.kind.is_empty() {
                                                ui.label(RichText::new(&it.kind).small().weak());
                                            }
                                            r
                                        })
                                        .inner;
                                    if selected && self.scroll_to_sel {
                                        r.scroll_to_me(None);
                                    }
                                    if r.clicked() {
                                        act = Some(Action::Accept(row));
                                    }
                                }
                            });
                        if let Some(it) = self.selected() {
                            if it.detail.is_some() || it.documentation.is_some() || it.snippet {
                                ui.separator();
                                ui.vertical(|ui| {
                                    ui.set_max_width(280.0);
                                    if let Some(d) = &it.detail {
                                        ui.label(RichText::new(d).font(mono.clone()));
                                    }
                                    if let Some(d) = &it.documentation {
                                        super::popups::markdown(ui, d, &mono, 30);
                                    } else if it.snippet && it.source == Source::Snippet {
                                        ui.label(
                                            RichText::new(myedit_lsp::snippet::plain_text(
                                                &it.insert,
                                            ))
                                            .font(mono.clone())
                                            .color(ui.visuals().weak_text_color()),
                                        );
                                    }
                                });
                            }
                        }
                    });
                    ui.label(
                        RichText::new("Intro/Tab: aceptar · Esc: cerrar")
                            .small()
                            .color(Color32::GRAY),
                    );
                });
            });
        self.scroll_to_sel = false;
        act
    }
}

/// Items for the words of the open documents.
pub fn word_items(words: Vec<String>) -> Vec<Item> {
    words
        .into_iter()
        .map(|w| Item {
            filter: w.clone(),
            sort: w.clone(),
            insert: w.clone(),
            label: w,
            kind: "palabra".into(),
            detail: None,
            documentation: None,
            snippet: false,
            replace_start: None,
            additional: Vec::new(),
            source: Source::Word,
            preselect: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use myedit_core::LoadState;

    #[test]
    fn word_boundaries_before_the_caret() {
        let mut d = Document::from_text("x = año_dé.prop");
        while !matches!(d.load_state(), LoadState::Ready) {
            d.poll();
        }
        let end = d.byte_len();
        assert_eq!(word_start(&d, end), end - 4);
        let dot = "x = año_dé".len() as u64;
        assert_eq!(word_start(&d, dot), 4);
        assert_eq!(char_before(&d, dot), Some('é'));
        assert_eq!(char_before(&d, 0), None);
    }

    #[test]
    fn filtering_ranks_and_keeps_the_selection() {
        let mut p = Popup::new(1, 0);
        p.set_items(
            Source::Word,
            word_items(vec!["contador".into(), "contexto".into(), "cnt".into()]),
        );
        p.refilter("cont");
        assert_eq!(p.shown.len(), 2);
        p.sel = p
            .shown
            .iter()
            .position(|&i| p.items[i].label == "contexto")
            .unwrap();
        let chosen = p.selected().unwrap().label.clone();
        p.refilter("conte");
        assert_eq!(p.selected().unwrap().label, chosen);
        p.refilter("cnt");
        assert!(
            p.shown.iter().all(|&i| p.items[i].label != "cnt"),
            "exact word hidden"
        );
    }
}
