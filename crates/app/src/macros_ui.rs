//! The "Macros" menu and everything the application needs for macros
//! (`crate::macros`): running them a little every frame (the UI stays
//! responsive), the stop bar, the output panel with clickable errors, the
//! alert / confirm / prompt dialogs, recording, the macro list as dynamic
//! commands, the settings dialog and the open / save events.
//!
//! Child module of `app` (like `feature_commands.rs`) so it can implement
//! [`Host`] directly on the application.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eframe::egui::{self, Align, Context, Key, Layout, RichText, TextEdit, Ui};
use myedit_core::{Document, Encoding};
use serde_json::{json, Value};

use super::app_commands::AppRegistry;
use super::MyEditApp;
use crate::commands::{Command, Menu, Scope};
use crate::editor::Editor;
use crate::macros::library::{self, Entry, MacroConfig};
use crate::macros::model::{locked_error, Ask, FilesSearch, Host};
use crate::macros::recorder::{self, FindOpts, Recorder};
use crate::macros::source;
use crate::macros::{outcome_text, Outcome, RunOptions, Runner, Script};

/// Time given to a running macro per frame.
const FRAME_BUDGET: Duration = Duration::from_millis(12);
/// Lines kept in the output panel.
const MAX_OUTPUT: usize = 5_000;
/// Reason shown when the user tries to type while a macro runs.
const LOCK_RUNNING: &str = "Se está ejecutando una macro (Macros › Detener)";

/// One line of the output panel; errors point at a file and line.
struct OutLine {
    text: String,
    error: bool,
    jump: Option<(PathBuf, u32)>,
}

/// Dialogs of the macro feature (drawn on top of the editor).
enum MacroDialog {
    /// "Ejecutar con argumentos…".
    Args {
        path: PathBuf,
        input: String,
    },
    /// Answer to a prompt() being typed.
    Prompt {
        input: String,
        focus: bool,
    },
    Settings(Box<SettingsForm>),
}

struct SettingsForm {
    folder: String,
    emeditor: String,
    timeout: String,
    one_undo: bool,
    on_open: Vec<PathBuf>,
    on_save: Vec<PathBuf>,
}

/// A macro waiting to run (events while another one runs).
struct Queued {
    path: PathBuf,
    doc: Option<u64>,
    why: &'static str,
}

/// State of the macro feature.
pub(super) struct MacroUi {
    pub config: MacroConfig,
    pub entries: Vec<Entry>,
    runner: Option<Runner>,
    /// File of the running macro (error links).
    running_path: Option<PathBuf>,
    queue: VecDeque<Queued>,
    pub recorder: Option<Recorder>,
    output: Vec<OutLine>,
    /// Partial line written with `OutputBar.Write`.
    partial: String,
    pub output_open: bool,
    dialog: Option<MacroDialog>,
    /// Tabs opened / saved since the last frame (events).
    pub opened: Vec<u64>,
    pub saved: Vec<u64>,
    /// Last `status = ...` of a macro.
    status: String,
    #[cfg(feature = "e2e")]
    pub(super) e2e: Option<super::macro_e2e::MacroE2e>,
}

impl MacroUi {
    pub fn new() -> MacroUi {
        MacroUi {
            config: MacroConfig::load(),
            entries: library::entries(),
            runner: None,
            running_path: None,
            queue: VecDeque::new(),
            recorder: None,
            output: Vec::new(),
            partial: String::new(),
            output_open: false,
            dialog: None,
            opened: Vec::new(),
            saved: Vec::new(),
            status: String::new(),
            #[cfg(feature = "e2e")]
            e2e: super::macro_e2e::MacroE2e::from_env(),
        }
    }

    pub fn is_running(&self) -> bool {
        self.runner.is_some()
    }

    /// Why the user cannot edit right now (a macro is running).
    pub fn lock_reason(&self) -> Option<&'static str> {
        self.runner.is_some().then_some(LOCK_RUNNING)
    }

    /// A macro dialog is open (the editor and shortcuts wait).
    pub fn modal_open(&self) -> bool {
        self.dialog.is_some() || self.runner.as_ref().is_some_and(|r| r.question().is_some())
    }

    fn push_output(&mut self, text: &str, error: bool, jump: Option<(PathBuf, u32)>) {
        self.output.push(OutLine {
            text: text.to_string(),
            error,
            jump,
        });
        if self.output.len() > MAX_OUTPUT {
            let n = self.output.len() - MAX_OUTPUT;
            self.output.drain(..n);
        }
    }

    /// `OutputBar.Write`: text with line breaks.
    fn write(&mut self, text: &str) {
        let mut s = std::mem::take(&mut self.partial);
        s += text;
        let mut parts: Vec<&str> = s.split('\n').collect();
        let last = parts.pop().unwrap_or("").to_string();
        for p in parts {
            self.push_output(p.trim_end_matches('\r'), false, None);
        }
        self.partial = last;
        self.output_open = true;
    }

    /// e2e: answers the running macro's question.
    #[cfg(feature = "e2e")]
    pub fn e2e_answer(&mut self, v: Value) {
        if let Some(r) = &mut self.runner {
            r.answer(v);
        }
        self.dialog = None;
    }

    /// Text of the output panel (e2e).
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn output_text(&self) -> String {
        let mut s: String = self
            .output
            .iter()
            .map(|l| format!("{}\n", l.text))
            .collect();
        s += &self.partial;
        s
    }

    fn timeout(&self) -> Option<Duration> {
        (self.config.timeout_secs > 0).then(|| Duration::from_secs(self.config.timeout_secs))
    }

    fn save_config(&mut self) -> Result<(), String> {
        self.config.save()
    }
}

// ----------------------------------------------------------------------
// Host: the object model against the application
// ----------------------------------------------------------------------

/// The application seen by the object model during one frame.
struct AppHost<'a> {
    app: &'a mut MyEditApp,
    ctx: &'a Context,
}

fn clipboard_read() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok()
}

fn clipboard_write(ctx: &Context, s: &str) {
    let ok = arboard::Clipboard::new()
        .and_then(|mut c| c.set_text(s.to_string()))
        .is_ok();
    if !ok {
        ctx.copy_text(s.to_string());
    }
}

