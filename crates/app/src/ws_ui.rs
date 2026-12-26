//! UI of the file / session features (child module of `app`): the tab bar
//! (drag to reorder, context menu, pinned tabs), the clickable status bar
//! segments, the "Preferencias" dialog and the other dialogs.

use std::path::Path;

use eframe::egui::{self, Button, Context, Key, RichText, ScrollArea, Sense, TextEdit, Ui};
use myedit_core::{Encoding, LineEnding, UndoKind};

use super::ws_app::{all_encodings, reveal_in_file_manager, CloseWhich};
use super::{Dialog, MyEditApp, Tab};
use crate::display::WrapMode;
use crate::format;
use crate::highlight::LANGUAGES;
use crate::insert::{self, Sequence};
use crate::session::eol_to_str;
use crate::settings::{LargeFileReads, Settings, Theme, MAX_FONT_SIZE, MIN_FONT_SIZE};
use crate::ws_settings::{BackupMode, ExternalTool, NewEol};

/// Dialogs of these features (one `Dialog::Workspace` at a time).
pub(super) enum WsDialog {
    ConfirmReopen {
        tab: u64,
        enc: Option<Encoding>,
    },
    ClipHistory {
        sel: usize,
    },
    UndoHistory,
    Properties {
        tab: u64,
    },
    Rename {
        tab: u64,
        name: String,
        error: Option<String>,
        focus: bool,
    },
    CodePoint {
        input: String,
        error: Option<String>,
        focus: bool,
    },
    Sequence {
        start: String,
        step: String,
        width: String,
        suffix: String,
        count: String,
        error: Option<String>,
    },
    RepeatText {
        text: String,
        count: String,
        newline: bool,
        error: Option<String>,
    },
    RepeatCommand {
        count: String,
        error: Option<String>,
    },
    Prefs(Prefs),
    ConfirmReset,
    Tools,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Section {
    #[default]
    General,
    Editor,
    Archivos,
    Codificaciones,
    Portapapeles,
    Herramientas,
    Paneles,
    Ajustes,
}

impl Section {
    const ALL: [Section; 8] = [
        Section::General,
        Section::Editor,
        Section::Archivos,
        Section::Codificaciones,
        Section::Portapapeles,
        Section::Herramientas,
        Section::Paneles,
        Section::Ajustes,
    ];

    fn title(self) -> &'static str {
        match self {
            Section::General => "General y sesión",
            Section::Editor => "Editor y apariencia",
            Section::Archivos => "Archivos",
            Section::Codificaciones => "Codificaciones",
            Section::Portapapeles => "Portapapeles e inserción",
            Section::Herramientas => "Herramientas externas",
            Section::Paneles => "Paneles y memoria",
            Section::Ajustes => "Importar y restablecer",
        }
    }
}

#[derive(Default)]
pub(super) struct Prefs {
    pub search: String,
    pub section: Section,
    pub focus_search: bool,
}

/// Lowercase without accents, for the preferences search.
fn fold(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'á' | 'à' | 'Á' => 'a',
            'é' | 'É' | 'è' => 'e',
            'í' | 'Í' => 'i',
            'ó' | 'Ó' => 'o',
            'ú' | 'Ú' | 'ü' => 'u',
            'ñ' | 'Ñ' => 'n',
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

/// Rows shown by the preferences search.
struct Filter(String);

impl Filter {
    fn hit(&self, words: &str) -> bool {
        self.0.is_empty() || fold(words).contains(&self.0)
    }
}

/// What a click in the status bar asks for.
pub(super) enum StatusAction {
    ToggleReadOnly,
    ConvertEol(LineEnding),
    Reopen(Option<Encoding>),
    Convert(Encoding),
    ToggleBom,
    SaveAs,
    /// Highlighting language (index in `highlight::LANGUAGES`; `None`: by
    /// extension).
    Language(Option<usize>),
}

fn eol_label(le: LineEnding) -> &'static str {
    match le {
        LineEnding::CrLf => "CRLF (Windows)",
        LineEnding::Lf => "LF (Unix)",
        LineEnding::Cr => "CR (Mac clásico)",
    }
}

/// Read-only segment (only when read-only).
pub(super) fn seg_read_only(ui: &mut Ui, tab: &Tab) -> Option<StatusAction> {
    if !tab.ws.read_only {
        return None;
    }
    ui.add(Button::new("Solo lectura").frame(false))
        .on_hover_text("Clic para permitir la edición")
        .clicked()
        .then_some(StatusAction::ToggleReadOnly)
}

pub(super) fn seg_eol(ui: &mut Ui, tab: &Tab) -> Option<StatusAction> {
    let cur = tab.doc.line_ending();
    let mut act = None;
    ui.menu_button(eol_to_str(cur), |ui| {
        ui.label(RichText::new("Convertir todos los finales de línea a:").weak());
        for le in [LineEnding::CrLf, LineEnding::Lf, LineEnding::Cr] {
            if ui.button(eol_label(le)).clicked() {
                act = Some(StatusAction::ConvertEol(le));
                ui.close();
            }
        }
    })
    .response
    .on_hover_text("Fin de línea predominante; clic para convertir el documento");
    act
}

pub(super) fn seg_encoding(ui: &mut Ui, tab: &Tab, encs: &[Encoding]) -> Option<StatusAction> {
    let enc = tab.doc.encoding();
    let bom = if tab.doc.has_bom() { " con BOM" } else { "" };
    let mut act = None;
    let has_path = tab.doc.path().is_some();
    ui.menu_button(format!("{}{bom}", enc.name()), |ui| {
        ui.add_enabled_ui(has_path, |ui| {
            ui.menu_button("Volver a abrir con codificación", |ui| {
                if ui.button("Detectar automáticamente").clicked() {
                    act = Some(StatusAction::Reopen(None));
                    ui.close();
                }
                ui.separator();
                for e in encs {
                    if ui.button(e.name()).clicked() {
                        act = Some(StatusAction::Reopen(Some(*e)));
                        ui.close();
                    }
                }
            });
        });
        ui.menu_button("Convertir a (al guardar)", |ui| {
            for e in encs {
                if ui.radio(*e == enc, e.name()).clicked() {
                    act = Some(StatusAction::Convert(*e));
                    ui.close();
                }
            }
        });
        if !enc.bom().is_empty() && ui.checkbox(&mut tab.doc.has_bom(), "Con BOM").clicked() {
            act = Some(StatusAction::ToggleBom);
            ui.close();
        }
        if ui.button("Guardar con codificación…").clicked() {
            act = Some(StatusAction::SaveAs);
            ui.close();
        }
    })
    .response
    .on_hover_text("Codificación; clic para volver a abrir o convertir");
    act
}

pub(super) fn seg_language(ui: &mut Ui, tab: &Tab) -> Option<StatusAction> {
    // The highlighter's languages (display): the status bar and Ver ›
    // Resaltado choose the same thing, `tab.ws.language`.
    let hl = &tab.ed.display.hl;
    let auto = LANGUAGES[hl.detected()].name;
    let manual = tab
        .ws
        .language
        .as_deref()
        .and_then(crate::highlight::language_index);
    let cur = LANGUAGES[manual.unwrap_or(hl.detected())].name;
    let mut act = None;
    ui.menu_button(cur, |ui| {
        ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            if ui
                .radio(manual.is_none(), format!("Automático ({auto})"))
                .clicked()
            {
                act = Some(StatusAction::Language(None));
                ui.close();
            }
            ui.separator();
            for (i, l) in LANGUAGES.iter().enumerate() {
                if ui.radio(manual == Some(i), l.name).clicked() {
                    act = Some(StatusAction::Language(Some(i)));
                    ui.close();
                }
            }
        });
    })
    .response
    .on_hover_text("Tipo de documento (resaltado y comentarios); clic para cambiarlo");
    act
}

