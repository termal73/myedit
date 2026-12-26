//! "Buscar en archivos" / "Reemplazar en archivos": the dialog and the live
//! results panel (grouped by file). The engine is the `myedit-grep` crate;
//! this module only draws and forwards the user's choices. Opening a result
//! is returned as a [`GrepAction`] for the application to perform with its
//! existing open + go-to-line code.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, pos2, text::LayoutJob, vec2, Align2, Color32, Context, EventFilter, FontId, Id, Key,
    KeyboardShortcut, Modifiers, RichText, ScrollArea, Sense, TextEdit, TextFormat, Ui,
};
use myedit_grep::{
    FileResult, GrepEvent, GrepOptions, GrepReplace, GrepSearch, GrepSummary, ReplaceEvent,
    ReplaceFile, ReplaceOptions, ReplaceOutcome, ReplaceSummary, SearchQuery,
};

use crate::format;

#[cfg(feature = "e2e")]
#[path = "grep_e2e.rs"]
mod grep_e2e;

/// What the results panel asks the application to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrepAction {
    /// Open `path` at `line` (1-based) selecting `len` bytes at `byte_col`
    /// (0-based byte offset in the line; `len` 0 = just place the caret).
    Open {
        path: PathBuf,
        line: u64,
        byte_col: u32,
        len: u32,
    },
    Message(String),
}

/// Application state a command may need.
#[derive(Default)]
pub struct GrepContext {
    /// Folder to propose (the active file's folder).
    pub folder: Option<PathBuf>,
    /// Text to seed the query with (a short single-line selection).
    pub seed: Option<String>,
}

/// A "Buscar en archivos" command (registered by app/feature_commands.rs).
pub struct GrepCommand {
    pub id: &'static str,
    pub name: &'static str,
    pub shortcut: Option<KeyboardShortcut>,
    pub run: fn(&mut GrepUi, &GrepContext),
}

pub const SC_GREP_FIND: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::F);
pub const SC_GREP_REPLACE: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::H);
pub const SC_GREP_NEXT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::NONE, Key::F4);
pub const SC_GREP_PREV: KeyboardShortcut = KeyboardShortcut::new(Modifiers::SHIFT, Key::F4);

/// Commands of this feature: (id, Spanish name, shortcut, function).
pub fn grep_commands() -> Vec<GrepCommand> {
    vec![
        GrepCommand {
            id: "grep.find",
            name: "Buscar en archivos…",
            shortcut: Some(SC_GREP_FIND),
            run: |g, c| g.open(false, c),
        },
        GrepCommand {
            id: "grep.replace",
            name: "Reemplazar en archivos…",
            shortcut: Some(SC_GREP_REPLACE),
            run: |g, c| g.open(true, c),
        },
        GrepCommand {
            id: "grep.next",
            name: "Siguiente resultado de archivos",
            shortcut: Some(SC_GREP_NEXT),
            run: |g, _| g.step(true),
        },
        GrepCommand {
            id: "grep.prev",
            name: "Anterior resultado de archivos",
            shortcut: Some(SC_GREP_PREV),
            run: |g, _| g.step(false),
        },
        GrepCommand {
            id: "grep.cancel",
            name: "Cancelar búsqueda en archivos",
            shortcut: None,
            run: |g, _| g.cancel(),
        },
        GrepCommand {
            id: "grep.toggle_results",
            name: "Mostrar u ocultar resultados de archivos",
            shortcut: None,
            run: |g, _| g.panel_open = !g.panel_open,
        },
    ]
}

struct Entry {
    r: FileResult,
    rel: String,
    expanded: bool,
    checked: bool,
    outcome: Option<ReplaceOutcome>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    File(usize),
    Hit(usize, usize),
}

/// The dialog, the running jobs and their results.
pub struct GrepUi {
    window_open: bool,
    replace_mode: bool,
    // Form.
    pub folder: String,
    pub query: String,
    pub replacement: String,
    pub include: String,
    pub exclude: String,
    pub match_case: bool,
    pub regex: bool,
    pub whole_word: bool,
    pub gitignore: bool,
    pub hidden: bool,
    pub max_mb: u32,
    pub backup: bool,
    /// Only files modified on or after this date (`AAAA-MM-DD`, empty: no
    /// limit).
    pub modified_from: String,
    /// Only files modified on or before this date (the whole day).
    pub modified_to: String,
    focus_query: bool,
    // Jobs.
    search: Option<GrepSearch>,
    replace: Option<GrepReplace>,
    // Results.
    entries: Vec<Entry>,
    rows: Vec<Row>,
    rows_dirty: bool,
    pub panel_open: bool,
    selected: Option<Row>,
    scan: Option<Scan>,
    summary: Option<GrepSummary>,
    replace_summary: Option<ReplaceSummary>,
    replace_done: usize,
    error: Option<String>,
    errors: Vec<String>,
    confirm: bool,
    started: Option<Instant>,
    open_docs: Vec<(PathBuf, bool)>,
    pending: Option<GrepAction>,
    reveal: bool,
    set_scroll: Option<f32>,
    scroll_y: f32,
    view_h: f32,
    #[cfg(feature = "e2e")]
    e2e: Option<grep_e2e::State>,
}

