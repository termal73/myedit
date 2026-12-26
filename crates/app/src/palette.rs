//! Command palette (Ctrl+Shift+P): a fuzzy-searchable list of every
//! command, keyboard driven (type to filter, Up/Down/PageUp/PageDown to
//! choose, Enter to run, Esc to close). With an empty query the recently
//! used commands come first.

use eframe::egui::{self, Align, Align2, Context, Key, Layout, Modifiers, RichText, TextEdit};

use crate::fuzzy::{self, Haystack};

/// One row: a command as the palette shows it.
pub struct PaletteItem {
    /// Registry index of the command.
    pub index: usize,
    pub id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub shortcut: String,
    /// `Some(reason)` when the command cannot run now.
    pub disabled: Option<&'static str>,
}

pub enum PaletteOutcome {
    None,
    Close,
    /// Run the command with this registry index.
    Run(usize),
    /// Enter on a disabled command: show why.
    Disabled(String),
}

/// Recently used bonus: enough to break ties and lift near-equal matches.
const RECENT_BONUS: i32 = 24;

/// Order of `items` (indexes into it) for `query`. Empty query: recently
/// used first (most recent first), then the rest in registry order.
/// Otherwise: matches only, best score first (with a bonus for recent
/// ones), ties in registry order.
pub fn rank(query: &str, items: &[(&str, &str)], recent: &[String]) -> Vec<usize> {
    let recent_pos = |id: &str| recent.iter().position(|r| r == id);
    if query.trim().is_empty() {
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by_key(|&i| (recent_pos(items[i].1).unwrap_or(usize::MAX), i));
        return order;
    }
    let mut scored: Vec<(i32, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, (name, id))| {
            let s = fuzzy::score(query, &[&Haystack::new(name), &Haystack::new(id)])?;
            let bonus = recent_pos(id).map_or(0, |p| RECENT_BONUS - (p as i32).min(RECENT_BONUS));
            Some((s + bonus, i))
        })
        .collect();
    scored.sort_by_key(|&(s, i)| (std::cmp::Reverse(s), i));
    scored.into_iter().map(|(_, i)| i).collect()
}

#[derive(Default)]
pub struct Palette {
    pub query: String,
    selected: usize,
    focus_done: bool,
    last_query: String,
    scroll_to_selected: bool,
}

impl Palette {
    pub fn new() -> Palette {
        Palette::default()
    }

    pub fn show(
        &mut self,
        ctx: &Context,
        items: &[PaletteItem],
        recent: &[String],
    ) -> PaletteOutcome {
        let keys: Vec<(&str, &str)> = items.iter().map(|i| (i.name, i.id)).collect();
        let order = rank(&self.query, &keys, recent);
        if self.query != self.last_query {
            self.selected = 0;
            self.last_query = self.query.clone();
        }

        // Navigation keys, taken before the text box sees them.
        let (up, down, pgup, pgdn, enter, esc) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::PageUp),
                i.consume_key(Modifiers::NONE, Key::PageDown),
                i.consume_key(Modifiers::NONE, Key::Enter),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        let n = order.len();
        if n > 0 {
            let page = 8;
            let sel = self.selected.min(n - 1);
            let new = if up {
                (sel + n - 1) % n
            } else if down {
                (sel + 1) % n
            } else if pgup {
                sel.saturating_sub(page)
            } else if pgdn {
                (sel + page).min(n - 1)
            } else {
                sel
            };
            if new != sel || up || down {
                self.scroll_to_selected = true;
            }
            self.selected = new;
        } else {
            self.selected = 0;
        }
        if esc {
            return PaletteOutcome::Close;
        }
        let run_row = |row: usize| -> PaletteOutcome {
            let it = &items[order[row]];
            match it.disabled {
                None => PaletteOutcome::Run(it.index),
                Some("") => {
                    PaletteOutcome::Disabled(format!("«{}» no está disponible ahora", it.name))
                }
                Some(r) => PaletteOutcome::Disabled(format!("«{}»: {r}", it.name)),
            }
        };
        if enter && n > 0 {
            return run_row(self.selected);
        }

