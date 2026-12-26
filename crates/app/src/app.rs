//! The application: tabs, menus, find bar, dialogs, status bar.

use crate::i18n::{tr, trf};
use std::collections::VecDeque;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use eframe::egui::{
    self, Align, Button, Color32, Context, Event, Key, Layout, RichText, TextEdit, ThemePreference,
    Ui, ViewportCommand,
};
use myedit_core::encoding_rs;
use myedit_core::{
    DocEvent, Document, Encoding, LineEnding, LoadState, Matcher, SaveConflict, SaveMethod,
    SaveOptions,
};

use crate::editor::{edit_error_text, Editor, EditorOutput, ViewConfig};
use crate::find::{replacement_for, FindJob, ReplaceJob, Search};
use crate::format;
use crate::grep_ui::{GrepAction, GrepContext, GrepUi};
use crate::json_panel::{JsonAction, JsonPanel};
use crate::results::{ResultsAction, SearchResults};
use crate::settings::{Settings, Theme, DEFAULT_FONT_SIZE, MAX_FONT_SIZE, MIN_FONT_SIZE};
use crate::updates::{Outcome, Updates};

#[cfg(feature = "e2e")]
#[path = "e2e.rs"]
mod e2e;
// Plug-ins compatibles con EmEditor (Windows).
#[cfg(all(windows, feature = "emeditor-plugins", feature = "e2e"))]
#[path = "plugins_e2e.rs"]
mod plugins_e2e;
#[cfg(all(windows, feature = "emeditor-plugins"))]
#[path = "plugins_ui.rs"]
mod plugins_ui;

/// The app as the window that shows it sees it (eframe on the GPU, or
/// `soft_window.rs` on the CPU).
pub trait Window {
    fn raw_input(&mut self, ctx: &Context, raw: &mut egui::RawInput);
    /// `hwnd`: the native window (Windows).
    fn frame(&mut self, ui: &mut Ui, hwnd: Option<isize>);
    fn exit(&mut self);
}

/// The app (wrapped for the plug-in host when it is built in).
pub fn create(
    ctx: &Context,
    hwnd: Option<isize>,
    launch: crate::instance::Launch,
    endpoint: crate::instance::Endpoint,
) -> Box<dyn Window> {
    #[cfg(all(windows, feature = "emeditor-plugins"))]
    {
        plugins_ui::create(ctx, hwnd, launch, endpoint)
    }
    #[cfg(not(all(windows, feature = "emeditor-plugins")))]
    {
        let _ = hwnd;
        Box::new(MyEditApp::new(ctx, launch, endpoint))
    }
}

#[cfg(feature = "e2e")]
#[path = "cmd_e2e.rs"]
mod cmd_e2e;

#[cfg(feature = "e2e")]
#[path = "combo_e2e.rs"]
mod combo_e2e;

#[path = "app_commands.rs"]
mod app_commands;
// Submenus of the menu bar and scrolling menus (0.8.0).
#[path = "menu_layout.rs"]
mod menu_layout;

#[path = "feature_commands.rs"]
mod feature_commands;

#[path = "lines_ui.rs"]
mod lines_ui;

// Advanced search modes, warning characters, batches, advanced sort and
// duplicates.
#[cfg(feature = "e2e")]
#[path = "searchsort_e2e.rs"]
mod searchsort_e2e;
#[path = "searchsort_ui.rs"]
mod searchsort_ui;

#[cfg(feature = "e2e")]
#[path = "lines_e2e.rs"]
mod lines_e2e;

#[path = "display_commands.rs"]
mod display_commands;
#[cfg(feature = "e2e")]
#[path = "display_e2e.rs"]
mod display_e2e;

#[path = "views.rs"]
mod views;

#[cfg(feature = "e2e")]
#[path = "views_e2e.rs"]
mod views_e2e;
// 0.8.0 flows (menus, customisation, chords, language, file types,
// groups, UTF-7, compare wrap).
#[cfg(feature = "e2e")]
#[path = "v08_e2e.rs"]
mod v08_e2e;

// Combined 0.5.0 e2e (highlighting + folding/filter + split + sessions).
#[cfg(feature = "e2e")]
#[path = "v05_e2e.rs"]
mod v05_e2e;

// File comparison (diff) side by side in the two tab groups.
#[path = "compare.rs"]
mod compare;
#[allow(unused_imports)]
pub use compare::CompareTarget;
#[cfg(feature = "e2e")]
#[path = "compare_e2e.rs"]
mod compare_e2e;

// Files, sessions, single instance, clipboard history, preferences...
#[cfg(test)]
#[path = "narrow_tests.rs"]
mod narrow_tests;
#[path = "nav_commands.rs"]
mod nav_commands;
#[cfg(feature = "e2e")]
#[path = "selection_e2e.rs"]
mod selection_e2e;
// Toolbars, function bar, context and user menus, language (0.8.0).
#[path = "custom_ui.rs"]
mod custom_ui;
// File types and settings synchronisation (0.8.0).
#[path = "config_ui.rs"]
mod config_ui;
#[path = "ws_app.rs"]
mod ws_app;
#[path = "ws_commands.rs"]
mod ws_commands;
#[cfg(feature = "e2e")]
#[path = "ws_e2e.rs"]
mod ws_e2e;
#[path = "ws_ui.rs"]
mod ws_ui;

// Preview, web panel, open documents, notifications, tail... (panels.rs).
#[path = "macros_ui.rs"]
mod macros_ui;
#[path = "panels.rs"]
mod panels;
#[path = "panels_commands.rs"]
mod panels_commands;
#[cfg(feature = "e2e")]
#[path = "panels_e2e.rs"]
mod panels_e2e;

#[path = "code_commands.rs"]
mod code_commands;
#[path = "filetools.rs"]
mod filetools;
#[cfg(feature = "e2e")]
#[path = "macro_e2e.rs"]
mod macro_e2e;

#[cfg(feature = "e2e")]
#[path = "code_e2e.rs"]
mod code_e2e;
#[path = "side_commands.rs"]
mod side_commands;
#[path = "trust_ui.rs"]
mod trust_ui;

#[path = "agent_exec.rs"]
mod agent_exec;

#[cfg(feature = "e2e")]
#[path = "agent_e2e.rs"]
mod agent_e2e;

#[cfg(feature = "e2e")]
#[path = "gitai_e2e.rs"]
mod gitai_e2e;
// CSV / TSV mode and column tools.
#[cfg(feature = "e2e")]
#[path = "csv_e2e.rs"]
mod csv_e2e;
#[path = "csv_ui.rs"]
mod csv_ui;
pub use csv_ui::CsvSettings;
// Printing, favorites, associations, window, help (winhelp_ui.rs) and the
// integrated title bar (titlebar.rs).
#[path = "titlebar.rs"]
mod titlebar;
#[cfg(feature = "e2e")]
#[path = "winhelp_e2e.rs"]
mod winhelp_e2e;
#[path = "winhelp_ui.rs"]
mod winhelp_ui;

pub use titlebar::{CUSTOM_FRAME, UNDECORATED};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Word wrap is disabled above this size to keep scrolling instant.
pub const WRAP_LIMIT: u64 = 50 << 20;

/// Selections up to this size can be "replaced" one by one.
const MAX_SINGLE_REPLACE: u64 = 1 << 20;

/// After running this long the update that started us counts as good and
/// the next launch may delete the previous exe.
const HEALTHY_AFTER: f64 = 30.0;

const LOCK_CLOSING: &str = "Se está guardando antes de cerrar; el documento no se puede editar";
const LOCK_REPLACING: &str =
    "Se está reemplazando todo; el documento no se puede editar hasta que termine";
const RELOAD_WHILE_SAVING: &str = "Espera a que termine de guardarse para recargar";

/// Encodings offered by "Guardar como".
fn save_encodings() -> Vec<Encoding> {
    vec![
        Encoding::Utf8,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::Windows1252,
        Encoding::from_encoding_rs(encoding_rs::ISO_8859_15),
        Encoding::from_encoding_rs(encoding_rs::WINDOWS_1250),
        Encoding::from_encoding_rs(encoding_rs::WINDOWS_1251),
        Encoding::from_encoding_rs(encoding_rs::SHIFT_JIS),
        Encoding::from_encoding_rs(encoding_rs::GBK),
        Encoding::from_encoding_rs(encoding_rs::BIG5),
        Encoding::from_encoding_rs(encoding_rs::EUC_KR),
        Encoding::Utf7,
    ]
}

fn has_bom_option(e: Encoding) -> bool {
    !e.bom().is_empty()
}

fn eol_name(le: LineEnding) -> &'static str {
    match le {
        LineEnding::CrLf => "CRLF",
        LineEnding::Lf => "LF",
        LineEnding::Cr => "CR",
    }
}

fn file_stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let m = fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// A background "replace all" finished after the tab was narrowed and its
/// matches reach outside the narrowed region.
const REPLACE_ALL_NARROWED: &str = "No se ha reemplazado nada: el documento se estrechó mientras se buscaba y hay coincidencias fuera de la zona estrechada (Ver › Ampliar, o vuelve a reemplazar dentro de la zona)";

/// One open document.
struct Tab {
    id: u64,
    doc: Document,
    ed: Editor,
    untitled: u32,
    /// Last "Buscar todas" (persists until the next one).
    results: Option<SearchResults>,
    /// Highlights of the visible part of the editor, refreshed every frame.
    matches: Vec<Range<u64>>,
    ext_changed: bool,
    ext_ignored: Option<(u64, SystemTime)>,
    close_after_save: bool,
    /// Bookmarked lines (bookmarks.rs).
    bookmarks: crate::bookmarks::Bookmarks,
    /// Word marker / incremental search highlights of the visible text.
    marks: Vec<(Range<u64>, Color32)>,
    /// Bookmarks to put back once a reload finishes (on their text).
    pending_bookmarks: Option<Vec<crate::bookmarks::SavedBookmark>>,
    /// Tab group, split window and hex view (views.rs).
    view: views::TabView,
    /// Pin, read-only, session and recovery state (ws_app.rs).
    ws: ws_app::TabWs,
    /// Title set by a plug-in (temporary documents, `EI_SET_TITLE`).
    title_override: Option<String>,
    /// Set when the tab is a range / fixed-width view of a bigger file
    /// (filetools.rs).
    range: Option<filetools::RangeInfo>,
    /// Read-only because of a tool (a "Ver cambios" view, an AI answer
    /// being streamed into it); see side_commands.rs.
    lock: Option<&'static str>,
    /// Title of a tab that is not a file ("Cambios: a.txt").
    fixed_title: Option<String>,
    /// CSV mode: grid, validation (csv_ui.rs).
    csv: csv_ui::TabCsv,
}

impl Tab {
    /// A tab for `doc` with everything else in its initial state.
    fn new(id: u64, doc: Document, untitled: u32) -> Tab {
        Tab {
            id,
            doc,
            ed: Editor::default(),
            untitled,
            results: None,
            matches: Vec::new(),
            ext_changed: false,
            ext_ignored: None,
            close_after_save: false,
            bookmarks: Default::default(),
            marks: Vec::new(),
            pending_bookmarks: None,
            view: views::TabView::default(),
            ws: ws_app::TabWs::default(),
            title_override: None,
            range: None,
            lock: None,
            fixed_title: None,
            csv: Default::default(),
        }
    }

    fn title(&self) -> String {
        if let Some(t) = self.title_override.as_ref().or(self.fixed_title.as_ref()) {
            return t.clone();
        }
        match self.doc.path().and_then(|p| p.file_name()) {
            Some(n) => n.to_string_lossy().into_owned(),
            None => format!("Sin título {}", self.untitled),
        }
    }

    /// Closing this tab would lose something: unsaved edits, or changes
    /// recovered from the last session not applied yet (the file is still
    /// loading). Every save / close prompt decides with this, never with
    /// `doc.is_dirty()` alone.
    fn has_unsaved(&self) -> bool {
        self.doc.is_dirty()
            || self.ws.pending.is_some()
            || self.range.as_ref().is_some_and(|r| r.unwritten)
    }

    fn is_pristine(&self) -> bool {
        self.doc.path().is_none()
            && self.doc.byte_len() == 0
            && !self.doc.is_dirty()
            && self.ws.pending.is_none()
    }

    fn clear_matches(&mut self) {
        self.results = None;
        self.matches.clear();
    }

    /// After an edit: "Buscar todas" results whose offsets no longer match
    /// the text are marked stale (kept, but no longer highlighted).
    fn mark_results_stale(&mut self) {
        if let Some(r) = &mut self.results {
            r.stale |= r.fa.doc_version() != self.doc.version();
        }
    }

    /// Why this tab cannot be edited right now, if it cannot.
    fn lock_reason(&self, replacing: bool) -> Option<&'static str> {
        if self.lock.is_some() {
            self.lock
        } else if self.close_after_save {
            Some(LOCK_CLOSING)
        } else if replacing {
            Some(LOCK_REPLACING)
        } else if self.ws.read_only {
            Some(ws_app::LOCK_READ_ONLY)
        } else if let Some(r) = self.range.as_ref().filter(|r| r.read_only) {
            Some(match r.kind {
                filetools::RangeKind::Range => filetools::LOCK_RANGE,
                filetools::RangeKind::Fixed => filetools::LOCK_FIXED,
            })
        } else {
            None
        }
    }

    /// The reusable gate for any edit of `range` that does not go through
    /// the editor's own `edit_each` (replace, transforms, plug-ins, and the
    /// macro / compare branches once merged): the tab locks
    /// ([`lock_reason`](Self::lock_reason); `replacing` when a background
    /// "replace all" runs on this tab) and the narrowed lines
    /// (`Editor::check_narrowed`). Several ranges: check each one.
    fn check_edit_range(&self, replacing: bool, range: &Range<u64>) -> Result<(), &'static str> {
        if let Some(r) = self.lock_reason(replacing) {
            return Err(r);
        }
        self.ed.check_narrowed(&self.doc, range)
    }

    fn check_external(&mut self) {
        let changed = self.doc.check_external_change();
        let stamp = self.doc.path().and_then(file_stamp);
        self.ext_changed = changed && (stamp.is_none() || stamp != self.ext_ignored);
        // A recovery delta against the old file is useless now (also when
        // the change is ignored): rewritten as full text right away.
        if changed && self.ws.written_base.is_some() {
            self.ws.rec_urgent = true;
        }
    }
}

/// Why `target` cannot be overwritten by a "Guardar como": another tab has
/// it open with unsaved changes or is saving it (`tabs`: path and "dirty
/// or saving" of every other tab). A clean tab of the same file is fine:
/// it sees the change on disk like any external change.
fn busy_elsewhere<'a>(
    tabs: impl Iterator<Item = (Option<&'a Path>, bool)>,
    target: &Path,
) -> Option<&'static str> {
    let canon = |p: &Path| {
        fs::canonicalize(p)
            .map(|c| simplify_unc(&c))
            .unwrap_or_else(|_| p.to_path_buf())
    };
    let target = canon(target);
    let same = |p: &Path| {
        let p = canon(p);
        if cfg!(windows) {
            p.to_string_lossy().to_lowercase() == target.to_string_lossy().to_lowercase()
        } else {
            p == target
        }
    };
    tabs.filter(|(_, busy)| *busy)
        .any(|(p, _)| p.is_some_and(same))
        .then_some("está abierto en otra pestaña con cambios sin guardar")
}