impl Host for AppHost<'_> {
    fn doc_ids(&self) -> Vec<u64> {
        self.app.tabs.iter().map(|t| t.id).collect()
    }

    fn active_id(&self) -> u64 {
        self.app.tabs[self.app.active].id
    }

    fn activate(&mut self, id: u64) -> bool {
        match self.app.tab_index(id) {
            Some(i) => {
                if i != self.app.active {
                    self.app.active = i;
                    self.app.on_tab_switch();
                }
                true
            }
            None => false,
        }
    }

    fn tab(&mut self, id: u64) -> Option<(&mut Document, &mut Editor)> {
        let i = self.app.tab_index(id)?;
        let t = &mut self.app.tabs[i];
        Some((&mut t.doc, &mut t.ed))
    }

    fn tab_ref(&self, id: u64) -> Option<(&Document, &Editor)> {
        let i = self.app.tab_index(id)?;
        let t = &self.app.tabs[i];
        Some((&t.doc, &t.ed))
    }

    fn edited(&mut self, id: u64) {
        if let Some(i) = self.app.tab_index(id) {
            let t = &mut self.app.tabs[i];
            t.matches.clear();
            t.mark_results_stale();
        }
    }

    fn new_file(&mut self) -> u64 {
        self.app.new_tab();
        self.app.tabs[self.app.active].id
    }

    fn open_file(&mut self, path: &Path, _enc: Option<Encoding>) -> Result<u64, String> {
        if !path.is_file() {
            return Err(format!("editor.OpenFile: no existe «{}»", path.display()));
        }
        let errors = self.app.errors.len();
        self.app.open_path(path.to_path_buf());
        if self.app.errors.len() > errors {
            return Err(self.app.errors.pop_back().unwrap_or_default());
        }
        Ok(self.app.tabs[self.app.active].id)
    }

    fn close(&mut self, id: u64) -> Result<(), String> {
        let i = self
            .app
            .tab_index(id)
            .ok_or("El documento ya está cerrado")?;
        self.app.close_tab(i);
        Ok(())
    }

    fn run_command(&mut self, id: &str) -> Result<(), String> {
        if id.starts_with("macro.") {
            return Err("una macro no puede ejecutar otra macro".into());
        }
        // The editor is read-only for the user while a macro runs, not for
        // the commands the macro runs; the tab's own locks (read-only,
        // range, compare / git / fixed-width views...) still apply.
        let a = self.app.active;
        let own = self.lock(self.app.tabs[a].id);
        let id_tab = self.app.tabs[a].id;
        let version = self.app.tabs[a].doc.version();
        let before = self.app.message.take();
        self.app.sync_lock(a);
        let r = self.app.run_command(self.ctx, id);
        if let Some(t) = self.app.tabs.get_mut(self.app.active) {
            t.ed.set_read_only(Some(LOCK_RUNNING));
        }
        let said = self.app.message.as_ref().map(|m| m.0.clone());
        if said.is_none() {
            self.app.message = before;
        }
        if let (Err(e), Some(reason)) = (&r, &own) {
            if e.contains(reason.as_str()) {
                return Err(locked_error(reason));
            }
        }
        r?;
        // Refused by a lock: an error for the macro, like EmEditor's.
        if let Some(reason) = own {
            let refused = said.as_deref() == Some(reason.as_str());
            let unchanged = self
                .app
                .tab_index(id_tab)
                .is_some_and(|i| self.app.tabs[i].doc.version() == version);
            if refused && unchanged {
                return Err(locked_error(&reason));
            }
        }
        Ok(())
    }

    /// `document.Save` / `SaveAs` go through the same save as Ctrl+S /
    /// "Guardar como" (range write-back, verify after save, backups,
    /// conflicts, events).
    fn start_save(
        &mut self,
        id: u64,
        target: Option<&Path>,
        opts: myedit_core::SaveOptions,
    ) -> Option<Result<(), String>> {
        let Some(i) = self.app.tab_index(id) else {
            return Some(Err("El documento ya está cerrado".into()));
        };
        let errors = self.app.errors.len();
        let before = self.app.message.take();
        match target {
            Some(t) => {
                self.app.save_as_path(i, t.to_path_buf(), opts, false);
            }
            None => self.app.save_tab(i, false),
        }
        let started = self.app.tab_index(id).is_some_and(|i| {
            let t = &self.app.tabs[i];
            t.doc.is_saving() || t.range.as_ref().is_some_and(|r| r.writing)
        });
        if started {
            if self.app.message.is_none() {
                self.app.message = before;
            }
            return Some(Ok(()));
        }
        let why = if self.app.errors.len() > errors {
            self.app.errors.pop_back()
        } else {
            self.app.message.as_ref().map(|m| m.0.clone())
        };
        Some(Err(why.unwrap_or_else(|| "no se ha podido guardar".into())))
    }

    fn save_done(&mut self, id: u64) -> Option<Result<(), String>> {
        let Some(i) = self.app.tab_index(id) else {
            return Some(Ok(()));
        };
        let t = &self.app.tabs[i];
        let conflict =
            matches!(&self.app.dialog, Some(super::Dialog::SaveConflict { tab, .. }) if *tab == id);
        if t.doc.is_saving() || t.range.as_ref().is_some_and(|r| r.writing) || conflict {
            return None;
        }
        if t.has_unsaved() {
            let why = self
                .app
                .errors
                .back()
                .cloned()
                .unwrap_or_else(|| "no se ha guardado".into());
            return Some(Err(why));
        }
        Some(Ok(()))
    }

    fn lock(&self, id: u64) -> Option<String> {
        let i = self.app.tab_index(id)?;
        let replacing = self.app.replace_job.as_ref().is_some_and(|j| j.tab == id);
        self.app.tabs[i].lock_reason(replacing).map(str::to_string)
    }

    fn command_status(&self, id: &str) -> Option<(bool, bool)> {
        let reg = &self.app.cmds.reg;
        let c = reg.get(id)?;
        Some((
            c.is_enabled(self.app).is_ok(),
            c.checked.is_some_and(|f| f(self.app)),
        ))
    }

    fn busy(&self) -> bool {
        self.app.transform_job.is_some()
            || self.app.replace_job.is_some()
            || self.app.find_job.is_some()
    }

    fn output(&mut self, text: &str) {
        self.app.macros.write(text);
    }

    fn output_clear(&mut self) {
        self.app.macros.output.clear();
        self.app.macros.partial.clear();
    }

    fn output_visible(&self) -> bool {
        self.app.macros.output_open
    }

    fn set_output_visible(&mut self, v: bool) {
        self.app.macros.output_open = v;
    }

    fn status(&self) -> String {
        self.app.macros.status.clone()
    }

    fn set_status(&mut self, s: &str) {
        self.app.macros.status = s.to_string();
        self.app.set_message(s);
    }

    fn clipboard_get(&mut self) -> Option<String> {
        clipboard_read()
    }

    fn clipboard_set(&mut self, s: &str) {
        clipboard_write(self.ctx, s);
    }

    fn find_in_files(&mut self, req: FilesSearch) -> Result<(), String> {
        if !req.folder.is_dir() {
            return Err(format!(
                "Buscar en archivos: no existe la carpeta «{}»",
                req.folder.display()
            ));
        }
        let gc = self.app.grep_context();
        let g = &mut self.app.grep;
        g.open(req.replacement.is_some(), &gc);
        g.folder = req.folder.display().to_string();
        g.query = req.query;
        g.include = req.include;
        g.regex = req.regex;
        g.match_case = req.match_case;
        g.whole_word = req.whole_word;
        if let Some(r) = req.replacement {
            // The replacement is confirmed by the user in the dialog.
            g.replacement = r;
        }
        g.start_search();
        Ok(())
    }

    fn profile_path(&self) -> Option<PathBuf> {
        crate::settings::config_dir().map(|d| d.join("macro_profile.json"))
    }

    fn page_rows(&self, id: u64) -> u64 {
        self.tab_ref(id)
            .map_or(30, |(_, ed)| ed.view_top().2 as u64)
    }

    fn read_only(&self, id: u64) -> Option<bool> {
        let i = self.app.tab_index(id)?;
        Some(self.app.tabs[i].ws.read_only)
    }

    fn set_read_only(&mut self, id: u64, on: bool) -> Result<(), String> {
        let i = self
            .app
            .tab_index(id)
            .ok_or("El documento ya está cerrado")?;
        if self.app.tabs[i].ws.read_only != on {
            self.app.toggle_read_only(i);
        }
        Ok(())
    }

    #[cfg(all(windows, feature = "emeditor-plugins"))]
    fn execute_plugin(&mut self, name: &str) -> Result<(), String> {
        let stem = Path::new(name)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let found = myedit_plugins::plugins().into_iter().find(|p| {
            p.name.eq_ignore_ascii_case(name)
                || p.path
                    .file_stem()
                    .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(&stem))
        });
        match found {
            Some(p) => {
                myedit_plugins::run_command(p.index);
                Ok(())
            }
            None => Err(format!(
                "editor.ExecutePlugin(\"{name}\"): no hay ningún plug-in instalado con ese nombre"
            )),
        }
    }

    fn compare(
        &mut self,
        left: Option<&Path>,
        right: &Path,
        report: Option<&Path>,
    ) -> Result<(), String> {
        let open = |h: &mut Self, p: &Path| h.open_file(p, None);
        let left = match left {
            Some(p) => open(self, p)?,
            None => self.active_id(),
        };
        let right = open(self, right)?;
        self.app
            .start_compare(left, super::CompareTarget::Tab(right))?;
        match report {
            Some(r) => self.app.compare_report_to(r.to_path_buf()),
            None => Ok(()),
        }
    }

    fn active_string(&self, id: u64) -> Option<(String, String)> {
        let i = self.app.tab_index(id)?;
        self.app.active_string_at(i)
    }
}

