//! "Plug-ins compatibles con EmEditor" in the app (Windows): glue between
//! `MyEditApp` and the host in `myedit-plugins`.
//!
//! * [`Shell`]: the eframe app is `Rc<RefCell<MyEditApp>>`, so plug-ins that
//!   call back at safe points (outside the egui frame) reach the editor
//!   through `try_borrow_mut`.
//! * `impl EditorHost for MyEditApp`: documents, (multiple) selections,
//!   registry commands, temporary documents, titles and view geometry in
//!   My Edit's own terms.
//! * Herramientas › Plug-ins (registry widget + `plugin.<name>` commands,
//!   see `feature_commands::register_plugins`), the plug-in toolbar, docked
//!   custom bars and plug-in toolbars, the Output panel and the plug-in
//!   manager window.
//!
//! Child module of `app` (uses its private state). The hooks in `app.rs`
//! are the `plugins` field, the `title_override` of tabs, the save and drop
//! hooks and the calls in `ui`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use eframe::egui::{self, Button, Context, RichText, Sense, TextureHandle, Ui};
use myedit_plugins::{
    self as plugins, BarPos, DocId, EditorAccess, EditorColors, EditorHost, EditorState,
    HostCommand, HostOptions, Notice, PluginConfig, PluginInfo, PluginState, PxRect, StatusKind,
    ViewMetrics,
};

use super::MyEditApp;
use crate::editor::Editor;
use myedit_core::{Document, LoadState};

/// Spanish UI language of My Edit (LCID of EmEditor's `mui` folders).
const LCID_SPANISH: u32 = 3082;
const MANAGER_TITLE: &str = "Plug-ins compatibles con EmEditor";

/// `%APPDATA%\MyEdit\plugins`.
fn data_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("MyEdit").join("plugins"))
}

fn config_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("config.json"))
}

/// Plug-in state kept by the app.
#[derive(Default)]
pub(super) struct PluginsUi {
    config: PluginConfig,
    /// The host was installed (plug-ins enabled and the window found).
    installed: bool,
    install_error: Option<String>,
    manager_open: bool,
    errors: Vec<String>,
    icons: HashMap<usize, TextureHandle>,
    /// Bar shown on each side (several bars on one side are tabs).
    selected_bar: HashMap<BarPos, u32>,
    known_bars: Vec<u32>,
    /// Restart needed for configuration changes.
    restart_note: bool,
    ctx: Option<Context>,
    /// Pixels per point of the last frame.
    ppp: f32,
}

// ----------------------------------------------------------------------
// Shell and installation
// ----------------------------------------------------------------------

/// The eframe app: `MyEditApp` behind `Rc<RefCell<..>>` so plug-in
/// callbacks at safe points can borrow it. A frame that finds it borrowed
/// (a plug-in modal loop running inside an editor call) is skipped.
pub struct Shell {
    app: Rc<RefCell<MyEditApp>>,
    exit: Rc<ExitGate>,
}

/// The exit sequence: the app's exit save (session, hot exit), then the
/// plug-in shutdown, in that order and never skipping the save. If
/// `on_exit` finds the app borrowed (a plug-in call further up the stack),
/// the save is done the moment the borrow is released (end of that call,
/// next frame or drop of the shell) and the shutdown waits for it.
#[derive(Default)]
struct ExitGate {
    save_pending: Cell<bool>,
    shutdown_pending: Cell<bool>,
}

impl ExitGate {
    fn request(&self) {
        self.save_pending.set(true);
        self.shutdown_pending.set(true);
    }

    /// Runs the pending exit save if `app` can be borrowed now.
    fn try_save<T>(&self, app: &RefCell<T>, save: impl FnOnce(&mut T)) {
        if !self.save_pending.get() {
            return;
        }
        if let Ok(mut a) = app.try_borrow_mut() {
            self.save_pending.set(false);
            save(&mut a);
        }
    }

    /// Runs the pending shutdown once the save is done. Only from the
    /// shell (never inside a plug-in call: it unloads the plug-ins).
    fn try_shutdown(&self, shutdown: impl FnOnce()) {
        if self.shutdown_pending.get() && !self.save_pending.get() {
            self.shutdown_pending.set(false);
            shutdown();
        }
    }
}

/// The app's exit save, outside eframe's own `on_exit` (no GL context;
/// `MyEditApp::on_exit` does not use it).
fn exit_save(app: &mut MyEditApp) {
    super::Window::exit(app);
}

impl Shell {
    /// Exit steps still pending whose turn has come.
    fn finish_exit(&self) {
        self.exit.try_save(&self.app, exit_save);
        // Outside the app borrow: plug-ins save their settings on close.
        self.exit.try_shutdown(plugins::shutdown);
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.finish_exit();
    }
}

impl super::Window for Shell {
    /// Forwarded like every `eframe::App` method `MyEditApp` implements:
    /// without it the e2e builds lost their "window focused" override and
    /// typed input was dropped whenever another window was in front.
    fn raw_input(&mut self, ctx: &Context, raw_input: &mut egui::RawInput) {
        if let Ok(mut app) = self.app.try_borrow_mut() {
            super::Window::raw_input(&mut *app, ctx, raw_input);
        }
    }

    fn frame(&mut self, ui: &mut Ui, hwnd: Option<isize>) {
        match self.app.try_borrow_mut() {
            Ok(mut app) => super::Window::frame(&mut *app, ui, hwnd),
            Err(_) => ui.ctx().request_repaint(),
        }
        self.finish_exit();
    }

