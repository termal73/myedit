//! Panels and pickers of code intelligence: "Problemas" (diagnostics of
//! every document), "Ubicaciones" (references, several definitions, tags),
//! the symbol picker (document / workspace / tags), the rename box and the
//! language server list.

use std::path::{Path, PathBuf};
use std::time::Instant;

use eframe::egui::{self, Align2, Color32, Context, Key, Modifiers, RichText, TextEdit, Ui};
use myedit_lsp::position::{Position, PositionEncoding};
use myedit_lsp::types::Severity;

use crate::fuzzy;

/// A place to jump to: a file and an LSP position in `enc` units.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub path: PathBuf,
    pub pos: Position,
    pub end: Option<Position>,
    pub enc: PositionEncoding,
}

pub fn file_label(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

pub fn severity_color(s: Severity, dark: bool) -> Color32 {
    match (s, dark) {
        (Severity::Error, true) => Color32::from_rgb(240, 90, 90),
        (Severity::Error, false) => Color32::from_rgb(200, 30, 30),
        (Severity::Warning, true) => Color32::from_rgb(230, 190, 60),
        (Severity::Warning, false) => Color32::from_rgb(170, 115, 0),
        (Severity::Information, _) => Color32::from_rgb(70, 140, 230),
        (Severity::Hint, _) => Color32::GRAY,
    }
}

// ----------------------------------------------------------------------
// Problems
// ----------------------------------------------------------------------

pub struct ProblemRow {
    pub target: Target,
    pub severity: Severity,
    pub message: String,
    pub source: String,
}

/// Draws the problems list; returns the row clicked.
pub fn problems_ui(ui: &mut Ui, rows: &[ProblemRow], sel: &mut usize) -> Option<Target> {
    let (e, w) = rows.iter().fold((0, 0), |(e, w), r| match r.severity {
        Severity::Error => (e + 1, w),
        Severity::Warning => (e, w + 1),
        _ => (e, w),
    });
    ui.horizontal(|ui| {
        ui.label(RichText::new("Problemas").strong());
        ui.label(format!(
            "{e} errores, {w} advertencias, {} en total",
            rows.len()
        ));
    });
    ui.separator();
    if rows.is_empty() {
        ui.label(RichText::new("No hay problemas en los documentos abiertos.").weak());
        return None;
    }
    let dark = ui.visuals().dark_mode;
    let mut jump = None;
    let h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show_rows(ui, h, rows.len(), |ui, range| {
            for i in range {
                let r = &rows[i];
                ui.horizontal(|ui| {
                    ui.label(RichText::new("●").color(severity_color(r.severity, dark)));
                    let text = format!(
                        "{}:{}:{}  {}{}",
                        file_label(&r.target.path),
                        r.target.pos.line + 1,
                        r.target.pos.character + 1,
                        r.message.lines().next().unwrap_or(""),
                        if r.source.is_empty() {
                            String::new()
                        } else {
                            format!("  [{}]", r.source)
                        }
                    );
                    let resp = ui.selectable_label(*sel == i, text).on_hover_text(format!(
                        "{}\n{}",
                        r.target.path.display(),
                        r.message
                    ));
                    if resp.clicked() {
                        *sel = i;
                        jump = Some(r.target.clone());
                    }
                });
            }
        });
    jump
}

// ----------------------------------------------------------------------
// Locations
// ----------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct LocItem {
    pub target: Target,
    /// Symbol name, kind... (optional).
    pub label: Option<String>,
    pub preview: String,
}

pub struct Locations {
    pub title: String,
    pub items: Vec<LocItem>,
    pub sel: usize,
}

impl Locations {
    pub fn ui(&mut self, ui: &mut Ui) -> (Option<Target>, bool) {
        let mut jump = None;
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new(&self.title).strong());
            ui.label(format!("{} resultados", self.items.len()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("✕").on_hover_text("Cerrar").clicked() {
                    close = true;
                }
            });
        });
        ui.separator();
        let h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let mono = egui::TextStyle::Monospace.resolve(ui.style());
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, h, self.items.len(), |ui, range| {
                for i in range {
                    let it = &self.items[i];
                    let mut text = format!(
                        "{}:{}  ",
                        file_label(&it.target.path),
                        it.target.pos.line + 1
                    );
                    if let Some(l) = &it.label {
                        text += l;
                        text += "  ";
                    }
                    let resp = ui
                        .selectable_label(
                            self.sel == i,
                            RichText::new(format!("{text}{}", it.preview.trim()))
                                .font(mono.clone()),
                        )
                        .on_hover_text(it.target.path.display().to_string());
                    if resp.clicked() {
                        self.sel = i;
                        jump = Some(it.target.clone());
                    }
                }
            });
        (jump, close)
    }

    /// F4-like stepping through the list.
    pub fn step(&mut self, forward: bool) -> Option<Target> {
        let n = self.items.len();
        if n == 0 {
            return None;
        }
        self.sel = if forward {
            (self.sel + 1) % n
        } else {
            (self.sel + n - 1) % n
        };
        Some(self.items[self.sel].target.clone())
    }
}