// ----------------------------------------------------------------------
// Commands
// ----------------------------------------------------------------------

fn running(a: &MyEditApp) -> Result<(), &'static str> {
    if a.macros.is_running() {
        Ok(())
    } else {
        Err("No se está ejecutando ninguna macro")
    }
}

fn idle(a: &MyEditApp) -> Result<(), &'static str> {
    if a.macros.is_running() {
        Err("Ya se está ejecutando una macro")
    } else if a.macros.recorder.is_some() {
        Err("Detén la grabación antes de ejecutar una macro")
    } else {
        Ok(())
    }
}

fn not_running(a: &MyEditApp) -> Result<(), &'static str> {
    if a.macros.is_running() {
        Err("Se está ejecutando una macro")
    } else {
        Ok(())
    }
}

/// Submenu of Macros with the macro list.
const LIST_MENU: &str = "Mis macros";

/// The Macros menu, its commands and one dynamic command per macro.
/// `Ctrl+Shift+P` is the command palette, so "Ejecutar" is `Alt+Shift+P`.
pub(super) fn register(r: &mut AppRegistry) {
    let m = Menu::Macros;
    r.add(
        Command::<MyEditApp>::new("macro.run", "Ejecutar la macro actual", m, |a, ctx| {
            a.run_current(ctx, Vec::new())
        })
        .keys(&["Alt+Shift+P"])
        .enabled(idle)
        .tooltip("La última grabada o seleccionada; si no hay ninguna, pide un archivo")
        .menu(10),
    );
    r.add(
        Command::<MyEditApp>::new(
            "macro.record",
            "Iniciar o detener la grabación",
            m,
            |a, _| a.toggle_recording(),
        )
        .keys(&["Ctrl+Shift+R"])
        .enabled(not_running)
        .checked(|a| a.macros.recorder.is_some())
        .menu(10),
    );
    r.add(
        Command::<MyEditApp>::new(
            "macro.run_with_args",
            "Ejecutar con argumentos…",
            m,
            |a, _| a.ask_args(),
        )
        .enabled(idle)
        .menu(10),
    );
    r.add(
        Command::<MyEditApp>::new(
            "macro.run_file",
            "Ejecutar archivo de macro…",
            m,
            |a, ctx| {
                let start = a.macros.config.user_folder();
                let mut d = rfd::FileDialog::new()
                    .set_title("Ejecutar macro")
                    .add_filter("Macros (*.jsee, *.js)", &["jsee", "js"]);
                if let Some(dir) = start.filter(|d| d.is_dir()) {
                    d = d.set_directory(dir);
                }
                if let Some(p) = d.pick_file() {
                    a.start_file(ctx, &p, Vec::new(), None, "");
                }
            },
        )
        .enabled(idle)
        .menu(20),
    );
    r.add(
        Command::<MyEditApp>::new(
            "macro.run_clipboard",
            "Ejecutar macro del portapapeles",
            m,
            |a, _| a.run_clipboard(),
        )
        .enabled(idle)
        .menu(20),
    );
    r.add(
        Command::<MyEditApp>::new("macro.stop", "Detener la macro", m, |a, _| a.stop_macro())
            .enabled(running)
            .menu(20),
    );
    r.add(
        Command::<MyEditApp>::new("macro.edit", "Editar la macro actual", m, |a, _| {
            a.edit_current()
        })
        .menu(30),
    );
    r.add(
        Command::<MyEditApp>::new(
            "macro.save_recorded",
            "Guardar la macro grabada como…",
            m,
            |a, _| a.save_recorded_as(),
        )
        .enabled(|a| {
            if a.recorded_path().is_some_and(|p| p.is_file()) {
                Ok(())
            } else {
                Err("Todavía no se ha grabado ninguna macro")
            }
        })
        .menu(30),
    );
    r.add(
        Command::<MyEditApp>::new("macro.output", "Panel de salida de macros", m, |a, _| {
            a.macros.output_open = !a.macros.output_open
        })
        .checked(|a| a.macros.output_open)
        .menu(40),
    );
    r.add(
        Command::<MyEditApp>::new(
            "macro.open_folder",
            "Abrir la carpeta de macros",
            m,
            |a, _| a.open_macro_folder(),
        )
        .menu(50),
    );
    r.add(
        Command::<MyEditApp>::new(
            "macro.install_samples",
            "Instalar las macros de ejemplo",
            m,
            |a, _| {
                a.install_sample_macros();
            },
        )
        .tooltip("Sumar números, envolver en etiquetas, información de una IP y validar XML, en la carpeta de macros")
        .menu(50),
    );
    r.add(
        Command::<MyEditApp>::new(
            "macro.refresh",
            "Actualizar la lista de macros",
            m,
            |a, _| a.refresh_macros(),
        )
        .menu(50),
    );
    r.add(
        Command::<MyEditApp>::new("macro.settings", "Opciones de macros…", m, |a, _| {
            a.open_settings()
        })
        .menu(50),
    );
    // One command per macro (palette, shortcuts, "Mis macros").
    fn run_entry(a: &mut MyEditApp, ctx: &Context, i: usize) {
        let Some(e) = a.macros.entries.get(i).cloned() else {
            return;
        };
        a.macros.config.current = Some(e.path.clone());
        let _ = a.macros.save_config();
        a.start_file(ctx, &e.path, Vec::new(), None, "");
    }
    for (i, e) in library::entries().iter().enumerate() {
        r.add(
            Command::with_arg(e.id, e.name, m, run_entry, i)
                .enabled(idle)
                .scope(Scope::Global)
                .menu(60)
                .submenu(LIST_MENU),
        );
    }
    r.add_widget(m, Some(LIST_MENU), 61, |a, ui| {
        if a.macros.entries.is_empty() {
            ui.label(RichText::new("(no hay macros en la carpeta)").weak());
        }
        let n = a.macros.entries.len();
        ui.label(
            RichText::new(format!(
                "{n} macro{} · .jsee/.js de la carpeta de macros",
                if n == 1 { "" } else { "s" }
            ))
            .small()
            .weak(),
        );
    });
}