    fn exit(&mut self) {
        self.exit.request();
        self.exit.try_save(&self.app, |a| super::Window::exit(a));
        self.finish_exit();
    }
}

struct AppAccess {
    app: Weak<RefCell<MyEditApp>>,
    ctx: Context,
    exit: Rc<ExitGate>,
}

impl EditorAccess for AppAccess {
    fn with(&self, f: &mut dyn FnMut(&mut dyn EditorHost)) -> Option<()> {
        let app = self.app.upgrade()?;
        {
            let mut a = app.try_borrow_mut().ok()?;
            f(&mut *a);
        }
        // An exit save deferred while this call held the app runs now.
        self.exit.try_save(&app, exit_save);
        Some(())
    }

    fn available(&self) -> bool {
        self.app
            .upgrade()
            .is_some_and(|a| a.try_borrow_mut().is_ok())
    }

    fn request_repaint(&self) {
        self.ctx.request_repaint();
    }
}

/// Creates the app and, when plug-ins are enabled, installs the host on
/// the main window.
pub fn create(
    ctx: &Context,
    hwnd: Option<isize>,
    launch: crate::instance::Launch,
    endpoint: crate::instance::Endpoint,
) -> Box<dyn super::Window> {
    let app = Rc::new(RefCell::new(MyEditApp::new(ctx, launch, endpoint)));
    let exit = Rc::new(ExitGate::default());
    let config = config_path()
        .map(|p| PluginConfig::load(&p))
        .unwrap_or_default();
    {
        let mut a = app.borrow_mut();
        a.plugins.config = config.clone();
        a.plugins.ctx = Some(ctx.clone());
    }
    if config.enabled {
        // Test hooks: a release never loads code named by the environment.
        let test_var = |k: &str| cfg!(feature = "e2e").then(|| std::env::var_os(k)).flatten();
        let folder = test_var("MYEDIT_PLUGINS_DIR")
            .map(PathBuf::from)
            .or_else(|| config.plugin_folder());
        let mut extra = Vec::new();
        if let Some(p) = test_var("MYEDIT_PLUGINS_EXTRA") {
            extra.extend(std::env::split_paths(&p));
        }
        let mut config = config.clone();
        for p in &extra {
            if let Some(f) = p.file_name() {
                config.set_enabled(&f.to_string_lossy(), true);
            }
        }
        let opts = HostOptions {
            emeditor_root: folder
                .as_deref()
                .and_then(plugins::config::emeditor_root_for),
            folder,
            config,
            data_dir: data_dir().unwrap_or_default(),
            lcid: LCID_SPANISH,
            extra,
        };
        let access = Rc::new(AppAccess {
            app: Rc::downgrade(&app),
            ctx: ctx.clone(),
            exit: Rc::clone(&exit),
        });
        let r = match hwnd {
            Some(hwnd) => plugins::install(hwnd, access, opts),
            None => Err("no se encontró la ventana principal".into()),
        };
        let mut a = app.borrow_mut();
        match r {
            Ok(()) => a.plugins.installed = true,
            Err(e) => a.plugins.install_error = Some(e),
        }
    }
    Box::new(Shell { app, exit })
}

// ----------------------------------------------------------------------
// The editor as seen by plug-ins
// ----------------------------------------------------------------------

impl MyEditApp {
    fn tab_of(&self, id: DocId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn replacing(&self, id: DocId) -> bool {
        self.replace_job.as_ref().is_some_and(|j| j.tab == id)
    }

    fn plugin_ctx(&self) -> Option<Context> {
        self.plugins.ctx.clone()
    }
}

/// Snaps an offset back to a UTF-8 character boundary.
fn snap(doc: &Document, off: u64) -> u64 {
    doc.floor_char_boundary(off)
}

impl EditorHost for MyEditApp {
    fn doc_ids(&self) -> Vec<DocId> {
        self.tabs.iter().map(|t| t.id).collect()
    }

    fn active_doc(&self) -> DocId {
        self.tabs[self.active].id
    }

    fn activate_doc(&mut self, id: DocId) -> bool {
        match self.tab_of(id) {
            Some(i) => {
                if i != self.active {
                    self.active = i;
                    self.on_tab_switch();
                }
                true
            }
            None => false,
        }
    }

    fn document(&self, id: DocId) -> Option<&Document> {
        self.tab_of(id).map(|i| &self.tabs[i].doc)
    }

    fn document_mut(&mut self, id: DocId) -> Option<&mut Document> {
        let i = self.tab_of(id)?;
        Some(&mut self.tabs[i].doc)
    }

    fn selection(&self, id: DocId) -> Option<(u64, u64)> {
        self.tab_of(id)
            .map(|i| (self.tabs[i].ed.anchor(), self.tabs[i].ed.caret()))
    }

    fn set_selection(&mut self, id: DocId, anchor: u64, caret: u64) -> bool {
        self.set_selections(id, &[(anchor, caret)], 0)
    }

    fn selections(&self, id: DocId) -> Option<(Vec<(u64, u64)>, usize)> {
        let i = self.tab_of(id)?;
        let (list, primary) = self.tabs[i].ed.selection_ranges();
        Some((list.iter().map(|r| (r.start, r.end)).collect(), primary))
    }