/// What the current results were searched with (replace uses this, not
/// whatever the form says now).
#[derive(Clone)]
struct Scan {
    root: PathBuf,
    query: SearchQuery,
    text: String,
}

impl Default for GrepUi {
    fn default() -> Self {
        GrepUi {
            window_open: false,
            replace_mode: false,
            folder: String::new(),
            query: String::new(),
            replacement: String::new(),
            include: String::new(),
            exclude: String::new(),
            match_case: false,
            regex: false,
            whole_word: false,
            gitignore: true,
            hidden: false,
            max_mb: 0,
            backup: true,
            modified_from: String::new(),
            modified_to: String::new(),
            focus_query: false,
            search: None,
            replace: None,
            entries: Vec::new(),
            rows: Vec::new(),
            rows_dirty: false,
            panel_open: true,
            selected: None,
            scan: None,
            summary: None,
            replace_summary: None,
            replace_done: 0,
            error: None,
            errors: Vec::new(),
            confirm: false,
            started: None,
            open_docs: Vec::new(),
            pending: None,
            reveal: false,
            set_scroll: None,
            scroll_y: 0.0,
            view_h: 0.0,
            #[cfg(feature = "e2e")]
            e2e: grep_e2e::State::from_env(),
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

impl GrepUi {
    // ------------------------------------------------------------------
    // Commands
    // ------------------------------------------------------------------

    pub fn open(&mut self, replace: bool, c: &GrepContext) {
        self.window_open = true;
        self.replace_mode = replace;
        self.focus_query = true;
        self.confirm = false;
        if self.folder.is_empty() {
            if let Some(f) = &c.folder {
                self.folder = f.to_string_lossy().into_owned();
            } else if let Ok(d) = std::env::current_dir() {
                self.folder = d.to_string_lossy().into_owned();
            }
        }
        if let Some(s) = &c.seed {
            self.query = s.clone();
        }
    }

    pub fn is_open(&self) -> bool {
        self.window_open
    }

    /// Combined e2e (app/combo_e2e.rs): searches `dir` for `query`.
    #[cfg(feature = "e2e")]
    pub fn e2e_search(&mut self, dir: &std::path::Path, query: &str) {
        self.folder = dir.to_string_lossy().into_owned();
        self.query = query.to_string();
        self.regex = false;
        self.replace_mode = false;
        self.window_open = true;
        self.start_search();
    }

    /// Combined e2e: `(files, matches)` of the finished search.
    #[cfg(feature = "e2e")]
    pub fn e2e_summary(&self) -> Option<(u64, u64)> {
        if self.is_busy() {
            return None;
        }
        self.summary.as_ref().map(|s| (s.files_matched, s.matches))
    }

    pub fn is_busy(&self) -> bool {
        self.search.is_some() || self.replace.is_some()
    }

    pub fn cancel(&mut self) {
        if let Some(s) = &self.search {
            s.cancel();
        }
        if let Some(r) = &self.replace {
            r.cancel();
        }
    }

    /// Selects the next / previous hit and asks to open it.
    pub fn step(&mut self, forward: bool) {
        self.rebuild_rows();
        let hits: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| matches!(r, Row::Hit(..)))
            .map(|(i, _)| i)
            .collect();
        if hits.is_empty() {
            return;
        }
        let cur = self
            .selected
            .and_then(|s| self.rows.iter().position(|r| *r == s));
        let next = match (cur, forward) {
            (None, true) => hits[0],
            (None, false) => hits[hits.len() - 1],
            (Some(c), true) => hits.iter().copied().find(|&h| h > c).unwrap_or(hits[0]),
            (Some(c), false) => hits
                .iter()
                .rev()
                .copied()
                .find(|&h| h < c)
                .unwrap_or(hits[hits.len() - 1]),
        };
        self.select_row(next);
        self.open_selected();
    }

    /// Feeds the paths (and unsaved state) of the open tabs, so replace can
    /// refuse files that have unsaved edits in the editor.
    pub fn set_open_docs(&mut self, docs: Vec<(PathBuf, bool)>) {
        self.open_docs = docs;
    }

    pub fn take_action(&mut self) -> Option<GrepAction> {
        self.pending.take()
    }

    // ------------------------------------------------------------------
    // Jobs
    // ------------------------------------------------------------------

    fn clear_results(&mut self) {
        self.entries.clear();
        self.rows.clear();
        self.rows_dirty = false;
        self.selected = None;
        self.summary = None;
        self.replace_summary = None;
        self.errors.clear();
        self.confirm = false;
    }

    /// Starts the search with the form's values.
    pub fn start_search(&mut self) {
        self.error = None;
        if let Some(s) = self.search.take() {
            s.cancel();
        }
        let folder = self.folder.trim().trim_matches('"').to_string();
        let root = std::fs::canonicalize(&folder)
            .map(|p| crate::app::simplify_unc(&p))
            .unwrap_or_else(|_| PathBuf::from(&folder));
        let mut q = if self.regex {
            SearchQuery::regex(self.query.clone())
        } else {
            SearchQuery::plain(self.query.clone())
        };
        q.case_sensitive = self.match_case;
        q.whole_word = self.whole_word;
        let mut o = GrepOptions::new(root.clone(), q.clone());
        o.include = self.include.clone();
        o.exclude = self.exclude.clone();
        o.respect_gitignore = self.gitignore;
        o.include_hidden = self.hidden;
        o.max_file_size = u64::from(self.max_mb) << 20;
        match (
            parse_day(&self.modified_from, false),
            parse_day(&self.modified_to, true),
        ) {
            (Ok(a), Ok(b)) => {
                o.modified_after = a;
                o.modified_before = b;
            }
            (Err(e), _) | (_, Err(e)) => {
                self.error = Some(e);
                return;
            }
        }
        o.threads = crate::panel_settings::grep_threads();
        match GrepSearch::start(o) {
            Ok(s) => {
                self.clear_results();
                self.search = Some(s);
                self.scan = Some(Scan {
                    root,
                    query: q,
                    text: self.query.clone(),
                });
                self.started = Some(Instant::now());
                self.panel_open = true;
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn checked_files(&self) -> Vec<&Entry> {
        self.entries.iter().filter(|e| e.checked).collect()
    }

    fn start_replace(&mut self) {
        self.confirm = false;
        let Some(scan) = self.scan.clone() else {
            return;
        };
        let mut files = Vec::new();
        for e in &mut self.entries {
            e.outcome = None;
            if !e.checked {
                continue;
            }
            let dirty = self
                .open_docs
                .iter()
                .any(|(p, d)| *d && same_path(p, &e.r.path));
            if dirty {
                e.outcome = Some(ReplaceOutcome::Failed(
                    "Tiene cambios sin guardar en el editor: guárdalo o ciérralo".into(),
                ));
            } else {
                files.push(ReplaceFile::from(&e.r));
            }
        }
        let opts = ReplaceOptions {
            root: scan.root,
            query: scan.query,
            replacement: self.replacement.clone(),
            files,
            backup: self.backup,
            read_mode: Default::default(),
        };
        match GrepReplace::start(opts) {
            Ok(r) => {
                self.replace = Some(r);
                self.replace_summary = None;
                self.replace_done = 0;
                self.started = Some(Instant::now());
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Drains the jobs' events (call once per frame).
    pub fn poll(&mut self, ctx: &Context) {
        let t0 = Instant::now();
        let mut end = false;
        if let Some(s) = &self.search {
            loop {
                match s.events().try_recv() {
                    Ok(GrepEvent::File(f)) => {
                        let rel = f
                            .path
                            .strip_prefix(self.scan.as_ref().map_or(Path::new(""), |s| &s.root))
                            .unwrap_or(&f.path)
                            .to_string_lossy()
                            .into_owned();
                        self.entries.push(Entry {
                            r: f,
                            rel,
                            expanded: true,
                            checked: true,
                            outcome: None,
                        });
                        self.rows_dirty = true;
                    }
                    Ok(GrepEvent::Error { path, message }) => {
                        if self.errors.len() < 200 {
                            self.errors.push(format!("{}: {message}", path.display()));
                        }
                    }
                    Ok(GrepEvent::Done(sum)) => {
                        self.summary = Some(sum);
                        end = true;
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(_) => {
                        end = true;
                        break;
                    }
                }
                if t0.elapsed() > Duration::from_millis(8) {
                    break;
                }
            }
            ctx.request_repaint_after(Duration::from_millis(if end { 0 } else { 30 }));
        }
        if end {
            self.search = None;
        }
        let mut end = false;
        if let Some(r) = &self.replace {
            while let Ok(ev) = r.events().try_recv() {
                match ev {
                    ReplaceEvent::File { path, outcome } => {
                        self.replace_done += 1;
                        if let Some(e) = self.entries.iter_mut().find(|e| e.r.path == path) {
                            e.outcome = Some(outcome);
                        }
                    }
                    ReplaceEvent::Done(s) => {
                        self.replace_summary = Some(s);
                        end = true;
                        break;
                    }
                }
            }
            ctx.request_repaint_after(Duration::from_millis(30));
        }
        if end {
            self.replace = None;
            self.rows_dirty = true;
            let s = self.replace_summary.clone().unwrap_or_default();
            self.pending = Some(GrepAction::Message(format!(
                "Reemplazados {} en {} archivos{}",
                format::num(s.replacements),
                format::num(s.files_replaced),
                if s.files_failed > 0 {
                    format!(" ({} con error)", s.files_failed)
                } else {
                    String::new()
                }
            )));
        }
        #[cfg(feature = "e2e")]
        self.e2e_step(ctx);
    }

    // ------------------------------------------------------------------
    // Rows / selection
    // ------------------------------------------------------------------

    fn rebuild_rows(&mut self) {
        if !std::mem::take(&mut self.rows_dirty) {
            return;
        }
        self.rows.clear();
        for (i, e) in self.entries.iter().enumerate() {
            self.rows.push(Row::File(i));
            if e.expanded {
                for j in 0..e.r.hits.len() {
                    self.rows.push(Row::Hit(i, j));
                }
            }
        }
    }

    fn select_row(&mut self, i: usize) {
        self.selected = self.rows.get(i).copied();
        self.reveal = true;
    }

    fn open_selected(&mut self) {
        match self.selected {
            Some(Row::Hit(i, j)) => {
                let e = &self.entries[i];
                let h = &e.r.hits[j];
                self.pending = Some(GrepAction::Open {
                    path: e.r.path.clone(),
                    line: h.line,
                    byte_col: h.byte_col,
                    len: h.len,
                });
            }
            Some(Row::File(i)) => {
                let e = &self.entries[i];
                self.pending = Some(GrepAction::Open {
                    path: e.r.path.clone(),
                    line: e.r.hits.first().map_or(1, |h| h.line),
                    byte_col: e.r.hits.first().map_or(0, |h| h.byte_col),
                    len: e.r.hits.first().map_or(0, |h| h.len),
                });
            }
            None => {}
        }
    }

    // ------------------------------------------------------------------
    // Dialog
    // ------------------------------------------------------------------

    pub fn show_window(&mut self, ctx: &Context) {
        if !self.window_open {
            return;
        }
        let title = if self.replace_mode {
            "Reemplazar en archivos"
        } else {
            "Buscar en archivos"
        };
        let mut open = true;
        let mut run = false;
        egui::Window::new(title)
            .id(Id::unique("grep-window"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .show(ctx, |ui| run = self.form(ui));
        if run {
            self.start_search();
        }
        if !open {
            self.window_open = false;
        }
    }

    /// Draws the form; returns true when the user asked to search.
    fn form(&mut self, ui: &mut Ui) -> bool {
        let mut run = false;
        let busy = self.is_busy();
        egui::Grid::new("grep-form")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label("Buscar:");
                let r = ui.add(
                    TextEdit::singleline(&mut self.query)
                        .desired_width(f32::INFINITY)
                        .hint_text("Texto o expresión regular"),
                );
                if std::mem::take(&mut self.focus_query) {
                    r.request_focus();
                }
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    run = true;
                }
                ui.end_row();
                if self.replace_mode {
                    ui.label("Reemplazar con:");
                    ui.add(
                        TextEdit::singleline(&mut self.replacement)
                            .desired_width(f32::INFINITY)
                            .hint_text("En regex: $1, ${nombre}"),
                    );
                    ui.end_row();
                }
                ui.label("Carpeta:");
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 90.0).max(80.0);
                    let r = ui.add(TextEdit::singleline(&mut self.folder).desired_width(w));
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        run = true;
                    }
                    if ui.button("Examinar…").clicked() {
                        let mut d = rfd::FileDialog::new().set_title("Carpeta donde buscar");
                        if Path::new(&self.folder).is_dir() {
                            d = d.set_directory(&self.folder);
                        }
                        if let Some(p) = d.pick_folder() {
                            self.folder = p.to_string_lossy().into_owned();
                        }
                    }
                });
                ui.end_row();
                ui.label("Incluir:");
                ui.add(
                    TextEdit::singleline(&mut self.include)
                        .desired_width(f32::INFINITY)
                        .hint_text("*.rs; *.toml (vacío: todos)"),
                );
                ui.end_row();
                ui.label("Excluir:");
                ui.add(
                    TextEdit::singleline(&mut self.exclude)
                        .desired_width(f32::INFINITY)
                        .hint_text("node_modules; target; *.min.js"),
                );
                ui.end_row();
            });
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.match_case, "Aa")
                .on_hover_text("Distinguir mayúsculas y minúsculas");
            ui.checkbox(&mut self.regex, ".*")
                .on_hover_text("Expresión regular");
            ui.checkbox(&mut self.whole_word, "ab|")
                .on_hover_text("Palabra completa");
            ui.separator();
            ui.checkbox(&mut self.gitignore, "Respetar .gitignore");
            ui.checkbox(&mut self.hidden, "Incluir ocultos");
        });
        ui.horizontal(|ui| {
            ui.label("Modificados desde:");
            ui.add(
                TextEdit::singleline(&mut self.modified_from)
                    .desired_width(110.0)
                    .hint_text("AAAA-MM-DD"),
            );
            ui.label("hasta:");
            ui.add(
                TextEdit::singleline(&mut self.modified_to)
                    .desired_width(110.0)
                    .hint_text("AAAA-MM-DD"),
            )
            .on_hover_text("Fecha incluida entera; vacío: sin límite");
        });
        ui.horizontal(|ui| {
            ui.label("Tamaño máximo (MB, 0 = sin límite):");
            ui.add(egui::DragValue::new(&mut self.max_mb).range(0..=1_000_000));
            if self.replace_mode {
                ui.separator();
                ui.checkbox(&mut self.backup, "Copia de seguridad (.bak)");
            }
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if busy && self.search.is_some() {
                if ui.button("Cancelar").clicked() {
                    self.cancel();
                }
            } else if ui.add_enabled(!busy, egui::Button::new("Buscar")).clicked() {
                run = true;
            }
            if ui.button("Cerrar").clicked() {
                self.window_open = false;
            }
        });
        if let Some(e) = &self.error {
            ui.colored_label(Color32::from_rgb(220, 80, 60), e);
        }
        ui.label(self.status_text());
        if self.replace_mode {
            self.replace_controls(ui);
        }
        run
    }

    fn replace_controls(&mut self, ui: &mut Ui) {
        ui.separator();
        let finished = self.summary.is_some() && self.search.is_none();
        let files = self.checked_files();
        let n_files = files.len();
        let n_hits: u64 = files.iter().map(|e| e.r.count).sum();
        if let Some(r) = &self.replace {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("Reemplazando… {} archivos", self.replace_done));
                if ui.button("Cancelar").clicked() {
                    r.cancel();
                }
            });
            return;
        }
        if !finished || self.entries.is_empty() {
            ui.label(
                RichText::new(
                    "Busca primero: verás la lista de archivos y coincidencias antes de reemplazar.",
                )
                .weak(),
            );
            return;
        }
        if self.confirm {
            ui.colored_label(
                Color32::from_rgb(220, 150, 0),
                format!(
                    "Se modificarán {} archivos ({} coincidencias) de forma permanente{}. ¿Continuar?",
                    format::num(n_files as u64),
                    format::num(n_hits),
                    if self.backup { ", con copia .bak" } else { " y SIN copia de seguridad" }
                ),
            );
            ui.horizontal(|ui| {
                if ui.button("Sí, reemplazar").clicked() {
                    self.start_replace();
                }
                if ui.button("No").clicked() {
                    self.confirm = false;
                }
            });
        } else if ui
            .add_enabled(
                n_files > 0 && !self.query.is_empty(),
                egui::Button::new(format!(
                    "Reemplazar en {} archivos ({} coincidencias)…",
                    format::num(n_files as u64),
                    format::num(n_hits)
                )),
            )
            .clicked()
        {
            self.confirm = true;
        }
    }

    fn status_text(&self) -> String {
        if let Some(s) = &self.search {
            let p = s.progress();
            use std::sync::atomic::Ordering::Relaxed;
            return format!(
                "Buscando… {} archivos, {} coincidencias en {} archivos",
                format::num(p.files_scanned.load(Relaxed)),
                format::num(p.matches.load(Relaxed)),
                format::num(p.files_matched.load(Relaxed))
            );
        }
        if let Some(s) = &self.summary {
            let mut t = format!(
                "{} coincidencias en {} archivos ({} analizados{}{}) · {:.1} s",
                format::num(s.matches),
                format::num(s.files_matched),
                format::num(s.files_scanned),
                if s.skipped_binary > 0 {
                    format!(", {} binarios omitidos", format::num(s.skipped_binary))
                } else {
                    String::new()
                },
                if s.skipped_large > 0 {
                    format!(", {} grandes omitidos", format::num(s.skipped_large))
                } else {
                    String::new()
                },
                s.elapsed.as_secs_f32()
            );
            if s.cancelled {
                t = format!("Cancelada · {t}");
            }
            if s.errors > 0 {
                t += &format!(" · {} errores", format::num(s.errors));
            }
            return t;
        }
        String::new()
    }

    // ------------------------------------------------------------------
    // Results panel
    // ------------------------------------------------------------------

    pub fn has_results(&self) -> bool {
        self.panel_open && (self.scan.is_some() || !self.entries.is_empty())
    }

    pub fn show_panel(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Resultados en archivos").strong());
            if let Some(s) = &self.scan {
                ui.label(RichText::new(format!("«{}»", s.text)).monospace());
            }
            ui.label(self.status_text());
            if self.search.is_some() && ui.button("Cancelar").clicked() {
                self.cancel();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(egui::Button::new("×").frame(false))
                    .on_hover_text("Ocultar el panel")
                    .clicked()
                {
                    self.panel_open = false;
                }
                if ui.button("Limpiar").clicked() && !self.is_busy() {
                    self.clear_results();
                    self.scan = None;
                }
                if self.replace_mode && !self.entries.is_empty() {
                    if ui.button("Ninguno").clicked() {
                        self.entries.iter_mut().for_each(|e| e.checked = false);
                    }
                    if ui.button("Todos").clicked() {
                        self.entries.iter_mut().for_each(|e| e.checked = true);
                    }
                }
            });
        });
        ui.separator();
        self.rebuild_rows();
        self.list(ui);
    }

    fn list(&mut self, ui: &mut Ui) {
        let font = FontId::monospace(ui.style().text_styles[&egui::TextStyle::Monospace].size);
        let row_h = ui.fonts_mut(|f| f.row_height(&font)) + 4.0;
        let list_id = Id::unique("grep-results-list");
        let area = ui.available_rect_before_wrap();
        let focus = ui.interact(area, list_id, Sense::click());
        if focus.clicked() {
            ui.memory_mut(|m| m.request_focus(list_id));
        }
        let focused = ui.memory(|m| m.has_focus(list_id));
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    list_id,
                    EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        tab: false,
                        escape: false,
                    },
                )
            });
            let page = ((self.view_h / row_h) as i64 - 1).max(1);
            let (mut delta, mut enter, mut left, mut right) = (0i64, false, false, false);
            ui.input(|i| {
                for (k, d) in [
                    (Key::ArrowDown, 1),
                    (Key::ArrowUp, -1),
                    (Key::PageDown, page),
                    (Key::PageUp, -page),
                    (Key::Home, i64::MIN / 2),
                    (Key::End, i64::MAX / 2),
                ] {
                    if i.key_pressed(k) {
                        delta = delta.saturating_add(d);
                    }
                }
                enter = i.key_pressed(Key::Enter);
                left = i.key_pressed(Key::ArrowLeft);
                right = i.key_pressed(Key::ArrowRight);
            });
            let n = self.rows.len() as i64;
            if delta != 0 && n > 0 {
                let cur = self
                    .selected
                    .and_then(|s| self.rows.iter().position(|r| *r == s))
                    .map_or(-1, |p| p as i64);
                let to = if cur < 0 && delta > 0 && delta < i64::MAX / 4 {
                    0
                } else {
                    cur.saturating_add(delta).clamp(0, n - 1)
                };
                self.select_row(to as usize);
            }
            if let Some(Row::File(i) | Row::Hit(i, _)) = self.selected {
                if left || right {
                    self.entries[i].expanded = right;
                    if left {
                        self.selected = Some(Row::File(i));
                    }
                    self.rows_dirty = true;
                    self.rebuild_rows();
                }
            }
            if enter {
                self.open_selected();
            }
        }

        let vis = ui.visuals().clone();
        let hl_bg = if vis.dark_mode {
            Color32::from_rgba_unmultiplied(255, 170, 0, 90)
        } else {
            Color32::from_rgba_unmultiplied(255, 190, 0, 140)
        };
        if self.rows.is_empty() {
            let msg = if self.search.is_some() {
                "Buscando…"
            } else if self.summary.is_some() {
                "No se ha encontrado"
            } else {
                ""
            };
            ui.label(RichText::new(msg).weak());
            return;
        }
        let mut sa = ScrollArea::vertical().auto_shrink([false, false]);
        if let Some(y) = self.set_scroll.take() {
            sa = sa.vertical_scroll_offset(y);
        }
        let total = self.rows.len();
        let replace_mode = self.replace_mode;
        let mut clicked: Option<(usize, bool, bool)> = None; // row, double, on checkbox
        let out = sa.show_rows(ui, row_h, total, |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for ri in range {
                let w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(vec2(w, row_h), Sense::click());
                let row = self.rows[ri];
                let sel = self.selected == Some(row);
                if sel {
                    ui.painter().rect_filled(rect, 0.0, vis.selection.bg_fill);
                } else if resp.hovered() {
                    ui.painter()
                        .rect_filled(rect, 0.0, vis.widgets.hovered.weak_bg_fill);
                }
                let p = ui.painter_at(rect);
                match row {
                    Row::File(i) => {
                        let e = &self.entries[i];
                        let mut x = rect.left() + 4.0;
                        p.text(
                            pos2(x, rect.top() + 2.0),
                            Align2::LEFT_TOP,
                            if e.expanded { "▾" } else { "▸" },
                            font.clone(),
                            vis.text_color(),
                        );
                        x += 18.0;
                        let cb_x = x;
                        if replace_mode {
                            p.text(
                                pos2(x, rect.top() + 2.0),
                                Align2::LEFT_TOP,
                                if e.checked { "☑" } else { "☐" },
                                font.clone(),
                                vis.text_color(),
                            );
                            x += 20.0;
                        }
                        let mut label = format!("{} ({})", e.rel, format::num(e.r.count));
                        if e.r.truncated {
                            label += " +";
                        }
                        let (suffix, col) = match &e.outcome {
                            Some(ReplaceOutcome::Replaced { count, .. }) => (
                                format!("  ✔ {} reemplazos", format::num(*count)),
                                Color32::from_rgb(60, 170, 90),
                            ),
                            Some(ReplaceOutcome::Unchanged) => {
                                ("  sin cambios".to_string(), vis.weak_text_color())
                            }
                            Some(ReplaceOutcome::Failed(m)) => {
                                (format!("  ✘ {m}"), Color32::from_rgb(220, 80, 60))
                            }
                            None => (String::new(), vis.text_color()),
                        };
                        let g = p.layout_no_wrap(label, font.clone(), vis.strong_text_color());
                        let gw = g.size().x;
                        p.galley(pos2(x, rect.top() + 2.0), g, vis.strong_text_color());
                        if !suffix.is_empty() {
                            p.text(
                                pos2(x + gw, rect.top() + 2.0),
                                Align2::LEFT_TOP,
                                suffix,
                                font.clone(),
                                col,
                            );
                        }
                        if resp.clicked() || resp.double_clicked() {
                            let on_cb = replace_mode
                                && resp
                                    .interact_pointer_pos()
                                    .is_some_and(|q| q.x >= cb_x - 2.0 && q.x < cb_x + 20.0);
                            clicked = Some((ri, resp.double_clicked(), on_cb));
                        }
                    }
                    Row::Hit(i, j) => {
                        let h = &self.entries[i].r.hits[j];
                        let pos = format!("{}:{}", h.line, h.column.max(1));
                        p.text(
                            pos2(rect.left() + 64.0, rect.top() + 2.0),
                            Align2::RIGHT_TOP,
                            pos,
                            font.clone(),
                            vis.weak_text_color(),
                        );
                        let mut job = LayoutJob::default();
                        let normal = TextFormat {
                            font_id: font.clone(),
                            color: vis.text_color(),
                            ..Default::default()
                        };
                        let strong = TextFormat {
                            background: hl_bg,
                            ..normal.clone()
                        };
                        let clean = |s: &str| s.replace(['\t', '\u{0}'], " ");
                        let hl = h.highlight.clone();
                        job.append(&clean(&h.preview[..hl.start]), 0.0, normal.clone());
                        job.append(&clean(&h.preview[hl.clone()]), 0.0, strong);
                        job.append(&clean(&h.preview[hl.end..]), 0.0, normal);
                        job.wrap.max_rows = 1;
                        let g = p.layout_job(job);
                        p.galley(
                            pos2(rect.left() + 74.0, rect.top() + 2.0),
                            g,
                            vis.text_color(),
                        );
                        if resp.clicked() || resp.double_clicked() {
                            clicked = Some((ri, resp.double_clicked(), false));
                        }
                    }
                }
            }
        });
        self.scroll_y = out.state.clamped_offset().y;
        self.view_h = out.inner_rect.height();
        if let Some((ri, double, on_cb)) = clicked {
            ui.memory_mut(|m| m.request_focus(list_id));
            self.select_row(ri);
            self.reveal = false;
            match self.rows[ri] {
                Row::File(i) if on_cb => self.entries[i].checked = !self.entries[i].checked,
                Row::File(i) => {
                    if double {
                        self.open_selected();
                    } else {
                        self.entries[i].expanded = !self.entries[i].expanded;
                        self.rows_dirty = true;
                    }
                }
                Row::Hit(..) => {
                    if double {
                        self.open_selected();
                    }
                }
            }
        }
        if std::mem::take(&mut self.reveal) {
            if let Some(p) = self
                .selected
                .and_then(|s| self.rows.iter().position(|r| *r == s))
            {
                let top = p as f32 * row_h;
                if top < self.scroll_y {
                    self.set_scroll = Some(top);
                } else if top + row_h > self.scroll_y + self.view_h {
                    self.set_scroll = Some(top + row_h - self.view_h);
                }
                ui.ctx().request_repaint();
            }
        }
    }
}