// ----------------------------------------------------------------------
// Running
// ----------------------------------------------------------------------

/// Splits "a b \"c d\"" into arguments.
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

impl MyEditApp {
    /// Runs a macro file (also the API for plug-ins: `EE_RUN_MACRO`).
    /// Returns an error if it cannot start now (another macro is running,
    /// the file cannot be read).
    #[allow(dead_code)] // API for feat/plugins
    pub(super) fn run_macro_file(&mut self, path: &Path) -> Result<(), String> {
        if self.macros.is_running() {
            return Err("Ya se está ejecutando una macro".into());
        }
        let loaded = source::load(path)?;
        self.start_script(loaded.script, Vec::new(), Some(path.to_path_buf()), None);
        Ok(())
    }

    /// Runs macro source text (plug-ins' `EE_RUN_MACRO` without a file).
    #[cfg_attr(not(all(windows, feature = "emeditor-plugins")), allow(dead_code))]
    pub(super) fn run_macro_text(&mut self, text: &str) -> Result<(), String> {
        if self.macros.is_running() {
            return Err("Ya se está ejecutando una macro".into());
        }
        let (text, _) = source::preprocess(text);
        self.start_script(Script::from_text("plug-in", &text), Vec::new(), None, None);
        Ok(())
    }

    /// Starts `path` (an error is shown in the output panel).
    fn start_file(
        &mut self,
        _ctx: &Context,
        path: &Path,
        args: Vec<String>,
        doc: Option<u64>,
        why: &str,
    ) {
        if self.macros.is_running() {
            self.set_message("Ya se está ejecutando una macro");
            return;
        }
        match source::load(path) {
            Ok(l) => {
                if !why.is_empty() {
                    self.macros
                        .push_output(&format!("{why}: {}", path.display()), false, None);
                }
                self.start_script(l.script, args, Some(path.to_path_buf()), doc);
            }
            Err(e) => {
                self.macros.push_output(&e, true, None);
                self.macros.output_open = true;
                self.set_message(e);
            }
        }
    }

    fn start_script(
        &mut self,
        script: Script,
        args: Vec<String>,
        path: Option<PathBuf>,
        doc: Option<u64>,
    ) {
        if let Some(i) = doc.and_then(|d| self.tab_index(d)) {
            self.active = i;
        }
        let opts = RunOptions {
            args,
            timeout: self.macros.timeout(),
        };
        let name = script.main.name.clone();
        self.macros.runner = Some(Runner::start(script, opts, self.macros.config.one_undo));
        self.macros.running_path = path;
        self.set_message(format!("Ejecutando la macro «{name}»…"));
    }

    fn run_current(&mut self, ctx: &Context, args: Vec<String>) {
        match self.current_macro() {
            Some(p) => self.start_file(ctx, &p, args, None, ""),
            None => self.run_command(ctx, "macro.run_file").unwrap_or_default(),
        }
    }

    /// Queued event macros: (file, tab).
    #[cfg(test)]
    pub(super) fn queued_macros(&self) -> Vec<(PathBuf, Option<u64>)> {
        self.macros
            .queue
            .iter()
            .map(|q| (q.path.clone(), q.doc))
            .collect()
    }

    /// Runs macro `path` on tab `doc` when no other macro runs ("Abrir
    /// avanzado" › Macro del documento).
    pub(super) fn queue_document_macro(&mut self, path: PathBuf, doc: u64) {
        self.macros.queue.push_back(Queued {
            path,
            doc: Some(doc),
            why: "Macro del documento",
        });
    }

    /// The current macro: the selected one, else the last recording.
    fn current_macro(&self) -> Option<PathBuf> {
        self.macros
            .config
            .current
            .clone()
            .filter(|p| p.is_file())
            .or_else(|| self.recorded_path().filter(|p| p.is_file()))
    }

    pub(super) fn recorded_path(&self) -> Option<PathBuf> {
        self.macros
            .config
            .user_folder()
            .map(|d| d.join(library::RECORDED_FILE))
    }

    fn ask_args(&mut self) {
        match self.current_macro() {
            Some(path) => {
                self.macros.dialog = Some(MacroDialog::Args {
                    path,
                    input: String::new(),
                })
            }
            None => self.set_message(
                "No hay macro actual: graba una (Ctrl+Shift+R) o elige una en Macros › Mis macros",
            ),
        }
    }

    fn run_clipboard(&mut self) {
        match clipboard_read().filter(|t| !t.trim().is_empty()) {
            Some(text) => {
                let (t, _) = source::preprocess(&text);
                self.start_script(
                    Script::from_text("portapapeles.jsee", &t),
                    Vec::new(),
                    None,
                    None,
                );
            }
            None => self.set_message("El portapapeles no contiene texto"),
        }
    }

    pub(super) fn stop_macro(&mut self) {
        if let Some(r) = &mut self.macros.runner {
            r.stop();
            self.set_message("Deteniendo la macro…");
        }
    }

    fn edit_current(&mut self) {
        match self.current_macro() {
            Some(p) => self.open_path(p),
            None => {
                let dir = self.macros.config.user_folder();
                let mut d = rfd::FileDialog::new()
                    .set_title("Editar macro")
                    .add_filter("Macros (*.jsee, *.js)", &["jsee", "js"]);
                if let Some(dir) = dir.filter(|d| d.is_dir()) {
                    d = d.set_directory(dir);
                }
                if let Some(p) = d.pick_file() {
                    self.open_path(p);
                }
            }
        }
    }