    fn set_selections(&mut self, id: DocId, list: &[(u64, u64)], primary: usize) -> bool {
        let Some(i) = self.tab_of(id) else {
            return false;
        };
        let t = &mut self.tabs[i];
        let ranges: Vec<std::ops::Range<u64>> = list
            .iter()
            .map(|&(a, c)| snap(&t.doc, a)..snap(&t.doc, c))
            .collect();
        if ranges.is_empty() {
            return false;
        }
        t.ed.set_selection_ranges(&mut t.doc, &ranges, primary);
        true
    }

    fn title(&self, id: DocId) -> String {
        self.tab_of(id)
            .map_or_else(String::new, |i| self.tabs[i].title())
    }

    fn read_only(&self, id: DocId) -> bool {
        self.tab_of(id).is_none_or(|i| {
            let t = &self.tabs[i];
            t.lock_reason(self.replacing(id)).is_some()
        })
    }

    fn editable_range(&self, id: DocId) -> Option<std::ops::Range<u64>> {
        let t = &self.tabs[self.tab_of(id)?];
        t.ed.narrowed_bytes(&t.doc)
    }

    fn open_file(&mut self, path: &Path) -> Option<DocId> {
        self.open_path(path.to_path_buf());
        let canon = std::fs::canonicalize(path)
            .map(|p| super::simplify_unc(&p))
            .unwrap_or_else(|_| path.to_path_buf());
        self.tabs
            .iter()
            .find(|t| t.doc.path() == Some(canon.as_path()) || t.doc.path() == Some(path))
            .map(|t| t.id)
    }

    fn close_doc(&mut self, id: DocId) -> bool {
        let Some(i) = self.tab_of(id) else {
            return false;
        };
        let dirty = self.tabs[i].has_unsaved();
        self.request_close(i);
        !dirty
    }

    fn save_doc(&mut self, id: DocId) -> bool {
        let Some(i) = self.tab_of(id) else {
            return false;
        };
        let has_path = self.tabs[i].doc.path().is_some();
        self.save_tab(i, false);
        has_path
    }

    fn save_as(&mut self, id: DocId, path: &Path) -> bool {
        let Some(i) = self.tab_of(id) else {
            return false;
        };
        // The normal Save As flow: locks, other tabs of that file, backup,
        // conflict dialog and recent files.
        let opts = myedit_core::SaveOptions::default();
        self.save_as_path(i, path.to_path_buf(), opts, false)
    }

    fn new_temp_doc(&mut self, title: &str, text: &str) -> Option<DocId> {
        self.new_tab();
        let t = self.tabs.last_mut()?;
        if !text.is_empty() {
            t.doc.insert(0, text).ok()?;
        }
        t.title_override = Some(title.to_owned());
        Some(t.id)
    }

    fn set_title_override(&mut self, id: DocId, title: Option<String>) -> bool {
        match self.tab_of(id) {
            Some(i) => {
                self.tabs[i].title_override = title;
                true
            }
            None => false,
        }
    }

    fn view_metrics(&self) -> Option<ViewMetrics> {
        let g = self.tabs[self.active].ed.geometry()?;
        let ppp = self.plugins.ppp.max(0.1);
        Some(ViewMetrics {
            text_left: g.text.left() * ppp,
            text_top: g.text.top() * ppp,
            text_width: g.text.width() * ppp,
            text_height: g.text.height() * ppp,
            view_left: g.view.left() * ppp,
            line_height: g.row_h * ppp,
            char_width: g.char_w * ppp,
            top_line: g.top_line,
            top_offset: g.top_px * ppp,
            scroll_x: g.scroll_x * ppp,
            pad: g.pad * ppp,
            tab_width: crate::text::TAB_WIDTH,
            wrap: g.wrap,
        })
    }

    fn scroll_to_line(&mut self, id: DocId, line: u64) {
        if let Some(i) = self.tab_of(id) {
            self.tabs[i].ed.scroll_to_line(line);
        }
    }

    fn colors(&self) -> EditorColors {
        let v = self
            .plugins
            .ctx
            .as_ref()
            .map(|c| c.global_style().visuals.clone())
            .unwrap_or_default();
        let cr =
            |c: egui::Color32| u32::from(c.r()) | u32::from(c.g()) << 8 | u32::from(c.b()) << 16;
        EditorColors {
            text: cr(v.text_color()),
            back: cr(v.extreme_bg_color),
            sel_text: cr(v.selection.stroke.color),
            sel_back: cr(v.selection.bg_fill),
            dark: v.dark_mode,
        }
    }