/// The active tab after closing tab `idx` (`groups`: the group of every
/// remaining tab). Closing the active tab activates a neighbour in the same
/// tab group (the next one, else the previous one), so the focus does not
/// jump to the other group; only an emptied group falls back to any tab.
fn active_after_close(groups: &[u8], active: usize, idx: usize, group: u8) -> usize {
    let last = groups.len().saturating_sub(1);
    if active != idx {
        return if active > idx { active - 1 } else { active }.min(last);
    }
    let next = (idx..groups.len()).find(|&i| groups[i] == group);
    let prev = (0..idx.min(groups.len()))
        .rev()
        .find(|&i| groups[i] == group);
    next.or(prev).unwrap_or(idx.min(last))
}

/// A downloaded update plus the files to reopen after the restart (taken
/// before the quit flow closes any saved tabs).
struct PendingApply {
    exe: PathBuf,
    sha256: String,
    args: Vec<std::ffi::OsString>,
}

enum Dialog {
    ConfirmClose {
        tab: u64,
    },
    /// A save that needs a decision (see [`SaveConflict`]); retried with
    /// `opts` adjusted to the choice.
    SaveConflict {
        tab: u64,
        target: PathBuf,
        opts: SaveOptions,
        conflict: SaveConflict,
        close_after: bool,
    },
    SaveAs {
        tab: u64,
        encodings: Vec<Encoding>,
        enc: usize,
        bom: bool,
        close_after: bool,
    },
    GoTo {
        input: String,
        error: Option<String>,
        focus: bool,
    },
    BigCopy {
        tab: u64,
        bytes: u64,
        cut: bool,
    },
    About,
    UpdateNotes,
    Notice(String),
    /// Opening a file that has the journal of an interrupted range
    /// write-back (filetools.rs).
    Journal {
        path: PathBuf,
        encoding: Option<Encoding>,
        binary: Option<bool>,
    },
    /// "Atajos de teclado" (app_commands.rs).
    Keybindings(app_commands::KbDialog),
    /// File / session / preferences dialogs (ws_ui.rs).
    Workspace(ws_ui::WsDialog),
}

pub struct MyEditApp {
    tabs: Vec<Tab>,
    active: usize,
    next_id: u64,
    next_untitled: u32,
    settings: Settings,
    settings_dirty: Option<f64>,
    /// An AI command without approval ran: the settings stay frozen for a
    /// few frames (its effects settle), then any change is undone
    /// (agent_exec.rs).
    agent_guard: Option<AgentGuard>,
    /// Navigation history, symbol window, character check (0.7.0).
    nav: nav_commands::NavState,
    search: Search,
    find_open: bool,
    replace_open: bool,
    focus_find: bool,
    find_status: Option<(String, bool)>,
    find_job: Option<FindJob>,
    replace_job: Option<ReplaceJob>,
    /// Background text transformation (transforms_ui.rs).
    transform_job: Option<crate::transforms_ui::TransformJob>,
    last_search_key: Search,
    /// The "Resultados de búsqueda" panel is shown.
    results_open: bool,
    dialog: Option<Dialog>,
    errors: VecDeque<String>,
    message: Option<(String, f64)>,
    exiting: bool,
    allow_close: bool,
    was_focused: bool,
    focus_editor: bool,
    pending_goto: Option<(u64, u64, Option<u64>)>,
    title: String,
    theme_applied: Option<Theme>,
    updates: Updates,
    /// Downloaded update to install once the unsaved-changes flow finishes.
    pending_apply: Option<PendingApply>,
    marked_healthy: bool,
    #[cfg(feature = "e2e")]
    e2e: Option<e2e::E2e>,
    /// JSON structure / filter side panel (json_panel.rs).
    json: JsonPanel,
    /// Command registry, shortcuts and palette (app_commands.rs).
    cmds: app_commands::CommandState,
    #[cfg(feature = "e2e")]
    cmd_e2e: Option<cmd_e2e::CmdE2e>,
    #[cfg(feature = "e2e")]
    combo_e2e: Option<combo_e2e::ComboE2e>,
    /// Buscar / reemplazar en archivos (grep_ui.rs).
    grep: GrepUi,
    /// Filter bar, bookmarks, word markers, folding (lines_ui.rs).
    lines: lines_ui::LinesUi,
    #[cfg(feature = "e2e")]
    lines_e2e: Option<lines_e2e::LinesE2e>,
    /// Search modes, batches, advanced sort (searchsort_ui.rs).
    ss: searchsort_ui::SearchSortUi,
    #[cfg(feature = "e2e")]
    ss_e2e: Option<searchsort_e2e::SsE2e>,
    /// Tab groups and hex dialogs (views.rs).
    views: views::ViewsState,
    #[cfg(feature = "e2e")]
    views_e2e: Option<views_e2e::ViewsE2e>,
    #[cfg(feature = "e2e")]
    v08_e2e: Option<v08_e2e::V08E2e>,
    #[cfg(feature = "e2e")]
    v05_e2e: Option<v05_e2e::V05E2e>,
    /// Sessions, single instance, clipboard history... (ws_app.rs).
    ws: ws_app::WsState,
    #[cfg(feature = "e2e")]
    ws_e2e: Option<ws_e2e::WsE2e>,
    /// Preview, web panel, open documents, notifications, tail... (panels.rs).
    panels: panels::PanelsState,
    #[cfg(feature = "e2e")]
    panels_e2e: Option<panels_e2e::PanelsE2e>,
    #[cfg(all(windows, feature = "emeditor-plugins"))]
    plugins: plugins_ui::PluginsUi,
    /// Macros (macros_ui.rs).
    macros: macros_ui::MacroUi,
    /// File tools: ranges, split/combine, checksums, spell check (filetools.rs).
    ft: filetools::FileTools,
    /// Code intelligence: LSP, ctags, snippets, completion (code/,
    /// code_commands.rs).
    code: crate::code::CodeIntel,
    #[cfg(feature = "e2e")]
    code_e2e: Option<code_e2e::CodeE2e>,
    /// Git, explorer / projects and AI assistant (side_commands.rs).
    side: side_commands::SideTools,
    /// The question about trusting the active file's folder (trust_ui.rs).
    trust: trust_ui::TrustUi,
    #[cfg(feature = "e2e")]
    gitai_e2e: Option<gitai_e2e::GitAiE2e>,
    #[cfg(feature = "e2e")]
    agent_e2e: Option<agent_e2e::AgentE2e>,
    /// File comparison (compare.rs).
    compare: compare::CompareState,
    #[cfg(feature = "e2e")]
    compare_e2e: Option<compare_e2e::CompareE2e>,
    /// CSV mode: dialogs, jobs, problems list (csv_ui.rs).
    csv: csv_ui::CsvState,
    /// "Pegar columnas" waits for the clipboard text.
    csv_paste_columns_armed: bool,
    #[cfg(feature = "e2e")]
    csv_e2e: Option<csv_e2e::CsvE2e>,
    /// Printing, favorites, help, window (winhelp_ui.rs).
    wh: winhelp_ui::WhState,
    #[cfg(feature = "e2e")]
    winhelp_e2e: Option<winhelp_e2e::WinHelpE2e>,
    #[cfg(feature = "e2e")]
    selection_e2e: Option<selection_e2e::SelectionE2e>,
    /// Toolbars, context / user menus, customisation dialog (custom_ui.rs).
    cui: custom_ui::CuiState,
    /// "Tipos de archivo" and "Sincronizar ajustes" (config_ui.rs).
    config: config_ui::ConfigUi,
}

impl MyEditApp {
    pub fn new(
        ctx: &Context,
        launch: crate::instance::Launch,
        endpoint: crate::instance::Endpoint,
    ) -> MyEditApp {
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        crate::settings::freeze(false);
        let settings = Settings::load();
        let clip = settings.workspace.clipboard_entries as usize;
        let mut app = MyEditApp {
            tabs: Vec::new(),
            active: 0,
            next_id: 1,
            next_untitled: 1,
            settings,
            settings_dirty: None,
            agent_guard: None,
            nav: Default::default(),
            search: Search::default(),
            find_open: false,
            replace_open: false,
            focus_find: false,
            find_status: None,
            find_job: None,
            replace_job: None,
            transform_job: None,
            last_search_key: Default::default(),
            results_open: true,
            dialog: None,
            errors: VecDeque::new(),
            message: None,
            exiting: false,
            allow_close: false,
            was_focused: true,
            focus_editor: true,
            pending_goto: None,
            title: String::new(),
            theme_applied: None,
            updates: Updates::new(),
            pending_apply: None,
            marked_healthy: false,
            #[cfg(feature = "e2e")]
            e2e: e2e::E2e::from_env(),
            json: JsonPanel::default(),
            cmds: app_commands::CommandState::new(),
            #[cfg(feature = "e2e")]
            cmd_e2e: cmd_e2e::CmdE2e::from_env(),
            #[cfg(feature = "e2e")]
            combo_e2e: combo_e2e::ComboE2e::from_env(),
            grep: GrepUi::default(),
            lines: lines_ui::LinesUi::default(),
            #[cfg(feature = "e2e")]
            lines_e2e: lines_e2e::LinesE2e::from_env(),
            ss: searchsort_ui::SearchSortUi::default(),
            #[cfg(feature = "e2e")]
            ss_e2e: searchsort_e2e::SsE2e::from_env(),
            views: views::ViewsState::default(),
            #[cfg(feature = "e2e")]
            views_e2e: views_e2e::ViewsE2e::from_env(),
            #[cfg(feature = "e2e")]
            v08_e2e: v08_e2e::V08E2e::from_env(),
            #[cfg(feature = "e2e")]
            v05_e2e: v05_e2e::V05E2e::from_env(),
            ws: ws_app::WsState::new(endpoint, clip),
            #[cfg(feature = "e2e")]
            ws_e2e: ws_e2e::WsE2e::from_env(),
            panels: Default::default(),
            #[cfg(feature = "e2e")]
            panels_e2e: panels_e2e::PanelsE2e::from_env(),
            #[cfg(all(windows, feature = "emeditor-plugins"))]
            plugins: Default::default(),
            macros: macros_ui::MacroUi::new(),
            ft: filetools::FileTools::default(),
            code: crate::code::CodeIntel::new(Default::default()),
            #[cfg(feature = "e2e")]
            code_e2e: code_e2e::CodeE2e::from_env(),
            side: Default::default(),
            trust: Default::default(),
            #[cfg(feature = "e2e")]
            gitai_e2e: gitai_e2e::GitAiE2e::from_env(),
            #[cfg(feature = "e2e")]
            agent_e2e: agent_e2e::AgentE2e::from_env(),
            compare: Default::default(),
            #[cfg(feature = "e2e")]
            compare_e2e: compare_e2e::CompareE2e::from_env(),
            csv: Default::default(),
            csv_paste_columns_armed: false,
            #[cfg(feature = "e2e")]
            csv_e2e: csv_e2e::CsvE2e::from_env(),
            wh: Default::default(),
            #[cfg(feature = "e2e")]
            winhelp_e2e: winhelp_e2e::WinHelpE2e::from_env(),
            #[cfg(feature = "e2e")]
            selection_e2e: selection_e2e::SelectionE2e::from_env(),
            cui: Default::default(),
            config: Default::default(),
        };
        app.side.load(&app.settings);
        app.code = crate::code::CodeIntel::new(app.settings.codigo.clone());
        app.code.lsp.trust = app.side.git.trust.clone();
        app.report_keybinding_warnings();
        let no_files = launch.files.is_empty();
        app.ws_startup(ctx, launch);
        // Start window: launched without files onto an empty editor.
        app.wh.start_auto = no_files
            && app.settings.window.start_window
            && app.tabs.len() == 1
            && app.tabs[0].is_pristine();
        app.wh.start_open = app.wh.start_auto;
        app
    }

    fn new_tab(&mut self) {
        let mut doc = Document::new();
        doc.set_line_ending(self.settings.workspace.new_line_ending());
        let tab = Tab {
            view: views::TabView::in_group(self.new_tab_group()),
            ..Tab::new(self.next_id, doc, self.next_untitled)
        };
        self.next_id += 1;
        self.next_untitled += 1;
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.focus_editor = true;
    }

    fn open_path(&mut self, path: PathBuf) {
        self.open_path_full(path, None, None);
    }

    /// Group new tabs go to: the active one.
    fn new_tab_group(&self) -> u8 {
        self.tabs.get(self.active).map_or(0, |t| t.view.group)
    }

    /// Opens `path`; `binary`: as raw bytes in the hex view (`None`:
    /// decided by sniffing the file for NUL bytes).
    fn open_path_as(&mut self, path: PathBuf, binary: Option<bool>) {
        self.open_path_full(path, None, binary);
    }

    /// Opens `path` (or activates its tab), reading it in `encoding` if
    /// given. True when the file's tab is active afterwards.
    fn open_path_with(&mut self, path: PathBuf, encoding: Option<Encoding>) -> bool {
        self.open_path_full(path, encoding, None)
    }

    /// [`open_path_with`](Self::open_path_with) and
    /// [`open_path_as`](Self::open_path_as) in one.
    fn open_path_full(
        &mut self,
        path: PathBuf,
        encoding: Option<Encoding>,
        binary: Option<bool>,
    ) -> bool {
        let path = fs::canonicalize(&path)
            .map(|p| simplify_unc(&p))
            .unwrap_or(path);
        if let Some(i) = self
            .tabs
            .iter()
            .position(|t| t.doc.path() == Some(path.as_path()))
        {
            self.active = i;
            return true;
        }
        if self.ft_journal_check(&path, encoding, binary) {
            return false;
        }
        self.open_path_now(path, encoding, binary)
    }

    /// Opens `path` (canonical, not open yet) in a new tab.
    fn open_path_now(
        &mut self,
        path: PathBuf,
        encoding: Option<Encoding>,
        binary: Option<bool>,
    ) -> bool {
        let (binary, sniffed) = self.open_as_binary(&path, binary);
        // The file type's encoding for files without a BOM (config_ui.rs).
        let encoding = match encoding {
            None if !binary => self.type_open_encoding(&path),
            e => e,
        };
        let opts = myedit_core::OpenOptions {
            read_mode: self.settings.large_file_reads.read_mode(),
            binary,
            encoding,
            ..Default::default()
        };
        match Document::open_with(&path, &opts) {
            Ok(doc) => {
                let mut tab = Tab {
                    view: views::TabView::in_group(self.new_tab_group()),
                    ..Tab::new(self.next_id, doc, 0)
                };
                tab.ws.read_encoding = encoding;
                tab.ws.warn_pending = true;
                // Files marked read-only on disk open read-only.
                tab.ws.read_only = fs::metadata(&path).is_ok_and(|m| m.permissions().readonly());
                self.next_id += 1;
                self.macros.opened.push(tab.id);
                if self.tabs.get(self.active).is_some_and(|t| t.is_pristine()) {
                    self.tabs[self.active] = tab;
                } else {
                    self.tabs.push(tab);
                    self.active = self.tabs.len() - 1;
                }
                self.settings.add_recent(&path);
                crate::win_shell::add_recent_doc(&path);
                if let Some(dir) = path.parent() {
                    self.settings.workspace.add_recent_folder(dir);
                }
                self.settings.save();
                self.focus_editor = true;
                self.after_open(self.active, binary, sniffed);
                self.panels_after_open(self.active);
                self.ws.session_dirty = true;
                true
            }
            Err(e) => {
                self.errors
                    .push_back(format!("No se pudo abrir «{}»:\n{}", path.display(), e));
                false
            }
        }
    }