    fn save_recorded_as(&mut self) {
        let Some(src) = self.recorded_path().filter(|p| p.is_file()) else {
            return;
        };
        let mut d = rfd::FileDialog::new()
            .set_title("Guardar la macro grabada")
            .add_filter("Macros (*.jsee)", &["jsee"])
            .set_file_name("Mi macro.jsee");
        if let Some(dir) = self.macros.config.user_folder().filter(|d| d.is_dir()) {
            d = d.set_directory(dir);
        }
        if let Some(dest) = d.save_file() {
            match std::fs::copy(&src, &dest) {
                Ok(_) => {
                    self.macros.config.current = Some(dest.clone());
                    let _ = self.macros.save_config();
                    self.refresh_macros();
                    self.set_message(format!("Macro guardada en «{}»", dest.display()));
                }
                Err(e) => self.set_message(format!("No se pudo guardar: {e}")),
            }
        }
    }

    fn open_macro_folder(&mut self) {
        let Some(dir) = self.macros.config.user_folder() else {
            return;
        };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.set_message(format!("No se pudo crear «{}»: {e}", dir.display()));
            return;
        }
        #[cfg(windows)]
        let r = std::process::Command::new("explorer").arg(&dir).spawn();
        #[cfg(not(windows))]
        let r = std::process::Command::new("xdg-open").arg(&dir).spawn();
        if r.is_err() {
            self.set_message(format!("Carpeta de macros: {}", dir.display()));
        }
    }

    /// "Instalar las macros de ejemplo": copies the bundled samples
    /// ([`SAMPLES`]) into the user's macro folder (files already there are
    /// kept) and refreshes the list. Returns how many were written.
    pub(super) fn install_sample_macros(&mut self) -> usize {
        let Some(dir) = self.macros.config.user_folder() else {
            self.set_message("No hay carpeta de macros");
            return 0;
        };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.set_message(format!("No se pudo crear «{}»: {e}", dir.display()));
            return 0;
        }
        let mut n = 0;
        for (name, text) in SAMPLES {
            let p = dir.join(name);
            if p.exists() {
                continue;
            }
            use std::io::Write as _;
            match myedit_core::replace_file_with(&p, |f| f.write_all(text.as_bytes())) {
                Ok(()) => n += 1,
                Err(e) => {
                    self.errors
                        .push_back(format!("No se pudo escribir «{}»:\n{e}", p.display()));
                    return n;
                }
            }
        }
        self.refresh_macros();
        self.set_message(format!(
            "{n} macros de ejemplo instaladas en «{}» ({} ya estaban)",
            dir.display(),
            SAMPLES.len() - n
        ));
        n
    }

    /// Scans the folders again and rebuilds the registry (dynamic commands).
    pub(super) fn refresh_macros(&mut self) {
        self.macros.entries = library::rescan(&self.macros.config);
        self.cmds.rebuild();
        let n = self.macros.entries.len();
        self.set_message(format!(
            "{n} macro{} en la lista",
            if n == 1 { "" } else { "s" }
        ));
    }

    fn open_settings(&mut self) {
        let c = &self.macros.config;
        self.macros.dialog = Some(MacroDialog::Settings(Box::new(SettingsForm {
            folder: c
                .user_folder()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            emeditor: c
                .emeditor_folder
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            timeout: c.timeout_secs.to_string(),
            one_undo: c.one_undo,
            on_open: c.on_open.clone(),
            on_save: c.on_save.clone(),
        })));
    }

    // ------------------------------------------------------------------
    // Recording
    // ------------------------------------------------------------------

    fn toggle_recording(&mut self) {
        match self.macros.recorder.take() {
            None => {
                self.macros.recorder = Some(Recorder::new());
                self.set_message("Grabando macro… (Ctrl+Shift+R para detener)");
            }
            Some(rec) => {
                let n = rec.len();
                let warnings = rec.warnings;
                let script = rec.finish();
                let Some(path) = self.recorded_path() else {
                    return;
                };
                match recorder::save(&path, &script) {
                    Ok(()) => {
                        self.macros.config.current = Some(path.clone());
                        let _ = self.macros.save_config();
                        self.refresh_macros();
                        let mut msg = format!(
                            "Macro grabada ({n} instrucciones) en «{}»; Alt+Shift+P la ejecuta",
                            path.display()
                        );
                        if warnings > 0 {
                            msg += &format!(" ({warnings} avisos)");
                        }
                        self.macros.push_output(&msg, false, Some((path, 1)));
                        self.set_message(msg);
                    }
                    Err(e) => self.set_message(e),
                }
            }
        }
    }

    /// Recording: a registry command ran (called by `run_index`).
    pub(super) fn macro_record_command(&mut self, id: &str) {
        if self.macros.runner.is_none() {
            if let Some(r) = &mut self.macros.recorder {
                r.command(id);
            }
        }
    }

    fn find_opts(&self) -> FindOpts {
        FindOpts {
            regex: self.search.regex,
            match_case: self.search.match_case,
            whole_word: self.search.whole_word,
        }
    }

    /// Recording: "Buscar siguiente / anterior".
    pub(super) fn macro_record_find(&mut self, backwards: bool) {
        let o = self.find_opts();
        if let Some(r) = &mut self.macros.recorder {
            r.find(&self.search.query, &o, backwards);
        }
    }

    /// Recording: "Reemplazar" replaced the selection.
    pub(super) fn macro_record_replace(&mut self, all: bool) {
        let o = self.find_opts();
        if let Some(r) = &mut self.macros.recorder {
            if all {
                r.replace_all(&self.search.query, &self.search.replacement, &o);
            } else {
                r.replace_selection(&self.search.query, &self.search.replacement, &o);
            }
        }
    }

    // ------------------------------------------------------------------
    // Per frame
    // ------------------------------------------------------------------

    /// Start of the frame, after the shortcut dispatcher: runs the macro a
    /// little, starts queued event macros, and lets the recorder see the
    /// input the editor is about to handle.
    pub(super) fn macros_frame(&mut self, ctx: &Context, editor_focused: bool) {
        self.macro_events();
        if let Some(mut r) = self.macros.runner.take() {
            let outcome = {
                let mut host = AppHost { app: self, ctx };
                r.pump(&mut host, FRAME_BUDGET)
            };
            match outcome {
                Some(o) => self.macro_finished(&r, o),
                None => {
                    self.macros.runner = Some(r);
                    ctx.request_repaint();
                }
            }
        }
        if self.macros.runner.is_none() {
            if let Some(q) = self.macros.queue.pop_front() {
                self.start_file(ctx, &q.path, Vec::new(), q.doc, q.why);
            }
        }
        if editor_focused && self.macros.runner.is_none() {
            if let Some(rec) = &mut self.macros.recorder {
                let events = ctx.input(|i| i.events.clone());
                let t = &self.tabs[self.active];
                rec.before_frame(&events, &t.doc, &t.ed);
            }
        }
    }

    /// After the editor handled the frame (recording).
    pub(super) fn macros_after_editor(&mut self) {
        if self.macros.runner.is_none() {
            if let Some(rec) = &mut self.macros.recorder {
                let t = &self.tabs[self.active];
                rec.after_frame(t.id, &t.doc, &t.ed);
            }
        }
    }

    fn macro_finished(&mut self, r: &Runner, o: Outcome) {
        let text = outcome_text(&r.name, &o, r.elapsed());
        if !self.macros.partial.is_empty() {
            let p = std::mem::take(&mut self.macros.partial);
            self.macros.push_output(&p, false, None);
        }
        match &o {
            Outcome::Error(e) => {
                let file = self.macros.running_path.clone().map(|p| match &e.file {
                    Some(f) if p.file_name().is_some_and(|n| n.to_string_lossy() != *f) => {
                        p.with_file_name(f)
                    }
                    _ => p,
                });
                let jump = file.zip(e.line);
                self.macros.push_output(&text, true, jump);
                self.macros.output_open = true;
            }
            _ => {
                if r.session.edits > 0 || matches!(o, Outcome::Stopped | Outcome::TimedOut) {
                    self.macros.push_output(&text, false, None);
                }
            }
        }
        self.macros.running_path = None;
        self.set_message(text);
        self.focus_editor = true;
    }

    /// Queues the macros of the open / save events.
    fn macro_events(&mut self) {
        let opened = std::mem::take(&mut self.macros.opened);
        let saved = std::mem::take(&mut self.macros.saved);
        // Saves and opens made by a macro do not trigger events (no loops).
        if self.macros.runner.is_some() {
            return;
        }
        for (ids, list, why) in [
            (opened, self.macros.config.on_open.clone(), "Al abrir"),
            (saved, self.macros.config.on_save.clone(), "Al guardar"),
        ] {
            for id in ids {
                for path in &list {
                    self.macros.queue.push_back(Queued {
                        path: path.clone(),
                        doc: Some(id),
                        why,
                    });
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Panels and dialogs
    // ------------------------------------------------------------------

    /// Bottom panels: the running / recording bar and the output panel.
    /// Called before the central panel.
    pub(super) fn macros_panels(&mut self, ui: &mut Ui) {
        let mut stop = false;
        let mut stop_rec = false;
        if let Some(r) = &self.macros.runner {
            let name = r.name.clone();
            let secs = r.elapsed().as_secs_f32();
            let stopping = r.stopping();
            egui::Panel::bottom("macro-run").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("Ejecutando la macro «{name}» ({secs:.1} s)"));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let b = ui.add_enabled(!stopping, egui::Button::new("⏹ Detener"));
                        stop = b.clicked();
                    });
                });
            });
        } else if let Some(rec) = &self.macros.recorder {
            let n = rec.len();
            egui::Panel::bottom("macro-rec").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("●")
                            .color(egui::Color32::from_rgb(220, 50, 50))
                            .strong(),
                    );
                    ui.label(format!(
                        "Grabando macro: {n} instrucciones · Ctrl+Shift+R para terminar"
                    ));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        stop_rec = ui.button("Terminar la grabación").clicked();
                    });
                });
            });
        }
        if stop {
            self.stop_macro();
        }
        if stop_rec {
            self.toggle_recording();
        }
        if !self.macros.output_open {
            return;
        }
        let mut jump = None;
        let mut clear = false;
        let mut close = false;
        egui::Panel::bottom("macro-output")
            .resizable(true)
            .default_size(160.0)
            .min_size(60.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Salida de macros");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        close = ui.small_button("✕").on_hover_text("Cerrar").clicked();
                        clear = ui.small_button("Limpiar").clicked();
                    });
                });
                ui.separator();
                let rows = self.macros.output.len() + usize::from(!self.macros.partial.is_empty());
                let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show_rows(ui, row_h, rows, |ui, range| {
                        for i in range {
                            let (text, error, link) = match self.macros.output.get(i) {
                                Some(l) => (l.text.as_str(), l.error, l.jump.clone()),
                                None => (self.macros.partial.as_str(), false, None),
                            };
                            let mut rt = RichText::new(text).monospace();
                            if error {
                                rt = rt.color(ui.visuals().error_fg_color);
                            }
                            if let Some(j) = link {
                                let r = ui.add(
                                    egui::Label::new(rt.underline()).sense(egui::Sense::click()),
                                );
                                if r.on_hover_text(format!("Abrir {}:{}", j.0.display(), j.1))
                                    .clicked()
                                {
                                    jump = Some(j);
                                }
                            } else {
                                ui.label(rt);
                            }
                        }
                    });
            });
        if clear {
            self.macros.output.clear();
            self.macros.partial.clear();
        }
        if close {
            self.macros.output_open = false;
        }
        if let Some((path, line)) = jump {
            self.open_path(path.clone());
            if self.tabs[self.active]
                .doc
                .path()
                .is_some_and(|p| p.ends_with(path.file_name().unwrap_or_default()))
            {
                self.goto_line(u64::from(line.max(1)) - 1);
            }
        }
    }

    /// The macro's questions and the macro dialogs.
    pub(super) fn macros_dialogs(&mut self, ctx: &Context) {
        // alert / confirm / prompt of the running macro.
        let question = self
            .macros
            .runner
            .as_ref()
            .and_then(|r| r.question().cloned());
        if let Some(q) = question {
            let name = self
                .macros
                .runner
                .as_ref()
                .map(|r| r.name.clone())
                .unwrap_or_default();
            if matches!(q, Ask::Prompt(..))
                && !matches!(self.macros.dialog, Some(MacroDialog::Prompt { .. }))
            {
                let def = match &q {
                    Ask::Prompt(_, d) => d.clone(),
                    _ => String::new(),
                };
                self.macros.dialog = Some(MacroDialog::Prompt {
                    input: def,
                    focus: true,
                });
            }
            let mut answer: Option<Value> = None;
            let mut dialog = self.macros.dialog.take();
            let r = egui::Modal::new(egui::Id::unique("macro-question")).show(ctx, |ui| {
                ui.set_max_width(460.0);
                ui.heading(match &q {
                    Ask::Confirm(_, t) if !t.is_empty() => t.clone(),
                    _ => format!("Macro «{name}»"),
                });
                ui.add_space(6.0);
                let enter = ui.input(|i| i.key_pressed(Key::Enter));
                match &q {
                    Ask::Alert(t) => {
                        ui.label(t.as_str());
                        ui.add_space(8.0);
                        if ui.button("Aceptar").clicked() || enter {
                            answer = Some(Value::Null);
                        }
                    }
                    Ask::Confirm(t, _) => {
                        ui.label(t.as_str());
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button("Aceptar").clicked() || enter {
                                answer = Some(json!(true));
                            }
                            if ui.button("Cancelar").clicked() {
                                answer = Some(json!(false));
                            }
                        });
                    }
                    Ask::Prompt(t, _) => {
                        ui.label(t.as_str());
                        if let Some(MacroDialog::Prompt { input, focus }) = &mut dialog {
                            let r = ui.add(TextEdit::singleline(input).desired_width(380.0));
                            if *focus {
                                r.request_focus();
                                *focus = false;
                            }
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui.button("Aceptar").clicked() || (enter && r.lost_focus()) {
                                    answer = Some(json!(input.clone()));
                                }
                                if ui.button("Cancelar").clicked() {
                                    answer = Some(json!(""));
                                }
                            });
                        }
                    }
                }
            });
            if answer.is_none() && r.should_close() {
                answer = Some(match q {
                    Ask::Confirm(..) => json!(false),
                    Ask::Prompt(..) => json!(""),
                    Ask::Alert(_) => Value::Null,
                });
            }
            match answer {
                Some(a) => {
                    if let Some(r) = &mut self.macros.runner {
                        r.answer(a);
                    }
                    if !matches!(dialog, Some(MacroDialog::Prompt { .. })) {
                        self.macros.dialog = dialog;
                    }
                }
                None => self.macros.dialog = dialog,
            }
            return;
        }
        let Some(mut dialog) = self.macros.dialog.take() else {
            return;
        };
        let mut keep = true;
        match &mut dialog {
            MacroDialog::Prompt { .. } => keep = false,
            MacroDialog::Args { path, input } => {
                let mut go = false;
                let r = egui::Modal::new(egui::Id::unique("macro-args")).show(ctx, |ui| {
                    ui.set_max_width(460.0);
                    ui.heading(crate::i18n::tr("Ejecutar con argumentos"));
                    ui.add_space(6.0);
                    ui.label(format!("Macro: {}", path.display()));
                    ui.label("Argumentos (separados por espacios; entre comillas si llevan espacios). La macro los recibe en MacroArguments.");
                    let r = ui.add(TextEdit::singleline(input).desired_width(420.0));
                    r.request_focus();
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        go = ui.button("Ejecutar").clicked() || enter;
                        if ui.button("Cancelar").clicked() {
                            keep = false;
                        }
                    });
                });
                if r.should_close() {
                    keep = false;
                }
                if go {
                    keep = false;
                    let args = split_args(input);
                    let p = path.clone();
                    self.start_file(ctx, &p, args, None, "");
                }
            }
            MacroDialog::Settings(f) => {
                let mut save = false;
                let entries = self.macros.entries.clone();
                let r = egui::Modal::new(egui::Id::unique("macro-settings")).show(ctx, |ui| {
                    ui.set_max_width(620.0);
                    ui.heading(crate::i18n::tr("Opciones de macros"));
                    ui.add_space(6.0);
                    egui::Grid::new("macro-settings-grid")
                        .num_columns(3)
                        .show(ui, |ui| {
                            ui.label("Carpeta de macros:");
                            ui.add(TextEdit::singleline(&mut f.folder).desired_width(360.0));
                            if ui.button("Examinar…").clicked() {
                                if let Some(d) = rfd::FileDialog::new().pick_folder() {
                                    f.folder = d.display().to_string();
                                }
                            }
                            ui.end_row();
                            ui.label("Carpeta de EmEditor:");
                            ui.add(
                                TextEdit::singleline(&mut f.emeditor)
                                    .desired_width(360.0)
                                    .hint_text("opcional: …\\EmEditor\\Macros"),
                            );
                            ui.horizontal(|ui| {
                                if ui.button("Examinar…").clicked() {
                                    if let Some(d) = rfd::FileDialog::new().pick_folder() {
                                        f.emeditor = d.display().to_string();
                                    }
                                }
                                if ui
                                    .button("Detectar")
                                    .on_hover_text(
                                        "Busca la carpeta Macros de una instalación de EmEditor",
                                    )
                                    .clicked()
                                {
                                    if let Some(d) = library::detect_emeditor_folder() {
                                        f.emeditor = d.display().to_string();
                                    }
                                }
                            });
                            ui.end_row();
                            ui.label("Tiempo máximo (s):");
                            ui.add(
                                TextEdit::singleline(&mut f.timeout)
                                    .desired_width(80.0)
                                    .hint_text("0 = sin límite"),
                            );
                            ui.label("");
                            ui.end_row();
                        });
                    ui.checkbox(
                        &mut f.one_undo,
                        "Deshacer los cambios de cada ejecución de una sola vez",
                    );
                    ui.add_space(6.0);
                    ui.strong("Ejecutar automáticamente");
                    if entries.is_empty() {
                        ui.label(RichText::new("No hay macros en la lista.").weak());
                    }
                    egui::ScrollArea::vertical()
                        .max_height(220.0)
                        .show(ui, |ui| {
                            egui::Grid::new("macro-events")
                                .num_columns(3)
                                .striped(true)
                                .show(ui, |ui| {
                                    ui.label(RichText::new("Macro").strong());
                                    ui.label(RichText::new("Al abrir").strong());
                                    ui.label(RichText::new("Al guardar").strong());
                                    ui.end_row();
                                    for e in &entries {
                                        ui.label(e.label());
                                        for list in [&mut f.on_open, &mut f.on_save] {
                                            let mut on = list.contains(&e.path);
                                            if ui.checkbox(&mut on, "").changed() {
                                                if on {
                                                    list.push(e.path.clone());
                                                } else {
                                                    list.retain(|p| p != &e.path);
                                                }
                                            }
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        save = ui.button("Aceptar").clicked();
                        if ui.button("Cancelar").clicked() {
                            keep = false;
                        }
                    });
                });
                if r.should_close() {
                    keep = false;
                }
                if save {
                    keep = false;
                    let c = &mut self.macros.config;
                    let default = MacroConfig::default().user_folder();
                    let folder = PathBuf::from(f.folder.trim());
                    c.folder = (!f.folder.trim().is_empty() && Some(&folder) != default.as_ref())
                        .then_some(folder);
                    c.emeditor_folder =
                        (!f.emeditor.trim().is_empty()).then(|| PathBuf::from(f.emeditor.trim()));
                    c.timeout_secs = f.timeout.trim().parse().unwrap_or(0);
                    c.one_undo = f.one_undo;
                    c.on_open = f.on_open.clone();
                    c.on_save = f.on_save.clone();
                    match self.macros.save_config() {
                        Ok(()) => self.refresh_macros(),
                        Err(e) => self.set_message(e),
                    }
                }
            }
        }
        if keep {
            self.macros.dialog = Some(dialog);
        } else {
            self.focus_editor = true;
        }
    }
}

/// An EmEditor command id (`EEID_*`) of the table the macros use, for the
/// plug-in host too (one table for both): `Some(None)` for an id that is
/// accepted and does nothing in My Edit, `Some(Some(id))` for a command of
/// the registry; ids mapped to selection methods are for macros only.
#[cfg_attr(not(all(windows, feature = "emeditor-plugins")), allow(dead_code))]
pub(super) fn eeid_command(id: u32) -> Option<Option<&'static str>> {
    use crate::macros::eeids::{lookup, Target};
    match lookup(id)?.1 {
        Target::Command(c) => Some(Some(c)),
        Target::NoOp => Some(None),
        Target::Selection(..) => None,
    }
}