// ----------------------------------------------------------------------
// Symbol picker
// ----------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct PickItem {
    pub label: String,
    pub detail: String,
    pub kind: String,
    pub depth: u32,
    pub target: Target,
    /// From a `tags` file without line numbers: the line is looked up when
    /// the item is chosen (`target.pos` is not known until then).
    pub tag: Option<Box<myedit_lsp::ctags::Tag>>,
}

pub struct Picker {
    pub title: String,
    pub query: String,
    pub items: Vec<PickItem>,
    pub shown: Vec<usize>,
    pub sel: usize,
    /// The list comes from the server for each query (workspace symbols).
    pub remote: bool,
    pub waiting: bool,
    pub changed_at: Option<Instant>,
    focus: bool,
}

pub enum PickOutcome {
    None,
    Close,
    Pick(PickItem),
}

impl Picker {
    pub fn new(title: impl Into<String>, remote: bool) -> Picker {
        Picker {
            title: title.into(),
            query: String::new(),
            items: Vec::new(),
            shown: Vec::new(),
            sel: 0,
            remote,
            waiting: false,
            changed_at: None,
            focus: true,
        }
    }

    pub fn set_items(&mut self, items: Vec<PickItem>) {
        self.items = items;
        self.waiting = false;
        self.refilter();
    }

    pub fn refilter(&mut self) {
        let q = self.query.trim();
        if q.is_empty() || self.remote {
            self.shown = (0..self.items.len()).collect();
        } else {
            let mut v: Vec<(i32, usize)> = self
                .items
                .iter()
                .enumerate()
                .filter_map(|(i, it)| fuzzy::score_str(q, &it.label).map(|s| (s, i)))
                .collect();
            v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            self.shown = v.into_iter().map(|x| x.1).collect();
        }
        self.sel = self.sel.min(self.shown.len().saturating_sub(1));
    }

    pub fn show(&mut self, ctx: &Context) -> PickOutcome {
        let mut outcome = PickOutcome::None;
        let n = self.shown.len();
        ctx.input_mut(|i| {
            if i.consume_key(Modifiers::NONE, Key::Escape) {
                outcome = PickOutcome::Close;
            }
            if n > 0 {
                if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                    self.sel = (self.sel + 1) % n;
                }
                if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                    self.sel = (self.sel + n - 1) % n;
                }
                if i.consume_key(Modifiers::NONE, Key::PageDown) {
                    self.sel = (self.sel + 10).min(n - 1);
                }
                if i.consume_key(Modifiers::NONE, Key::PageUp) {
                    self.sel = self.sel.saturating_sub(10);
                }
                if i.consume_key(Modifiers::NONE, Key::Enter) {
                    outcome = PickOutcome::Pick(self.items[self.shown[self.sel]].clone());
                }
            }
        });
        if !matches!(outcome, PickOutcome::None) {
            return outcome;
        }
        let screen = ctx.content_rect();
        let width = (screen.width() * 0.6).clamp(320.0, 760.0);
        egui::Area::new(egui::Id::unique("code-picker"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_TOP, [0.0, 60.0])
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(width);
                    ui.label(RichText::new(&self.title).strong());
                    let r = ui.add(
                        TextEdit::singleline(&mut self.query)
                            .hint_text("Escribe para filtrar")
                            .desired_width(f32::INFINITY),
                    );
                    if self.focus {
                        r.request_focus();
                        self.focus = false;
                    }
                    if r.changed() {
                        self.sel = 0;
                        self.changed_at = Some(Instant::now());
                        if !self.remote {
                            self.refilter();
                        }
                    }
                    if self.waiting {
                        ui.label(RichText::new("Buscando…").weak());
                    } else if self.shown.is_empty() {
                        ui.label(RichText::new("Sin resultados").weak());
                    }
                    let h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
                    egui::ScrollArea::vertical()
                        .max_height(420.0)
                        .auto_shrink([false, true])
                        .show_rows(ui, h, self.shown.len(), |ui, range| {
                            for row in range {
                                let it = &self.items[self.shown[row]];
                                let indent = "  ".repeat(it.depth.min(8) as usize);
                                let text = format!("{indent}{}", it.label);
                                ui.horizontal(|ui| {
                                    let resp = ui.selectable_label(row == self.sel, text);
                                    if row == self.sel {
                                        resp.scroll_to_me(None);
                                    }
                                    ui.label(RichText::new(&it.kind).small().weak());
                                    if !it.detail.is_empty() {
                                        ui.label(RichText::new(&it.detail).small().weak());
                                    }
                                    if resp.clicked() {
                                        outcome = PickOutcome::Pick(it.clone());
                                    }
                                });
                            }
                        });
                    ui.label(
                        RichText::new("Intro: ir · Esc: cerrar")
                            .small()
                            .color(Color32::GRAY),
                    );
                });
            });
        outcome
    }
}