    fn open_dialog(&mut self) {
        let mut d = rfd::FileDialog::new().set_title("Abrir");
        if let Some(dir) = self.tabs[self.active].doc.path().and_then(|p| p.parent()) {
            d = d.set_directory(dir);
        }
        if let Some(files) = d.pick_files() {
            for f in files {
                self.open_path(f);
            }
        }
    }

    fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn save_tab(&mut self, idx: usize, close_after: bool) {
        #[cfg(all(windows, feature = "emeditor-plugins"))]
        if myedit_plugins::intercept_save(self.tabs[idx].id) {
            return;
        }
        if self.ft_intercept_save(idx) {
            if close_after {
                self.exiting = false;
            }
            return;
        }
        let tab = &mut self.tabs[idx];
        if tab.doc.path().is_none() {
            self.show_save_as(idx, close_after);
            return;
        }
        if tab.doc.is_saving() {
            self.set_message("Ya se está guardando este archivo");
            return;
        }
        let Some(target) = tab.doc.path().map(Path::to_path_buf) else {
            return;
        };
        self.start_save(idx, target, SaveOptions::default(), close_after);
    }

    /// Starts saving tab `idx` to `target`; a [`SaveConflict`] opens the
    /// dialog that asks how to go on.
    fn start_save(
        &mut self,
        idx: usize,
        target: PathBuf,
        opts: SaveOptions,
        close_after: bool,
    ) -> bool {
        let own = self.tabs[idx].doc.path() == Some(target.as_path());
        let mut opts = opts;
        // The copy itself is made by the save's background thread, right
        // before the file is replaced (also when overwriting a file that
        // changed on disk or a damaged source, after the user confirmed).
        opts.backup = if own {
            self.backup_target(&target)
        } else {
            None
        };
        self.set_staged_hook(idx);
        self.ft_before_save(idx);
        let tab = &mut self.tabs[idx];
        let r = if own {
            tab.doc.save_with(opts.clone())
        } else {
            tab.doc.save_as(&target, opts.clone())
        };
        match r {
            Ok(()) => {
                tab.close_after_save = close_after;
                if !own {
                    self.ft_saved_as(idx);
                }
                true
            }
            Err(e) => {
                if let Some(c) = SaveConflict::of(&e) {
                    self.active = idx;
                    self.dialog = Some(Dialog::SaveConflict {
                        tab: tab.id,
                        target,
                        opts,
                        conflict: c.clone(),
                        close_after,
                    });
                } else {
                    self.exiting = false;
                    self.errors
                        .push_back(format!("No se pudo guardar «{}»:\n{e}", target.display()));
                }
                false
            }
        }
    }

    fn show_save_as(&mut self, idx: usize, close_after: bool) {
        let mut encodings = self.encoding_list();
        let doc = &self.tabs[idx].doc;
        let cur = doc.encoding();
        let enc = match encodings.iter().position(|e| *e == cur) {
            Some(i) => i,
            None => {
                encodings.push(cur);
                encodings.len() - 1
            }
        };
        self.dialog = Some(Dialog::SaveAs {
            tab: self.tabs[idx].id,
            encodings,
            enc,
            bom: doc.has_bom(),
            close_after,
        });
    }

    fn pick_and_save_as(&mut self, tab: u64, enc: Encoding, bom: bool, close_after: bool) {
        let Some(idx) = self.tab_index(tab) else {
            return;
        };
        let t = &mut self.tabs[idx];
        let mut d = rfd::FileDialog::new()
            .set_title("Guardar como")
            .add_filter("Texto", &["txt", "log", "csv", "json", "xml", "md"])
            .add_filter("Todos los archivos", &["*"]);
        match t.doc.path() {
            Some(p) => {
                if let Some(dir) = p.parent() {
                    d = d.set_directory(dir);
                }
                if let Some(n) = p.file_name() {
                    d = d.set_file_name(n.to_string_lossy());
                }
            }
            None => d = d.set_file_name(format!("Sin título {}.txt", t.untitled)),
        }
        let Some(path) = d.save_file() else {
            self.exiting = false;
            return;
        };
        let opts = SaveOptions {
            encoding: Some(enc),
            bom: Some(bom && has_bom_option(enc)),
            ..Default::default()
        };
        self.save_as_path(idx, path, opts, close_after);
    }

