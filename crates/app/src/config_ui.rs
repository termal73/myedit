//! File-type configurations and settings synchronisation in the app
//! (0.8.0): the "Tipos de archivo" and "Sincronizar ajustes" dialogs,
//! their commands (Herramientas › Ajustes), what a file type changes in
//! the tabs and the synchronisation run. Child module of `app`; the
//! logic is in `crate::filetypes` and `crate::sync`.

use std::collections::BTreeMap;
use std::path::Path;

use eframe::egui::{self, Context, RichText, TextEdit, Ui};

use super::app_commands::AppRegistry;
use super::MyEditApp;
use crate::commands::{Command, Menu};
use crate::filetypes::{self, FileType};
use crate::highlight::LANGUAGES;
use crate::i18n::tr;
use crate::sync::{self, FileState, Plan};

/// State of this module's dialogs.
#[derive(Default)]
pub(super) struct ConfigUi {
    types: Option<TypesDialog>,
    sync: Option<SyncDialog>,
}

struct TypesDialog {
    work: Vec<FileType>,
    sel: usize,
}

struct SyncDialog {
    folder: String,
    /// Files in conflict, from the last run.
    conflicts: Vec<FileState>,
    note: String,
}

/// What a synchronisation run did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SyncOutcome {
    pub pushed: Vec<&'static str>,
    pub pulled: Vec<&'static str>,
    pub conflicts: Vec<FileState>,
}

impl MyEditApp {
    // ------------------------------------------------------------------
    // File types in the tabs
    // ------------------------------------------------------------------

    /// The file type of tab `idx` (by its file name).
    pub(super) fn tab_file_type(&self, idx: usize) -> Option<&FileType> {
        let p = self.tabs.get(idx)?.doc.path()?;
        let i = filetypes::type_for(&self.settings.file_types, p)?;
        self.settings.file_types.get(i)
    }

    /// Tab width and "insert spaces" of tab `idx`: its file type's, else
    /// the language's / general ones.
    pub(super) fn tab_indent(&self, idx: usize) -> (u32, bool) {
        let lang = self.tabs[idx].ed.display.hl.language();
        let (w, s) = self.settings.display.indent_for(lang);
        match self.tab_file_type(idx) {
            Some(t) => (t.tab_width().unwrap_or(w), t.insert_spaces.unwrap_or(s)),
            None => (w, s),
        }
    }

    /// Word wrap wanted for tab `idx`: its file type's, else the setting.
    pub(super) fn tab_wraps(&self, idx: usize) -> bool {
        self.tab_file_type(idx)
            .and_then(|t| t.wrap)
            .unwrap_or(self.settings.word_wrap)
    }

    /// Encoding for opening `path` when none was asked for: its file
    /// type's, for files without a byte-order mark.
    pub(super) fn type_open_encoding(&self, path: &Path) -> Option<myedit_core::Encoding> {
        let i = filetypes::type_for(&self.settings.file_types, path)?;
        let enc = self.settings.file_types[i].encoding()?;
        let mut head = [0u8; 4];
        let n = std::fs::File::open(path)
            .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
            .unwrap_or(0);
        let (_, bom, _) = myedit_core::detect_encoding(&head[..n]);
        (!bom).then_some(enc)
    }