    fn exec(&mut self, cmd: HostCommand) -> bool {
        use HostCommand::*;
        let i = self.active;
        // Commands of the registry run exactly as from the menu.
        if let Some(ctx) = self.plugin_ctx() {
            let id = cmd.registry_id();
            if self.cmds.reg.index_of(id).is_some() {
                return self.run_command(&ctx, id).is_ok();
            }
        }
        match cmd {
            FocusEditor => self.focus_editor = true,
            SaveAll => {
                for k in 0..self.tabs.len() {
                    if self.tabs[k].doc.is_dirty() && self.tabs[k].doc.path().is_some() {
                        self.save_tab(k, false);
                    }
                }
            }
            CloseOthers => {
                let keep = self.tabs[i].id;
                let ids: Vec<u64> = self
                    .tabs
                    .iter()
                    .map(|t| t.id)
                    .filter(|&t| t != keep)
                    .collect();
                for id in ids {
                    if let Some(k) = self.tab_of(id) {
                        if !self.tabs[k].has_unsaved() {
                            self.close_tab(k);
                        }
                    }
                }
                if let Some(k) = self.tab_of(keep) {
                    self.active = k;
                }
            }
            Delete => {
                if self.read_only(self.tabs[i].id) {
                    return false;
                }
                let id = self.tabs[i].id;
                return myedit_plugins::ops::insert_text(self, id, "", false, false);
            }
            SelectWord => {
                let t = &mut self.tabs[i];
                let caret = t.ed.caret();
                let Some(line) = t.doc.line_of_offset(caret) else {
                    return false;
                };
                let Some(r) = t.doc.line_range(line) else {
                    return false;
                };
                let text = t.doc.text(r.clone()).into_owned();
                let at = (caret - r.start) as usize;
                let w = |c: char| c.is_alphanumeric() || c == '_';
                let s = text[..at.min(text.len())]
                    .char_indices()
                    .rev()
                    .take_while(|(_, c)| w(*c))
                    .last()
                    .map_or(at, |(k, _)| k);
                let e = at
                    + text[at.min(text.len())..]
                        .char_indices()
                        .find(|(_, c)| !w(*c))
                        .map_or(text.len() - at.min(text.len()), |(k, _)| k);
                t.ed.select(&mut t.doc, r.start + s as u64..r.start + e as u64);
            }
            CombineWindows => {}
            _ => return false,
        }
        true
    }

    fn exec_eeid(&mut self, id: u32) -> Option<bool> {
        match super::macros_ui::eeid_command(id)? {
            None => Some(true),
            Some(cmd) => {
                let ctx = self.plugin_ctx()?;
                Some(self.run_command(&ctx, cmd).is_ok())
            }
        }
    }

    fn eeid_status(&self, id: u32) -> Option<(bool, bool)> {
        match super::macros_ui::eeid_command(id)? {
            None => Some((true, false)),
            Some(cmd) => {
                let c = self.cmds.reg.get(cmd)?;
                Some((
                    c.is_enabled(self).is_ok(),
                    c.checked.is_some_and(|f| f(self)),
                ))
            }
        }
    }

    fn command_status(&self, cmd: HostCommand) -> (bool, bool) {
        use HostCommand::*;
        let t = &self.tabs[self.active];
        let editable = t.lock_reason(self.replacing(t.id)).is_none();
        match cmd {
            ReadOnly => return (false, !editable),
            CombineWindows => return (true, true),
            _ => {}
        }
        match self.cmds.reg.get(cmd.registry_id()) {
            Some(c) => (c.is_enabled(self).is_ok(), false),
            None => (true, false),
        }
    }

    fn compare_files(&mut self, left: Option<&Path>, right: &Path, report: Option<&Path>) -> bool {
        let left = match left {
            Some(p) => match self.open_file(p) {
                Some(id) => id,
                None => return false,
            },
            None => self.tabs[self.active].id,
        };
        let Some(right) = self.open_file(right) else {
            return false;
        };
        if let Err(e) = self.start_compare(left, super::CompareTarget::Tab(right)) {
            self.set_message(e);
            return false;
        }
        match report {
            Some(r) => self.compare_report_to(r.to_path_buf()).is_ok(),
            None => true,
        }
    }

    fn set_status(&mut self, text: &str, kind: StatusKind) {
        let text = match kind {
            StatusKind::Message => text.to_owned(),
            StatusKind::Warning => format!("⚠ {text}"),
            StatusKind::Error => format!("✖ {text}"),
        };
        self.set_message(text);
    }

    fn open_url(&mut self, url: &str) {
        if let Some(ctx) = self.plugin_ctx() {
            ctx.open_url(egui::OpenUrl::new_tab(url));
        }
    }

    fn run_macro(&mut self, file: Option<&Path>, text: Option<&str>) -> Result<(), String> {
        match (file, text) {
            (Some(p), _) => self.run_macro_file(p),
            (None, Some(t)) => self.run_macro_text(t),
            (None, None) => Err("EE_RUN_MACRO sin macro".into()),
        }
    }

    fn active_string(&self, doc: DocId) -> Option<String> {
        let i = self.tab_index(doc)?;
        self.active_string_at(i).map(|(text, _)| text)
    }

    fn cell(&self, doc: DocId, line: u64, column: usize) -> Option<String> {
        let t = &self.tabs[self.tab_index(doc)?];
        let d = t.csv.view.as_ref()?.dialect;
        let rows = crate::csvgrid::read_rows(&t.doc, line, 1, &d);
        let r = rows.first().filter(|r| r.line == line)?;
        Some(r.value(column, &d))
    }

    fn set_cell(&mut self, doc: DocId, line: u64, column: usize, value: &str) -> bool {
        let Some(i) = self.tab_index(doc) else {
            return false;
        };
        // Same guard as every other edit (read-only, ranges, locked views).
        if let Some(r) = self.tabs[i].lock_reason(self.replacing(doc)) {
            self.set_message(r);
            return false;
        }
        let t = &mut self.tabs[i];
        let Some(view) = &t.csv.view else {
            return false;
        };
        let pos = crate::csvgrid::CellPos { line, col: column };
        match view.set_cell(&mut t.doc, pos, value) {
            Ok(_) => {
                t.mark_results_stale();
                true
            }
            Err(e) => {
                self.set_message(e);
                false
            }
        }
    }

    fn filter(
        &mut self,
        text: &str,
        column: Option<usize>,
        match_case: bool,
        regex: bool,
        whole_word: bool,
        negate: bool,
    ) -> Option<()> {
        if text.is_empty() {
            self.clear_filter();
            return Some(());
        }
        let c = &mut self.lines.spec.conds[0];
        c.text = text.to_string();
        c.column = column;
        c.match_case = match_case;
        c.regex = regex;
        c.whole_word = whole_word;
        c.negate = negate;
        self.apply_filter();
        Some(())
    }