/// A date of the "Modificados desde / hasta" filters: any format of
/// "ordenar por fecha" (`2024-05-31`, `31/05/2024`, with a time or not),
/// read as local time (what the file explorer shows). `end`: a date
/// without a time covers its whole day.
pub fn parse_day(s: &str, end: bool) -> Result<Option<std::time::SystemTime>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let ms = myedit_core::transform::sort::parse_date(s)
        .ok_or_else(|| format!("«{s}» no es una fecha (use AAAA-MM-DD)"))?;
    let ms = if end && !s.contains(':') {
        ms + 86_400_000 - 1
    } else {
        ms
    };
    let ms = local_to_utc_ms(ms);
    let t = std::time::UNIX_EPOCH;
    Ok(Some(if ms >= 0 {
        t + std::time::Duration::from_millis(ms as u64)
    } else {
        t - std::time::Duration::from_millis(ms.unsigned_abs())
    }))
}

/// `(year, month, day, hour, minute, second, millisecond)` of a count of
/// milliseconds since 1970-01-01 00:00 (proleptic Gregorian calendar).
fn civil(ms: i64) -> (i64, u32, u32, u32, u32, u32, u32) {
    let days = ms.div_euclid(86_400_000);
    let rest = ms.rem_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    let secs = (rest / 1000) as u32;
    (
        y,
        m,
        d,
        secs / 3600,
        secs / 60 % 60,
        secs % 60,
        (rest % 1000) as u32,
    )
}