/// Tab context menu / tab bar actions.
enum TabAction {
    Switch(usize),
    Close(usize),
    CloseMany(usize, CloseWhich),
    Pin(usize),
    CopyPath(usize),
    CopyName(usize),
    CopyDir(usize),
    Reveal(usize),
    Terminal(usize),
    ReadOnly(usize),
    Properties(usize),
    Rename(usize),
    Reload(usize),
    Save(usize),
    Move(usize, usize),
    New,
}

impl MyEditApp {
    pub(super) fn ws_status_action(&mut self, a: StatusAction) {
        match a {
            StatusAction::ToggleReadOnly => self.toggle_read_only(self.active),
            StatusAction::ConvertEol(le) => self.convert_eol(le),
            StatusAction::Reopen(e) => self.reopen_with_encoding(e),
            StatusAction::Convert(e) => self.convert_encoding(e),
            StatusAction::ToggleBom => self.toggle_bom(),
            StatusAction::SaveAs => self.show_save_as(self.active, false),
            StatusAction::Language(l) => self.set_tab_language(self.active, l),
        }
    }

    pub(super) fn toggle_read_only(&mut self, idx: usize) {
        let t = &mut self.tabs[idx];
        t.ws.read_only = !t.ws.read_only;
        let ro = t.ws.read_only;
        self.sync_lock(idx);
        self.ws.session_dirty = true;
        self.set_message(if ro {
            "Documento de solo lectura"
        } else {
            "Documento editable"
        });
    }