    fn show_outline(&mut self, show: bool) {
        self.lines.outline_open = show;
    }
}

// ----------------------------------------------------------------------
// UI
// ----------------------------------------------------------------------

fn state_text(s: &PluginState) -> String {
    match s {
        PluginState::Active => "Activo".into(),
        PluginState::Disabled => "Desactivado".into(),
        PluginState::Error(e) => format!("No cargado: {e}"),
        PluginState::Faulted(e) => format!("Ha fallado ({e}); reinicia My Edit"),
    }
}

impl MyEditApp {
    fn plugin_icon(&mut self, ctx: &Context, p: &PluginInfo) -> Option<TextureHandle> {
        let icon = p.icon.as_ref()?;
        Some(
            self.plugins
                .icons
                .entry(p.index)
                .or_insert_with(|| {
                    let img = egui::ColorImage::from_rgba_unmultiplied(
                        [icon.width, icon.height],
                        &icon.rgba,
                    );
                    ctx.load_texture(
                        format!("plugin-icon-{}", p.index),
                        img,
                        egui::TextureOptions::NEAREST,
                    )
                })
                .clone(),
        )
    }

    pub(super) fn plugins_open_manager(&mut self) {
        self.plugins.manager_open = true;
    }

    /// Toolbar row with the icons of the active plug-ins.
    pub(super) fn plugins_toolbar(&mut self, ui: &mut Ui) {
        let list: Vec<PluginInfo> = plugins::plugins()
            .into_iter()
            .filter(|p| p.state == PluginState::Active && p.icon.is_some())
            .collect();
        if list.is_empty() {
            return;
        }
        let ctx = ui.ctx().clone();
        egui::Panel::top("plugins-toolbar").show(ui, |ui| {
            ui.horizontal(|ui| {
                for p in &list {
                    let Some(t) = self.plugin_icon(&ctx, p) else {
                        continue;
                    };
                    let img = egui::Image::new(&t).fit_to_exact_size(egui::vec2(16.0, 16.0));
                    let r = ui
                        .add_enabled(p.enabled, Button::image(img).selected(p.checked))
                        .on_hover_text(if p.tooltip.is_empty() {
                            &p.menu_text
                        } else {
                            &p.tooltip
                        });
                    if r.clicked() {
                        plugins::run_command(p.index);
                    }
                }
            });
        });
    }

    /// Reserves panels for the docked custom bars and plug-in toolbars and
    /// tells the host where they are (native windows follow at the next
    /// safe point). Also the Output panel.
    pub(super) fn plugins_bars(&mut self, ui: &mut Ui) {
        let ppp = ui.ctx().pixels_per_point();
        let px = |r: egui::Rect| PxRect {
            left: (r.left() * ppp).round() as i32,
            top: (r.top() * ppp).round() as i32,
            right: (r.right() * ppp).round() as i32,
            bottom: (r.bottom() * ppp).round() as i32,
        };
        // Native windows would cover an egui dialog: hide them meanwhile.
        let shown = self.dialog.is_none() && self.errors.is_empty();
        let all = plugins::bars();
        for t in all.iter().filter(|b| b.toolbar) {
            if t.hidden {
                plugins::set_bar_rect(t.id, None);
                continue;
            }
            let h = t.min_height as f32 / ppp;
            let rect = egui::Panel::top(format!("plugin-toolbar-{}", t.id))
                .exact_size(h + 2.0)
                .show(ui, |ui| {
                    let rect = ui.available_rect_before_wrap();
                    ui.allocate_rect(rect, Sense::hover());
                    rect
                })
                .inner;
            plugins::set_bar_rect(t.id, shown.then(|| px(rect)));
        }
        let all: Vec<plugins::BarInfo> = all.into_iter().filter(|b| !b.toolbar).collect();
        // New bars and plug-in requests come to the front of their side.
        for b in &all {
            if !self.plugins.known_bars.contains(&b.id) {
                self.plugins.selected_bar.insert(b.pos, b.id);
            }
        }
        self.plugins.known_bars = all.iter().map(|b| b.id).collect();
        for id in plugins::take_top_requests() {
            if let Some(b) = all.iter().find(|b| b.id == id) {
                self.plugins.selected_bar.insert(b.pos, id);
            }
        }
        for pos in [BarPos::Left, BarPos::Right, BarPos::Top, BarPos::Bottom] {
            let side: Vec<&plugins::BarInfo> = all.iter().filter(|b| b.pos == pos).collect();
            if side.is_empty() {
                continue;
            }
            let front = self
                .plugins
                .selected_bar
                .get(&pos)
                .copied()
                .filter(|id| side.iter().any(|b| b.id == *id))
                .unwrap_or(side[side.len() - 1].id);
            let id = match pos {
                BarPos::Left => "plugin-bar-left",
                BarPos::Top => "plugin-bar-top",
                BarPos::Right => "plugin-bar-right",
                BarPos::Bottom => "plugin-bar-bottom",
            };
            let mut close = false;
            let mut pick = None;
            let body = |ui: &mut Ui, close: &mut bool, pick: &mut Option<u32>| {
                ui.horizontal(|ui| {
                    for b in &side {
                        let title = RichText::new(&b.title);
                        let title = if b.id == front { title.strong() } else { title };
                        if ui.selectable_label(b.id == front, title).clicked() {
                            *pick = Some(b.id);
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(Button::new("✕").small().frame(false))
                            .on_hover_text("Cerrar")
                            .clicked()
                        {
                            *close = true;
                        }
                    });
                });
                let rect = ui.available_rect_before_wrap();
                ui.allocate_rect(rect, Sense::hover());
                rect
            };
            let rect = match pos {
                BarPos::Left => {
                    egui::Panel::left(id)
                        .resizable(true)
                        .default_size(280.0)
                        .min_size(120.0)
                        .show(ui, |ui| body(ui, &mut close, &mut pick))
                        .inner
                }
                BarPos::Right => {
                    egui::Panel::right(id)
                        .resizable(true)
                        .default_size(280.0)
                        .min_size(120.0)
                        .show(ui, |ui| body(ui, &mut close, &mut pick))
                        .inner
                }
                BarPos::Top => {
                    egui::Panel::top(id)
                        .resizable(true)
                        .default_size(160.0)
                        .min_size(60.0)
                        .show(ui, |ui| body(ui, &mut close, &mut pick))
                        .inner
                }
                BarPos::Bottom => {
                    egui::Panel::bottom(id)
                        .resizable(true)
                        .default_size(180.0)
                        .min_size(60.0)
                        .show(ui, |ui| body(ui, &mut close, &mut pick))
                        .inner
                }
            };
            for b in &side {
                plugins::set_bar_rect(b.id, (b.id == front && shown).then(|| px(rect)));
            }
            if let Some(p) = pick {
                self.plugins.selected_bar.insert(pos, p);
            }
            if close {
                plugins::close_bar(front);
            }
        }
        if plugins::output_open() {
            self.plugins_output(ui);
        }
    }