    /// "Guardar como" tab `idx` to `path` (the dialog and plug-ins'
    /// `EE_SAVE_FILEW`): refused while the tab is already saving or closing
    /// and when another tab holds unsaved changes of that file; otherwise
    /// [`start_save`](Self::start_save) (backup, conflict dialog) and the
    /// recent files list. True if saving started.
    fn save_as_path(
        &mut self,
        idx: usize,
        path: PathBuf,
        opts: SaveOptions,
        close_after: bool,
    ) -> bool {
        let t = &self.tabs[idx];
        if t.doc.is_saving() || t.close_after_save {
            self.set_message("Ya se está guardando este archivo");
            self.exiting = false;
            return false;
        }
        let others = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != idx)
            .map(|(_, t)| (t.doc.path(), t.doc.is_dirty() || t.doc.is_saving()));
        if let Some(busy) = busy_elsewhere(others, &path) {
            self.exiting = false;
            self.errors.push_back(format!(
                "No se puede guardar como «{}»: {busy}",
                path.display()
            ));
            return false;
        }
        if self.start_save(idx, path.clone(), opts, close_after) {
            self.settings.add_recent(&path);
            self.settings.save();
            true
        } else {
            false
        }
    }

    fn request_close(&mut self, idx: usize) {
        if self.tabs[idx].has_unsaved() {
            self.active = idx;
            self.dialog = Some(Dialog::ConfirmClose {
                tab: self.tabs[idx].id,
            });
        } else {
            self.close_tab(idx);
        }
    }

    fn close_tab(&mut self, idx: usize) {
        self.remember_closed(idx);
        self.panels_tab_closing(idx);
        if let Some(job) = &self.find_job {
            if job.tab == self.tabs[idx].id {
                self.find_job = None;
            }
        }
        if let Some(job) = &self.replace_job {
            if job.tab == self.tabs[idx].id {
                job.cancel();
                self.replace_job = None;
            }
        }
        if let Some(job) = &self.transform_job {
            if job.tab == self.tabs[idx].id {
                job.cancel();
                self.transform_job = None;
            }
        }
        let range_info = self.ft_take_range(idx);
        let closed_group = self.tabs.remove(idx).view.group;
        self.ft_release(range_info);
        if self.tabs.is_empty() {
            self.new_tab();
        }
        let groups: Vec<u8> = self.tabs.iter().map(|t| t.view.group).collect();
        self.active = active_after_close(&groups, self.active, idx, closed_group);
        // A group left empty: the other one becomes the only (left) group.
        self.normalize_groups();
        self.focus_editor = true;
    }

    fn set_message(&mut self, m: impl Into<String>) {
        // Fixed messages in the interface language (i18n.rs).
        let m = m.into();
        let t = crate::i18n::tr(&m);
        let m = if t == m { m } else { t.to_string() };
        self.message = Some((m, f64::NAN));
    }

    /// Everything an AI command could change that ends up in the settings
    /// file: the settings themselves, the side tools' state that
    /// `save_side_settings` writes (explorer, projects, AI connection, MCP,
    /// Git gutter) and the code settings in use.
    fn guard_snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "settings": serde_json::to_value(&self.settings).unwrap_or_default(),
            "side": self.side_snapshot(),
            "code": serde_json::to_value(&self.code.settings).unwrap_or_default(),
        })
    }

    /// Settings frozen for an AI command without approval (see
    /// `agent_guard_tick`). `user_input`: this frame had input from the
    /// user (keys, clicks), whose changes made before the command are kept.
    pub(super) fn agent_guard_start(&mut self, user_input: bool) {
        let now = self.guard_snapshot();
        let g = match self.agent_guard.take() {
            Some(mut g) => {
                // A second command while the first settles: what the user
                // changed earlier in this frame is theirs.
                if let Some(start) = g
                    .frame_start
                    .take()
                    .filter(|_| user_input && !g.agent_frame)
                {
                    g.user.extend(crate::settings_guard::diff(&start, &now));
                }
                g.left = AGENT_GUARD_FRAMES;
                g.agent_frame = true;
                g
            }
            None => AgentGuard {
                before: self.settings.clone(),
                before_snap: now,
                left: AGENT_GUARD_FRAMES,
                frame_start: None,
                agent_frame: true,
                user: Vec::new(),
            },
        };
        self.agent_guard = Some(g);
        crate::settings::freeze(true);
    }

    /// Start of a frame while the guard lasts: what changes from here to
    /// the end of the frame is the user's if the frame has user input and
    /// no AI command ran in it.
    fn agent_guard_frame_start(&mut self) {
        if self.agent_guard.is_none() {
            return;
        }
        let snap = self.guard_snapshot();
        if let Some(g) = &mut self.agent_guard {
            g.frame_start = Some(snap);
            g.agent_frame = false;
        }
    }

    /// At the end of each frame: after the frames an unapproved AI command
    /// gets to settle, any change it made to the settings (and to the side
    /// tools' and code settings in use) meanwhile is undone (and counted)
    /// and the settings thaw. Changes the user made in those frames (frames
    /// with their input and no AI command) are kept and saved.
    pub(super) fn agent_guard_tick(&mut self, user_input: bool, now_time: f64) {
        let Some(mut g) = self.agent_guard.take() else {
            return;
        };
        if let Some(start) = g.frame_start.take() {
            if user_input && !g.agent_frame {
                g.user
                    .extend(crate::settings_guard::diff(&start, &self.guard_snapshot()));
            }
        }
        if g.left > 1 {
            g.left -= 1;
            self.agent_guard = Some(g);
            return;
        }
        crate::settings::freeze(false);
        let now = self.guard_snapshot();
        let mut want = g.before_snap.clone();
        crate::settings_guard::apply(&mut want, &g.user);
        if now == want {
            if !g.user.is_empty() {
                // Only the user's changes: saved now that the settings thaw.
                self.settings_dirty = Some(now_time + 1.0);
            }
            return;
        }
        crate::settings::count_refused();
        if g.user.is_empty() {
            self.settings = g.before;
        } else {
            match serde_json::from_value::<Settings>(want["settings"].clone()) {
                Ok(s) => {
                    self.settings = s;
                    self.settings_dirty = Some(now_time + 1.0);
                }
                Err(_) => self.settings = g.before,
            }
        }
        if now["side"] != want["side"] {
            self.side_restore(&want["side"]);
        }
        if now["code"] != want["code"] {
            if let Ok(c) = serde_json::from_value(want["code"].clone()) {
                self.code.apply_settings(c);
            }
        }
    }

    fn mark_settings(&mut self, now: f64) {
        if crate::settings::refused_now() {
            return;
        }
        self.settings_dirty = Some(now + 1.0);
    }

    fn zoom(&mut self, factor: f32, now: f64) {
        let s = (self.settings.font_size * factor).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        self.settings.font_size = (s * 2.0).round() / 2.0;
        self.mark_settings(now);
    }

    // ------------------------------------------------------------------
    // Find / replace
    // ------------------------------------------------------------------

    fn find(&mut self, ctx: &Context, backwards: bool) {
        if !self.find_open
            && self.search.query.is_empty()
            && self.search.kind != crate::find::FindKind::Warning
        {
            self.open_find(false);
            return;
        }
        if self.find_job.is_some() {
            return;
        }
        let m = match self.search.matcher() {
            Ok(m) => m,
            Err(e) => {
                self.find_status = Some((e, true));
                return;
            }
        };
        if self.search.all_tabs && self.tabs.len() > 1 {
            self.find_in_all_tabs(ctx, m, backwards);
            return;
        }
        self.ss.warn_find = false;
        self.find_with(ctx, m, backwards);
    }

    /// "Buscar siguiente / anterior" in the active tab with matcher `m`.
    fn find_with(&mut self, ctx: &Context, m: Matcher, backwards: bool) {
        if self.find_job.is_some() {
            return;
        }
        let scope = self.search_scope();
        self.ss.find_matcher = Some(m.clone());
        let tab = &mut self.tabs[self.active];
        let sel = tab.ed.selection();
        let from = if backwards {
            sel.start
        } else if self.search.overlapping && !sel.is_empty() {
            // One character after the selected match's start, in the
            // document's bytes (an invalid UTF-8 byte is one step).
            let head = tab.doc.bytes(sel.start..sel.end.min(sel.start + 4));
            sel.start + utf8_step(&head)
        } else {
            sel.end
        };
        self.find_job = Some(match scope {
            Some(s) => FindJob::spawn_scoped(ctx, &mut tab.doc, tab.id, m, from, backwards, s),
            None => FindJob::spawn(ctx, &mut tab.doc, tab.id, m, from, backwards),
        });
        self.find_status = Some(("Buscando…".into(), false));
        self.macro_record_find(backwards);
    }

    fn poll_find_job(&mut self) {
        let Some(job) = &self.find_job else { return };
        let Some((res, wrapped)) = job.poll() else {
            return;
        };
        let (tab_id, version) = (job.tab, job.version);
        self.find_job = None;
        let Some(idx) = self.tab_index(tab_id) else {
            return;
        };
        let tab = &mut self.tabs[idx];
        if tab.doc.version() != version {
            self.find_status = Some((
                "El documento cambió durante la búsqueda; vuelve a buscar".into(),
                true,
            ));
            return;
        }
        let warn = std::mem::take(&mut self.ss.warn_find);
        match res {
            Some(r) => {
                let what = warn.then(|| searchsort_ui::describe_warning(&tab.doc, r.clone()));
                tab.ed.select(&mut tab.doc, r);
                self.find_status = wrapped.then(|| {
                    (
                        "Se ha llegado al final; se continúa desde el otro extremo".to_string(),
                        false,
                    )
                });
                if let Some(w) = what {
                    self.set_message(w);
                }
            }
            None if warn => {
                self.find_status = None;
                self.set_message("No hay caracteres de aviso");
            }
            None => {
                // The advanced engine stops on a too costly pattern.
                let e = self
                    .ss
                    .find_matcher
                    .take()
                    .and_then(|m| m.runtime_error())
                    .unwrap_or_else(|| "No se ha encontrado".into());
                self.find_status = Some((e, true));
            }
        }
    }

    fn find_all(&mut self) {
        let s = self.search.clone();
        self.find_all_with(s);
    }

    /// "Buscar todas" with search `s` (its options are shown by the
    /// results panel and used by "Volver a buscar").
    fn find_all_with(&mut self, s: Search) {
        let m = match s.matcher() {
            Ok(m) => m,
            Err(e) => {
                self.find_status = Some((e, true));
                return;
            }
        };
        if s.all_tabs && self.tabs.len() > 1 {
            for tab in &mut self.tabs {
                tab.matches.clear();
                let fa = tab
                    .doc
                    .find_all(&m, Some(crate::panel_settings::find_all_cap()));
                tab.results = Some(SearchResults::new(fa, s.clone()));
            }
            self.lines.all_tabs_summary = true;
            self.results_open = true;
            self.find_status = Some((format!("Buscando en {} pestañas…", self.tabs.len()), false));
            return;
        }
        let tab = &mut self.tabs[self.active];
        tab.matches.clear();
        let fa = tab
            .doc
            .find_all(&m, Some(crate::panel_settings::find_all_cap()));
        tab.results = Some(SearchResults::new(fa, s));
        self.results_open = true;
        self.find_status = None;
    }

    /// F8 / Shift+F8: next / previous "Buscar todas" result.
    fn step_result(&mut self, forward: bool) {
        if self.search.all_tabs && self.step_result_across_tabs(forward) {
            return;
        }
        let tab = &mut self.tabs[self.active];
        let caret = tab.ed.caret();
        let stale = tab
            .results
            .as_ref()
            .is_some_and(|r| r.stale || r.fa.doc_version() != tab.doc.version());
        match tab.results.as_mut().and_then(|r| r.step(caret, forward)) {
            Some(r) => {
                let r = snap_to_chars(&tab.doc, r);
                tab.ed.select(&mut tab.doc, r);
                self.results_open = true;
                if stale {
                    self.set_message(STALE_RESULTS);
                }
            }
            None => self.set_message("No hay resultados de «Buscar todas» (Ctrl+Mayús+F)"),
        }
    }

    fn results_action(&mut self, a: ResultsAction) {
        let tab = &mut self.tabs[self.active];
        match a {
            ResultsAction::Jump(r) => {
                let stale = tab
                    .results
                    .as_ref()
                    .is_some_and(|x| x.stale || x.fa.doc_version() != tab.doc.version());
                let r = snap_to_chars(&tab.doc, r);
                tab.ed.select(&mut tab.doc, r);
                if stale {
                    self.set_message(STALE_RESULTS);
                }
            }
            ResultsAction::Rerun(s) => {
                self.search = s;
                self.find_all();
            }
            ResultsAction::Clear => {
                tab.clear_matches();
                self.results_open = false;
                self.focus_editor = true;
            }
            ResultsAction::Hide => {
                self.results_open = false;
                self.focus_editor = true;
            }
        }
    }

    fn replace_one(&mut self, ctx: &Context) {
        let m = match self.search.matcher() {
            Ok(m) => m,
            Err(e) => {
                self.find_status = Some((e, true));
                return;
            }
        };
        let replacing = self.replace_job.is_some();
        let tab = &mut self.tabs[self.active];
        if let Some(r) = tab.lock_reason(replacing) {
            self.find_status = Some((r.into(), true));
            return;
        }
        let sel = tab.ed.selection();
        if !sel.is_empty() {
            // A match found in another tab or before narrowing: refused
            // outside the narrowed lines.
            if let Err(r) = tab.check_edit_range(replacing, &sel) {
                self.find_status = Some((r.into(), true));
                return;
            }
        }
        let mut replaced = false;
        if !sel.is_empty() && sel.end - sel.start <= MAX_SINGLE_REPLACE {
            let text = tab.doc.text(sel.clone()).into_owned();
            let replacement = match self.search.replacement_text() {
                Ok(r) => r,
                Err(e) => {
                    self.find_status = Some((e, true));
                    return;
                }
            };
            if let Some(rep) = replacement_for(&m, &text, &replacement, self.search.expands()) {
                match tab.doc.replace(sel.clone(), &rep) {
                    Ok(()) => {
                        let end = sel.start + rep.len() as u64;
                        tab.ed.select(&mut tab.doc, end..end);
                        tab.clear_matches();
                        replaced = true;
                    }
                    Err(e) => {
                        self.find_status = Some((edit_error_text(e), true));
                        return;
                    }
                }
            }
        }
        if replaced {
            self.macro_record_replace(false);
        }
        self.find(ctx, false);
    }

    fn replace_all(&mut self, ctx: &Context) {
        let m = match self.search.matcher() {
            Ok(m) => m,
            Err(e) => {
                self.find_status = Some((e, true));
                return;
            }
        };
        if self.replace_job.is_some() {
            return;
        }
        let replacement = match self.search.replacement_text() {
            Ok(r) => r,
            Err(e) => {
                self.find_status = Some((e, true));
                return;
            }
        };
        if self.tabs[self.active].lock_reason(false).is_none() && self.replace_in_scope() {
            return;
        }
        let tab = &mut self.tabs[self.active];
        if let Some(r) = tab.lock_reason(false) {
            self.find_status = Some((r.into(), true));
            return;
        }
        if !matches!(
            tab.doc.load_state(),
            LoadState::Ready | LoadState::Indexing { .. }
        ) {
            self.find_status = Some((edit_error_text(myedit_core::EditError::NotReady), true));
            return;
        }
        tab.clear_matches();
        self.replace_job = Some(ReplaceJob::spawn(ctx, &mut tab.doc, tab.id, m, replacement));
        self.find_status = None;
        self.macro_record_replace(true);
    }

    /// Applies a finished background "replace all" (O(1) on this thread).
    fn poll_replace_job(&mut self) {
        let Some(job) = &self.replace_job else { return };
        let Some(plan) = job.poll() else { return };
        let tab_id = job.tab;
        self.replace_job = None;
        let Some(plan) = plan else {
            self.find_status = Some(("Reemplazo cancelado".into(), false));
            return;
        };
        let Some(idx) = self.tab_index(tab_id) else {
            return;
        };
        let tab = &mut self.tabs[idx];
        match tab.doc.apply_replace_plan(plan) {
            Ok(0) => self.find_status = Some(("No se ha encontrado".into(), true)),
            Ok(n) => {
                tab.ed.reset(&tab.doc);
                tab.clear_matches();
                self.find_status = Some((
                    format!(
                        "{} reemplazos (se deshacen con Ctrl+Z de una vez)",
                        format::num(n)
                    ),
                    false,
                ));
            }
            // Narrowed while the plan was computed: the document refuses
            // a plan that changes hidden text, nothing is replaced.
            Err(myedit_core::EditError::OutsideEditable) => {
                self.find_status = Some((REPLACE_ALL_NARROWED.into(), true))
            }
            Err(e) => self.find_status = Some((edit_error_text(e), true)),
        }
    }

    fn open_find(&mut self, replace: bool) {
        self.find_open = true;
        self.replace_open = replace;
        self.focus_find = true;
        // Seed the query with a short single-line selection.
        let tab = &self.tabs[self.active];
        let sel = tab.ed.selection();
        if !sel.is_empty() && sel.end - sel.start <= 256 {
            let t = tab.doc.text(sel);
            if !t.contains(['\n', '\r']) {
                self.search.query = t.into_owned();
            }
        }
    }

    // ------------------------------------------------------------------
    // Find / replace in files (grep_ui.rs)
    // ------------------------------------------------------------------

    fn grep_context(&self) -> GrepContext {
        let tab = &self.tabs[self.active];
        let sel = tab.ed.selection();
        let seed = (!sel.is_empty() && sel.end - sel.start <= 256)
            .then(|| tab.doc.text(sel).into_owned())
            .filter(|t| !t.contains(['\n', '\r']));
        GrepContext {
            folder: tab
                .doc
                .path()
                .and_then(|p| p.parent())
                .map(Path::to_path_buf),
            seed,
        }
    }

    fn poll_grep(&mut self, ctx: &Context) {
        if self.grep.is_open() {
            let docs = self
                .tabs
                .iter()
                .filter_map(|t| Some((t.doc.path()?.to_path_buf(), t.doc.is_dirty())))
                .collect();
            self.grep.set_open_docs(docs);
        }
        self.grep.poll(ctx);
        match self.grep.take_action() {
            Some(GrepAction::Open {
                path,
                line,
                byte_col,
                len,
            }) => self.open_grep_hit(path, line, byte_col, len),
            Some(GrepAction::Message(m)) => self.set_message(m),
            None => {}
        }
    }

    /// Opens a result of "Buscar en archivos": the file at the line, with
    /// the match selected.
    fn open_grep_hit(&mut self, path: PathBuf, line: u64, byte_col: u32, len: u32) {
        self.open_path(path.clone());
        let want = fs::canonicalize(&path)
            .map(|p| simplify_unc(&p))
            .unwrap_or(path);
        if self.tabs[self.active].doc.path() != Some(want.as_path()) {
            return;
        }
        self.goto_line(line.saturating_sub(1));
        let tab = &mut self.tabs[self.active];
        if len > 0 {
            if let Some(off) = tab.doc.offset_of_line(line.saturating_sub(1)) {
                let s = off + u64::from(byte_col);
                if tab.doc.is_char_boundary(s) && tab.doc.is_char_boundary(s + u64::from(len)) {
                    tab.ed.set_caret(&mut tab.doc, s + u64::from(len), false);
                    tab.ed.set_caret(&mut tab.doc, s, true);
                }
            }
        }
    }

    fn close_find(&mut self) {
        self.find_open = false;
        self.focus_editor = true;
    }

    // ------------------------------------------------------------------
    // Go to line
    // ------------------------------------------------------------------

    fn goto_line(&mut self, line: u64) {
        self.goto_line_col(line, None);
    }

    /// Line `line` (0-based) and, once it is indexed, column `col`
    /// (characters, 0-based) of the active document.
    fn goto_line_col(&mut self, line: u64, col: Option<u64>) {
        let tab = &mut self.tabs[self.active];
        let lc = tab.doc.line_count();
        if line < lc.known || lc.complete {
            let target = line.min(lc.known.saturating_sub(1));
            if let Some(off) = tab.doc.offset_of_line(target) {
                tab.ed.set_caret(&mut tab.doc, off, false);
            }
            self.pending_goto = None;
            if let Some(c) = col {
                self.caret_to_column(c);
            }
        } else {
            self.pending_goto = Some((tab.id, line, col));
            self.set_message(format!(
                "Esperando a que se indexe la línea {}…",
                format::num(line + 1)
            ));
        }
        self.focus_editor = true;
    }

    // ------------------------------------------------------------------
    // Per-frame work
    // ------------------------------------------------------------------

    fn poll_documents(&mut self, ctx: &Context, now: f64) -> bool {
        let mut busy = false;
        let mut to_close = Vec::new();
        let mut reprompt = None;
        let mut conflicts = Vec::new();
        let mut errors = Vec::new();
        let mut messages = Vec::new();
        let mut session_now = false;
        let mut ft_saved = Vec::new();
        for tab in &mut self.tabs {
            for ev in tab.doc.poll() {
                match ev {
                    DocEvent::Saved(r) => {
                        self.macros.saved.push(tab.id);
                        messages.push(format!(
                            "Guardado «{}» ({})",
                            r.path.file_name().map_or_else(
                                || r.path.display().to_string(),
                                |n| n.to_string_lossy().into_owned()
                            ),
                            format::size(r.bytes_written)
                        ));
                        if let Some(e) = &r.backup_error {
                            errors.push(format!("No se pudo crear la copia de seguridad {e}"));
                        }
                        // The session must stop referencing the recovery
                        // file of the saved content now (L5).
                        session_now = true;
                        if r.unmappable_chars > 0 {
                            errors.push(format!(
                                "{} caracteres no se pueden representar en {} y se han guardado como «?».",
                                format::num(r.unmappable_chars),
                                r.encoding.name()
                            ));
                        }
                        tab.ext_changed = false;
                        tab.ext_ignored = None;
                        ft_saved.push(tab.id);
                        if tab.close_after_save {
                            tab.close_after_save = false;
                            if tab.doc.is_dirty() {
                                // Changed after the snapshot that was saved: ask again.
                                reprompt = Some(tab.id);
                            } else if !Self::ft_defer_close(tab) {
                                to_close.push(tab.id);
                            }
                        }
                    }
                    DocEvent::SaveFailed(e) => {
                        session_now = true;
                        tab.close_after_save = false;
                        self.exiting = false;
                        errors.push(format!("No se pudo guardar «{}»:\n{e}", tab.title()));
                    }
                    DocEvent::SaveConflict {
                        target,
                        options,
                        conflict,
                    } => {
                        conflicts.push(Dialog::SaveConflict {
                            tab: tab.id,
                            target,
                            opts: options,
                            conflict,
                            close_after: tab.close_after_save,
                        });
                        tab.close_after_save = false;
                    }
                    DocEvent::LoadFailed(e) => {
                        errors.push(format!("No se pudo cargar «{}»:\n{e}", tab.title()))
                    }
                    DocEvent::UndoTrimmed { dropped } => messages.push(if dropped == 1 {
                        "Se ha descartado 1 paso antiguo de deshacer (límite de memoria)"
                            .to_string()
                    } else {
                        format!(
                            "Se han descartado {} pasos antiguos de deshacer (límite de memoria)",
                            format::num(dropped)
                        )
                    }),
                    _ => {}
                }
            }
            if let Some(r) = &mut tab.results {
                r.stale |= r.fa.doc_version() != tab.doc.version();
                busy |= !r.fa.is_finished();
            }
            busy |= tab.doc.is_saving()
                || !matches!(
                    tab.doc.load_state(),
                    LoadState::Ready | LoadState::Failed(_)
                );
        }
        self.ws.session_now |= session_now;
        self.ft_saved(ft_saved);
        for m in messages {
            self.message = Some((m, now + 6.0));
        }
        for c in conflicts {
            if self.dialog.is_none() {
                if let Dialog::SaveConflict { tab, .. } = &c {
                    if let Some(i) = self.tab_index(*tab) {
                        self.active = i;
                    }
                }
                self.dialog = Some(c);
            } else if let Dialog::SaveConflict { conflict, .. } = c {
                self.exiting = false;
                errors_late(&mut self.errors, conflict);
            }
        }
        self.errors.extend(errors);
        for id in to_close {
            if let Some(i) = self.tab_index(id) {
                self.close_tab(i);
            }
        }
        if let Some(id) = reprompt {
            if let Some(i) = self.tab_index(id) {
                if self.dialog.is_none() {
                    self.active = i;
                    self.dialog = Some(Dialog::ConfirmClose { tab: id });
                }
            }
        }
        busy |=
            self.find_job.is_some() || self.replace_job.is_some() || self.transform_job.is_some();
        if let Some((tab_id, line, col)) = self.pending_goto {
            match self.tab_index(tab_id) {
                Some(i) if i == self.active => {
                    let lc = self.tabs[i].doc.line_count();
                    if line < lc.known || lc.complete {
                        self.goto_line_col(line, col);
                    } else {
                        busy = true;
                    }
                }
                _ => self.pending_goto = None,
            }
        }
        if busy {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
        busy
    }

    fn on_tab_switch(&mut self) {
        #[cfg(test)]
        {
            self.nav.tab_switches += 1;
        }
        self.focus_editor = true;
        self.tabs[self.active].check_external();
    }

    fn handle_close_request(&mut self, ctx: &Context) {
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.exiting = true;
            self.pending_apply = None; // closing the window means quitting, not updating
        }
        if !self.exiting {
            self.pending_apply = None; // the user cancelled the save prompt
        }
        if !self.exiting || self.dialog.is_some() || !self.errors.is_empty() {
            return;
        }
        // Hot exit: changes that can be recovered are kept, not asked for.
        let hot = self.hot_exit() && self.pending_apply.is_none();
        if let Some(i) = self
            .tabs
            .iter()
            .position(|t| t.has_unsaved() && !t.doc.is_saving() && !(hot && Self::recoverable(t)))
        {
            self.active = i;
            self.dialog = Some(Dialog::ConfirmClose {
                tab: self.tabs[i].id,
            });
        } else if !self.tabs.iter().any(|t| t.doc.is_saving()) && !self.ft_close_wait(ctx) {
            // Launches accepted just before closing began are not lost:
            // they cancel the quit (from now on new ones are refused).
            self.ws_set_closing(true);
            if self.ws_take_forwarded() {
                return;
            }
            // Recovery files and the session first: a tab whose changes
            // cannot be kept is asked about instead (next frame).
            if !self.ws.exit_saved {
                self.ws_set_closing(true);
                let failed = self.ws_exit_save();
                if !failed.is_empty() {
                    self.ws_set_closing(false);
                    self.errors.push_back(format!(
                        "No se pudieron guardar los cambios sin guardar de {} documento(s) para recuperarlos al volver a abrir My Edit: guárdalos o descártalos antes de cerrar.",
                        failed.len()
                    ));
                    return;
                }
                self.ws.exit_saved = true;
            }
            if let Some(p) = self.pending_apply.take() {
                // The new process must not hand its files to this window.
                self.ws_set_closing(true);
                if let Err(e) = myedit_update::apply_and_restart(&p.exe, &p.sha256, &p.args) {
                    self.ws_set_closing(false);
                    self.ws.exit_saved = false;
                    self.exiting = false;
                    self.errors
                        .push_back(format!("No se pudo instalar la actualización:\n{e}"));
                    return;
                }
            }
            self.ws_on_exit();
            self.panels_on_exit();
            self.settings.save();
            self.allow_close = true;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    fn handle_update_outcomes(&mut self, ctx: &Context) {
        for o in self.updates.poll(ctx, self.settings.check_updates) {
            match o {
                Outcome::UpToDate => {
                    self.dialog = Some(Dialog::Notice(format!(
                        "Tienes la última versión ({VERSION})."
                    )))
                }
                Outcome::Unreachable => {
                    self.dialog = Some(Dialog::Notice(
                        "No se puede contactar con el servidor de actualizaciones.".into(),
                    ))
                }
                Outcome::CheckFailed => {
                    self.dialog = Some(Dialog::Notice(
                        "No se pudo verificar la información de actualización.".into(),
                    ))
                }
                Outcome::Downloaded(p) => self.begin_apply(p),
                Outcome::DownloadFailed(e) => self
                    .errors
                    .push_back(format!("No se pudo descargar la actualización:\n{e}")),
            }
        }
    }

    /// Starts the normal quit flow (unsaved-changes prompts included); the
    /// update is installed when it completes.
    fn begin_apply(&mut self, path: PathBuf) {
        let Some(sha256) = self.updates.available.as_ref().map(|i| i.sha256.clone()) else {
            return;
        };
        // `--` so that a file named like an option is never taken for one.
        let mut args = vec![
            std::ffi::OsString::from("--new-window"),
            std::ffi::OsString::from("--"),
        ];
        args.extend(
            self.tabs
                .iter()
                .filter_map(|t| t.doc.path())
                .map(|p| p.as_os_str().to_owned()),
        );
        self.pending_apply = Some(PendingApply {
            exe: path,
            sha256,
            args,
        });
        self.exiting = true;
    }

    fn start_update(&mut self, ctx: &Context) {
        if !myedit_update::can_self_update() {
            // Linux outside an AppImage: point to the download instead.
            if let Some(info) = &self.updates.available {
                crate::updates::open_in_browser(&info.url);
                self.dialog = Some(Dialog::Notice(format!(
                    "Descarga la versión {} desde:\n{}",
                    info.version, info.url
                )));
            }
            return;
        }
        match self.updates.ready.clone().filter(|p| p.is_file()) {
            Some(p) => self.begin_apply(p),
            None => self.updates.start_download(ctx),
        }
    }

    fn update_notice(&mut self, ui: &mut Ui) {
        let Some(info) = self.updates.available.clone() else {
            return;
        };
        let (mut notes, mut install, mut dismiss, mut cancel) = (false, false, false, false);
        ui.horizontal(|ui| {
            if let Some(d) = &self.updates.download {
                let done = d.progress.load(Ordering::Relaxed);
                if info.size > 0 && done >= info.size {
                    // All bytes are in; the sha256 check runs now.
                    ui.add(egui::Spinner::new());
                    ui.label(format!("Verificando la versión {}…", info.version));
                } else {
                    let pct = if info.size > 0 {
                        (done as f32 / info.size as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    ui.label(format!("Descargando la versión {}…", info.version));
                    ui.add(
                        egui::ProgressBar::new(pct)
                            .desired_width(200.0)
                            .show_percentage(),
                    );
                }
                cancel = ui.button("Cancelar").clicked();
            } else if self.pending_apply.is_some() {
                ui.label("Actualización lista: se instalará al terminar de guardar.");
            } else {
                ui.label(format!("Nueva versión {} disponible", info.version));
                ui.label("—");
                notes = ui.link("Ver novedades").clicked();
                ui.label("·");
                install = ui.link("Actualizar").clicked();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    dismiss = ui.small_button("✕").on_hover_text("Descartar").clicked();
                });
            }
        });
        if notes {
            self.dialog = Some(Dialog::UpdateNotes);
        }
        if install {
            let ctx = ui.ctx().clone();
            self.start_update(&ctx);
        }
        if dismiss {
            self.updates.dismiss();
        }
        if cancel {
            self.updates.cancel_download();
        }
    }

    fn apply_theme(&mut self, ctx: &Context) {
        if self.theme_applied != Some(self.settings.theme) {
            ctx.set_theme(match self.settings.theme {
                Theme::System => ThemePreference::System,
                Theme::Light => ThemePreference::Light,
                Theme::Dark => ThemePreference::Dark,
            });
            self.theme_applied = Some(self.settings.theme);
        }
    }

    fn update_title(&mut self, ctx: &Context) {
        let tab = &self.tabs[self.active];
        let dirty = if tab.has_unsaved() { "● " } else { "" };
        let title = format!("{dirty}{} — My Edit", tab.title());
        if title != self.title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    // ------------------------------------------------------------------
    // UI
    // ------------------------------------------------------------------

    fn tab_bar(&mut self, ui: &mut Ui) {
        self.ws_tab_bar(ui);
    }

    /// Reloads the active tab from disk; false if it did not (reported).
    fn reload_active(&mut self) -> bool {
        if self
            .replace_job
            .as_ref()
            .is_some_and(|j| j.tab == self.tabs[self.active].id)
        {
            self.set_message(LOCK_REPLACING);
            return false;
        }
        let tab = &mut self.tabs[self.active];
        if tab.doc.is_saving() {
            self.set_message(RELOAD_WHILE_SAVING);
            return false;
        }
        let saved = tab.bookmarks.save(&tab.doc);
        match Self::reload_doc(tab) {
            Ok(()) => {
                tab.bookmarks.clear();
                tab.pending_bookmarks = Some(saved);
                tab.ed.reset(&tab.doc);
                tab.ed.lines = Default::default();
                if let Some(s) = &mut tab.view.split {
                    s.other.reset(&tab.doc);
                    s.other.lines = Default::default();
                    s.seen = tab.doc.version();
                }
                tab.clear_matches();
                tab.ext_changed = false;
                tab.ext_ignored = None;
                tab.close_after_save = false;
                tab.ws.reload_failed = None;
                true
            }
            Err(e) => {
                // No automatic retry until the file changes again (M4).
                tab.ws.reload_failed = Some(tab.doc.path().and_then(file_stamp));
                self.errors
                    .push_back(format!("No se pudo recargar «{}»:\n{e}", tab.title()));
                false
            }
        }
    }

    fn banner(&mut self, ui: &mut Ui) {
        let tab = &self.tabs[self.active];
        let dirty = tab.doc.is_dirty();
        let saving = tab.doc.is_saving();
        let changed = tab.ext_changed;
        let mut reload = false;
        let mut ignore = false;
        ui.horizontal(|ui| {
            let gone = tab.doc.path().is_some_and(|p| !p.exists());
            let text = if changed && gone {
                "El archivo se ha borrado o movido en disco (Guardar lo vuelve a crear)"
            } else if changed {
                "El archivo ha cambiado en disco"
            } else {
                "Otro programa está escribiendo en este archivo; la vista puede no estar actualizada"
            };
            ui.label(RichText::new(text).strong().color(Color32::from_rgb(220, 150, 0)));
            if dirty {
                ui.label(RichText::new("(si recargas se perderán los cambios sin guardar)").weak());
            }
            reload = ui.add_enabled(!saving && !gone, Button::new("Recargar")).on_disabled_hover_text(RELOAD_WHILE_SAVING).clicked();
            if changed {
                ignore = ui.button("Ignorar").clicked();
            }
        });
        if reload {
            self.reload_active();
        } else if ignore {
            let tab = &mut self.tabs[self.active];
            tab.ext_ignored = tab.doc.path().and_then(file_stamp);
            tab.ext_changed = false;
        }
    }

    fn status_bar(&mut self, ui: &mut Ui, now: f64) {
        let hex = self.hex_status().or_else(|| self.csv_status());
        let encs = self.encoding_list();
        let eol_job = self.eol_job_status();
        let mut ws_action = None;
        let mut char_detail = false;
        let tab = &mut self.tabs[self.active];
        let lc = tab.doc.line_count();
        let pos = tab.ed.line_col(&tab.doc);
        let load = tab.doc.load_state();
        let saving = tab.doc.save_progress();
        let msg = match &self.message {
            Some((m, until)) if until.is_nan() || *until > now => Some(m.clone()),
            _ => None,
        };
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(format!("{:.0} %", self.settings.font_size / DEFAULT_FONT_SIZE * 100.0)).on_hover_text(tr("Zoom (Ctrl+rueda)"));
            ui.separator();
            ui.label(if tab.ed.overwrite { tr("SOB") } else { "INS" }).on_hover_text(tr("Insertar / sobrescribir (tecla Insert)"));
            ui.separator();
            ws_action = ws_ui::seg_eol(ui, tab);
            ui.separator();
            ws_action = ws_action.take().or(ws_ui::seg_encoding(ui, tab, &encs));
            ui.separator();
            ws_action = ws_action.take().or(ws_ui::seg_language(ui, tab));
            ui.separator();
            if let Some(a) = ws_ui::seg_read_only(ui, tab) {
                ws_action = Some(a);
            }
            if tab.ws.read_only {
                ui.separator();
            }
            // Character under the caret (display); clic: the full detail.
            if hex.is_none() && matches!(load, LoadState::Ready | LoadState::Indexing { .. }) {
                let code = display_commands::char_code_short(&tab.doc, tab.ed.caret());
                char_detail = ui
                    .add(egui::Label::new(code).sense(egui::Sense::click()))
                    .on_hover_text(tr("Código del carácter bajo el cursor (Ctrl+I); clic para el detalle"))
                    .clicked();
                ui.separator();
            }
            ui.label(format::size(tab.doc.byte_len()));
            ui.separator();
            if tab.doc.is_local_copy() {
                ui.label(tr("copia local")).on_hover_text(
                    tr("El archivo está en una unidad de red o extraíble: se muestra una copia local. Guardar escribe en el archivo original."),
                );
                ui.separator();
            }
            let lines = if lc.complete {
                trf("{} líneas", &[&format::num(lc.known)])
            } else {
                trf("~{} líneas", &[&format::num(lc.estimated.max(lc.known))])
            };
            let r = ui.label(lines);
            if !lc.complete {
                r.on_hover_text(trf("Estimado; indexadas {} por ahora", &[&format::num(lc.known)]));
            }
            ui.separator();
            let n_sel = tab.ed.selection_count();
            if n_sel > 1 {
                ui.label(trf("{} selecciones", &[&format::num(n_sel as u64)]));
                ui.separator();
            }
            let sel = tab.ed.selection();
            if !sel.is_empty() {
                ui.label(trf("Sel: {}", &[&format::size(sel.end - sel.start)]));
                ui.separator();
            }
            // The hex view shows its offset instead of line and column.
            match (hex, pos) {
                (Some(s), _) => ui.label(s),
                (None, Some((l, c))) => ui.label(trf("Ln {}, Col {}", &[&format::num(l + 1), &format::num(c + 1)])),
                (None, None) => ui.label("Ln …"),
            };
            // Progress and messages use the space left on the left side.
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                self.json.status_hint(ui, tab.id);
                lines_ui::status(ui, tab, &self.lines);
                MyEditApp::ft_status_hint(ui, tab);
                code_commands::status_hint(&mut self.code, ui, tab.id);
                match &load {
                    LoadState::Copying { progress } => {
                        ui.label(trf("Copiando a una copia local… {} %", &[&format!("{:.0}", progress * 100.0)]));
                    }
                    LoadState::Transcoding { progress } => {
                        ui.label(trf("Convirtiendo a UTF-8… {} %", &[&format!("{:.0}", progress * 100.0)]));
                    }
                    LoadState::Indexing { progress } => {
                        ui.label(trf("Indexando… {} %", &[&format!("{:.0}", progress * 100.0)]));
                    }
                    LoadState::Failed(e) => {
                        ui.add(egui::Label::new(RichText::new(trf("Error de carga: {}", &[&e])).color(ui.visuals().error_fg_color)).truncate());
                    }
                    LoadState::Ready => {}
                }
                if let Some(p) = saving {
                    ui.label(trf("Guardando… {} %", &[&format!("{:.0}", p * 100.0)]));
                }
                if let Some((label, cancel)) = &eol_job {
                    ui.add(egui::Spinner::new());
                    ui.label(label);
                    if ui.small_button(tr("Cancelar")).clicked() {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
                csv_ui::job_status(ui, &self.csv);
                if let Some(job) = &self.transform_job {
                    ui.add(egui::Spinner::new());
                    ui.label(job.label());
                    if ui.small_button(tr("Cancelar")).on_hover_text(tr("Cancelar la transformación")).clicked() {
                        job.cancel();
                    }
                }
                if let Some(m) = msg {
                    ui.add(egui::Label::new(m).truncate());
                }
            });
        });
        if let Some(a) = ws_action {
            self.ws_status_action(a);
        }
        if char_detail {
            let t = &self.tabs[self.active];
            let m = display_commands::char_code_text(&t.doc, t.ed.caret());
            self.set_message(m);
        }
    }

    fn find_bar(&mut self, ui: &mut Ui, ctx: &Context) {
        let mut do_next = false;
        let mut do_prev = false;
        let mut do_all = false;
        let mut do_rep = false;
        let mut do_rep_all = false;
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label(tr("Buscar:"));
            let r = ui.add(TextEdit::singleline(&mut self.search.query).id_salt("find-query").desired_width(260.0).hint_text(tr("Texto o expresión regular")));
            if self.focus_find {
                r.request_focus();
                self.focus_find = false;
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                if ui.input(|i| i.modifiers.alt) {
                    do_all = true;
                } else if ui.input(|i| i.modifiers.shift) {
                    do_prev = true;
                } else {
                    do_next = true;
                }
                r.request_focus();
            }
            if r.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                close = true;
            }
            ui.toggle_value(&mut self.search.match_case, "Aa").on_hover_text(tr("Coincidir mayúsculas y minúsculas"));
            ui.toggle_value(&mut self.search.regex, ".*").on_hover_text(tr("Expresión regular"));
            ui.toggle_value(&mut self.search.whole_word, "ab|").on_hover_text(tr("Solo palabras completas"));
            self.find_bar_modes(ui);
            self.find_bar_extras(ui);
            do_prev |= ui.button(tr("Anterior")).on_hover_text("Mayús+F3").clicked();
            do_next |= ui.button(tr("Siguiente")).on_hover_text("F3").clicked();
            do_all |= ui
                .button(tr("Buscar todas"))
                .on_hover_text(tr("Ctrl+Mayús+F / Alt+Intro: lista todas las coincidencias en el panel «Resultados de búsqueda» mientras las encuentra"))
                .clicked();
            if let Some(r) = &self.tabs[self.active].results {
                if !r.fa.is_finished() {
                    ui.add(egui::Spinner::new());
                }
                if ui.link(r.summary()).on_hover_text(tr("Mostrar el panel de resultados")).clicked() {
                    self.results_open = true;
                }
            }
            if let Some(job) = &self.replace_job {
                ui.add(egui::Spinner::new());
                ui.label(job.label());
                if ui.button(tr("Cancelar")).clicked() {
                    job.cancel();
                }
            }
            if let Some((m, err)) = &self.find_status {
                let col = if *err { ui.visuals().error_fg_color } else { ui.visuals().text_color() };
                ui.label(RichText::new(m).color(col));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                close |= ui.add(Button::new("×").frame(false)).on_hover_text(tr("Cerrar (Esc)")).clicked();
                if !self.replace_open && ui.button(tr("Reemplazar…")).clicked() {
                    self.replace_open = true;
                }
            });
        });
        if self.replace_open {
            ui.horizontal(|ui| {
                ui.label(tr("Reemplazar:"));
                ui.add(
                    TextEdit::singleline(&mut self.search.replacement)
                        .id_salt("find-replace")
                        .desired_width(260.0)
                        .hint_text(if self.search.regex {
                            "$1, ${nombre}…"
                        } else {
                            ""
                        }),
                );
                do_rep = ui.button(tr("Reemplazar")).clicked();
                do_rep_all = ui
                    .add_enabled(
                        self.replace_job.is_none(),
                        Button::new(tr("Reemplazar todo")),
                    )
                    .on_hover_text(tr("Un solo paso de deshacer"))
                    .clicked();
            });
        }
        if self.search.key() != self.last_search_key {
            self.last_search_key = self.search.key();
            self.find_status = None;
        }
        if close {
            self.close_find();
        }
        if do_next {
            self.find(ctx, false);
        }
        if do_prev {
            self.find(ctx, true);
        }
        if do_all {
            self.find_all();
        }
        if do_rep {
            self.replace_one(ctx);
        }
        if do_rep_all {
            self.replace_all(ctx);
        }
    }

    fn editor_output(&mut self, out: EditorOutput) {
        if let Some((bytes, cut)) = out.big_copy {
            self.dialog = Some(Dialog::BigCopy {
                tab: self.tabs[self.active].id,
                bytes,
                cut,
            });
        }
        if let Some(m) = out.message {
            self.set_message(m);
        }
        if let Some(l) = out.toggle_bookmark {
            self.toggle_bookmark_line(l);
        }
        if out.edited {
            self.tabs[self.active].mark_results_stale();
            if matches!(&self.message, Some((_, t)) if t.is_nan()) {
                self.message = None;
            }
        }
    }

    fn dialogs(&mut self, ctx: &Context) {
        if self.dialog.is_none() {
            if let Some(e) = self.errors.front().cloned() {
                let r = egui::Modal::new(egui::Id::unique("error-dialog")).show(ctx, |ui| {
                    ui.set_max_width(460.0);
                    ui.heading(crate::i18n::tr("My Edit"));
                    ui.add_space(6.0);
                    ui.label(e);
                    ui.add_space(8.0);
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        ui.button(tr("Aceptar")).clicked()
                    })
                    .inner
                });
                if r.inner || r.should_close() {
                    self.errors.pop_front();
                    self.focus_editor = true;
                }
            }
            return;
        }
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let mut keep = true;
        match &mut dialog {
            Dialog::ConfirmClose { tab } => {
                let tab = *tab;
                let Some(idx) = self.tab_index(tab) else {
                    return;
                };
                let name = self.tabs[idx].title();
                // Recovered changes not applied yet (still loading): they
                // cannot be saved now; dropping them is an explicit choice
                // and cancelling keeps them (and their recovery file).
                let pending = self.tabs[idx].ws.pending.is_some();
                let mut choice = 0;
                let r = egui::Modal::new(egui::Id::unique("confirm-close")).show(ctx, |ui| {
                    ui.set_max_width(420.0);
                    ui.heading(tr("Cambios sin guardar"));
                    ui.add_space(6.0);
                    if pending {
                        ui.label(trf(
                            "«{}» tiene cambios sin guardar recuperados de la sesión anterior que aún no se han aplicado (el archivo se está cargando). Si cierras ahora se perderán; cancela y espera a que termine de cargar para revisarlos y guardarlos.",
                            &[&name],
                        ));
                    } else {
                        ui.label(trf("¿Quieres guardar los cambios de «{}»?", &[&name]));
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if !pending && ui.button(tr("Guardar")).clicked() {
                            choice = 1;
                        }
                        let discard = if pending {
                            tr("Descartar los cambios recuperados")
                        } else {
                            tr("No guardar")
                        };
                        if ui.button(discard).clicked() {
                            choice = 2;
                        }
                        if ui.button(tr("Cancelar")).clicked() {
                            choice = 3;
                        }
                    });
                });
                if r.should_close() && choice == 0 {
                    choice = 3;
                }
                match choice {
                    1 => {
                        keep = false;
                        self.save_tab(idx, true);
                    }
                    2 => {
                        keep = false;
                        self.close_tab(idx);
                    }
                    3 => {
                        keep = false;
                        self.exiting = false;
                        self.focus_editor = true;
                        self.ws.close_queue.clear();
                    }
                    _ => {}
                }
            }
            Dialog::SaveAs {
                tab,
                encodings,
                enc,
                bom,
                close_after,
            } => {
                let Some(idx) = self.tab_index(*tab) else {
                    return;
                };
                let eol = eol_name(self.tabs[idx].doc.line_ending());
                let mut go = false;
                let mut cancel = false;
                let r = egui::Modal::new(egui::Id::unique("save-as")).show(ctx, |ui| {
                    ui.set_min_width(380.0);
                    ui.heading(crate::i18n::tr("Guardar como"));
                    ui.add_space(6.0);
                    egui::Grid::new("save-as-grid")
                        .num_columns(2)
                        .spacing([12.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("Codificación:");
                            egui::ComboBox::from_id_salt("save-enc")
                                .selected_text(encodings[*enc].name())
                                .width(200.0)
                                .show_ui(ui, |ui| {
                                    for (i, e) in encodings.iter().enumerate() {
                                        if ui.selectable_label(i == *enc, e.name()).clicked() {
                                            *enc = i;
                                            *bom =
                                                matches!(e, Encoding::Utf16Le | Encoding::Utf16Be);
                                        }
                                    }
                                });
                            ui.end_row();
                            ui.label("");
                            let can_bom = has_bom_option(encodings[*enc]);
                            let mut b = *bom && can_bom;
                            if ui
                                .add_enabled(
                                    can_bom,
                                    egui::Checkbox::new(
                                        &mut b,
                                        "Escribir BOM (marca de orden de bytes)",
                                    ),
                                )
                                .changed()
                            {
                                *bom = b;
                            }
                            ui.end_row();
                            ui.label("Fin de línea:");
                            ui.label(format!(
                                "{eol} (los finales de línea existentes se conservan)"
                            ));
                            ui.end_row();
                        });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        go = ui.button("Elegir archivo y guardar…").clicked();
                        cancel = ui.button("Cancelar").clicked();
                    });
                });
                if go {
                    keep = false;
                    let (t, e, b, c) = (*tab, encodings[*enc], *bom, *close_after);
                    self.pick_and_save_as(t, e, b, c);
                } else if cancel || r.should_close() {
                    keep = false;
                    self.exiting = false;
                }
            }
            Dialog::GoTo {
                input,
                error,
                focus,
            } => {
                let lc = self.tabs[self.active].doc.line_count();
                let mut go = None;
                let mut cancel = false;
                let r = egui::Modal::new(egui::Id::unique("goto")).show(ctx, |ui| {
                    ui.set_min_width(300.0);
                    ui.heading(crate::i18n::tr("Ir a"));
                    ui.add_space(6.0);
                    let total = if lc.complete {
                        format::num(lc.known)
                    } else {
                        format!("~{} (indexando…)", format::num(lc.estimated.max(lc.known)))
                    };
                    ui.label(format!("Línea (1 – {total}), línea:columna o @byte:"));
                    let r = ui.add(TextEdit::singleline(input).desired_width(200.0));
                    if *focus {
                        r.request_focus();
                        *focus = false;
                    }
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if let Some(e) = error.as_ref() {
                        ui.label(RichText::new(e.as_str()).color(ui.visuals().error_fg_color));
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Ir").clicked() || enter {
                            match nav_commands::parse_goto(input) {
                                Ok(g) => go = Some(g),
                                Err(e) => *error = Some(e.into()),
                            }
                        }
                        cancel = ui.button("Cancelar").clicked();
                    });
                });
                if let Some(g) = go {
                    keep = false;
                    self.goto_target(g);
                } else if cancel || r.should_close() {
                    keep = false;
                    self.focus_editor = true;
                }
            }
            Dialog::BigCopy { tab, bytes, cut } => {
                let mut choice = 0;
                let verb = if *cut { "Cortar" } else { "Copiar" };
                let r = egui::Modal::new(egui::Id::unique("big-copy")).show(ctx, |ui| {
                    ui.set_max_width(440.0);
                    ui.heading(crate::i18n::tr("Selección muy grande"));
                    ui.add_space(6.0);
                    ui.label(format!(
                        "La selección ocupa {}. Copiarla al portapapeles puede tardar y necesitar varias veces esa memoria.",
                        format::size(*bytes)
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button(format!("{verb} igualmente")).clicked() {
                            choice = 1;
                        }
                        if ui.button("Cancelar").clicked() {
                            choice = 2;
                        }
                    });
                });
                if choice == 1 {
                    keep = false;
                    if let Some(i) = self.tab_index(*tab) {
                        let t = &mut self.tabs[i];
                        if let Some(m) = t.ed.copy_selection(ctx, &mut t.doc, *cut) {
                            self.set_message(m);
                        }
                    }
                } else if choice == 2 || r.should_close() {
                    keep = false;
                }
                self.focus_editor = !keep;
            }
            Dialog::UpdateNotes => {
                let Some(info) = self.updates.available.clone() else {
                    return;
                };
                let mut install = false;
                let r = egui::Modal::new(egui::Id::unique("update-notes")).show(ctx, |ui| {
                    ui.set_max_width(460.0);
                    ui.heading(format!("Novedades de la versión {}", info.version));
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical()
                        .max_height(260.0)
                        .show(ui, |ui| {
                            ui.label(if info.notes.trim().is_empty() {
                                "(sin notas)"
                            } else {
                                info.notes.trim()
                            });
                        });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        install = ui.button("Actualizar").clicked();
                        ui.button("Cerrar").clicked()
                    })
                    .inner
                });
                if install || r.inner || r.should_close() {
                    keep = false;
                    self.focus_editor = true;
                }
                if install {
                    self.start_update(ctx);
                }
            }
            Dialog::SaveConflict {
                tab,
                target,
                opts,
                conflict,
                close_after,
            } => {
                let Some(idx) = self.tab_index(*tab) else {
                    return;
                };
                let own = self.tabs[idx].doc.path() == Some(target.as_path());
                let name = target.file_name().map_or_else(
                    || target.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                );
                let mut choice = None;
                let r = egui::Modal::new(egui::Id::unique("save-conflict")).show(ctx, |ui| {
                    ui.set_max_width(480.0);
                    ui.heading(conflict_title(conflict));
                    ui.add_space(6.0);
                    ui.label(format!("«{name}»"));
                    ui.add_space(4.0);
                    ui.label(conflict.to_string());
                    ui.add_space(10.0);
                    ui.horizontal_wrapped(|ui| {
                        for (i, label) in conflict_choices(conflict, own).iter().enumerate() {
                            if ui.button(*label).clicked() {
                                choice = Some(i);
                            }
                        }
                    });
                });
                let choices = conflict_choices(conflict, own);
                let picked = match choice {
                    Some(i) => choices.get(i).copied(),
                    None if r.should_close() => Some(CANCEL),
                    None => None,
                };
                if let Some(label) = picked {
                    keep = false;
                    let (target, mut opts, close_after) =
                        (target.clone(), opts.clone(), *close_after);
                    match label {
                        RELOAD => {
                            self.active = idx;
                            self.exiting = false;
                            self.reload_active();
                        }
                        SAVE_AS => {
                            self.exiting = false;
                            self.show_save_as(idx, close_after);
                        }
                        CANCEL => {
                            self.exiting = false;
                            self.focus_editor = true;
                        }
                        _ => {
                            match label {
                                SAVE_ANYWAY => match conflict {
                                    SaveConflict::SourceDamaged => opts.allow_damaged = true,
                                    _ => opts.overwrite_changed = true,
                                },
                                IN_PLACE => opts.method = SaveMethod::InPlace,
                                REPLACE => opts.method = SaveMethod::Replace,
                                _ => {}
                            }
                            self.start_save(idx, target, opts, close_after);
                        }
                    }
                }
            }
            Dialog::Notice(text) => {
                let r = egui::Modal::new(egui::Id::unique("notice")).show(ctx, |ui| {
                    ui.set_max_width(380.0);
                    ui.heading(crate::i18n::tr("My Edit"));
                    ui.add_space(6.0);
                    ui.label(text.as_str());
                    ui.add_space(8.0);
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        ui.button("Aceptar").clicked()
                    })
                    .inner
                });
                if r.inner || r.should_close() {
                    keep = false;
                    self.focus_editor = true;
                }
            }
            Dialog::Journal {
                path,
                encoding,
                binary,
            } => {
                let r = egui::Modal::new(egui::Id::unique("journal")).show(ctx, |ui| {
                    ui.set_max_width(440.0);
                    ui.heading(crate::i18n::tr("Escritura de rango sin terminar"));
                    ui.add_space(6.0);
                    ui.label(format!(
                        "«{}» tiene el diario de una escritura de rango que no terminó (cierre inesperado): \
                         puede contener bytes a medio escribir.\n\n\
                         Restaurar pone de nuevo el contenido anterior a esa escritura, solo si esa zona no \
                         ha cambiado después; si ha cambiado, el diario se descarta y el archivo se deja como está.",
                        path.display()
                    ));
                    ui.add_space(8.0);
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        if ui.button("Cancelar").clicked() {
                            return Some(None);
                        }
                        if ui.button("Abrir sin restaurar").clicked() {
                            return Some(Some(false));
                        }
                        if ui.button("Restaurar y abrir").clicked() {
                            return Some(Some(true));
                        }
                        None
                    })
                    .inner
                });
                let answer = if r.should_close() {
                    Some(None)
                } else {
                    r.inner
                };
                if let Some(a) = answer {
                    keep = false;
                    if let Some(restore) = a {
                        self.ft_journal_answer(path.clone(), *encoding, *binary, restore);
                    }
                }
            }
            Dialog::Keybindings(d) => {
                keep = self.keybindings_dialog(ctx, d);
            }
            Dialog::Workspace(d) => {
                keep = self.ws_dialog(ctx, d);
                if !keep {
                    self.focus_editor = true;
                }
            }
            Dialog::About => {
                let r = egui::Modal::new(egui::Id::unique("about")).show(ctx, |ui| {
                    ui.set_max_width(380.0);
                    ui.vertical_centered(|ui| {
                        ui.heading(format!("My Edit {VERSION}"));
                        ui.add_space(6.0);
                        ui.label("Editor de texto para Windows pensado para archivos enormes.");
                        ui.label("Abre archivos de varios GB al instante y los edita sin cargarlos en memoria.");
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(
                                "Software libre (AGPL-3.0): sin licencias de pago, registro ni cuentas.",
                            )
                            .weak(),
                        );
                        ui.add_space(10.0);
                        ui.button("Cerrar").clicked()
                    })
                    .inner
                });
                if r.inner || r.should_close() {
                    keep = false;
                    self.focus_editor = true;
                }
            }
        }
        if keep && self.dialog.is_none() {
            self.dialog = Some(dialog);
        }
    }
}