        let mut clicked = None;
        let area = egui::Modal::default_area(egui::Id::unique("command-palette"))
            .anchor(Align2::CENTER_TOP, [0.0, 56.0]);
        let r = egui::Modal::new(egui::Id::unique("command-palette"))
            .area(area)
            .backdrop_color(egui::Color32::from_black_alpha(40))
            .show(ctx, |ui| {
                ui.set_width(560.0);
                let te = ui.add(
                    TextEdit::singleline(&mut self.query)
                        .id_salt("palette-query")
                        .desired_width(f32::INFINITY)
                        .hint_text("Escribe el nombre de un comando…"),
                );
                if !self.focus_done {
                    te.request_focus();
                    self.focus_done = true;
                }
                // Keep the focus in the box (clicks on rows run them).
                if !te.has_focus() && !ctx.memory(|m| m.focused().is_some()) {
                    te.request_focus();
                }
                ui.add_space(4.0);
                if order.is_empty() {
                    ui.label(RichText::new("Ningún comando coincide").weak());
                    return;
                }
                egui::ScrollArea::vertical()
                    .max_height(380.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (row, &i) in order.iter().enumerate() {
                            let it = &items[i];
                            let selected = row == self.selected;
                            let resp = ui
                                .scope(|ui| {
                                    let mut text = RichText::new(it.name);
                                    if it.disabled.is_some() {
                                        text = text.weak();
                                    }
                                    let resp = ui.add(
                                        egui::Button::selectable(selected, text)
                                            .right_text(RichText::new(&it.shortcut).weak())
                                            .min_size([ui.available_width(), 0.0].into()),
                                    );
                                    ui.with_layout(Layout::left_to_right(Align::Min), |ui| {
                                        ui.add_space(8.0);
                                        ui.label(
                                            RichText::new(format!("{} · {}", it.category, it.id))
                                                .small()
                                                .weak(),
                                        );
                                    });
                                    resp
                                })
                                .inner;
                            let resp = match it.disabled {
                                Some(r) if !r.is_empty() => resp.on_hover_text(r),
                                _ => resp,
                            };
                            if resp.clicked() {
                                clicked = Some(row);
                            }
                            if selected && self.scroll_to_selected {
                                resp.scroll_to_me(None);
                                self.scroll_to_selected = false;
                            }
                        }
                    });
            });
        if let Some(row) = clicked {
            return run_row(row);
        }
        if r.backdrop_response.clicked() {
            return PaletteOutcome::Close;
        }
        PaletteOutcome::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEMS: &[(&str, &str)] = &[
        ("Nuevo", "file.new"),
        ("Guardar", "file.save"),
        ("Guardar como…", "file.save_as"),
        ("Acercar", "view.zoom_in"),
        ("Alejar", "view.zoom_out"),
        ("Buscar…", "search.find"),
    ];

    fn ids(order: &[usize]) -> Vec<&'static str> {
        order.iter().map(|&i| ITEMS[i].1).collect()
    }

    #[test]
    fn empty_query_lists_recent_first() {
        let recent = vec!["view.zoom_out".to_string(), "file.save".to_string()];
        let o = rank("", ITEMS, &recent);
        assert_eq!(
            ids(&o),
            [
                "view.zoom_out",
                "file.save",
                "file.new",
                "file.save_as",
                "view.zoom_in",
                "search.find"
            ]
        );
    }

    #[test]
    fn query_filters_and_sorts_by_score() {
        let o = rank("guardar", ITEMS, &[]);
        assert_eq!(ids(&o), ["file.save", "file.save_as"]);
        let o = rank("zoom", ITEMS, &[]);
        assert_eq!(ids(&o), ["view.zoom_in", "view.zoom_out"]);
        assert!(rank("qqq", ITEMS, &[]).is_empty());
        // Accents/case-insensitive, words in any field.
        assert_eq!(ids(&rank("ACERCAR zoom", ITEMS, &[])), ["view.zoom_in"]);
    }

    #[test]
    fn recent_use_breaks_ties() {
        let recent = vec!["view.zoom_out".to_string()];
        assert_eq!(
            ids(&rank("zoom", ITEMS, &recent)),
            ["view.zoom_out", "view.zoom_in"]
        );
    }
}