    /// "Salida": text written by plug-ins and the processes they run
    /// (`EE_OUTPUT_STRING`, `EE_OUTPUT_PROCESS`).
    fn plugins_output(&mut self, ui: &mut Ui) {
        let text = plugins::output_text();
        egui::Panel::bottom("plugins-output")
            .resizable(true)
            .default_size(160.0)
            .min_size(60.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Salida").strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(Button::new("✕").small().frame(false))
                            .on_hover_text("Cerrar")
                            .clicked()
                        {
                            plugins::set_output_open(false);
                        }
                        if ui.small_button("Limpiar").clicked() {
                            plugins::clear_output();
                        }
                        if ui.small_button("Copiar").clicked() {
                            ui.ctx().copy_text(text.clone());
                        }
                    });
                });
                egui::ScrollArea::both()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.label(RichText::new(text.replace("\r\n", "\n")).monospace());
                    });
            });
    }

    /// After the frame: the editor state for plug-in events, the text area
    /// for the view window, and notices for the user.
    pub(super) fn plugins_after_frame(&mut self, ctx: &Context, editor_rect: egui::Rect) {
        if !self.plugins.installed {
            return;
        }
        let ppp = ctx.pixels_per_point();
        self.plugins.ppp = ppp;
        plugins::set_editor_rect(PxRect {
            left: (editor_rect.left() * ppp).round() as i32,
            top: (editor_rect.top() * ppp).round() as i32,
            right: (editor_rect.right() * ppp).round() as i32,
            bottom: (editor_rect.bottom() * ppp).round() as i32,
        });
        // Any pane (split, tab group): `tab.ed` is always the one with the
        // keyboard, and the plug-ins see that one.
        let editor_focused = Editor::any_focused(ctx);
        let typed: Vec<u16> = if editor_focused {
            ctx.input(|i| {
                i.events
                    .iter()
                    .filter_map(|e| match e {
                        egui::Event::Text(s) => Some(s.encode_utf16().collect::<Vec<u16>>()),
                        _ => None,
                    })
                    .flatten()
                    .collect()
            })
        } else {
            Vec::new()
        };
        let t = &self.tabs[self.active];
        let (line, seg, _) = t.ed.view_top();
        plugins::notify(EditorState {
            docs: self.tabs.iter().map(|t| t.id).collect(),
            active: t.id,
            version: t.doc.version(),
            dirty: t.doc.is_dirty(),
            anchor: t.ed.anchor(),
            caret: t.ed.caret(),
            scroll: (line, seg),
            window_focused: ctx.input(|i| i.focused),
            editor_focused,
            loaded: self
                .tabs
                .iter()
                .filter(|t| {
                    t.doc.path().is_some() && matches!(t.doc.load_state(), LoadState::Ready)
                })
                .map(|t| t.id)
                .collect(),
            typed,
            dark: ctx.global_style().visuals.dark_mode,
        });
        for n in plugins::take_notices() {
            match n {
                Notice::Fault { .. } => self.errors.push_back(n.text()),
                Notice::Error(e) => self.plugins.errors.push(e),
            }
        }
        if self.plugins.manager_open {
            self.plugins_manager(ctx);
        }
    }

    fn save_plugin_config(&mut self) {
        if let Some(p) = config_path() {
            if let Err(e) = self.plugins.config.save(&p) {
                self.errors.push_back(format!(
                    "No se pudo guardar la configuración de plug-ins:\n{e}"
                ));
            }
        }
        self.plugins.restart_note = true;
    }

    /// "Plug-ins compatibles con EmEditor": list, enable/disable, folder,
    /// load errors and unimplemented messages.
    fn plugins_manager(&mut self, ctx: &Context) {
        let mut open = true;
        let mut changed = false;
        egui::Window::new(MANAGER_TITLE)
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(620.0)
            .show(ctx, |ui| {
                ui.label(
                    "My Edit puede cargar los plug-ins de tu instalación de EmEditor. \
                     Los archivos se usan en su sitio: no se copian ni se distribuyen.",
                );
                if ui
                    .checkbox(
                        &mut self.plugins.config.enabled,
                        "Cargar plug-ins compatibles con EmEditor",
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.horizontal(|ui| {
                    ui.label("Carpeta:");
                    let shown = self
                        .plugins
                        .config
                        .plugin_folder()
                        .map_or_else(|| "(no encontrada)".to_owned(), |p| p.display().to_string());
                    ui.monospace(shown);
                });
                ui.horizontal(|ui| {
                    if ui.button("Cambiar carpeta…").clicked() {
                        if let Some(dir) = rfd::FileDialog::new()
                            .set_title("Carpeta de plug-ins")
                            .pick_folder()
                        {
                            self.plugins.config.folder = Some(dir);
                            changed = true;
                        }
                    }
                    if ui
                        .add_enabled(
                            self.plugins.config.folder.is_some(),
                            Button::new("Usar la predeterminada"),
                        )
                        .clicked()
                    {
                        self.plugins.config.folder = None;
                        changed = true;
                    }
                });
                if let Some(e) = &self.plugins.install_error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                ui.separator();
                let list = plugins::plugins();
                let listed: Vec<(String, String, String, &'static str)> = if list.is_empty() {
                    self.plugins
                        .config
                        .plugin_folder()
                        .and_then(|f| plugins::config::discover(&f).ok())
                        .unwrap_or_default()
                        .iter()
                        .map(|p| {
                            let file = p
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned();
                            let stem = p
                                .file_stem()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned();
                            (
                                file,
                                stem.clone(),
                                "No cargado".to_owned(),
                                plugins::config::support_note(&stem),
                            )
                        })
                        .collect()
                } else {
                    list.iter()
                        .map(|p| (p.file.clone(), p.name.clone(), state_text(&p.state), p.note))
                        .collect()
                };
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| {
                        egui::Grid::new("plugins-grid")
                            .striped(true)
                            .num_columns(4)
                            .show(ui, |ui| {
                                ui.strong("Activar");
                                ui.strong("Plug-in");
                                ui.strong("Estado");
                                ui.strong("Compatibilidad");
                                ui.end_row();
                                for (file, name, state, note) in &listed {
                                    let mut on = self.plugins.config.is_enabled(file);
                                    if ui.checkbox(&mut on, "").changed() {
                                        self.plugins.config.set_enabled(file, on);
                                        changed = true;
                                    }
                                    ui.label(format!("{name} ({file})"));
                                    ui.label(state);
                                    ui.label(*note);
                                    ui.end_row();
                                }
                            });
                    });
                if !self.plugins.errors.is_empty() {
                    ui.collapsing("Errores de carga", |ui| {
                        for e in &self.plugins.errors {
                            ui.label(e);
                        }
                    });
                }
                let cov = plugins::coverage();
                if !cov.is_empty() {
                    ui.collapsing("Funciones de EmEditor aún no disponibles", |ui| {
                        for (p, m, n) in cov {
                            ui.label(format!("{p}: {m} (×{n})"));
                        }
                    });
                }
                if self.plugins.restart_note {
                    ui.separator();
                    ui.label(
                        RichText::new("Los cambios se aplican al reiniciar My Edit.").strong(),
                    );
                }
            });
        if changed {
            self.save_plugin_config();
        }
        if !open {
            self.plugins.manager_open = false;
        }
    }
}