const RELOAD: &str = "Recargar";
const SAVE_AS: &str = "Guardar como…";
const SAVE_ANYWAY: &str = "Guardar de todos modos";
const IN_PLACE: &str = "Guardar en el sitio";
const REPLACE: &str = "Reemplazar";
const CANCEL: &str = "Cancelar";

fn conflict_title(c: &SaveConflict) -> &'static str {
    match c {
        SaveConflict::SourceDamaged => "El archivo se truncó en disco",
        SaveConflict::ExternalChange => "El archivo cambió en disco",
        SaveConflict::HardLinks(_) => "Archivo con enlaces duros",
        SaveConflict::NeedsInPlace(_) => "No se puede reemplazar el archivo",
    }
}

/// Buttons of the save-conflict dialog, in order. `own`: saving to the
/// tab's own file (only then can it be reloaded).
fn conflict_choices(c: &SaveConflict, own: bool) -> Vec<&'static str> {
    let mut v = match c {
        SaveConflict::SourceDamaged | SaveConflict::ExternalChange => {
            let mut v = Vec::new();
            if own {
                v.push(RELOAD);
            }
            v.extend([SAVE_AS, SAVE_ANYWAY]);
            v
        }
        SaveConflict::HardLinks(_) => vec![IN_PLACE, REPLACE],
        SaveConflict::NeedsInPlace(_) => vec![IN_PLACE, SAVE_AS],
    };
    v.push(CANCEL);
    v
}