    /// The tab bar: click to switch, middle click or × to close, drag to
    /// reorder, right click for the tab menu. Pinned tabs come first.
    pub(super) fn ws_tab_bar(&mut self, ui: &mut Ui) {
        let mut act = None;
        let mut rects = Vec::with_capacity(self.tabs.len());
        let dragging = self.ws.drag_tab;
        egui::ScrollArea::horizontal()
            .id_salt("tabs")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (i, t) in self.tabs.iter().enumerate() {
                        let mut label = String::new();
                        if t.ws.pinned {
                            label.push_str("📌 ");
                        }
                        if t.has_unsaved() {
                            label.push_str("• ");
                        }
                        label.push_str(&t.title());
                        if t.ws.read_only {
                            label.push_str(" 🔒");
                        }
                        let r = ui.add(
                            Button::selectable(i == self.active, label)
                                .sense(Sense::click_and_drag()),
                        );
                        rects.push(r.rect);
                        let r = match t.doc.path() {
                            Some(p) => r.on_hover_text(p.display().to_string()),
                            None => r,
                        };
                        if r.clicked() {
                            act = Some(TabAction::Switch(i));
                        }
                        if r.middle_clicked() {
                            act = Some(TabAction::Close(i));
                        }
                        if r.drag_started() {
                            self.ws.drag_tab = Some(i);
                        }
                        if r.drag_stopped() {
                            if let (Some(from), Some(p)) =
                                (dragging, ui.ctx().pointer_interact_pos())
                            {
                                if let Some(to) = self
                                    .ws
                                    .tab_rects
                                    .iter()
                                    .position(|rc| rc.x_range().contains(p.x))
                                {
                                    act = Some(TabAction::Move(from, to));
                                }
                            }
                            self.ws.drag_tab = None;
                        }
                        r.context_menu(|ui| tab_menu(ui, t, i, &mut act));
                        if !t.ws.pinned
                            && ui
                                .add(Button::new("×").small().frame(false))
                                .on_hover_text("Cerrar")
                                .clicked()
                        {
                            act = Some(TabAction::Close(i));
                        }
                        ui.add_space(6.0);
                    }
                    if ui
                        .add(Button::new("+").small().frame(false))
                        .on_hover_text("Nuevo documento")
                        .clicked()
                    {
                        act = Some(TabAction::New);
                    }
                });
            });
        if let (Some(from), Some(p)) = (self.ws.drag_tab, ui.ctx().pointer_interact_pos()) {
            // Insertion marker while dragging.
            if let Some(to) = rects.iter().position(|rc| rc.x_range().contains(p.x)) {
                if to != from {
                    let rc = rects[to];
                    let x = if to > from { rc.right() } else { rc.left() };
                    ui.painter().vline(
                        x,
                        rc.y_range(),
                        egui::Stroke::new(2.0, ui.visuals().selection.bg_fill),
                    );
                }
            }
        }
        self.ws.tab_rects = rects;
        let Some(a) = act else { return };
        let ctx = ui.ctx().clone();
        match a {
            TabAction::Switch(i) => {
                self.active = i;
                self.on_tab_switch();
            }
            TabAction::Close(i) => self.request_close(i),
            TabAction::CloseMany(i, w) => {
                let ids = self.tabs_to_close(i, w);
                self.queue_close(ids);
            }
            TabAction::Pin(i) => self.toggle_pin(i),
            TabAction::CopyPath(i) => {
                if let Some(p) = self.tabs[i].doc.path() {
                    ctx.copy_text(p.display().to_string());
                }
            }
            TabAction::CopyName(i) => ctx.copy_text(self.tabs[i].title()),
            TabAction::CopyDir(i) => {
                if let Some(d) = self.tabs[i].doc.path().and_then(Path::parent) {
                    ctx.copy_text(d.display().to_string());
                }
            }
            TabAction::Reveal(i) => {
                if let Some(p) = self.tabs[i].doc.path().map(Path::to_path_buf) {
                    if let Err(e) = reveal_in_file_manager(&p) {
                        self.errors
                            .push_back(format!("No se pudo abrir la carpeta:\n{e}"));
                    }
                }
            }
            TabAction::Terminal(i) => {
                if let Some(d) = self.tabs[i]
                    .doc
                    .path()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                {
                    if let Err(e) = super::ws_app::open_terminal(&d) {
                        self.errors
                            .push_back(format!("No se pudo abrir el terminal:\n{e}"));
                    }
                }
            }
            TabAction::ReadOnly(i) => self.toggle_read_only(i),
            TabAction::Properties(i) => {
                self.dialog = Some(Dialog::Workspace(WsDialog::Properties {
                    tab: self.tabs[i].id,
                }))
            }
            TabAction::Rename(i) => {
                self.dialog = Some(Dialog::Workspace(WsDialog::Rename {
                    tab: self.tabs[i].id,
                    name: self.tabs[i].title(),
                    error: None,
                    focus: true,
                }))
            }
            TabAction::Reload(i) => {
                self.reload_tab(i);
            }
            TabAction::Save(i) => self.save_tab(i, false),
            TabAction::Move(from, to) => self.move_tab(from, to),
            TabAction::New => self.new_tab(),
        }
    }

    /// The dialogs of `WsDialog`; false when it closes.
    pub(super) fn ws_dialog(&mut self, ctx: &Context, d: &mut WsDialog) -> bool {
        let now = ctx.input(|i| i.time);
        match d {
            WsDialog::ConfirmReopen { tab, enc } => {
                let Some(idx) = self.tab_index(*tab) else {
                    return false;
                };
                let name = self.tabs[idx].title();
                let mut choice = 0;
                let r = egui::Modal::new(egui::Id::unique("ws-reopen")).show(ctx, |ui| {
                    ui.set_max_width(420.0);
                    ui.heading(crate::i18n::tr("Volver a abrir"));
                    ui.add_space(6.0);
                    ui.label(format!(
                        "«{name}» tiene cambios sin guardar que se perderán al volver a abrirlo."
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Descartar y volver a abrir").clicked() {
                            choice = 1;
                        }
                        if ui.button("Cancelar").clicked() {
                            choice = 2;
                        }
                    });
                });
                if choice == 1 {
                    let e = *enc;
                    self.do_reopen(idx, e);
                }
                !(choice != 0 || r.should_close())
            }
            WsDialog::ClipHistory { sel } => self.clip_dialog(ctx, sel),
            WsDialog::UndoHistory => self.undo_dialog(ctx),
            WsDialog::Properties { tab } => {
                let Some(idx) = self.tab_index(*tab) else {
                    return false;
                };
                let rows = self.properties(idx);
                let mut close = false;
                let mut copy = None;
                let r = egui::Modal::new(egui::Id::unique("ws-props")).show(ctx, |ui| {
                    ui.set_min_width(420.0);
                    ui.heading(crate::i18n::tr("Propiedades del archivo"));
                    ui.add_space(6.0);
                    egui::Grid::new("ws-props-grid")
                        .num_columns(2)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            for (k, v) in &rows {
                                ui.label(RichText::new(*k).strong());
                                ui.add(egui::Label::new(v.as_str()).wrap());
                                ui.end_row();
                            }
                        });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Copiar ruta").clicked() {
                            copy = rows.iter().find(|r| r.0 == "Ruta").map(|r| r.1.clone());
                        }
                        close = ui.button("Cerrar").clicked();
                    });
                });
                if let Some(c) = copy {
                    ctx.copy_text(c);
                }
                !(close || r.should_close())
            }
            WsDialog::Rename {
                tab,
                name,
                error,
                focus,
            } => {
                let Some(idx) = self.tab_index(*tab) else {
                    return false;
                };
                let mut go = false;
                let mut cancel = false;
                let r = egui::Modal::new(egui::Id::unique("ws-rename")).show(ctx, |ui| {
                    ui.set_min_width(360.0);
                    ui.heading(crate::i18n::tr("Renombrar archivo"));
                    ui.add_space(6.0);
                    let r = ui.add(TextEdit::singleline(name).desired_width(320.0));
                    if std::mem::take(focus) {
                        r.request_focus();
                    }
                    go = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if let Some(e) = error.as_ref() {
                        ui.label(RichText::new(e.as_str()).color(ui.visuals().error_fg_color));
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        go |= ui.button("Renombrar").clicked();
                        cancel = ui.button("Cancelar").clicked();
                    });
                });
                if go {
                    let n = name.clone();
                    match self.rename_file(idx, &n) {
                        Ok(()) => return false,
                        Err(e) => *error = Some(e),
                    }
                }
                !(cancel || r.should_close())
            }
            WsDialog::CodePoint {
                input,
                error,
                focus,
            } => {
                let mut go = false;
                let mut cancel = false;
                let preview = insert::chars_from_code_points(input);
                let r = egui::Modal::new(egui::Id::unique("ws-codepoint")).show(ctx, |ui| {
                    ui.set_min_width(360.0);
                    ui.heading(crate::i18n::tr("Insertar carácter por código"));
                    ui.label(
                        RichText::new(
                            "U+00E9, 0xE9, &#233;, \\u{1F600}… (varios separados por espacios)",
                        )
                        .weak(),
                    );
                    let r = ui.add(TextEdit::singleline(input).desired_width(320.0));
                    if std::mem::take(focus) {
                        r.request_focus();
                    }
                    go = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    match &preview {
                        Ok(s) => ui.label(RichText::new(format!("Vista previa: {s}")).size(18.0)),
                        Err(e) if !input.trim().is_empty() => {
                            ui.label(RichText::new(e).color(ui.visuals().error_fg_color))
                        }
                        Err(_) => ui.label(""),
                    };
                    if let Some(e) = error.as_ref() {
                        ui.label(RichText::new(e.as_str()).color(ui.visuals().error_fg_color));
                    }
                    ui.horizontal(|ui| {
                        go |= ui.button("Insertar").clicked();
                        cancel = ui.button("Cancelar").clicked();
                    });
                });
                if go {
                    match preview {
                        Ok(s) => {
                            self.insert_text(&s);
                            return false;
                        }
                        Err(e) => *error = Some(e),
                    }
                }
                !(cancel || r.should_close())
            }
            WsDialog::Sequence {
                start,
                step,
                width,
                suffix,
                count,
                error,
            } => {
                let mut go = false;
                let mut cancel = false;
                let r = egui::Modal::new(egui::Id::unique("ws-seq")).show(ctx, |ui| {
                    ui.set_min_width(380.0);
                    ui.heading(crate::i18n::tr("Insertar secuencia numérica"));
                    ui.label(
                        RichText::new(
                            "Con varias líneas seleccionadas numera cada una; con varios cursores, uno por cursor; si no, inserta N líneas.",
                        )
                        .weak(),
                    );
                    egui::Grid::new("ws-seq-grid").num_columns(2).show(ui, |ui| {
                        for (label, v) in [
                            ("Inicio:", &mut *start),
                            ("Incremento:", &mut *step),
                            ("Dígitos mínimos (ceros):", &mut *width),
                            ("Texto detrás:", &mut *suffix),
                            ("Líneas (sin selección):", &mut *count),
                        ] {
                            ui.label(label);
                            ui.add(TextEdit::singleline(v).desired_width(120.0));
                            ui.end_row();
                        }
                    });
                    if let Some(e) = error.as_ref() {
                        ui.label(RichText::new(e.as_str()).color(ui.visuals().error_fg_color));
                    }
                    ui.horizontal(|ui| {
                        go = ui.button("Insertar").clicked();
                        cancel = ui.button("Cancelar").clicked();
                    });
                });
                if go {
                    let p = |s: &str| s.trim().parse::<i64>().ok();
                    match (p(start), p(step), p(width), p(count)) {
                        (Some(a), Some(b), Some(w), Some(n))
                            if (0..=30).contains(&w) && (1..=1_000_000).contains(&n) =>
                        {
                            let seq = Sequence {
                                start: a,
                                step: b,
                                width: w as usize,
                                suffix: suffix.clone(),
                            };
                            self.insert_sequence(&seq, n as u64);
                            return false;
                        }
                        _ => {
                            *error =
                                Some("Revisa los números (dígitos 0-30, líneas 1-1 000 000)".into())
                        }
                    }
                }
                !(cancel || r.should_close())
            }
            WsDialog::RepeatText {
                text,
                count,
                newline,
                error,
            } => {
                let mut go = false;
                let mut cancel = false;
                let r = egui::Modal::new(egui::Id::unique("ws-rep")).show(ctx, |ui| {
                    ui.set_min_width(380.0);
                    ui.heading(crate::i18n::tr("Insertar texto repetido"));
                    ui.add(
                        TextEdit::multiline(text)
                            .desired_rows(3)
                            .desired_width(340.0),
                    );
                    ui.horizontal(|ui| {
                        ui.label("Veces:");
                        ui.add(TextEdit::singleline(count).desired_width(80.0));
                        ui.checkbox(newline, "Una por línea");
                    });
                    if let Some(e) = error.as_ref() {
                        ui.label(RichText::new(e.as_str()).color(ui.visuals().error_fg_color));
                    }
                    ui.horizontal(|ui| {
                        go = ui.button("Insertar").clicked();
                        cancel = ui.button("Cancelar").clicked();
                    });
                });
                if go {
                    let nl = self.tabs[self.active].doc.newline();
                    let sep = if *newline { nl } else { "" };
                    match count
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .and_then(|n| insert::repeat_text(text, n, sep, 64 << 20))
                    {
                        Some(s) => {
                            self.insert_text(&s);
                            return false;
                        }
                        None => {
                            *error = Some("Número no válido o resultado de más de 64 MB".into())
                        }
                    }
                }
                !(cancel || r.should_close())
            }
            WsDialog::RepeatCommand { count, error } => {
                let Some(id) = self.ws.repeatable else {
                    self.set_message("Todavía no se ha ejecutado ningún comando que repetir");
                    return false;
                };
                let name = self
                    .cmds
                    .reg
                    .index_of(id)
                    .map_or(id, |i| self.cmds.reg.commands()[i].name);
                let mut go = false;
                let mut cancel = false;
                let r = egui::Modal::new(egui::Id::unique("ws-repcmd")).show(ctx, |ui| {
                    ui.set_min_width(340.0);
                    ui.heading(crate::i18n::tr("Repetir acción N veces"));
                    ui.label(format!("Comando: {name}"));
                    ui.horizontal(|ui| {
                        ui.label("Veces:");
                        let r = ui.add(TextEdit::singleline(count).desired_width(80.0));
                        go = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    });
                    if let Some(e) = error.as_ref() {
                        ui.label(RichText::new(e.as_str()).color(ui.visuals().error_fg_color));
                    }
                    ui.horizontal(|ui| {
                        go |= ui.button("Repetir").clicked();
                        cancel = ui.button("Cancelar").clicked();
                    });
                });
                if go {
                    match count.trim().parse::<u32>() {
                        Ok(n) if (1..=100_000).contains(&n) => {
                            self.dialog = None;
                            for _ in 0..n {
                                if self.run_command(ctx, id).is_err() || self.dialog.is_some() {
                                    break;
                                }
                            }
                            return false;
                        }
                        _ => *error = Some("Escribe un número entre 1 y 100 000".into()),
                    }
                }
                !(cancel || r.should_close())
            }
            WsDialog::Prefs(p) => self.prefs_dialog(ctx, p, now),
            WsDialog::ConfirmReset => {
                let mut choice = 0;
                let r = egui::Modal::new(egui::Id::unique("ws-reset")).show(ctx, |ui| {
                    ui.set_max_width(420.0);
                    ui.heading(crate::i18n::tr("Restablecer todos los ajustes"));
                    ui.label("Se perderán las preferencias, la lista de recientes y las herramientas externas. Los atajos de teclado no cambian.");
                    ui.horizontal(|ui| {
                        if ui.button("Restablecer").clicked() {
                            choice = 1;
                        }
                        if ui.button("Cancelar").clicked() {
                            choice = 2;
                        }
                    });
                });
                if choice == 1 {
                    self.settings = Settings::default();
                    self.settings.save();
                    self.theme_applied = None;
                    self.set_message("Ajustes restablecidos");
                }
                !(choice != 0 || r.should_close())
            }
            WsDialog::Tools => {
                let tools = self.settings.workspace.tools.clone();
                let mut run = None;
                let mut close = false;
                let mut prefs = false;
                let r = egui::Modal::new(egui::Id::unique("ws-tools")).show(ctx, |ui| {
                    ui.set_min_width(360.0);
                    ui.heading(crate::i18n::tr("Herramientas externas"));
                    if tools.is_empty() {
                        ui.label("No hay herramientas configuradas.");
                    }
                    for (i, t) in tools.iter().enumerate() {
                        if ui
                            .button(&t.name)
                            .on_hover_text(format!("{} {}", t.command, t.args))
                            .clicked()
                        {
                            run = Some(i);
                        }
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        prefs = ui.button("Configurar…").clicked();
                        close = ui.button("Cerrar").clicked();
                    });
                });
                if let Some(i) = run {
                    let t = tools[i].clone();
                    self.run_tool(&t);
                    return false;
                }
                if prefs {
                    self.dialog = Some(Dialog::Workspace(WsDialog::Prefs(Prefs {
                        section: Section::Herramientas,
                        ..Default::default()
                    })));
                    return false;
                }
                !(close || r.should_close())
            }
        }
    }

    fn properties(&mut self, idx: usize) -> Vec<(&'static str, String)> {
        let t = &mut self.tabs[idx];
        let lc = t.doc.line_count();
        let mut rows = vec![("Nombre", t.title())];
        if let Some(p) = t.doc.path() {
            rows.push(("Ruta", p.display().to_string()));
            if let Ok(m) = std::fs::metadata(p) {
                rows.push((
                    "Tamaño en disco",
                    format!("{} ({} bytes)", format::size(m.len()), format::num(m.len())),
                ));
                if let Some(t) = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                {
                    rows.push(("Modificado", format_epoch(t.as_secs())));
                }
                rows.push((
                    "Atributo de solo lectura",
                    if m.permissions().readonly() {
                        "Sí"
                    } else {
                        "No"
                    }
                    .into(),
                ));
            } else {
                rows.push(("En disco", "No existe (se ha borrado o movido)".into()));
            }
        }
        rows.push((
            "Tamaño en el editor",
            format!(
                "{} ({} bytes)",
                format::size(t.doc.byte_len()),
                format::num(t.doc.byte_len())
            ),
        ));
        let bom = if t.doc.has_bom() { " con BOM" } else { "" };
        rows.push(("Codificación", format!("{}{bom}", t.doc.encoding().name())));
        rows.push(("Fin de línea", eol_label(t.doc.line_ending()).into()));
        rows.push((
            "Líneas",
            if lc.complete {
                format::num(lc.known)
            } else {
                format!("~{} (indexando)", format::num(lc.estimated.max(lc.known)))
            },
        ));
        rows.push((
            "Tipo",
            LANGUAGES[t.ed.display.hl.language()].name.to_string(),
        ));
        rows.push((
            "Cambios sin guardar",
            if t.doc.is_dirty() { "Sí" } else { "No" }.into(),
        ));
        rows.push((
            "Solo lectura en el editor",
            if t.ws.read_only { "Sí" } else { "No" }.into(),
        ));
        if t.doc.is_local_copy() {
            rows.push(("Lectura", "Copia local (unidad de red o extraíble)".into()));
        } else if t.doc.direct_reads() {
            rows.push(("Lectura", "Directa, sin caché".into()));
        }
        rows
    }

    fn clip_dialog(&mut self, ctx: &Context, sel: &mut usize) -> bool {
        let n = self.ws.clip.entries().len();
        let mut paste = None;
        let mut remove = None;
        let mut clear = false;
        let mut close = false;
        if n > 0 {
            ctx.input_mut(|i| {
                if i.consume_key(egui::Modifiers::NONE, Key::ArrowDown) {
                    *sel = (*sel + 1).min(n - 1);
                }
                if i.consume_key(egui::Modifiers::NONE, Key::ArrowUp) {
                    *sel = sel.saturating_sub(1);
                }
                if i.consume_key(egui::Modifiers::NONE, Key::Enter) {
                    paste = Some(*sel);
                }
                for (k, key) in [
                    Key::Num1,
                    Key::Num2,
                    Key::Num3,
                    Key::Num4,
                    Key::Num5,
                    Key::Num6,
                    Key::Num7,
                    Key::Num8,
                    Key::Num9,
                ]
                .into_iter()
                .enumerate()
                {
                    if k < n && i.consume_key(egui::Modifiers::NONE, key) {
                        paste = Some(k);
                    }
                }
            });
        }
        let r = egui::Modal::new(egui::Id::unique("ws-clip")).show(ctx, |ui| {
            ui.set_min_width(520.0);
            ui.heading(crate::i18n::tr("Historial del portapapeles"));
            ui.label(
                RichText::new("Intro o doble clic: pegar · 1-9: pegar esa entrada · Esc: cerrar")
                    .weak(),
            );
            ui.add_space(4.0);
            if n == 0 {
                ui.label("Todavía no se ha copiado nada en esta sesión.");
            }
            ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                for (i, e) in self.ws.clip.entries().iter().enumerate() {
                    ui.horizontal(|ui| {
                        let num = if i < 9 {
                            format!("{}", i + 1)
                        } else {
                            " ".into()
                        };
                        ui.label(RichText::new(num).monospace().weak());
                        let mut text = e.preview.clone();
                        if e.text.is_none() {
                            text = format!(
                                "[{}, no guardado completo] {text}",
                                format::size(e.bytes as u64)
                            );
                        }
                        let r = ui.selectable_label(i == *sel, RichText::new(text).monospace());
                        if r.clicked() {
                            *sel = i;
                        }
                        if r.double_clicked() {
                            paste = Some(i);
                        }
                        if ui
                            .small_button("✕")
                            .on_hover_text("Quitar del historial")
                            .clicked()
                        {
                            remove = Some(i);
                        }
                    });
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(n > 0, Button::new("Pegar")).clicked() {
                    paste = Some(*sel);
                }
                clear = ui.add_enabled(n > 0, Button::new("Vaciar")).clicked();
                close = ui.button("Cerrar").clicked();
            });
        });
        if let Some(i) = remove {
            self.ws.clip.remove(i);
            *sel = (*sel).min(self.ws.clip.entries().len().saturating_sub(1));
        }
        if clear {
            self.ws.clip.clear();
        }
        if let Some(i) = paste {
            self.dialog = None;
            self.paste_history(i);
            return false;
        }
        !(close || r.should_close())
    }

    fn undo_dialog(&mut self, ctx: &Context) -> bool {
        let (undo, redo) = self.tabs[self.active].doc.undo_history();
        let mut undo_n = 0usize;
        let mut redo_n = 0usize;
        let mut clear = false;
        let mut close = false;
        let describe = |s: &myedit_core::UndoStepInfo| -> String {
            let at =
                s.at.map_or_else(String::new, |a| format!(" en {}", format::num(a)));
            match s.kind {
                UndoKind::Typing => format!("Escritura: {}{at}", format::size(s.inserted)),
                UndoKind::Insert => format!("Inserción: {}{at}", format::size(s.inserted)),
                UndoKind::Delete => format!("Borrado: {}{at}", format::size(s.deleted)),
                UndoKind::Replace => format!(
                    "Sustitución: −{} +{}{at}",
                    format::size(s.deleted),
                    format::size(s.inserted)
                ),
                UndoKind::Bulk => "Operación masiva (reemplazar todo, conversión…)".into(),
            }
        };
        let r = egui::Modal::new(egui::Id::unique("ws-undo")).show(ctx, |ui| {
            ui.set_min_width(460.0);
            ui.heading(crate::i18n::tr("Historial de deshacer"));
            ui.label(RichText::new("Clic en un paso para volver hasta él.").weak());
            ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                for (i, s) in redo.iter().enumerate().rev() {
                    if ui
                        .selectable_label(false, RichText::new(format!("↷ {}", describe(s))).weak())
                        .on_hover_text("Rehacer hasta aquí")
                        .clicked()
                    {
                        redo_n = i + 1;
                    }
                }
                ui.label(RichText::new("▶ estado actual").strong());
                for (i, s) in undo.iter().enumerate() {
                    if ui
                        .selectable_label(false, format!("↶ {}", describe(s)))
                        .on_hover_text("Deshacer hasta antes de este paso")
                        .clicked()
                    {
                        undo_n = i + 1;
                    }
                }
                if undo.is_empty() && redo.is_empty() {
                    ui.label("No hay pasos.");
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!undo.is_empty(), Button::new("Deshacer todo"))
                    .clicked()
                {
                    undo_n = undo.len();
                }
                if ui
                    .add_enabled(!redo.is_empty(), Button::new("Rehacer todo"))
                    .clicked()
                {
                    redo_n = redo.len();
                }
                clear = ui
                    .add_enabled(
                        !undo.is_empty() || !redo.is_empty(),
                        Button::new("Borrar historial"),
                    )
                    .on_hover_text("Libera la memoria del historial; no se podrá deshacer")
                    .clicked();
                close = ui.button("Cerrar").clicked();
            });
        });
        if undo_n > 0 || redo_n > 0 {
            super::app_commands::edit_with(self, |t, out| {
                for _ in 0..undo_n {
                    t.ed.undo(&mut t.doc, out);
                }
                for _ in 0..redo_n {
                    t.ed.redo(&mut t.doc, out);
                }
            });
        }
        if clear {
            self.tabs[self.active].doc.clear_undo();
        }
        !(close || r.should_close())
    }

    fn prefs_dialog(&mut self, ctx: &Context, p: &mut Prefs, now: f64) -> bool {
        let mut close = false;
        let mut changed = false;
        let mut action: Option<&'static str> = None;
        // "Fuente…" opens display's font picker (Ver › Fuente…).
        let font_cmd = self.cmds.reg.get("view.font").map(|c| c.id);
        let r = egui::Modal::new(egui::Id::unique("ws-prefs")).show(ctx, |ui| {
            ui.set_width(680.0);
            ui.horizontal(|ui| {
                ui.heading(crate::i18n::tr("Preferencias"));
                ui.add_space(24.0);
                let r = ui.add(
                    TextEdit::singleline(&mut p.search)
                        .hint_text("Buscar ajuste…")
                        .desired_width(240.0),
                );
                if std::mem::take(&mut p.focus_search) {
                    r.request_focus();
                }
            });
            ui.separator();
            let f = Filter(fold(p.search.trim()));
            ui.horizontal_top(|ui| {
                if f.0.is_empty() {
                    ui.vertical(|ui| {
                        ui.set_width(170.0);
                        for s in Section::ALL {
                            if ui.selectable_label(p.section == s, s.title()).clicked() {
                                p.section = s;
                            }
                        }
                    });
                    ui.add_space(12.0);
                }
                ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                    ui.set_width(if f.0.is_empty() { 470.0 } else { 660.0 });
                    ui.vertical(|ui| {
                        for s in Section::ALL {
                            if !f.0.is_empty() || s == p.section {
                                changed |= self.prefs_section(ui, s, &f, font_cmd, &mut action);
                            }
                        }
                    });
                });
            });
            ui.separator();
            ui.horizontal(|ui| {
                close = ui.button("Cerrar").clicked();
                ui.label(RichText::new("Los cambios se aplican y guardan al momento.").weak());
            });
        });
        if changed {
            self.ws
                .clip
                .set_max_entries(self.settings.workspace.clipboard_entries as usize);
            self.mark_settings(now);
        }
        match action {
            Some("font") => {
                if let Some(id) = font_cmd {
                    self.dialog = None;
                    let _ = self.run_command(ctx, id);
                    return false;
                }
            }
            Some("theme_colors") => {
                self.dialog = None;
                let _ = self.run_command(ctx, "view.theme_colors");
                return false;
            }
            Some("export") => self.export_settings(),
            Some("import") => self.import_settings(),
            Some("reset") => {
                self.dialog = Some(Dialog::Workspace(WsDialog::ConfirmReset));
                return false;
            }
            Some("backup_dir") => {
                if let Some(d) = rfd::FileDialog::new()
                    .set_title("Carpeta de copias de seguridad")
                    .pick_folder()
                {
                    self.settings.workspace.backup_dir = Some(d);
                    self.mark_settings(now);
                }
            }
            Some("templates") => self.open_templates_folder(),
            Some("forget_bookmarks") => {
                self.panels.store.clear();
                self.set_message("Se han olvidado los marcadores guardados");
            }
            _ => {}
        }
        !(close || r.should_close())
    }

    /// One section of the preferences (only the rows matching `f`).
    fn prefs_section(
        &mut self,
        ui: &mut Ui,
        s: Section,
        f: &Filter,
        font_cmd: Option<&'static str>,
        action: &mut Option<&'static str>,
    ) -> bool {
        let mut ch = false;
        let header = |ui: &mut Ui| {
            ui.label(RichText::new(s.title()).strong().size(15.0));
        };
        let st = &mut self.settings;
        match s {
            Section::General => {
                if f.hit("general sesion restaurar pestañas salida rapida guardar cambios recuperacion autoguardado instancia unica ventana actualizaciones recargar avisos duracion") {
                    header(ui);
                }
                let w = &mut st.workspace;
                if f.hit("restaurar sesion pestañas al iniciar") {
                    ch |= ui
                        .checkbox(
                            &mut w.restore_session,
                            "Restaurar las pestañas de la última sesión al iniciar",
                        )
                        .changed();
                }
                if f.hit("salida rapida hot exit cerrar sin preguntar cambios sin guardar") {
                    ch |= ui.checkbox(&mut w.hot_exit, "Salida rápida: al cerrar, conservar los cambios sin guardar para la próxima vez (sin preguntar)").changed();
                }
                if f.hit("recuperacion autoguardado segundos fallo") {
                    ui.horizontal(|ui| {
                        ui.label("Guardar datos de recuperación cada");
                        ch |= ui
                            .add(
                                egui::DragValue::new(&mut w.autosave_secs)
                                    .range(0..=3600)
                                    .suffix(" s"),
                            )
                            .changed();
                        ui.label(RichText::new("(0 = nunca)").weak());
                    });
                }
                if f.hit("guardar automaticamente archivos minutos autoguardado") {
                    ui.horizontal(|ui| {
                        ch |= ui
                            .checkbox(
                                &mut w.autosave_files,
                                "Guardar los archivos modificados cada",
                            )
                            .changed();
                        ch |= ui
                            .add(
                                egui::DragValue::new(&mut w.autosave_files_min)
                                    .range(1..=240)
                                    .suffix(" min"),
                            )
                            .changed();
                    });
                }
                if f.hit("instancia unica ventana abrir archivos misma ventana") {
                    ch |= ui
                        .checkbox(
                            &mut w.single_instance,
                            "Abrir los archivos en la ventana ya abierta (instancia única)",
                        )
                        .changed();
                }
                if f.hit("recargar automaticamente cambios en disco externo") {
                    ch |= ui.checkbox(&mut w.auto_reload, "Recargar sin preguntar los archivos que cambian en disco (si no tienen cambios)").changed();
                }
                if f.hit("avisos al abrir nul binario utf-8 fin de linea mezclado") {
                    ch |= ui.checkbox(&mut w.open_warnings, "Avisar al abrir de bytes NUL, UTF-8 no válido y finales de línea mezclados").changed();
                }
                if f.hit("duracion tiempo operacion barra de estado") {
                    ch |= ui.checkbox(&mut w.show_durations, "Mostrar en la barra de estado cuánto tardan el guardado y la indexación").changed();
                }
                if f.hit("tarjeta grafica dibujar procesador gpu cpu opengl memoria") {
                    ch |= ui
                        .checkbox(&mut st.graphics_card, "Dibujar con la tarjeta gráfica (al reiniciar)")
                        .on_hover_text("Sin marcar dibuja el procesador: My Edit arranca antes y ocupa menos memoria")
                        .changed();
                }
                if f.hit("actualizaciones buscar al iniciar") {
                    ch |= ui
                        .checkbox(&mut st.check_updates, "Buscar actualizaciones al iniciar")
                        .changed();
                }
                if f.hit("carpetas de confianza confiar git servidores de lenguaje seguridad") {
                    self.trust_prefs(ui);
                }
            }
            Section::Editor => {
                if f.hit("editor apariencia fuente tamaño tema ajuste de linea espacios") {
                    header(ui);
                }
                if f.hit("fuente tamaño letra zoom") {
                    ui.horizontal(|ui| {
                        ui.label("Tamaño de letra:");
                        ch |= ui
                            .add(
                                egui::Slider::new(&mut st.font_size, MIN_FONT_SIZE..=MAX_FONT_SIZE)
                                    .step_by(0.5),
                            )
                            .changed();
                        let b = ui.add_enabled(font_cmd.is_some(), Button::new("Fuente…"));
                        let b = b.on_disabled_hover_text(
                            "La elección de la familia de fuente está en el menú Ver",
                        );
                        if b.clicked() {
                            *action = Some("font");
                        }
                    });
                    let font = st.display.font.as_ref().map_or_else(
                        || "Monoespaciada integrada".to_string(),
                        |p| p.display().to_string(),
                    );
                    ui.label(RichText::new(format!("Fuente: {font}")).weak());
                }
                if f.hit("tema claro oscuro sistema colores") {
                    ui.horizontal(|ui| {
                        ui.label("Tema:");
                        for (t, n) in [
                            (Theme::System, "Según el sistema"),
                            (Theme::Light, "Claro"),
                            (Theme::Dark, "Oscuro"),
                        ] {
                            ch |= ui.radio_value(&mut st.theme, t, n).changed();
                        }
                        if ui.button("Colores del tema…").clicked() {
                            *action = Some("theme_colors");
                        }
                    });
                }
                if f.hit("ajuste de linea word wrap ventana columnas pagina sangria") {
                    ch |= ui
                        .checkbox(&mut st.word_wrap, "Ajuste de línea (hasta 50 MB)")
                        .changed();
                    let d = &mut st.display;
                    ui.horizontal(|ui| {
                        ui.label("Ajustar:");
                        for (v, n) in [
                            (WrapMode::Window, "Al ancho de la ventana"),
                            (WrapMode::Column, "A un número de columnas"),
                            (WrapMode::Page, "Al ancho de la página"),
                        ] {
                            ch |= ui.radio_value(&mut d.wrap_mode, v, n).changed();
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Columnas del ajuste:");
                        ch |= ui
                            .add(egui::DragValue::new(&mut d.wrap_column).range(10..=1000))
                            .changed();
                        ch |= ui
                            .checkbox(&mut d.wrap_indent, "Mantener la sangría al ajustar")
                            .changed();
                    });
                }
                if f.hit("tabulacion tabulador ancho espacios sangria") {
                    let d = &mut st.display;
                    ui.horizontal(|ui| {
                        ui.label("Ancho de tabulación:");
                        ch |= ui
                            .add(egui::DragValue::new(&mut d.tab_width).range(1..=16))
                            .changed();
                        ch |= ui
                            .checkbox(
                                &mut d.insert_spaces,
                                "Insertar espacios en lugar de tabuladores",
                            )
                            .changed();
                    });
                    let langs: Vec<String> = d
                        .languages
                        .iter()
                        .filter_map(|(id, li)| {
                            let w = li.tab_width.map(|w| format!("ancho {w}"));
                            let s = li
                                .insert_spaces
                                .map(|s| if s { "espacios" } else { "tabuladores" }.to_string());
                            let parts: Vec<String> = [w, s].into_iter().flatten().collect();
                            (!parts.is_empty()).then(|| {
                                let name = crate::highlight::language_index(id)
                                    .map_or(id.as_str(), |i| LANGUAGES[i].name);
                                format!("{name}: {}", parts.join(", "))
                            })
                        })
                        .collect();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(if langs.is_empty() {
                            "Sin ajustes por lenguaje (Ver › Tabulación y sangría los fija para el lenguaje del documento).".to_string()
                        } else {
                            format!("Por lenguaje: {}", langs.join(" · "))
                        }).weak());
                        if !langs.is_empty() && ui.small_button("Quitar").clicked() {
                            d.languages.clear();
                            ch = true;
                        }
                    });
                }
                if f.hit("resaltado sintaxis numeros de linea regla linea actual guias sangria columna palabra parentesis cambios minimapa marcas barra") {
                    let d = &mut st.display;
                    egui::Grid::new("ws-display").num_columns(2).show(ui, |ui| {
                        let mut row = |ui: &mut Ui, v: &mut bool, n: &str, end: bool| {
                            ch |= ui.checkbox(v, n).changed();
                            if end {
                                ui.end_row();
                            }
                        };
                        row(ui, &mut d.syntax, "Resaltado de sintaxis", false);
                        row(ui, &mut d.line_numbers, "Números de línea", true);
                        row(ui, &mut d.relative_numbers, "Números relativos", false);
                        row(ui, &mut d.ruler, "Regla", true);
                        row(ui, &mut d.current_line, "Resaltar la línea actual", false);
                        row(ui, &mut d.indent_guides, "Guías de sangría", true);
                        row(ui, &mut d.column_guides_on, "Guías de columna", false);
                        row(ui, &mut d.highlight_word, "Resaltar la palabra del cursor", true);
                        row(ui, &mut d.bracket_match, "Paréntesis parejos", false);
                        row(ui, &mut d.change_marks, "Marcar las líneas cambiadas", true);
                        row(ui, &mut st.minimap, "Minimapa", false);
                        row(ui, &mut st.scroll_marks, "Marcas en la barra de desplazamiento", true);
                    });
                }
                if f.hit("mostrar espacios en blanco tabuladores") {
                    ch |= ui
                        .checkbox(&mut st.show_whitespace, "Mostrar espacios en blanco")
                        .changed();
                }
            }
            Section::Archivos => {
                if f.hit("archivos documentos nuevos fin de linea copias de seguridad lectura grandes plantillas") {
                    header(ui);
                }
                let w = &mut st.workspace;
                if f.hit("fin de linea documentos nuevos crlf lf") {
                    ui.horizontal(|ui| {
                        ui.label("Fin de línea de los documentos nuevos:");
                        for (v, n) in [
                            (NewEol::System, "Del sistema"),
                            (NewEol::CrLf, "CRLF"),
                            (NewEol::Lf, "LF"),
                        ] {
                            ch |= ui.radio_value(&mut w.new_eol, v, n).changed();
                        }
                    });
                }
                if f.hit("copias de seguridad backup bak carpeta") {
                    ui.horizontal(|ui| {
                        ui.label("Copia de seguridad al guardar:");
                        for (v, n) in [
                            (BackupMode::Off, "No"),
                            (BackupMode::SameFolder, "«.bak» junto al archivo"),
                            (BackupMode::Folder, "En una carpeta, con fecha"),
                        ] {
                            ch |= ui.radio_value(&mut w.backup, v, n).changed();
                        }
                    });
                    if w.backup == BackupMode::Folder {
                        ui.horizontal(|ui| {
                            ui.label(w.backup_dir.as_ref().map_or_else(
                                || "(sin carpeta)".into(),
                                |d| d.display().to_string(),
                            ));
                            if ui.button("Elegir carpeta…").clicked() {
                                *action = Some("backup_dir");
                            }
                        });
                    }
                }
                if f.hit("lectura archivos grandes cache sin cache") {
                    ui.horizontal(|ui| {
                        ui.label("Lectura de archivos grandes:");
                        for (v, n) in [
                            (LargeFileReads::Auto, "Automático"),
                            (LargeFileReads::Cached, "Usar caché"),
                            (LargeFileReads::Uncached, "Sin caché"),
                        ] {
                            ch |= ui.radio_value(&mut st.large_file_reads, v, n).changed();
                        }
                    });
                }
                if f.hit("plantillas archivo nuevo carpeta")
                    && ui.button("Abrir la carpeta de plantillas").clicked()
                {
                    *action = Some("templates");
                }
            }
            Section::Codificaciones => {
                if f.hit("codificaciones lista menus utf-8 windows iso") {
                    header(ui);
                    ui.label(RichText::new("Codificaciones de los menús «Volver a abrir con», «Convertir a» y «Guardar como». Sin ninguna marcada se usa la lista predeterminada.").weak());
                    let w = &mut st.workspace;
                    egui::Grid::new("ws-encs").num_columns(3).show(ui, |ui| {
                        for (k, e) in all_encodings().into_iter().enumerate() {
                            let name = e.name().to_string();
                            let mut on = w.encodings.contains(&name);
                            if ui.checkbox(&mut on, e.name()).changed() {
                                if on {
                                    w.encodings.push(name);
                                } else {
                                    w.encodings.retain(|n| *n != name);
                                }
                                ch = true;
                            }
                            if k % 3 == 2 {
                                ui.end_row();
                            }
                        }
                    });
                }
            }
            Section::Portapapeles => {
                if f.hit("portapapeles historial copiar al seleccionar fecha hora formato insertar")
                {
                    header(ui);
                }
                let w = &mut st.workspace;
                if f.hit("historial portapapeles entradas") {
                    ui.horizontal(|ui| {
                        ui.label("Entradas del historial del portapapeles:");
                        ch |= ui
                            .add(egui::DragValue::new(&mut w.clipboard_entries).range(1..=200))
                            .changed();
                    });
                }
                if f.hit("copiar al seleccionar auto copy") {
                    ch |= ui
                        .checkbox(&mut w.auto_copy, "Copiar al portapapeles al seleccionar")
                        .changed();
                }
                if f.hit("fecha hora formato insertar") {
                    ui.horizontal(|ui| {
                        ui.label("Formato de «Insertar fecha y hora»:");
                        ch |= ui
                            .add(TextEdit::singleline(&mut w.date_format).desired_width(180.0))
                            .changed();
                    });
                    let now = insert::now_local();
                    ui.label(
                        RichText::new(format!(
                            "Ejemplo: {}   (%d %m %Y %H %M %S %A %B %j…)",
                            insert::format_date(&w.date_format, &now)
                        ))
                        .weak(),
                    );
                }
            }
            Section::Herramientas => {
                if f.hit("herramientas externas programas variables") {
                    header(ui);
                    ui.label(
                        RichText::new(
                            "Variables: $(Path) $(Dir) $(FileName) $(SelText) $(Line) $(Col)",
                        )
                        .weak(),
                    );
                    let w = &mut st.workspace;
                    let mut remove = None;
                    for (i, t) in w.tools.iter_mut().enumerate() {
                        ui.group(|ui| {
                            egui::Grid::new(("ws-tool", i))
                                .num_columns(2)
                                .show(ui, |ui| {
                                    for (label, v) in [
                                        ("Nombre:", &mut t.name),
                                        ("Programa:", &mut t.command),
                                        ("Argumentos:", &mut t.args),
                                        ("Carpeta:", &mut t.cwd),
                                    ] {
                                        ui.label(label);
                                        ch |= ui
                                            .add(TextEdit::singleline(v).desired_width(300.0))
                                            .changed();
                                        ui.end_row();
                                    }
                                });
                            if ui.small_button("Quitar").clicked() {
                                remove = Some(i);
                            }
                        });
                    }
                    if let Some(i) = remove {
                        w.tools.remove(i);
                        ch = true;
                    }
                    if ui.button("Añadir herramienta").clicked() {
                        w.tools.push(ExternalTool {
                            name: "Nueva herramienta".into(),
                            ..Default::default()
                        });
                        ch = true;
                    }
                }
            }
            Section::Paneles => {
                let mut forget = false;
                ch |= super::panels::prefs_rows(ui, &mut st.panels, &|w| f.hit(w), &mut forget);
                if forget {
                    *action = Some("forget_bookmarks");
                }
            }
            Section::Ajustes => {
                if f.hit("importar exportar restablecer ajustes settings") {
                    header(ui);
                    ui.horizontal(|ui| {
                        if ui.button("Exportar ajustes…").clicked() {
                            *action = Some("export");
                        }
                        if ui.button("Importar ajustes…").clicked() {
                            *action = Some("import");
                        }
                        if ui.button("Restablecer todo…").clicked() {
                            *action = Some("reset");
                        }
                    });
                    if let Some(p) = Settings::file_path() {
                        ui.label(RichText::new(format!("Archivo: {}", p.display())).weak());
                    }
                }
            }
        }
        ch
    }

    pub(super) fn export_settings(&mut self) {
        let Some(p) = rfd::FileDialog::new()
            .set_title("Exportar ajustes")
            .set_file_name("myedit-ajustes.json")
            .add_filter("JSON", &["json"])
            .save_file()
        else {
            return;
        };
        match serde_json::to_vec_pretty(&self.settings)
            .map_err(std::io::Error::other)
            .and_then(|j| std::fs::write(&p, j))
        {
            Ok(()) => self.set_message(format!("Ajustes exportados a {}", p.display())),
            Err(e) => self.errors.push_back(format!("No se pudo exportar:\n{e}")),
        }
    }

    pub(super) fn import_settings(&mut self) {
        let Some(p) = rfd::FileDialog::new()
            .set_title("Importar ajustes")
            .add_filter("JSON", &["json"])
            .pick_file()
        else {
            return;
        };
        match std::fs::read(&p)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice::<Settings>(&b).map_err(|e| e.to_string()))
            .and_then(|s| crate::sync::imported(s, &self.settings).map_err(|e| e.to_string()))
        {
            Ok(s) => {
                self.settings = s;
                self.settings.font_size =
                    self.settings.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                self.settings.save();
                self.theme_applied = None;
                self.ws
                    .clip
                    .set_max_entries(self.settings.workspace.clipboard_entries as usize);
                self.set_message("Ajustes importados (la conexión de IA, el servidor MCP y las herramientas externas siguen siendo las de este equipo)");
            }
            Err(e) => self
                .errors
                .push_back(format!("No se pudieron importar los ajustes:\n{e}")),
        }
    }

    pub(super) fn templates_dir() -> Option<std::path::PathBuf> {
        crate::settings::config_dir().map(|d| d.join("plantillas"))
    }

    pub(super) fn open_templates_folder(&mut self) {
        let Some(d) = Self::templates_dir() else {
            return;
        };
        let _ = std::fs::create_dir_all(&d);
        let probe = d.join(".");
        if let Err(e) = reveal_in_file_manager(&probe) {
            self.errors
                .push_back(format!("No se pudo abrir la carpeta:\n{e}"));
        }
    }
}