// ----------------------------------------------------------------------
// Rename
// ----------------------------------------------------------------------

pub struct Rename {
    pub tab: u64,
    pub at: u64,
    pub old: String,
    pub text: String,
    focus: bool,
}

pub enum RenameOutcome {
    None,
    Cancel,
    Ok(String),
}

impl Rename {
    pub fn new(tab: u64, at: u64, old: String) -> Rename {
        Rename {
            tab,
            at,
            text: old.clone(),
            old,
            focus: true,
        }
    }

    pub fn show(&mut self, ctx: &Context, caret: Option<egui::Rect>) -> RenameOutcome {
        let mut out = RenameOutcome::None;
        let pos = caret.map_or(egui::pos2(200.0, 120.0), |r| {
            egui::pos2(r.left(), r.bottom() + 2.0)
        });
        egui::Area::new(egui::Id::unique("code-rename"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.label(format!("Cambiar el nombre de «{}» a:", self.old));
                    let r = ui.add(TextEdit::singleline(&mut self.text).desired_width(260.0));
                    if self.focus {
                        r.request_focus();
                        let mut st = egui::text_edit::TextEditState::load(ui.ctx(), r.id)
                            .unwrap_or_default();
                        let n = self.text.chars().count();
                        st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                            egui::text::CCursor::new(0),
                            egui::text::CCursor::new(n),
                        )));
                        st.store(ui.ctx(), r.id);
                        self.focus = false;
                    }
                    let enter = ui.input(|i| i.key_pressed(Key::Enter));
                    let esc = ui.input(|i| i.key_pressed(Key::Escape));
                    ui.horizontal(|ui| {
                        if ui.button("Cambiar nombre").clicked() || (enter && r.lost_focus()) {
                            out = if self.text.trim().is_empty() || self.text == self.old {
                                RenameOutcome::Cancel
                            } else {
                                RenameOutcome::Ok(self.text.trim().to_string())
                            };
                        }
                        if ui.button("Cancelar").clicked() || esc {
                            out = RenameOutcome::Cancel;
                        }
                    });
                });
            });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(l: &str) -> PickItem {
        PickItem {
            label: l.into(),
            detail: String::new(),
            kind: String::new(),
            depth: 0,
            target: Target {
                path: PathBuf::from("a.rs"),
                pos: Position::default(),
                end: None,
                enc: PositionEncoding::Utf16,
            },
            tag: None,
        }
    }

    #[test]
    fn local_picker_filters() {
        let mut p = Picker::new("Símbolos", false);
        p.set_items(vec![item("principal"), item("norma"), item("Punto")]);
        assert_eq!(p.shown.len(), 3);
        p.query = "pun".into();
        p.refilter();
        assert_eq!(p.items[p.shown[0]].label, "Punto");
        let mut r = Picker::new("Área de trabajo", true);
        r.query = "zz".into();
        r.set_items(vec![item("a")]);
        assert_eq!(r.shown.len(), 1, "remote lists are not filtered again");
    }

    #[test]
    fn locations_step_wraps() {
        let mut l = Locations {
            title: "Referencias".into(),
            items: vec![
                LocItem {
                    target: item("a").target,
                    label: None,
                    preview: String::new(),
                },
                LocItem {
                    target: item("b").target,
                    label: None,
                    preview: String::new(),
                },
            ],
            sel: 0,
        };
        l.step(true);
        assert_eq!(l.sel, 1);
        l.step(true);
        assert_eq!(l.sel, 0);
        l.step(false);
        assert_eq!(l.sel, 1);
    }
}