/// A conflict reported while another dialog is open: shown as an error
/// (saving again asks).
fn errors_late(errors: &mut VecDeque<String>, c: SaveConflict) {
    errors.push_back(format!("No se ha guardado:\n{c}"));
}

/// Removes the `\\?\` prefix that `canonicalize` adds on Windows.
pub(crate) fn simplify_unc(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        Some(rest) => PathBuf::from(format!(r"\\{}", &rest[4..])),
        None => p.to_path_buf(),
    }
}

/// Frames an unapproved AI command's effects get before its settings
/// guard ends.
const AGENT_GUARD_FRAMES: u8 = 3;

/// The settings guard of an AI command run without approval (see
/// `MyEditApp::agent_guard_tick`).
pub(super) struct AgentGuard {
    /// The settings when the guard started.
    before: Settings,
    /// Everything guarded then (`MyEditApp::guard_snapshot`).
    before_snap: serde_json::Value,
    /// Frames left.
    left: u8,
    /// Snapshot at the start of this frame.
    frame_start: Option<serde_json::Value>,
    /// An AI command ran in this frame.
    agent_frame: bool,
    /// What the user changed meanwhile.
    user: crate::settings_guard::Patch,
}

/// The user pressed a key, typed, clicked, scrolled or zoomed in this
/// frame (an AI command never makes input events). Mouse buttons (held,
/// pressed or released) count only away from the text panes: a selection
/// dragged in the text never changes a setting, so a button held there
/// while an AI command settles does not make that command's changes the
/// user's.
fn frame_has_user_input(ctx: &Context) -> bool {
    let over_text = ctx.pointer_latest_pos().is_some_and(|p| {
        (0..crate::editor::Editor::PANES).any(|i| {
            ctx.read_response(crate::editor::Editor::pane_id(i))
                .is_some_and(|r| r.rect.contains(p))
        })
    });
    ctx.input(|i| {
        // Releases count too: buttons, checkboxes and menu items act on the
        // release (the click), and drags change values while held.
        let pointer = !over_text
            && (i.pointer.any_down()
                || i.pointer.any_released()
                || i.events
                    .iter()
                    .any(|e| matches!(e, Event::PointerButton { .. })));
        pointer
            || i.events.iter().any(|e| {
                matches!(
                    e,
                    Event::Key { .. }
                        | Event::Text(_)
                        | Event::Paste(_)
                        | Event::MouseWheel { .. }
                        | Event::Zoom(_)
                )
            })
    })
}