fn tab_menu(ui: &mut Ui, t: &Tab, i: usize, act: &mut Option<TabAction>) {
    let has_path = t.doc.path().is_some();
    let mut item = |ui: &mut Ui, enabled: bool, label: &str, a: TabAction| {
        if ui.add_enabled(enabled, Button::new(label)).clicked() {
            *act = Some(a);
            ui.close();
        }
    };
    item(ui, true, "Cerrar", TabAction::Close(i));
    item(
        ui,
        true,
        "Cerrar las demás",
        TabAction::CloseMany(i, CloseWhich::Others),
    );
    item(
        ui,
        true,
        "Cerrar las de la derecha",
        TabAction::CloseMany(i, CloseWhich::Right),
    );
    item(
        ui,
        true,
        "Cerrar las de la izquierda",
        TabAction::CloseMany(i, CloseWhich::Left),
    );
    item(
        ui,
        true,
        "Cerrar las que no tienen cambios",
        TabAction::CloseMany(i, CloseWhich::Unmodified),
    );
    item(
        ui,
        true,
        "Cerrar todas",
        TabAction::CloseMany(i, CloseWhich::All),
    );
    ui.separator();
    item(
        ui,
        true,
        if t.ws.pinned {
            "Desfijar pestaña"
        } else {
            "Fijar pestaña"
        },
        TabAction::Pin(i),
    );
    item(
        ui,
        true,
        if t.ws.read_only {
            "Permitir edición"
        } else {
            "Solo lectura"
        },
        TabAction::ReadOnly(i),
    );
    ui.separator();
    item(ui, true, "Guardar", TabAction::Save(i));
    item(
        ui,
        has_path,
        "Recargar desde el disco",
        TabAction::Reload(i),
    );
    item(ui, has_path, "Renombrar…", TabAction::Rename(i));
    ui.separator();
    item(ui, has_path, "Copiar ruta completa", TabAction::CopyPath(i));
    item(ui, true, "Copiar nombre", TabAction::CopyName(i));
    item(ui, has_path, "Copiar carpeta", TabAction::CopyDir(i));
    item(
        ui,
        has_path,
        "Abrir carpeta contenedora",
        TabAction::Reveal(i),
    );
    item(ui, has_path, "Abrir terminal aquí", TabAction::Terminal(i));
    ui.separator();
    item(ui, true, "Propiedades…", TabAction::Properties(i));
}

/// `secs` since 1970 as a UTC date (properties dialog).
pub(super) fn format_epoch(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    // Civil from days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{d:02}/{m:02}/{y} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_and_fold() {
        assert_eq!(format_epoch(0), "01/01/1970 00:00:00 UTC");
        assert_eq!(format_epoch(1_772_323_200), "01/03/2026 00:00:00 UTC");
        assert_eq!(fold("Línea Única Ñ"), "linea unica n");
        assert!(Filter(fold("sesión")).hit("restaurar sesion"));
        assert!(!Filter("zzz".into()).hit("sesion"));
    }
}