// ----------------------------------------------------------------------
// Command registry
// ----------------------------------------------------------------------

/// Submenu of Herramientas with the plug-ins.
pub(super) const PLUGINS_MENU: &str = "Plug-ins";

/// A plug-in command known when the registry is built (from the folder
/// and the configuration, before the plug-ins load): palette entry and
/// rebindable shortcut `plugin.<name>`.
pub(super) struct PluginSlot {
    pub id: &'static str,
    pub name: &'static str,
    stem: String,
}

/// The plug-in commands of the registry (computed once).
pub(super) fn plugin_slots() -> &'static [PluginSlot] {
    static SLOTS: std::sync::OnceLock<Vec<PluginSlot>> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| {
        // Unit tests (keymap document, registry checks) must not depend on
        // the plug-ins installed on the machine.
        if cfg!(test) {
            return Vec::new();
        }
        let config = config_path()
            .map(|p| PluginConfig::load(&p))
            .unwrap_or_default();
        if !config.enabled {
            return Vec::new();
        }
        let folder = cfg!(feature = "e2e")
            .then(|| std::env::var_os("MYEDIT_PLUGINS_DIR"))
            .flatten()
            .map(PathBuf::from)
            .or_else(|| config.plugin_folder());
        let files = folder
            .and_then(|f| plugins::config::discover(&f).ok())
            .unwrap_or_default();
        files
            .iter()
            .filter_map(|p| {
                let file = p.file_name()?.to_string_lossy().into_owned();
                if !config.is_enabled(&file) {
                    return None;
                }
                let stem = p.file_stem()?.to_string_lossy().into_owned();
                let id: &'static str =
                    Box::leak(format!("plugin.{}", stem.to_ascii_lowercase()).into_boxed_str());
                let name: &'static str = Box::leak(format!("Plug-in: {stem}").into_boxed_str());
                Some(PluginSlot { id, name, stem })
            })
            .take(64)
            .collect()
    })
}