#[cfg(feature = "e2e")]
impl MyEditApp {
    fn e2e_input(&mut self, raw_input: &mut egui::RawInput) {
        let scripted = self.combo_e2e.is_some()
            || self.views_e2e.is_some()
            || self.v08_e2e.is_some()
            || self.v05_e2e.is_some()
            || self.cmd_e2e.is_some()
            || self.lines_e2e.is_some()
            || self.ss_e2e.is_some()
            || self.ws_e2e.is_some()
            || self.panels_e2e.is_some()
            || self.macros.e2e.is_some()
            || self.code_e2e.is_some()
            || self.csv_e2e.is_some()
            || self.winhelp_e2e.is_some()
            || self.selection_e2e.is_some();
        if scripted {
            raw_input.focused = true;
        }
        // Key events of the 0.8.0 script, into this app's own input.
        if let Some(e) = &mut self.v08_e2e {
            raw_input.events.append(&mut e.inject);
        }
    }
}

impl Window for MyEditApp {
    /// In-app e2e scripts: the window counts as focused while a script
    /// runs, so the keys and text it adds reach the focused widget even when
    /// Windows keeps another window in the foreground (egui's
    /// `Response::has_focus` requires the window focus; no global input is
    /// used to focus it). With plug-ins this is reached through
    /// `plugins_ui::Shell`, which must forward it.
    ///
    /// Always: a narrower font texture. egui makes it as wide as the GPU
    /// allows (16384), so its smallest size and each time it grows cost
    /// several megabytes, here and in the driver.
    fn raw_input(&mut self, _ctx: &Context, raw_input: &mut egui::RawInput) {
        if let Some(m) = &mut raw_input.max_texture_side {
            *m = (*m).min(4096);
        }
        #[cfg(feature = "e2e")]
        self.e2e_input(raw_input);
    }

    fn frame(&mut self, ui: &mut Ui, hwnd: Option<isize>) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        self.agent_guard_frame_start();
        self.cui_frame();
        self.apply_theme(&ctx);
        self.winhelp_before(&ctx, hwnd);
        self.install_frame(&ctx);
        self.poll_documents(&ctx, now);
        self.poll_find_job();
        self.poll_replace_job();
        self.poll_transform_job();
        self.ss_frame(&ctx);
        self.csv_frame(&ctx);
        self.poll_grep(&ctx);
        self.ws_before_frame(&ctx, now);
        self.panels_before_frame(&ctx, now);
        #[cfg(feature = "e2e")]
        self.ws_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.panels_e2e_step(&ctx);
        self.ft_poll(&ctx);
        #[cfg(feature = "e2e")]
        self.ft_e2e_step(&ctx);
        self.ft_update_squiggles(&ctx);
        #[cfg(feature = "e2e")]
        self.e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.e2e_update(&ctx);
        #[cfg(feature = "e2e")]
        self.cmd_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.combo_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.lines_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.ss_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.views_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.v08_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.v05_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.macro_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.code_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.gitai_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.agent_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.csv_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.winhelp_e2e_step(&ctx);
        #[cfg(feature = "e2e")]
        self.selection_e2e_step(&ctx);
        self.handle_update_outcomes(&ctx);
        if !self.marked_healthy {
            if now >= HEALTHY_AFTER {
                self.marked_healthy = true;
                std::thread::spawn(myedit_update::mark_healthy);
            } else {
                ctx.request_repaint_after(Duration::from_secs_f64(HEALTHY_AFTER - now));
            }
        }
        let replacing_tab = self.replace_job.as_ref().map(|j| j.tab);
        let macro_lock = self.macros.lock_reason();
        for t in &mut self.tabs {
            let reason = t.lock_reason(replacing_tab == Some(t.id)).or(macro_lock);
            t.ed.set_read_only(reason);
        }

        // External changes are checked when the window regains focus.
        let focused = ctx.input(|i| i.focused);
        if focused && !self.was_focused {
            for t in &mut self.tabs {
                t.check_external();
            }
        }
        self.was_focused = focused;

        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        #[cfg(all(windows, feature = "emeditor-plugins"))]
        myedit_plugins::offer_dropped(&dropped);
        for p in dropped {
            self.open_path(p);
        }

        #[cfg(feature = "e2e")]
        self.display_e2e_step(&ctx);
        self.display_frame(&ctx);
        #[cfg(feature = "e2e")]
        self.compare_e2e_step(&ctx);
        self.compare_frame(&ctx, now);
        let editor_focused = Self::view_focused(&ctx);
        self.code_frame_start(&ctx, editor_focused);
        if self.dialog.is_none() && !self.csv_dialog_open() {
            self.csv_pre_dispatch(&ctx);
        }
        self.dispatch_shortcuts(&ctx, editor_focused);
        self.csv_take_paste(&ctx);
        self.macros_frame(&ctx, editor_focused);
        self.handle_close_request(&ctx);

        if CUSTOM_FRAME {
            self.resize_edges(&ctx);
            egui::Panel::top("menu")
                .exact_size(titlebar::TITLE_H)
                .frame(egui::Frame::side_top_panel(&ctx.global_style()).inner_margin(0.0))
                .show(ui, |ui| self.title_bar(ui));
        } else {
            egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        }
        self.cui_toolbars(ui);
        if self.settings.window.favorites_bar {
            egui::Panel::top("favorites").show(ui, |ui| self.favorites_bar(ui));
        }
        #[cfg(all(windows, feature = "emeditor-plugins"))]
        self.plugins_toolbar(ui);
        if !self.groups_shown() {
            egui::Panel::top("tabs").show(ui, |ui| self.tab_bar(ui));
        }
        if self.tabs[self.active].ext_changed || self.tabs[self.active].doc.shared_write() {
            egui::Panel::top("banner").show(ui, |ui| self.banner(ui));
        }
        self.trust_banner(ui);
        self.panels_draw_top(ui);
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui, now));
        self.cui_function_bar(ui);
        if self.updates.notice_visible() {
            egui::Panel::bottom("update").show(ui, |ui| self.update_notice(ui));
        }
        if self.find_open {
            egui::Panel::bottom("find").show(ui, |ui| self.find_bar(ui, &ctx));
        }
        if self.lines.filter_open {
            egui::Panel::bottom("filter").show(ui, |ui| self.filter_bar(ui));
        }
        if self.csv_problems_shown() {
            egui::Panel::bottom("csv-problems")
                .resizable(true)
                .default_size(160.0)
                .min_size(60.0)
                .show(ui, |ui| self.csv_problems_panel(ui));
        }
        // "Resultados de búsqueda" panel and live highlights of the visible rows.
        if self.results_open && self.tabs[self.active].results.is_some() {
            let action = egui::Panel::bottom("results")
                .resizable(true)
                .default_size(220.0)
                .min_size(80.0)
                .show(ui, |ui| {
                    self.tabs[self.active]
                        .results
                        .as_mut()
                        .and_then(|r| r.show(ui))
                })
                .inner;
            if let Some(a) = action {
                self.results_action(a);
            }
        }
        if self.grep.has_results() {
            egui::Panel::bottom("grep-results")
                .resizable(true)
                .default_size(220.0)
                .min_size(80.0)
                .show(ui, |ui| self.grep.show_panel(ui));
        }
        self.grep.show_window(&ctx);
        self.code_panels(ui);
        if self.lines.bookmarks_open || self.lines.markers_open || self.lines.outline_open {
            egui::Panel::right("marks")
                .resizable(true)
                .default_size(260.0)
                .min_size(160.0)
                .show(ui, |ui| self.marks_panel(ui));
        }
        self.macros_panels(ui);
        // Highlights of the visible rows (find all, word markers,
        // incremental search), bookmarks and change marks.
        self.lines_frame(&ctx);
        self.ss_windows(&ctx);

        self.panels_draw(ui, now);

        // --- JSON panel (json_panel.rs) ---
        let live: Vec<u64> = self.tabs.iter().map(|t| t.id).collect();
        let tab = &mut self.tabs[self.active];
        match self.json.show(ui, tab.id, &mut tab.doc, &live) {
            Some(JsonAction::Select(r)) => {
                // Data panel e2e: start from several selections, so the
                // jump is checked to collapse them to the primary one.
                #[cfg(feature = "e2e")]
                let e2e_dir = std::env::var_os("MYEDIT_E2E_JSON_DIR").map(PathBuf::from);
                #[cfg(feature = "e2e")]
                if e2e_dir.is_some() {
                    tab.ed
                        .set_selection_ranges(&mut tab.doc, &[0..0, 1..1, 2..2], 2);
                }
                // Caret at the record start so the view shows its beginning;
                // any other selection is dropped (set_caret keeps one).
                let r = snap_to_chars(&tab.doc, r);
                tab.ed.set_caret(&mut tab.doc, r.end, false);
                tab.ed.set_caret(&mut tab.doc, r.start, true);
                self.focus_editor = true;
                // e2e: what the jump selected (json_jump.txt) and how many
                // selections are left (json_jump_sels.txt).
                #[cfg(feature = "e2e")]
                if let Some(d) = e2e_dir {
                    let sel = tab.doc.text(tab.ed.selection()).into_owned();
                    let _ = fs::write(d.join("json_jump.txt"), sel);
                    let n = tab.ed.selection_count();
                    let _ = fs::write(d.join("json_jump_sels.txt"), n.to_string());
                }
            }
            Some(JsonAction::Open(path, msg)) => {
                self.open_path(path);
                self.set_message(msg);
            }
            Some(JsonAction::Message(m)) => self.set_message(m),
            None => {}
        }
        // --- end JSON panel ---

        #[cfg(all(windows, feature = "emeditor-plugins"))]
        self.plugins_bars(ui);
        // Git, explorer / projects, AI assistant (side_commands.rs).
        self.side_panels(ui, &ctx, now);

        let wrap_allowed = self.tabs[self.active].doc.byte_len() <= WRAP_LIMIT;
        let interactive = self.dialog.is_none()
            && self.errors.is_empty()
            && self.cmds.palette.is_none()
            && !self.views_dialog_open()
            && !self.macros.modal_open()
            && !self.side.modal_open()
            && !self.csv_dialog_open()
            && !self.wh_modal_open()
            && !self.cui_modal_open()
            && !self.config_modal_open();
        let request_focus = interactive && std::mem::take(&mut self.focus_editor);
        let font_size = self.settings.font_size;
        let wrap = self.tab_wraps(self.active) && wrap_allowed;
        let show_ws = self.settings.show_whitespace;
        let (scroll_marks, minimap) = (self.settings.scroll_marks, self.settings.minimap);
        let lang = self.tabs[self.active].ed.display.hl.language();
        // A copy: the central area borrows the app mutably (each pane then
        // resolves the per-language tab settings of its own document).
        let display_settings = self.settings.display.clone();
        let display = crate::display::ViewOptions::new(&display_settings, show_ws, lang);
        #[cfg(all(windows, feature = "emeditor-plugins"))]
        let editor_rect = ui.available_rect_before_wrap();
        let mut out = egui::CentralPanel::no_frame()
            .show(ui, |ui| {
                // Tab groups, split panes and hex views (views.rs).
                let base = ViewConfig {
                    font_size,
                    wrap,
                    matches: &[],
                    squiggles: &[],
                    request_focus,
                    interactive,
                    read_only: None,
                    marks: &[],
                    bookmarks: None,
                    hits: None,
                    scroll_marks,
                    minimap,
                    display: &display,
                    pane: 0,
                    passive: false,
                    compare: None,
                };
                self.central_views(ui, &base, replacing_tab)
            })
            .inner;
        self.compare_after_frame(&ctx);
        if let Some(z) = out.zoom {
            self.zoom(z, now);
        }
        self.ft_editor_output(&ctx, &out);
        if let Some(off) = out.right_click {
            self.cui_right_click(&ctx, off);
        }
        let edited = out.edited;
        let (command, link) = (out.command.take(), out.open_link.take());
        self.editor_output(out);
        if let Some(id) = command {
            if let Err(e) = self.run_command(&ctx, id) {
                self.set_message(e);
            }
        }
        if let Some(l) = link {
            self.open_link(l);
        }
        self.code_frame_end(&ctx, edited);
        self.macros_after_editor();
        self.csv_after_frame(&ctx);

        self.stats_window(&ctx);
        self.regex_window(&ctx);
        self.palette_ui(&ctx);
        self.cui_popups(&ctx);
        self.cui_dialogs(&ctx);
        self.config_dialogs(&ctx);
        self.panels_popups(&ctx);
        self.ft_windows(&ctx);
        self.dialogs(&ctx);
        self.views_dialogs(&ctx);
        self.macros_dialogs(&ctx);
        self.csv_dialogs(&ctx);
        self.winhelp_after(&ctx);
        self.update_title(&ctx);
        self.ws_after_frame(&ctx);
        self.nav_after_frame(&ctx);
        #[cfg(all(windows, feature = "emeditor-plugins"))]
        {
            self.plugins_after_frame(&ctx, editor_rect);
            #[cfg(feature = "e2e")]
            self.plugins_e2e_step(&ctx);
        }

        if self.updates.download.is_some() {
            ctx.request_repaint_after(Duration::from_millis(150));
        }

        // After the whole frame (window geometry, replies...), before the
        // settings are saved.
        if self.agent_guard.is_some() {
            self.agent_guard_tick(frame_has_user_input(&ctx), now);
            ctx.request_repaint();
        }
        // A save already due waits until the guard ends.
        if let Some(at) = self.settings_dirty.filter(|_| self.agent_guard.is_none()) {
            if now >= at {
                self.settings.save();
                self.settings_dirty = None;
            } else {
                ctx.request_repaint_after(Duration::from_secs_f64(at - now));
            }
        }
        if let Some((_, until)) = &self.message {
            if !until.is_nan() {
                if *until > now {
                    ctx.request_repaint_after(Duration::from_secs_f64(until - now));
                } else {
                    self.message = None;
                }
            }
        }
    }

    fn exit(&mut self) {
        // An AI command's settings guard ends now (its changes undone).
        while self.agent_guard.is_some() {
            self.agent_guard_tick(false, 0.0);
        }
        // Range write-backs still running finish first (blocking), so the
        // session below records where the ranges ended up.
        self.ft_on_exit();
        // Session / hot-exit save if the window closed without the normal
        // close flow (it is a no-op after it). Runs before the plug-in
        // host shuts down (plugins_ui::Shell::on_exit).
        self.ws_on_exit();
        if self.settings_dirty.is_some() {
            self.settings.save();
        }
    }
}