/// A wall-clock time of the local time zone (as milliseconds since the
/// epoch "as if UTC") to the real UTC instant, daylight saving included.
/// Falls back to the value itself when the system cannot convert it.
#[cfg(windows)]
pub fn local_to_utc_ms(ms: i64) -> i64 {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime};
    let (y, mo, d, h, mi, s, milli) = civil(ms);
    let Ok(year) = u16::try_from(y) else {
        return ms;
    };
    let local = SYSTEMTIME {
        wYear: year,
        wMonth: mo as u16,
        wDayOfWeek: 0,
        wDay: d as u16,
        wHour: h as u16,
        wMinute: mi as u16,
        wSecond: s as u16,
        wMilliseconds: milli as u16,
    };
    // SAFETY: plain structs passed by pointer; a null zone = the current one.
    unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) == 0 {
            return ms;
        }
        let mut ft: FILETIME = std::mem::zeroed();
        if SystemTimeToFileTime(&utc, &mut ft) == 0 {
            return ms;
        }
        let t = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
        // 100 ns units since 1601-01-01.
        (t / 10_000) as i64 - 11_644_473_600_000
    }
}

/// See the Windows version.
#[cfg(unix)]
pub fn local_to_utc_ms(ms: i64) -> i64 {
    let (y, mo, d, h, mi, s, milli) = civil(ms);
    // SAFETY: mktime reads and normalises the local `tm`.
    let t = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = (y - 1900) as libc::c_int;
        tm.tm_mon = mo as libc::c_int - 1;
        tm.tm_mday = d as libc::c_int;
        tm.tm_hour = h as libc::c_int;
        tm.tm_min = mi as libc::c_int;
        tm.tm_sec = s as libc::c_int;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm)
    };
    if t == -1 {
        return ms;
    }
    t as i64 * 1000 + i64::from(milli)
}