/// Sample macros bundled with My Edit (own implementations of the classic
/// EmEditor samples), installed by "Instalar las macros de ejemplo".
const SAMPLES: [(&str, &str); 4] = [
    ("Sum.jsee", include_str!("macros/samples/Sum.jsee")),
    (
        "WrapTags.jsee",
        include_str!("macros/samples/WrapTags.jsee"),
    ),
    ("IPTip.jsee", include_str!("macros/samples/IPTip.jsee")),
    (
        "ValidateXml.jsee",
        include_str!("macros/samples/ValidateXml.jsee"),
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_split_with_quotes() {
        assert_eq!(split_args(r#"a  "b c" "" d"#), ["a", "b c", "", "d"]);
        assert!(split_args("   ").is_empty());
    }

    #[test]
    fn mapped_emeditor_commands_exist() {
        let r = super::super::app_commands::build_registry();
        for (n, name, t) in crate::macros::eeids::TABLE {
            if let crate::macros::eeids::Target::Command(c) = t {
                assert!(r.get(c).is_some(), "{name} ({n}) -> {c} no existe");
            }
        }
    }

    /// Macros respect the tab's locks: commands keep the tab's own lock
    /// (not wiped for the run) and direct edits are refused, both with an
    /// error for the macro (M4).
    #[test]
    fn macros_cannot_edit_locked_tabs() {
        use crate::macros::model::{dispatch, Dispatch, Session};
        let root = std::env::temp_dir().join(format!(
            "myedit-mlock-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        std::fs::create_dir_all(root.join("session")).unwrap();
        crate::session::set_test_root(&root);
        let ctx = Context::default();
        let ep = crate::instance::Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
        let mut app = MyEditApp::new(&ctx, crate::instance::Launch::default(), ep);
        app.new_tab_with("uno\ndos\n");
        let i = app.active;
        let id = app.tabs[i].id;
        let text = |a: &MyEditApp| a.tabs[i].doc.text(0..a.tabs[i].doc.byte_len()).into_owned();
        for lock in ["read_only", "view"] {
            match lock {
                "read_only" => app.tabs[i].ws.read_only = true,
                _ => {
                    app.tabs[i].ws.read_only = false;
                    app.tabs[i].lock = Some("Vista bloqueada (prueba)");
                }
            }
            let mut s = Session::new(true);
            let mut host = AppHost {
                app: &mut app,
                ctx: &ctx,
            };
            let e = host.run_command("edit.delete_line").unwrap_err();
            assert!(e.contains("solo lectura"), "{lock}: {e}");
            for (target, name, args) in [
                ("doc", "setText", vec![json!(id), json!("X")]),
                ("doc", "write", vec![json!(id), json!("X")]),
                ("sel", "setText", vec![json!(id), json!("X")]),
                ("sel", "Delete", vec![json!(id), json!(1)]),
                ("doc", "Undo", vec![json!(id)]),
                ("doc", "setEncoding", vec![json!(id), json!(1200)]),
            ] {
                match dispatch(&mut host, &mut s, target, name, &args) {
                    Dispatch::Reply(Err(e)) => assert!(e.contains("solo lectura"), "{name}: {e}"),
                    _ => panic!("{lock}: {target}.{name} was not refused"),
                }
            }
            assert_eq!(text(&app), "uno\ndos\n", "{lock}");
            assert_eq!(
                app.tabs[i].doc.encoding(),
                myedit_core::Encoding::Utf8,
                "{lock}"
            );
            // The tab's own lock survives the run.
            assert!(app.tabs[i].lock_reason(false).is_some(), "{lock}");
        }
        // Unlocked: the same calls work.
        app.tabs[i].lock = None;
        let mut s = Session::new(true);
        let mut host = AppHost {
            app: &mut app,
            ctx: &ctx,
        };
        host.run_command("edit.delete_line").unwrap();
        assert!(matches!(
            dispatch(&mut host, &mut s, "doc", "write", &[json!(id), json!("Z")]),
            Dispatch::Reply(Ok(_))
        ));
        assert_ne!(text(&app), "uno\ndos\n");
        app.tabs.clear();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `document.Save` goes through the app's save (backups, verification,
    /// range write-back, events), not a bare blocking save.
    #[test]
    fn macro_save_uses_the_app_save_flow() {
        use crate::macros::model::{dispatch, Dispatch, Session};
        let root = std::env::temp_dir().join(format!(
            "myedit-msave-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        std::fs::create_dir_all(root.join("session")).unwrap();
        crate::session::set_test_root(&root);
        let f = root.join("a.txt");
        std::fs::write(&f, "viejo\n").unwrap();
        let ctx = Context::default();
        let ep = crate::instance::Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
        let mut app = MyEditApp::new(&ctx, crate::instance::Launch::default(), ep);
        app.settings.workspace.backup = crate::ws_settings::BackupMode::SameFolder;
        assert!(app.open_path_with(f.clone(), None));
        let i = app.active;
        for _ in 0..2000 {
            app.tabs[i].doc.poll();
            if matches!(app.tabs[i].doc.load_state(), myedit_core::LoadState::Ready) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let id = app.tabs[i].id;
        app.tabs[i].doc.insert(0, "nuevo ").unwrap();
        let mut s = Session::new(true);
        let mut done = false;
        for _ in 0..2000 {
            let mut host = AppHost {
                app: &mut app,
                ctx: &ctx,
            };
            match dispatch(&mut host, &mut s, "doc", "Save", &[json!(id)]) {
                Dispatch::Wait => {}
                Dispatch::Reply(r) => {
                    r.unwrap();
                    done = true;
                    break;
                }
                Dispatch::Ask(_) => panic!("asked"),
            }
            app.poll_documents(&ctx, 0.0);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(done);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "nuevo viejo\n");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt.bak")).unwrap(),
            "viejo\n",
            "the app's backup ran"
        );
        assert!(app.macros.saved.contains(&id), "save event");
        app.tabs.clear();
        let _ = std::fs::remove_dir_all(&root);
    }
}