const STALE_RESULTS: &str = "Resultados desactualizados: el documento ha cambiado desde la búsqueda; la posición puede no coincidir («Volver a buscar»)";

/// Clamps `r` to the document and widens it to UTF-8 character boundaries,
/// so offsets from stale results never put the caret inside a character.
fn snap_to_chars(doc: &Document, r: Range<u64>) -> Range<u64> {
    let len = doc.byte_len();
    let s = doc.floor_char_boundary(r.start.min(len));
    let mut e = doc.ceil_char_boundary(r.end.min(len).max(s));
    if r.start >= r.end {
        e = s;
    }
    s..e
}

/// Length of the first character of `b` when it is valid UTF-8; 1 for an
/// invalid byte (so "Coincidencias solapadas" never steps over a match).
fn utf8_step(b: &[u8]) -> u64 {
    let n = match b.first() {
        None => return 1,
        Some(&x) if x < 0x80 => 1,
        Some(&x) if x >> 5 == 0b110 => 2,
        Some(&x) if x >> 4 == 0b1110 => 3,
        Some(&x) if x >> 3 == 0b11110 => 4,
        Some(_) => return 1,
    };
    match b.get(..n).map(std::str::from_utf8) {
        Some(Ok(_)) => n as u64,
        _ => 1,
    }
}

#[cfg(test)]
mod utf8_step_tests {
    use super::utf8_step;

    #[test]
    fn steps_one_character_or_one_invalid_byte() {
        assert_eq!(utf8_step(b"abc"), 1);
        assert_eq!(utf8_step("ñx".as_bytes()), 2);
        assert_eq!(utf8_step("€".as_bytes()), 3);
        assert_eq!(utf8_step("😀".as_bytes()), 4);
        // Invalid UTF-8 (would decode as U+FFFD, 3 bytes): one byte.
        assert_eq!(utf8_step(b"\xffaa"), 1);
        assert_eq!(utf8_step(b"\xe2\x82"), 1, "cut short");
        assert_eq!(utf8_step(b"\xc3("), 1, "bad continuation");
        assert_eq!(utf8_step(b""), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A finished background transformation keeps "Buscar todas" results,
    /// marked stale like after any other edit (finding: they were dropped
    /// without being marked).
    #[test]
    fn edits_mark_find_all_results_stale() {
        let search = Search {
            query: "ab".into(),
            ..Search::default()
        };
        let mut doc = Document::from_text(&"x ab\n".repeat(100));
        let fa = doc.find_all(
            &search.matcher().unwrap(),
            Some(crate::panel_settings::find_all_cap()),
        );
        let mut tab = Tab {
            results: Some(SearchResults::new(fa, search)),
            ..Tab::new(1, doc, 0)
        };
        while !tab.results.as_ref().unwrap().fa.is_finished() {
            std::thread::yield_now();
        }
        tab.mark_results_stale();
        assert!(!tab.results.as_ref().unwrap().stale, "unchanged document");
        let mut ed = Editor::default();
        let ctx = egui::Context::default();
        let cmd = crate::transforms_ui::commands()
            .iter()
            .position(|c| c.id == "convert.upper")
            .unwrap();
        let len = tab.doc.byte_len();
        ed.set_selection_ranges(&mut tab.doc, std::slice::from_ref(&(0..len)), 0);
        let started = crate::transforms_ui::start(&ctx, &mut ed, &mut tab.doc, 1, cmd);
        assert!(matches!(
            started,
            Ok(crate::transforms_ui::Started::Done(_, true))
        ));
        tab.mark_results_stale();
        let r = tab.results.as_ref().expect("results kept");
        assert!(r.stale);
    }

    /// "z y x w" narrowed to its 2nd and 3rd lines ("y\nx" = 2..5).
    fn narrowed_tab() -> Tab {
        let mut tab = Tab::new(1, Document::from_text("z\ny\nx\nw\n"), 0);
        tab.ed
            .set_selection_ranges(&mut tab.doc, std::slice::from_ref(&(2..5)), 0);
        tab.ed.narrow_to_selection(&mut tab.doc);
        assert_eq!(tab.ed.narrowed_bytes(&tab.doc), Some(2..5));
        tab
    }

    /// One gate for every edit path (finding H2): locks first, then the
    /// narrowed lines.
    #[test]
    fn check_edit_range_enforces_locks_and_narrowing() {
        let tab = narrowed_tab();
        let narrow = Err(crate::editor::NARROW_LOCKED);
        assert_eq!(tab.check_edit_range(false, &(2..5)), Ok(()));
        assert_eq!(tab.check_edit_range(false, &(5..5)), Ok(()));
        assert_eq!(tab.check_edit_range(false, &(0..3)), narrow);
        assert_eq!(tab.check_edit_range(false, &(4..6)), narrow);
        assert_eq!(tab.check_edit_range(false, &(7..7)), narrow);
        assert_eq!(tab.check_edit_range(true, &(2..3)), Err(LOCK_REPLACING));
        let mut plain = Tab::new(2, Document::from_text("abc"), 0);
        assert_eq!(plain.check_edit_range(false, &(0..3)), Ok(()));
        plain.ws.read_only = true;
        assert_eq!(
            plain.check_edit_range(false, &(0..1)),
            Err(ws_app::LOCK_READ_ONLY)
        );
    }

    /// Cut with one selection went straight to `Document::delete`,
    /// bypassing the narrowing check (finding H2).
    #[test]
    fn cut_of_one_selection_respects_narrowing() {
        let mut tab = narrowed_tab();
        let ctx = egui::Context::default();
        tab.ed
            .set_selection_ranges(&mut tab.doc, std::slice::from_ref(&(2..6)), 0);
        let sel = tab.ed.selection();
        assert_eq!(sel, 2..6, "selection into the hidden line");
        {
            let m = tab.ed.copy_selection(&ctx, &mut tab.doc, true);
            assert_eq!(m.as_deref(), Some(crate::editor::NARROW_LOCKED));
            assert_eq!(tab.doc.text(0..tab.doc.byte_len()), "z\ny\nx\nw\n");
        }
        // Inside: cut as usual.
        tab.ed
            .set_selection_ranges(&mut tab.doc, std::slice::from_ref(&(2..4)), 0);
        assert_eq!(tab.ed.copy_selection(&ctx, &mut tab.doc, true), None);
        assert_eq!(tab.doc.text(0..tab.doc.byte_len()), "z\nx\nw\n");
        assert_eq!(tab.ed.selection(), 2..2);
    }

    /// A plug-in's Save As goes through the normal flow, which refuses to
    /// overwrite a file another tab holds with unsaved changes (finding L5).
    #[test]
    fn save_as_refuses_a_file_dirty_in_another_tab() {
        let dir = std::env::temp_dir().join(format!("myedit-saveas-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        fs::write(&a, "x").unwrap();
        let b = dir.join("b.txt");
        let tabs = [
            (Some(a.as_path()), true),
            (None, true),
            (Some(b.as_path()), false),
        ];
        assert!(busy_elsewhere(tabs.iter().copied(), &a).is_some());
        let upper = PathBuf::from(a.to_string_lossy().to_uppercase());
        if cfg!(windows) {
            assert!(busy_elsewhere(tabs.iter().copied(), &upper).is_some());
        }
        assert!(
            busy_elsewhere(tabs.iter().copied(), &b).is_none(),
            "clean tab"
        );
        assert!(busy_elsewhere(tabs.iter().copied(), &dir.join("c.txt")).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Closing the active tab keeps the focus in its tab group (finding
    /// L3: it moved to the previous tab, often in the other group).
    #[test]
    fn closing_the_active_tab_keeps_its_group() {
        // Tabs (after removing index 2, which was in group 1):
        // [0:g0, 1:g1, 2:g0, 3:g1]
        let g = [0, 1, 0, 1];
        assert_eq!(active_after_close(&g, 2, 2, 1), 3, "next in group 1");
        assert_eq!(active_after_close(&g, 2, 2, 0), 2, "next in group 0");
        assert_eq!(active_after_close(&g, 4, 4, 0), 2, "previous in group 0");
        assert_eq!(active_after_close(&g, 4, 4, 1), 3, "previous in group 1");
        assert_eq!(active_after_close(&[0, 0], 2, 2, 1), 1, "group emptied");
        // Closing another tab keeps the active one.
        assert_eq!(active_after_close(&g, 3, 1, 0), 2);
        assert_eq!(active_after_close(&g, 0, 1, 0), 0);
        assert_eq!(active_after_close(&[0], 0, 0, 0), 0);
    }

    #[test]
    fn stale_offsets_snap_to_char_boundaries() {
        let doc = Document::from_text("añb€c");
        // "a"=0, "ñ"=1..3, "b"=3, "€"=4..7, "c"=7
        assert_eq!(snap_to_chars(&doc, 2..5), 1..7);
        assert_eq!(snap_to_chars(&doc, 2..2), 1..1);
        assert_eq!(snap_to_chars(&doc, 3..4), 3..4);
        assert_eq!(snap_to_chars(&doc, 6..100), 4..8);
        assert_eq!(snap_to_chars(&doc, 50..60), 8..8);
        for s in 0..9 {
            for e in s..9 {
                let r = snap_to_chars(&doc, s..e);
                assert!(
                    doc.is_char_boundary(r.start) && doc.is_char_boundary(r.end),
                    "{s}..{e} -> {r:?}"
                );
                assert!(r.start <= r.end);
            }
        }
    }

    #[test]
    fn unc_prefix_is_removed() {
        assert_eq!(
            simplify_unc(Path::new(r"\\?\C:\x\y.txt")),
            PathBuf::from(r"C:\x\y.txt")
        );
        assert_eq!(
            simplify_unc(Path::new(r"\\?\UNC\srv\share\a.txt")),
            PathBuf::from(r"\\srv\share\a.txt")
        );
        assert_eq!(
            simplify_unc(Path::new(r"C:\a.txt")),
            PathBuf::from(r"C:\a.txt")
        );
    }

    #[test]
    fn save_conflicts_offer_safe_choices() {
        let damaged = conflict_choices(&SaveConflict::SourceDamaged, true);
        assert_eq!(damaged, [RELOAD, SAVE_AS, SAVE_ANYWAY, CANCEL]);
        assert_eq!(
            conflict_choices(&SaveConflict::ExternalChange, false),
            [SAVE_AS, SAVE_ANYWAY, CANCEL],
            "no reload when saving to another file"
        );
        assert_eq!(
            conflict_choices(&SaveConflict::HardLinks(3), true),
            [IN_PLACE, REPLACE, CANCEL]
        );
        assert_eq!(
            conflict_choices(&SaveConflict::NeedsInPlace("x".into()), true),
            [IN_PLACE, SAVE_AS, CANCEL]
        );
        let msg = SaveConflict::SourceDamaged.to_string();
        assert!(
            msg.contains("El archivo cambió en disco / se truncó"),
            "{msg}"
        );
        assert!(msg.contains("Recarga o usa «Guardar como»"), "{msg}");
        assert!(SaveConflict::HardLinks(3)
            .to_string()
            .contains("Este archivo tiene 3 enlaces duros"));
    }

    #[test]
    fn save_encodings_offer_bom_only_for_unicode() {
        let encs = save_encodings();
        assert!(has_bom_option(encs[0]));
        assert!(has_bom_option(Encoding::Utf16Le));
        assert!(!has_bom_option(Encoding::Windows1252));
        assert_eq!(eol_name(LineEnding::CrLf), "CRLF");
    }
}