#[cfg(not(any(windows, unix)))]
pub fn local_to_utc_ms(ms: i64) -> i64 {
    ms
}

#[cfg(test)]
mod date_tests {
    use super::{civil, local_to_utc_ms, parse_day};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0, 0));
        assert_eq!(
            civil(19_724 * 86_400_000 + 3_723_004),
            (2024, 1, 2, 1, 2, 3, 4)
        );
        assert_eq!(civil(-1), (1969, 12, 31, 23, 59, 59, 999));
        assert_eq!(civil(951_782_400_000), (2000, 2, 29, 0, 0, 0, 0));
    }

    #[test]
    fn day_filters() {
        assert_eq!(parse_day("  ", false), Ok(None));
        let d = parse_day("2024-01-02", false).unwrap().unwrap();
        // Local midnight: UTC midnight moved by the zone's offset.
        let utc = local_to_utc_ms(19_724 * 86_400_000);
        assert_eq!(d, UNIX_EPOCH + Duration::from_millis(utc as u64));
        let off = utc - 19_724 * 86_400_000;
        assert!(off.abs() <= 14 * 3_600_000, "offset {off}");
        let e = parse_day("02/01/2024", true).unwrap().unwrap();
        assert_eq!(e, d + Duration::from_millis(86_400_000 - 1));
        assert!(parse_day("ayer", false)
            .unwrap_err()
            .contains("no es una fecha"));
    }
}