/// Runs the plug-in of slot `i` (registry command).
pub(super) fn run_slot(_app: &mut MyEditApp, i: usize) {
    let Some(slot) = plugin_slots().get(i) else {
        return;
    };
    if let Some(p) = plugins::plugins().into_iter().find(|p| {
        p.path
            .file_stem()
            .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(&slot.stem))
    }) {
        plugins::run_command(p.index);
    }
}

/// Menu content of Herramientas › Plug-ins: one entry per active plug-in
/// (text, icon, checked and enabled state from the plug-in), properties.
pub(super) fn draw_plugins_menu(app: &mut MyEditApp, ui: &mut Ui) {
    let ctx = ui.ctx().clone();
    let list = plugins::plugins();
    let active: Vec<&PluginInfo> = list
        .iter()
        .filter(|p| p.state == PluginState::Active)
        .collect();
    if active.is_empty() {
        let why = if !app.plugins.config.enabled {
            "(desactivados)"
        } else if !plugins::is_ready() && app.plugins.installed {
            "(cargando…)"
        } else {
            "(ninguno)"
        };
        ui.label(RichText::new(why).weak());
    }
    for p in active {
        let icon = app.plugin_icon(&ctx, p);
        let text = if p.checked {
            format!("✔ {}", p.menu_text)
        } else {
            p.menu_text.clone()
        };
        let b = match icon {
            Some(t) => Button::image_and_text(
                egui::Image::new(&t).fit_to_exact_size(egui::vec2(16.0, 16.0)),
                text,
            ),
            None => Button::new(text),
        };
        let mut r = ui.add_enabled(p.enabled, b);
        if !p.tooltip.is_empty() {
            r = r.on_hover_text(&p.tooltip);
        }
        if r.clicked() {
            plugins::run_command(p.index);
            ui.close();
        }
    }
    let props: Vec<&PluginInfo> = list
        .iter()
        .filter(|p| p.state == PluginState::Active && p.has_properties)
        .collect();
    if !props.is_empty() {
        ui.separator();
        ui.menu_button("Propiedades de plug-ins", |ui| {
            for p in props {
                if ui.button(format!("{}…", p.name)).clicked() {
                    plugins::show_properties(p.index);
                    ui.close();
                }
            }
        });
    }
    if plugins::output_open() || !plugins::output_text().is_empty() {
        let mut open = plugins::output_open();
        if ui.checkbox(&mut open, "Panel Salida").changed() {
            plugins::set_output_open(open);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// on_exit finding the app borrowed: the save is deferred (not
    /// skipped) and the plug-in shutdown waits for it.
    #[test]
    fn exit_save_is_deferred_never_skipped() {
        let log = RefCell::new(Vec::new());
        let app = RefCell::new(0u32);
        let gate = ExitGate::default();
        // Nothing requested: nothing runs.
        gate.try_save(&app, |_| log.borrow_mut().push("save"));
        gate.try_shutdown(|| log.borrow_mut().push("shutdown"));
        assert!(log.borrow().is_empty());
        {
            let _held = app.borrow_mut(); // a plug-in call up the stack
            gate.request();
            gate.try_save(&app, |_| log.borrow_mut().push("save"));
            gate.try_shutdown(|| log.borrow_mut().push("shutdown"));
            assert!(log.borrow().is_empty(), "shutdown before the save");
        }
        // Borrow released (end of the plug-in call): the save runs...
        gate.try_save(&app, |n| {
            *n += 1;
            log.borrow_mut().push("save");
        });
        // ...then the shutdown, each once.
        gate.try_shutdown(|| log.borrow_mut().push("shutdown"));
        gate.try_save(&app, |_| log.borrow_mut().push("save"));
        gate.try_shutdown(|| log.borrow_mut().push("shutdown"));
        assert_eq!(*log.borrow(), ["save", "shutdown"]);
        assert_eq!(*app.borrow(), 1);
    }

    /// EE_SET_CELL respects the tab's locks like every other edit (M5).
    #[test]
    fn set_cell_refuses_a_read_only_tab() {
        let root = std::env::temp_dir().join(format!(
            "myedit-plug-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        std::fs::create_dir_all(root.join("session")).unwrap();
        crate::session::set_test_root(&root);
        let ctx = Context::default();
        let ep = crate::instance::Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
        let mut app = MyEditApp::new(&ctx, crate::instance::Launch::default(), ep);
        app.new_tab_with("a,b\nc,d\n");
        app.csv_toggle();
        let i = app.active;
        let id = app.tabs[i].id;
        assert!(app.tabs[i].csv.view.is_some());
        assert!(EditorHost::set_cell(&mut app, id, 0, 1, "X"));
        assert_eq!(
            app.tabs[i].doc.text(0..app.tabs[i].doc.byte_len()),
            "a,X\nc,d\n"
        );
        app.tabs[i].ws.read_only = true;
        assert!(!EditorHost::set_cell(&mut app, id, 1, 0, "Y"));
        assert_eq!(
            app.tabs[i].doc.text(0..app.tabs[i].doc.byte_len()),
            "a,X\nc,d\n"
        );
        assert!(app.message.is_some());
        app.tabs.clear();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn slots_have_registry_ids() {
        for s in plugin_slots() {
            assert!(s.id.starts_with("plugin."));
            assert!(s.name.starts_with("Plug-in: "));
        }
    }
}