    /// Once per frame: a tab that gets a file type (opened, saved under a
    /// new name, types edited) takes its open-time defaults once: the
    /// highlighting language (unless chosen by the user) and, for an
    /// empty document, the line ending and encoding.
    pub(super) fn sync_file_types(&mut self) {
        for i in 0..self.tabs.len() {
            let ty = self.tab_file_type(i).cloned();
            let name = ty.as_ref().map(|t| t.name.clone());
            if self.tabs[i].ws.file_type == name {
                continue;
            }
            let t = &mut self.tabs[i];
            if !matches!(
                t.doc.load_state(),
                myedit_core::LoadState::Ready | myedit_core::LoadState::Indexing { .. }
            ) {
                continue;
            }
            t.ws.file_type = name;
            let Some(ty) = ty else {
                continue;
            };
            if t.ws.language.is_none() {
                if let Some(l) = ty
                    .syntax
                    .as_deref()
                    .filter(|l| crate::highlight::language_index(l).is_some())
                {
                    t.ws.language = Some(l.to_string());
                }
            }
            if t.doc.byte_len() == 0 && !t.doc.is_dirty() {
                if let Some(le) = ty.line_ending() {
                    t.doc.set_line_ending(le);
                }
                if let Some(enc) = ty.encoding() {
                    let bom = !enc.bom().is_empty() && enc != myedit_core::Encoding::Utf8;
                    t.doc.set_encoding(enc, bom);
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Settings synchronisation
    // ------------------------------------------------------------------

    /// Synchronises `settings.json` and `keybindings.json` with the
    /// folder. `choose`: how to resolve conflicts (file name -> `Push` to
    /// keep this machine's, `Pull` to take the folder's); unresolved
    /// conflicts are returned and nothing is copied for them.
    pub(super) fn sync_settings_run(
        &mut self,
        choose: &BTreeMap<String, Plan>,
    ) -> Result<SyncOutcome, String> {
        let folder = sync::folder(&self.settings.sync)
            .ok_or_else(|| tr("No hay carpeta de sincronización").to_string())?;
        let local = crate::settings::config_dir()
            .ok_or_else(|| tr("No se encuentra la carpeta de configuración").to_string())?;
        // What is in memory goes to disk first.
        if crate::settings::refused_now() {
            return Err(tr("Los ajustes no se pueden guardar ahora").into());
        }
        self.settings.save();
        let _ = self.cmds.overrides.save();
        let mut bases = self.settings.sync.bases.clone();
        let states = sync::inspect(&local, &folder, &bases).map_err(|e| e.to_string())?;
        let mut out = SyncOutcome::default();
        let mut todo = Vec::new();
        for f in states {
            let plan = match f.plan {
                Plan::Conflict => match choose.get(f.name) {
                    Some(p) => *p,
                    None => {
                        out.conflicts.push(f);
                        continue;
                    }
                },
                p => p,
            };
            todo.push((f, plan));
        }
        // Every file to copy is checked first: one invalid file refuses the
        // whole synchronisation, before anything is written.
        for (f, plan) in &todo {
            let r = match plan {
                Plan::Push => sync::validate(&local, f.name, "este equipo"),
                Plan::Pull => sync::validate(&folder, f.name, "la carpeta"),
                _ => Ok(()),
            };
            r.map_err(|e| e.to_string())?;
        }
        let mut failure = None;
        for (f, plan) in todo {
            let r = match plan {
                Plan::InSync => Ok(f
                    .local
                    .as_ref()
                    .or(f.remote.as_ref())
                    .map(|s| s.hash.clone())),
                Plan::Push => sync::push(&local, &folder, f.name).map(Some),
                Plan::Pull => sync::pull(&local, &folder, f.name).map(Some),
                Plan::Conflict => unreachable!(),
            };
            let h = match r {
                Ok(h) => h,
                Err(e) => {
                    // An invalid file already names itself in the message.
                    failure = Some(match e.kind() {
                        std::io::ErrorKind::InvalidData => e.to_string(),
                        _ => format!("{}: {e}", f.name),
                    });
                    // What was already copied is still applied below.
                    break;
                }
            };
            match h {
                Some(h) => {
                    bases.insert(f.name.to_string(), h);
                }
                None => {
                    bases.remove(f.name);
                }
            }
            match plan {
                Plan::Push => out.pushed.push(f.name),
                Plan::Pull => out.pulled.push(f.name),
                _ => {}
            }
        }
        if out.pulled.contains(&sync::FILES[0]) {
            let folder_text = self.settings.sync.folder.clone();
            self.settings = crate::settings::Settings::load();
            self.settings.sync.folder = folder_text;
            self.settings.font_size = self.settings.font_size.clamp(
                crate::settings::MIN_FONT_SIZE,
                crate::settings::MAX_FONT_SIZE,
            );
            self.theme_applied = None;
            self.ws
                .clip
                .set_max_entries(self.settings.workspace.clipboard_entries as usize);
            for t in &mut self.tabs {
                t.ws.file_type = None;
            }
        }
        if out.pulled.contains(&sync::FILES[1]) {
            self.cmds.overrides = crate::keybindings::Overrides::load();
            self.cmds.rebuild();
        }
        self.settings.sync.bases = bases;
        self.settings.save();
        match failure {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    fn sync_now(&mut self, choose: &BTreeMap<String, Plan>) {
        match self.sync_settings_run(choose) {
            Ok(o) if o.conflicts.is_empty() => {
                let mut parts = Vec::new();
                if !o.pushed.is_empty() {
                    parts.push(format!("{} {}", tr("enviado:"), o.pushed.join(", ")));
                }
                if !o.pulled.is_empty() {
                    parts.push(format!("{} {}", tr("recibido:"), o.pulled.join(", ")));
                }
                let m = if parts.is_empty() {
                    tr("Ajustes sincronizados: ya estaban al día").to_string()
                } else {
                    format!("{} ({})", tr("Ajustes sincronizados"), parts.join("; "))
                };
                if let Some(d) = &mut self.config.sync {
                    d.conflicts.clear();
                    d.note = m.clone();
                }
                self.set_message(m);
            }
            Ok(o) => {
                let n = o.conflicts.len();
                let d = self.config.sync.get_or_insert_with(|| SyncDialog {
                    folder: self.settings.sync.folder.clone(),
                    conflicts: Vec::new(),
                    note: String::new(),
                });
                d.conflicts = o.conflicts;
                d.note = tr("Los dos lados han cambiado: elige qué versión se queda").into();
                self.set_message(format!("{}: {n}", tr("Conflictos de sincronización")));
            }
            Err(e) => {
                if let Some(d) = &mut self.config.sync {
                    d.note = e.clone();
                }
                self.errors.push_back(format!(
                    "{}:\n{e}",
                    tr("No se pudieron sincronizar los ajustes")
                ));
            }
        }
    }

    // ------------------------------------------------------------------
    // Dialogs
    // ------------------------------------------------------------------

    pub(super) fn config_modal_open(&self) -> bool {
        self.config.types.is_some() || self.config.sync.is_some()
    }

    pub(super) fn open_file_types(&mut self) {
        self.config.types = Some(TypesDialog {
            work: self.settings.file_types.clone(),
            sel: 0,
        });
    }

    pub(super) fn open_sync_dialog(&mut self) {
        self.config.sync = Some(SyncDialog {
            folder: self.settings.sync.folder.clone(),
            conflicts: Vec::new(),
            note: String::new(),
        });
    }

    /// Saves the edited file types (and re-applies them to the tabs).
    pub(super) fn set_file_types(&mut self, ctx: &Context, types: Vec<FileType>) {
        self.settings.file_types = types;
        for t in &mut self.tabs {
            t.ws.file_type = None;
        }
        self.mark_settings(ctx.input(|i| i.time));
    }

    pub(super) fn config_dialogs(&mut self, ctx: &Context) {
        self.types_dialog(ctx);
        self.sync_dialog(ctx);
    }

    fn types_dialog(&mut self, ctx: &Context) {
        let Some(mut d) = self.config.types.take() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        let encodings = super::save_encodings();
        egui::Window::new(tr("Tipos de archivo"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(620.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(tr(
                        "Valores por extensión: tabulación, ajuste y resaltado mientras la pestaña tiene ese archivo; codificación al abrir archivos sin BOM; fin de línea y codificación de los archivos vacíos.",
                    ))
                    .small()
                    .weak(),
                );
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(170.0);
                        egui::ScrollArea::vertical()
                            .id_salt("ft-types-list")
                            .max_height(260.0)
                            .show(ui, |ui| {
                                for (i, t) in d.work.iter().enumerate() {
                                    let label = if t.name.is_empty() {
                                        tr("(sin nombre)").to_string()
                                    } else {
                                        t.name.clone()
                                    };
                                    if ui.selectable_label(d.sel == i, label).clicked() {
                                        d.sel = i;
                                    }
                                }
                            });
                        ui.horizontal(|ui| {
                            if ui.button(tr("Nuevo")).clicked() {
                                d.work.push(FileType {
                                    name: tr("Nuevo tipo").into(),
                                    ..Default::default()
                                });
                                d.sel = d.work.len() - 1;
                            }
                            if ui
                                .add_enabled(d.sel < d.work.len(), egui::Button::new(tr("Quitar")))
                                .clicked()
                            {
                                d.work.remove(d.sel);
                                d.sel = d.sel.saturating_sub(1);
                            }
                        });
                    });
                    ui.separator();
                    if let Some(t) = d.work.get_mut(d.sel) {
                        type_form(ui, t, &encodings);
                    } else {
                        ui.label(RichText::new(tr("No hay tipos de archivo.")).weak());
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button(tr("Guardar")).clicked() {
                        save = true;
                    }
                    if ui.button(tr("Cancelar")).clicked() {
                        cancel = true;
                    }
                });
            });
        if save {
            self.set_file_types(ctx, d.work);
            self.set_message(tr("Tipos de archivo guardados"));
            self.focus_editor = true;
        } else if open && !cancel {
            self.config.types = Some(d);
        } else {
            self.focus_editor = true;
        }
    }

    fn sync_dialog(&mut self, ctx: &Context) {
        let Some(mut d) = self.config.sync.take() else {
            return;
        };
        let mut open = true;
        let mut close = false;
        let mut run = false;
        let mut choose = BTreeMap::new();
        egui::Window::new(tr("Sincronizar ajustes"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(520.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(tr(
                        "Copia settings.json y keybindings.json a una carpeta (por ejemplo, de un NAS) y desde ella. Sin servicios en la nube: copias de archivos.",
                    ))
                    .small()
                    .weak(),
                );
                ui.horizontal(|ui| {
                    ui.label(tr("Carpeta:"));
                    let w = (ui.available_width() - 90.0).max(160.0);
                    ui.add(TextEdit::singleline(&mut d.folder).desired_width(w));
                    if ui.button(tr("Examinar…")).clicked() {
                        if let Some(p) = rfd::FileDialog::new()
                            .set_title(tr("Carpeta de sincronización"))
                            .pick_folder()
                        {
                            d.folder = p.to_string_lossy().into_owned();
                        }
                    }
                });
                for f in &d.conflicts {
                    ui.separator();
                    ui.label(RichText::new(f.name).strong());
                    ui.label(format!(
                        "{} {}",
                        tr("Este equipo:"),
                        when(f.local.as_ref().and_then(|s| s.modified))
                    ));
                    ui.label(format!(
                        "{} {}",
                        tr("Carpeta:"),
                        when(f.remote.as_ref().and_then(|s| s.modified))
                    ));
                    ui.horizontal(|ui| {
                        if ui.button(tr("Quedarse con la de este equipo")).clicked() {
                            choose.insert(f.name.to_string(), Plan::Push);
                        }
                        if ui.button(tr("Usar la de la carpeta")).clicked() {
                            choose.insert(f.name.to_string(), Plan::Pull);
                        }
                    });
                }
                if !d.note.is_empty() {
                    ui.label(RichText::new(&d.note).weak());
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button(tr("Sincronizar ahora")).clicked() {
                        run = true;
                    }
                    if ui.button(tr("Cerrar")).clicked() {
                        close = true;
                    }
                });
            });
        let folder_changed = d.folder.trim() != self.settings.sync.folder;
        if (run || !choose.is_empty() || close || !open) && folder_changed {
            self.settings.sync.folder = d.folder.trim().to_string();
            // A different folder starts from scratch.
            self.settings.sync.bases.clear();
            self.mark_settings(ctx.input(|i| i.time));
        }
        if close || !open {
            self.focus_editor = true;
            return;
        }
        self.config.sync = Some(d);
        if run || !choose.is_empty() {
            self.sync_now(&choose);
        }
    }
}

/// Date and time of a file, or a dash.
fn when(t: Option<std::time::SystemTime>) -> String {
    t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| super::ws_ui::format_epoch(d.as_secs()))
        .unwrap_or_else(|| "—".into())
}

/// Tri-state choice: general setting, yes, no.
fn tri(ui: &mut Ui, id: &str, v: &mut Option<bool>) {
    let label = |v: Option<bool>| match v {
        None => tr("(general)"),
        Some(true) => tr("Sí"),
        Some(false) => tr("No"),
    };
    egui::ComboBox::from_id_salt(id)
        .selected_text(label(*v))
        .show_ui(ui, |ui| {
            for o in [None, Some(true), Some(false)] {
                ui.selectable_value(v, o, label(o));
            }
        });
}

fn type_form(ui: &mut Ui, t: &mut FileType, encodings: &[myedit_core::Encoding]) {
    egui::Grid::new("ft-type-form")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label(tr("Nombre:"));
            ui.add(TextEdit::singleline(&mut t.name).desired_width(260.0));
            ui.end_row();
            ui.label(tr("Extensiones:"));
            ui.add(
                TextEdit::singleline(&mut t.extensions)
                    .hint_text("md markdown")
                    .desired_width(260.0),
            );
            ui.end_row();
            ui.label(tr("Ancho de tabulación:"));
            ui.horizontal(|ui| {
                let mut on = t.tab_width.is_some();
                if ui.checkbox(&mut on, "").changed() {
                    t.tab_width = on.then_some(4);
                }
                if let Some(w) = &mut t.tab_width {
                    ui.add(egui::DragValue::new(w).range(1..=16));
                } else {
                    ui.label(RichText::new(tr("(general)")).weak());
                }
            });
            ui.end_row();
            ui.label(tr("Tab inserta espacios:"));
            tri(ui, "ft-spaces", &mut t.insert_spaces);
            ui.end_row();
            ui.label(tr("Ajuste de línea:"));
            tri(ui, "ft-wrap", &mut t.wrap);
            ui.end_row();
            ui.label(tr("Resaltado:"));
            let cur = t
                .syntax
                .as_deref()
                .and_then(crate::highlight::language_index)
                .map_or(tr("(automático)"), |i| tr(LANGUAGES[i].name));
            egui::ComboBox::from_id_salt("ft-syntax")
                .selected_text(cur)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut t.syntax, None, tr("(automático)"));
                    for l in LANGUAGES {
                        ui.selectable_value(&mut t.syntax, Some(l.id.to_string()), tr(l.name));
                    }
                });
            ui.end_row();
            ui.label(tr("Codificación:"));
            egui::ComboBox::from_id_salt("ft-encoding")
                .selected_text(
                    t.encoding
                        .clone()
                        .unwrap_or_else(|| tr("(detectar)").into()),
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut t.encoding, None, tr("(detectar)"));
                    for e in encodings {
                        ui.selectable_value(&mut t.encoding, Some(e.name().to_string()), e.name());
                    }
                });
            ui.end_row();
            ui.label(tr("Fin de línea:"));
            egui::ComboBox::from_id_salt("ft-eol")
                .selected_text(
                    t.eol
                        .clone()
                        .map_or(tr("(general)").to_string(), |e| e.to_uppercase()),
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut t.eol, None, tr("(general)"));
                    for e in ["crlf", "lf", "cr"] {
                        ui.selectable_value(&mut t.eol, Some(e.to_string()), e.to_uppercase());
                    }
                });
            ui.end_row();
        });
}

/// Registers the commands of this module (Herramientas › Ajustes).
pub(super) fn register(r: &mut AppRegistry) {
    let m = Menu::Herramientas;
    r.add(
        Command::new(
            "tools.file_types",
            "Tipos de archivo…",
            m,
            |a: &mut MyEditApp, _| a.open_file_types(),
        )
        .tooltip("Tabulación, ajuste, resaltado, codificación y fin de línea por extensión")
        .menu(80)
        .submenu("Ajustes"),
    );
    r.add(
        Command::new(
            "tools.sync_settings",
            "Sincronizar ajustes…",
            m,
            |a: &mut MyEditApp, _| a.open_sync_dialog(),
        )
        .tooltip("Copia los ajustes y los atajos a una carpeta (NAS, unidad USB…) y desde ella")
        .menu(80)
        .submenu("Ajustes"),
    );
    r.add(
        Command::new(
            "tools.sync_now",
            "Sincronizar ajustes ahora",
            m,
            |a: &mut MyEditApp, _| {
                if a.settings.sync.folder.trim().is_empty() {
                    a.open_sync_dialog();
                } else {
                    a.sync_now(&BTreeMap::new());
                }
            },
        )
        .menu(80)
        .submenu("Ajustes"),
    );
}
