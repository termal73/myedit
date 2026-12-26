//! Glue between code intelligence (`crate::code`) and the application:
//! the commands (registry), the per-frame hooks called from `app.rs`
//! (`code_frame_start`, `code_panels`, `code_frame_end`), jumps to other
//! files and workspace edits across tabs.
//!
//! Child module of `app` so it can use the tabs directly.

use std::path::{Path, PathBuf};
use std::time::Instant;

use eframe::egui::{self, Context, Event, Key, Modifiers, RichText, Ui};
use myedit_core::{Document, LoadState};
use myedit_lsp::position::{Position, PositionEncoding};
use myedit_lsp::types::{self, Severity, TextEdit, WorkspaceEdit};
use serde_json::{json, Value};

use super::app_commands::AppRegistry;
use super::MyEditApp;
use crate::code::completion::{self, Item, Popup, Source};
use crate::code::lsp::{self as clsp, Outcome, Pending};
use crate::code::panels::{self, LocItem, Locations, PickItem, PickOutcome, Picker, Target};
use crate::code::popups::{self, ActionPick, Actions, Hover, Signature};
use crate::code::snippets_ui::SnippetAction;
use crate::code::tags::{self, Done, Then};
use crate::code::{self, CodeIntel, Outline, OutlineSymbol};
use crate::commands::{Command, Menu, Scope};
use crate::editor::code_edit::{DecoKind, Decoration};
use crate::editor::EditorOutput;

/// Files read to show previews or resolve tags (bigger ones are skipped).
const MAX_PREVIEW_FILE: u64 = 16 << 20;
/// Items kept from a tags file in the symbol picker.
const MAX_TAG_ITEMS: usize = 50_000;
/// Longest time looking up the lines of tags that only have a pattern.
const TAG_LINES_TIME: std::time::Duration = std::time::Duration::from_millis(150);

/// The last file read to look up tag lines, and when to stop doing it.
struct TagTexts {
    file: Option<(PathBuf, Option<String>)>,
    until: Instant,
}

impl Default for TagTexts {
    fn default() -> Self {
        TagTexts {
            file: None,
            until: Instant::now() + TAG_LINES_TIME,
        }
    }
}

fn cmd(
    id: &'static str,
    name: &'static str,
    category: Menu,
    run: fn(&mut MyEditApp, &Context),
) -> Command<MyEditApp> {
    Command::new(id, name, category, run)
}

fn has_path(a: &MyEditApp) -> Result<(), &'static str> {
    if a.tabs[a.active].doc.path().is_some() {
        Ok(())
    } else {
        Err("El documento no tiene nombre de archivo")
    }
}

/// Commands of code intelligence. Menus: Buscar group 40 (navigation),
/// Editar group 60 (submenu "Código"), Convertir group 50 (format), Ver
/// group 25 (panels), Herramientas group 30 (submenu "Código").
pub(super) fn register_code(r: &mut AppRegistry) {
    let ed = Scope::Editor;
    // --- Navigation (Buscar) ---
    r.add(
        cmd(
            "code.goto_definition",
            "Ir a la definición",
            Menu::Buscar,
            |a, _| a.code_goto_definition(),
        )
        .keys(&["F12"])
        .scope(ed)
        .menu(40),
    );
    r.add(
        cmd(
            "code.find_references",
            "Buscar referencias",
            Menu::Buscar,
            |a, _| a.code_references(),
        )
        .keys(&["Alt+Shift+F12"])
        .scope(ed)
        .menu(40),
    );
    r.add(
        cmd(
            "code.document_symbols",
            "Ir a un símbolo del documento…",
            Menu::Buscar,
            |a, _| a.code_document_symbols(),
        )
        .keys(&["Alt+Shift+O"])
        .menu(40),
    );
    r.add(
        cmd(
            "code.workspace_symbols",
            "Ir a un símbolo del área de trabajo…",
            Menu::Buscar,
            |a, _| a.code_workspace_symbols(),
        )
        .keys(&["Ctrl+T"])
        .menu(40),
    );
    r.add(
        cmd(
            "code.tag_jump",
            "Salto a etiqueta (archivo:línea bajo el cursor)",
            Menu::Buscar,
            |a, _| a.code_tag_jump(),
        )
        .keys(&["F10"])
        .scope(ed)
        .menu(40),
    );
    r.add(
        cmd(
            "code.next_problem",
            "Problema siguiente",
            Menu::Buscar,
            |a, _| a.code_step_problem(true),
        )
        .keys(&["Alt+F8"])
        .menu(40),
    );
    r.add(
        cmd(
            "code.prev_problem",
            "Problema anterior",
            Menu::Buscar,
            |a, _| a.code_step_problem(false),
        )
        .keys(&["Alt+Shift+F8"])
        .menu(40),
    );
    r.add(
        cmd(
            "code.next_location",
            "Ubicación siguiente (referencias)",
            Menu::Buscar,
            |a, _| a.code_step_location(true),
        )
        .enabled(|a| {
            if a.code.locations.is_some() {
                Ok(())
            } else {
                Err("No hay ninguna lista de ubicaciones")
            }
        }),
    );
    r.add(
        cmd(
            "code.prev_location",
            "Ubicación anterior (referencias)",
            Menu::Buscar,
            |a, _| a.code_step_location(false),
        )
        .enabled(|a| {
            if a.code.locations.is_some() {
                Ok(())
            } else {
                Err("No hay ninguna lista de ubicaciones")
            }
        }),
    );
    // --- Editing (Editar › Código) ---
    const SUB: &str = "Código";
    r.add(
        cmd(
            "code.complete",
            "Sugerencias de completado",
            Menu::Editar,
            |a, ctx| a.code_request_completion(ctx, true, None),
        )
        .keys(&["Ctrl+Space"])
        .scope(ed)
        .menu(60)
        .submenu(SUB),
    );
    r.add(
        cmd(
            "code.complete_word",
            "Completar palabra (documentos abiertos)",
            Menu::Editar,
            |a, ctx| a.code_complete_words(ctx),
        )
        .scope(ed)
        .menu(60)
        .submenu(SUB),
    );
    r.add(
        cmd(
            "code.signature_help",
            "Mostrar parámetros",
            Menu::Editar,
            |a, _| a.code_request_signature(true),
        )
        .keys(&["Ctrl+Shift+Space"])
        .scope(ed)
        .menu(60)
        .submenu(SUB),
    );
    r.add(
        cmd(
            "code.hover",
            "Información del símbolo",
            Menu::Editar,
            |a, _| a.code_request_hover_at_caret(),
        )
        .keys(&["Ctrl+Shift+I"])
        .scope(ed)
        .menu(60)
        .submenu(SUB),
    );
    r.add(
        cmd(
            "code.code_actions",
            "Acciones de código…",
            Menu::Editar,
            |a, _| a.code_request_actions(),
        )
        .keys(&["Ctrl+Period"])
        .scope(ed)
        .menu(60)
        .submenu(SUB),
    );
    r.add(
        cmd(
            "code.rename",
            "Cambiar el nombre del símbolo…",
            Menu::Editar,
            |a, _| a.code_start_rename(),
        )
        .keys(&["Shift+F6"])
        .scope(ed)
        .menu(60)
        .submenu(SUB),
    );
    r.add(
        cmd(
            "code.insert_snippet",
            "Insertar fragmento…",
            Menu::Editar,
            |a, _| {
                a.code.snippets_window.open = true;
            },
        )
        .menu(61)
        .submenu(SUB),
    );
    // --- Formatting (Convertir) ---
    r.add(
        cmd(
            "code.format_document",
            "Formatear documento",
            Menu::Convertir,
            |a, _| a.code_format(false),
        )
        .keys(&["Alt+Shift+F"])
        .scope(ed)
        .menu(50),
    );
    r.add(
        cmd(
            "code.format_selection",
            "Formatear selección",
            Menu::Convertir,
            |a, _| a.code_format(true),
        )
        .scope(ed)
        .enabled(|a| {
            if a.tabs[a.active].ed.selection().is_empty() {
                Err("No hay selección")
            } else {
                Ok(())
            }
        })
        .menu(50),
    );
    // --- Panels (Ver) ---
    r.add(
        cmd(
            "code.problems",
            "Problemas (diagnósticos)",
            Menu::Ver,
            |a, _| {
                a.code.problems_open = !a.code.problems_open;
            },
        )
        .keys(&["Alt+Shift+M"])
        .checked(|a| a.code.problems_open)
        .menu(25),
    );
    r.add(
        cmd(
            "code.locations",
            "Ubicaciones (referencias y símbolos)",
            Menu::Ver,
            |a, _| {
                if a.code.locations.take().is_none() {
                    a.set_message("No hay ninguna lista de ubicaciones");
                }
            },
        )
        .checked(|a| a.code.locations.is_some())
        .menu(25),
    );
    // --- Tools (Herramientas › Código) ---
    r.add(
        cmd(
            "code.snippets",
            "Fragmentos…",
            Menu::Herramientas,
            |a, _| {
                a.code.snippets_window.open = true;
            },
        )
        .menu(30)
        .submenu(SUB),
    );
    r.add(
        cmd(
            "code.servers",
            "Servidores de lenguaje…",
            Menu::Herramientas,
            |a, _| a.code.servers_open = true,
        )
        .menu(30)
        .submenu(SUB),
    );
    r.add(
        cmd(
            "code.toggle_lsp",
            "Usar servidores de lenguaje",
            Menu::Herramientas,
            |a, ctx| {
                let mut s = a.settings.codigo.clone();
                s.servidores_lenguaje = !s.servidores_lenguaje;
                a.code_set_settings(ctx, s);
            },
        )
        .checked(|a| a.settings.codigo.servidores_lenguaje)
        .menu(30)
        .submenu(SUB),
    );
    r.add(
        cmd(
            "code.restart_servers",
            "Reiniciar servidores de lenguaje",
            Menu::Herramientas,
            |a, _| {
                a.code.lsp.restart_all();
                a.code.outlines.clear();
                a.set_message("Servidores de lenguaje reiniciados");
            },
        )
        .menu(30)
        .submenu(SUB),
    );
    r.add(
        cmd(
            "code.generate_tags",
            "Generar archivo de etiquetas (ctags -R)",
            Menu::Herramientas,
            |a, _| a.code_generate_tags(),
        )
        .enabled(has_path)
        .menu(31)
        .submenu(SUB),
    );
}

/// Status bar: server state and diagnostics of the active tab (click:
/// problems panel).
pub(super) fn status_hint(code: &mut CodeIntel, ui: &mut Ui, tab: u64) {
    let diags = code.lsp.diagnostics_of(tab);
    if !diags.is_empty() {
        let e = diags
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count();
        let w = diags
            .iter()
            .filter(|d| d.severity == Severity::Warning)
            .count();
        let dark = ui.visuals().dark_mode;
        let r = ui
            .add(
                egui::Label::new(RichText::new(format!("✖ {e}  ⚠ {w}")).color(
                    panels::severity_color(
                        if e > 0 {
                            Severity::Error
                        } else {
                            Severity::Warning
                        },
                        dark,
                    ),
                ))
                .sense(egui::Sense::click()),
            )
            .on_hover_text("Problemas (Ctrl+Mayús+M)");
        if r.clicked() {
            code.problems_open = !code.problems_open;
        }
        ui.separator();
    }
    if let Some(s) = code.lsp.status_of(tab) {
        ui.add(egui::Label::new(RichText::new(s).small()).truncate())
            .on_hover_text(
                "Servidor de lenguaje (Herramientas › Código › Servidores de lenguaje…)",
            );
        ui.separator();
    }
    if let Some(s) = &code.session {
        if s.tab == tab {
            ui.label(RichText::new("Fragmento: Tab / Mayús+Tab").small());
            ui.separator();
        }
    }
}

/// `tabSize` / `insertSpaces` for formatting, guessed from the document.
fn format_options(doc: &Document) -> Value {
    let mut tabs = 0;
    let mut spaces = 0;
    let lines = doc.line_count().known.min(400);
    for l in 0..lines {
        if let Some(t) = doc.line_slice(l, 0, 8) {
            if t.starts_with('\t') {
                tabs += 1;
            } else if t.starts_with("  ") {
                spaces += 1;
            }
        }
    }
    json!({"tabSize": 4, "insertSpaces": spaces >= tabs, "trimTrailingWhitespace": true})
}

/// Text of line `line` (0-based) of a file on disk, for previews.
fn file_lines(path: &Path) -> Option<Vec<String>> {
    let m = std::fs::metadata(path).ok()?;
    if m.len() > MAX_PREVIEW_FILE {
        return None;
    }
    let b = std::fs::read(path).ok()?;
    Some(
        String::from_utf8_lossy(&b)
            .lines()
            .map(|l| l.chars().take(200).collect())
            .collect(),
    )
}

/// What [`MyEditApp::code_apply_workspace_edit`] did.
#[derive(Default)]
struct Applied {
    /// Edits applied now or queued for a loading document.
    edits: usize,
    /// Why parts were not applied.
    refused: Vec<String>,
}

impl Applied {
    fn message(&self, done: &str) -> String {
        if self.refused.is_empty() {
            done.to_string()
        } else {
            format!("{done}; no aplicado: {}", self.refused.join("; "))
        }
    }
}

/// `path` is inside the folder `root`. Both are resolved on disk; a path
/// that does not exist yet (a file an edit creates) is its nearest
/// existing folder, resolved, plus the rest, which may only hold plain
/// names (never `..`). False when either cannot be resolved.
fn inside(root: &Path, path: &Path) -> bool {
    use std::path::Component;
    let real = |p: &Path| -> Option<PathBuf> {
        if let Ok(c) = std::fs::canonicalize(p) {
            return Some(c);
        }
        let base = p.ancestors().skip(1).find_map(|a| {
            let c = std::fs::canonicalize(a).ok()?;
            Some((c, p.strip_prefix(a).ok()?))
        })?;
        let (dir, rest) = base;
        rest.components()
            .all(|c| matches!(c, Component::Normal(_)))
            .then(|| dir.join(rest))
    };
    let (Some(root), Some(path)) = (std::fs::canonicalize(root).ok(), real(path)) else {
        return false;
    };
    if cfg!(windows) {
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        lower(&path).starts_with(lower(&root))
    } else {
        path.starts_with(&root)
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

fn kind_label(k: u32) -> String {
    types::symbol_kind_name(k).to_string()
}

fn tag_kind(k: &str) -> &'static str {
    match k {
        "f" | "function" | "func" => "función",
        "m" | "method" | "member" => "método",
        "s" | "struct" => "estructura",
        "c" | "class" => "clase",
        "e" | "enum" | "enumerator" => "enumeración",
        "v" | "variable" | "var" => "variable",
        "t" | "typedef" | "type" => "tipo",
        "i" | "interface" | "trait" => "interfaz",
        "n" | "namespace" | "module" | "mod" => "módulo",
        "d" | "macro" | "define" => "macro",
        "C" | "constant" | "const" => "constante",
        "P" | "implementation" | "impl" => "implementación",
        "F" | "field" => "campo",
        _ => "etiqueta",
    }
}

impl MyEditApp {
    /// Applies new code settings (and saves them).
    pub(super) fn code_set_settings(&mut self, ctx: &Context, s: code::CodeSettings) {
        self.settings.codigo = s.clone();
        self.code.apply_settings(s);
        self.mark_settings(ctx.input(|i| i.time));
    }

    fn code_tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    // ------------------------------------------------------------------
    // Per-frame hooks
    // ------------------------------------------------------------------

    /// Start of the frame, before the shortcuts: servers, background work,
    /// and the keys owned by open popups / snippet sessions.
    pub(super) fn code_frame_start(&mut self, ctx: &Context, editor_focused: bool) {
        self.code.lsp.set_wake(ctx);
        let now = Instant::now();
        let mut msgs = Vec::new();
        for t in &self.tabs {
            self.code.lsp.track(t.id, &t.doc, now, &mut msgs);
        }
        let live: Vec<u64> = self.tabs.iter().map(|t| t.id).collect();
        self.code.lsp.retain_tabs(&live);
        self.code.words.retain(&live);
        self.code.outlines.retain(|k, _| live.contains(k));
        self.code.deco_state.retain(|k, _| live.contains(k));
        for o in self.code.lsp.poll() {
            self.code_outcome(o);
        }
        for d in self.code.tags.poll() {
            match d {
                Done::Ready(then) => self.code_tags_ready(then),
                Done::Message(m) => msgs.push(m),
            }
        }
        self.code_apply_pending();
        if self.code.tags.busy() || !self.code.lsp.progress.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        // Background word index of the active document.
        if self.code.settings.palabras {
            let t = &self.tabs[self.active];
            self.code.words.update(t.id, &t.doc);
        }
        self.code_refresh_outline(now);
        self.code_workspace_query(now);
        if let Some(m) = msgs.pop() {
            self.set_message(m);
        }
        // Popups own some keys while the editor has the focus.
        let blocked =
            self.dialog.is_some() || !self.errors.is_empty() || self.cmds.palette.is_some();
        if blocked || !editor_focused || self.code.modal_open() {
            return;
        }
        let tab_id = self.tabs[self.active].id;
        if let Some(a) = &mut self.code.actions {
            if a.tab == tab_id {
                if let Some(p) = a.handle_keys(ctx) {
                    self.code_pick_action(p);
                }
                return;
            }
        }
        if let Some(p) = &mut self.code.completion {
            if p.tab == tab_id {
                match p.handle_keys(ctx) {
                    Some(completion::Action::Accept(i)) => self.code_accept_completion(ctx, i),
                    Some(completion::Action::Close) => self.code_close_completion(true),
                    None => {}
                }
                return;
            }
        }
        if self.code.session.as_ref().is_some_and(|s| s.tab == tab_id) {
            let (fwd, back, esc) = ctx.input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::Tab),
                    i.consume_key(Modifiers::SHIFT, Key::Tab),
                    i.consume_key(Modifiers::NONE, Key::Escape),
                )
            });
            if esc {
                self.code.session = None;
            } else if fwd || back {
                let t = &mut self.tabs[self.active];
                if let Some(s) = &mut self.code.session {
                    if !s.step(&mut t.ed, &mut t.doc, fwd) {
                        self.code.session = None;
                    }
                }
            }
        }
        let popup_open =
            self.code.signature.is_some() || self.code.hover.as_ref().is_some_and(|h| h.sticky);
        if popup_open && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.code.signature = None;
            self.code.hover = None;
        }
        // Tab right after a snippet prefix inserts the snippet.
        if self.code.settings.tab_fragmentos && self.code.session.is_none() {
            let tab_pressed = ctx.input(|i| {
                i.events.iter().any(|e| {
                    matches!(e, Event::Key { key: Key::Tab, pressed: true, modifiers, .. } if modifiers.is_none())
                })
            });
            if tab_pressed && self.code_try_tab_snippet(ctx) {
                ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab));
            }
        }
    }

    /// Bottom panels (before the central editor panel).
    pub(super) fn code_panels(&mut self, ui: &mut Ui) {
        if self.code.problems_open {
            let rows = self.code_problem_rows();
            let mut sel = self.code.problems_sel;
            let jump = egui::Panel::bottom("code-problems")
                .resizable(true)
                .default_size(180.0)
                .min_size(70.0)
                .show(ui, |ui| panels::problems_ui(ui, &rows, &mut sel))
                .inner;
            self.code.problems_sel = sel;
            if let Some(t) = jump {
                self.code_jump(t);
            }
        }
        if let Some(mut l) = self.code.locations.take() {
            let (jump, close) = egui::Panel::bottom("code-locations")
                .resizable(true)
                .default_size(180.0)
                .min_size(70.0)
                .show(ui, |ui| l.ui(ui))
                .inner;
            if !close {
                self.code.locations = Some(l);
            }
            if let Some(t) = jump {
                self.code_jump(t);
            }
        }
    }

    /// After the editor: follow-ups of typing, popups, hover, decorations.
    pub(super) fn code_frame_end(&mut self, ctx: &Context, edited: bool) {
        let tab_id = self.tabs[self.active].id;
        // Snippet session follows the edits.
        if let Some(s) = &mut self.code.session {
            let t = &self.tabs[self.active];
            if s.tab != tab_id || !s.update(&t.doc, &t.ed) {
                self.code.session = None;
            }
        }
        if edited {
            self.code_after_edit(ctx);
        }
        // Popups only for the active tab.
        if self
            .code
            .completion
            .as_ref()
            .is_some_and(|p| p.tab != tab_id)
        {
            self.code.completion = None;
        }
        if self
            .code
            .signature
            .as_ref()
            .is_some_and(|p| p.tab != tab_id)
        {
            self.code.signature = None;
        }
        if self.code.actions.as_ref().is_some_and(|p| p.tab != tab_id) {
            self.code.actions = None;
        }
        let caret_rect = self.tabs[self.active].ed.caret_screen_rect();
        let font = self.settings.font_size;
        if let (Some(cr), Some(p)) = (caret_rect, &mut self.code.completion) {
            match p.show(ctx, cr, font) {
                Some(completion::Action::Accept(i)) => self.code_accept_completion(ctx, i),
                Some(completion::Action::Close) => self.code_close_completion(true),
                None => {}
            }
        }
        if let (Some(cr), Some(s)) = (caret_rect, &self.code.signature) {
            if self.code.completion.is_none() {
                popups::show_signature(ctx, s, cr, font);
            }
        }
        if let (Some(cr), Some(a)) = (caret_rect, &mut self.code.actions) {
            if let Some(p) = a.show(ctx, cr) {
                self.code_pick_action(p);
            }
        }
        self.code_hover_frame(ctx);
        if let Some(r) = &mut self.code.rename {
            match r.show(ctx, caret_rect) {
                panels::RenameOutcome::Ok(name) => {
                    let (tab, at) = (r.tab, r.at);
                    self.code.rename = None;
                    self.code_do_rename(tab, at, name);
                }
                panels::RenameOutcome::Cancel => {
                    self.code.rename = None;
                    self.focus_editor = true;
                }
                panels::RenameOutcome::None => {}
            }
        }
        if let Some(p) = &mut self.code.picker {
            match p.show(ctx) {
                PickOutcome::Pick(it) => {
                    self.code.picker = None;
                    let target = match &it.tag {
                        Some(t) => self.code_tag_target(t, &mut TagTexts::default()),
                        None => Some(it.target),
                    };
                    match target {
                        Some(t) => self.code_jump(t),
                        None => {
                            self.focus_editor = true;
                            self.set_message(format!("«{}» ya no está en su archivo", it.label));
                        }
                    }
                }
                PickOutcome::Close => {
                    self.code.picker = None;
                    self.focus_editor = true;
                }
                PickOutcome::None => {}
            }
        }
        let lang = code::language_of(&self.tabs[self.active].doc);
        if let Some(SnippetAction::Insert(def)) =
            self.code
                .snippets_window
                .show(ctx, &mut self.code.snippets, lang)
        {
            let t = &self.tabs[self.active];
            let (carets, _) = t.ed.selection_ranges();
            let ranges: Vec<std::ops::Range<u64>> = carets
                .iter()
                .map(|r| r.start.min(r.end)..r.start.max(r.end))
                .collect();
            self.code_insert_snippet(ctx, &ranges, &def.body, Vec::new());
            self.focus_editor = true;
        }
        if self.code.servers_open {
            self.code_servers_window(ctx);
        }
        self.code_decorations();
    }

    // ------------------------------------------------------------------
    // Server outcomes
    // ------------------------------------------------------------------

    fn code_outcome(&mut self, o: Outcome) {
        match o {
            Outcome::Message(m) => self.set_message(m),
            Outcome::Diagnostics => {}
            Outcome::ApplyEdit {
                server,
                id,
                label,
                edit,
            } => {
                let enc = self.code.lsp.servers[server].client.caps.encoding;
                let root = self.code.lsp.servers[server].client.root.clone();
                let r = self.code_apply_workspace_edit(&edit, enc, &root);
                // `applied` only when every edit was: the server must not
                // assume refused ones happened.
                let why = (!r.refused.is_empty()).then(|| r.refused.join("; "));
                self.code
                    .lsp
                    .answer_apply_edit(server, id, why.is_none(), why.clone());
                match (label, why) {
                    (_, Some(w)) => self.set_message(format!(
                        "Cambios del servidor de lenguaje no aplicados: {w}"
                    )),
                    (Some(l), None) => self.set_message(format!("{l}: {} cambios", r.edits)),
                    (None, None) => {}
                }
            }
            Outcome::Response {
                pending,
                server,
                result,
            } => {
                let enc = self.code.lsp.servers[server].client.caps.encoding;
                match result {
                    Ok(v) => self.code_response(pending, server, enc, v),
                    Err(e) => {
                        if matches!(pending, Pending::Completion { .. }) {
                            if let Some(p) = &mut self.code.completion {
                                p.waiting = false;
                            }
                        }
                        // Cancelled / content-modified answers are routine.
                        if !e.contains("cancel") && !e.contains("modified") {
                            self.set_message(format!("Servidor de lenguaje: {e}"));
                        }
                    }
                }
            }
        }
    }

    fn code_response(&mut self, pending: Pending, server: usize, enc: PositionEncoding, v: Value) {
        match pending {
            Pending::Hover { tab, at } => {
                let text = v
                    .get("contents")
                    .map(types::markup_text)
                    .unwrap_or_default();
                let Some(i) = self.code_tab_index(tab) else {
                    return;
                };
                if text.trim().is_empty() {
                    if self.code.hover.as_ref().is_some_and(|h| h.sticky) {
                        self.code.hover = None;
                        self.set_message("Sin información para este símbolo");
                    }
                    return;
                }
                let t = &self.tabs[i];
                let range = v
                    .get("range")
                    .and_then(myedit_lsp::LspRange::from_json)
                    .map(|r| clsp::range_offsets(&t.doc, r, enc))
                    .unwrap_or_else(|| crate::text::word_at(&t.doc, at));
                let sticky = self
                    .code
                    .hover
                    .as_ref()
                    .is_some_and(|h| h.sticky && h.range == (at..at));
                let pos = if sticky {
                    t.ed.caret_screen_rect().map(|r| r.left_top())
                } else {
                    t.ed.hovered_offset().map(|(_, p)| p)
                };
                let Some(at_pos) = pos else { return };
                self.code.hover = Some(Hover {
                    tab,
                    text,
                    at: at_pos - egui::vec2(0.0, 4.0),
                    range,
                    sticky,
                    rect: None,
                });
            }
            Pending::Definition { tab } => {
                let locs = types::parse_locations(&v);
                if locs.is_empty() {
                    if !self.code_definition_from_tags(tab) {
                        self.set_message("No se encontró la definición");
                    }
                    return;
                }
                let items = self.code_loc_items(&locs, enc);
                self.code_show_locations("Definiciones", items);
            }
            Pending::References { .. } => {
                let locs = types::parse_locations(&v);
                if locs.is_empty() {
                    self.set_message("No hay referencias");
                    return;
                }
                let items = self.code_loc_items(&locs, enc);
                let n = items.len();
                self.code.locations = Some(Locations {
                    title: "Referencias".into(),
                    items,
                    sel: 0,
                });
                self.set_message(format!("{n} referencias"));
            }
            Pending::Symbols {
                tab,
                version,
                picker,
            } => {
                let syms = types::parse_symbols(&v);
                let Some(i) = self.code_tab_index(tab) else {
                    return;
                };
                let t = &self.tabs[i];
                let path = t.doc.path().map(Path::to_path_buf).unwrap_or_default();
                if t.doc.version() == version {
                    let symbols = syms
                        .iter()
                        .map(|s| OutlineSymbol {
                            name: s.name.clone(),
                            kind: types::symbol_kind_name(s.kind),
                            detail: s.detail.clone(),
                            depth: s.depth,
                            range: clsp::range_offsets(&t.doc, s.range, enc),
                            selection: clsp::range_offsets(&t.doc, s.selection, enc),
                        })
                        .collect();
                    self.code.outlines.insert(
                        tab,
                        Outline {
                            version,
                            symbols,
                            from_ctags: false,
                        },
                    );
                }
                if picker {
                    if let Some(p) = &mut self.code.picker {
                        p.set_items(
                            syms.iter()
                                .map(|s| PickItem {
                                    label: s.name.clone(),
                                    detail: s.detail.clone().unwrap_or_default(),
                                    kind: kind_label(s.kind),
                                    depth: s.depth,
                                    target: Target {
                                        path: path.clone(),
                                        pos: s.selection.start,
                                        end: Some(s.selection.end),
                                        enc,
                                    },
                                    tag: None,
                                })
                                .collect(),
                        );
                    }
                }
            }
            Pending::WorkspaceSymbols { query } => {
                let syms = types::parse_symbols(&v);
                if let Some(p) = &mut self.code.picker {
                    if p.remote && p.query.trim() == query {
                        p.set_items(
                            syms.iter()
                                .filter_map(|s| {
                                    let path = myedit_lsp::uri::to_path(s.uri.as_deref()?)?;
                                    Some(PickItem {
                                        detail: format!(
                                            "{}{}",
                                            s.container
                                                .as_deref()
                                                .map(|c| format!("{c} · "))
                                                .unwrap_or_default(),
                                            panels::file_label(&path)
                                        ),
                                        label: s.name.clone(),
                                        kind: kind_label(s.kind),
                                        depth: 0,
                                        target: Target {
                                            path,
                                            pos: s.selection.start,
                                            end: Some(s.selection.end),
                                            enc,
                                        },
                                        tag: None,
                                    })
                                })
                                .collect(),
                        );
                    }
                }
            }
            Pending::Completion { tab, anchor, .. } => {
                let Some(i) = self.code_tab_index(tab) else {
                    return;
                };
                let Some(p) = &mut self.code.completion else {
                    return;
                };
                if p.tab != tab || p.start != anchor {
                    return;
                }
                let (list, incomplete) = types::parse_completion(&v);
                let t = &self.tabs[i];
                let items: Vec<Item> = list
                    .into_iter()
                    .take(2000)
                    .map(|c| Item {
                        kind: types::completion_kind_name(c.kind).to_string(),
                        detail: c.detail,
                        documentation: c.documentation,
                        filter: c.filter_text,
                        sort: c.sort_text,
                        insert: c.insert_text,
                        snippet: c.is_snippet,
                        replace_start: c.edit_range.map(|r| clsp::offset(&t.doc, r.start, enc)),
                        additional: c
                            .additional_edits
                            .iter()
                            .map(|e| {
                                (
                                    clsp::range_offsets(&t.doc, e.range, enc),
                                    e.new_text.clone(),
                                )
                            })
                            .collect(),
                        source: Source::Lsp,
                        preselect: c.preselect,
                        label: c.label,
                    })
                    .collect();
                p.set_items(Source::Lsp, items);
                p.incomplete = incomplete;
                p.waiting = false;
                let caret = t.ed.caret();
                let prefix = t.doc.text(p.start..caret.max(p.start)).into_owned();
                p.refilter(&prefix);
                if p.shown.is_empty() {
                    self.code.completion = None;
                }
            }
            Pending::Signature { tab } => match types::parse_signature_help(&v) {
                Some(help) => self.code.signature = Some(Signature { tab, help }),
                None => self.code.signature = None,
            },
            Pending::Format { tab, version } => {
                let Some(i) = self.code_tab_index(tab) else {
                    return;
                };
                let edits = types::parse_text_edits(&v);
                let t = &mut self.tabs[i];
                if t.doc.version() != version {
                    self.set_message(
                        "El documento cambió mientras se formateaba; vuelve a intentarlo",
                    );
                    return;
                }
                if edits.is_empty() {
                    self.set_message("El documento ya tiene el formato correcto");
                    return;
                }
                let n = edits.len();
                let e: Vec<(std::ops::Range<u64>, String)> = edits
                    .iter()
                    .map(|e| {
                        (
                            clsp::range_offsets(&t.doc, e.range, enc),
                            e.new_text.clone(),
                        )
                    })
                    .collect();
                let mut out = EditorOutput::default();
                t.ed.apply_code_edits(&mut t.doc, e, None, &mut out);
                if out.edited {
                    out.message
                        .get_or_insert(format!("Formato aplicado ({n} cambios)"));
                }
                self.editor_output(out);
            }
            Pending::Rename { .. } => {
                let we = WorkspaceEdit::parse(&v);
                let files = we.changes.len();
                let root = self.code.lsp.servers[server].client.root.clone();
                let r = self.code_apply_workspace_edit(&we, enc, &root);
                self.set_message(r.message(&format!(
                    "Nombre cambiado: {} cambios en {files} archivos",
                    r.edits
                )));
            }
            Pending::CodeActions { tab } => {
                let list = types::parse_code_actions(&v);
                if list.is_empty() {
                    self.set_message("No hay acciones de código aquí");
                    return;
                }
                let sel = list.iter().position(|a| a.preferred).unwrap_or(0);
                self.code.actions = Some(Actions {
                    tab,
                    server,
                    list,
                    sel,
                });
            }
            Pending::Execute => {}
        }
    }

    // ------------------------------------------------------------------
    // Jumps and workspace edits
    // ------------------------------------------------------------------

    /// Opens `t.path` (or activates its tab) and moves the caret there.
    pub(super) fn code_jump(&mut self, t: Target) {
        let path = std::fs::canonicalize(&t.path)
            .map(|p| super::simplify_unc(&p))
            .unwrap_or(t.path.clone());
        let found = self
            .tabs
            .iter()
            .position(|x| x.doc.path().is_some_and(|p| same_path(p, &path)));
        match found {
            Some(i) => {
                if i != self.active {
                    self.active = i;
                    self.on_tab_switch();
                }
            }
            None => {
                if !path.is_file() {
                    self.set_message(format!("No existe «{}»", path.display()));
                    return;
                }
                self.open_path(path.clone());
            }
        }
        let Some(i) = self
            .tabs
            .iter()
            .position(|x| x.doc.path().is_some_and(|p| same_path(p, &path)))
        else {
            return;
        };
        self.active = i;
        self.focus_editor = true;
        let id = self.tabs[i].id;
        if matches!(self.tabs[i].doc.load_state(), LoadState::Ready) {
            self.code_place(i, &t);
        } else {
            self.code.pending_jump = Some((id, t));
        }
    }

    fn code_place(&mut self, i: usize, t: &Target) {
        let tab = &mut self.tabs[i];
        let a = clsp::offset(&tab.doc, t.pos, t.enc);
        match t.end {
            Some(e) if e != t.pos => {
                let b = clsp::offset(&tab.doc, e, t.enc);
                tab.ed.select(&mut tab.doc, a..b);
            }
            _ => tab.ed.set_caret(&mut tab.doc, a, false),
        }
    }

    fn code_apply_pending(&mut self) {
        if let Some((id, t)) = self.code.pending_jump.clone() {
            match self.code_tab_index(id) {
                Some(i) => {
                    if matches!(self.tabs[i].doc.load_state(), LoadState::Ready) {
                        self.code.pending_jump = None;
                        if i == self.active {
                            self.code_place(i, &t);
                        }
                    }
                }
                None => self.code.pending_jump = None,
            }
        }
        if self.code.pending_edits.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.code.pending_edits);
        for (path, edits, enc) in pending {
            let idx = self
                .tabs
                .iter()
                .position(|x| x.doc.path().is_some_and(|p| same_path(p, &path)));
            match idx {
                Some(i) if matches!(self.tabs[i].doc.load_state(), LoadState::Ready) => {
                    self.code_edit_tab(i, &edits, enc);
                }
                Some(_) => self.code.pending_edits.push((path, edits, enc)),
                None => {}
            }
        }
    }

    /// Applies LSP text edits to tab `i` (one undo step).
    fn code_edit_tab(&mut self, i: usize, edits: &[TextEdit], enc: PositionEncoding) -> usize {
        let replacing = self
            .replace_job
            .as_ref()
            .is_some_and(|j| j.tab == self.tabs[i].id);
        if let Some(r) = self.tabs[i].lock_reason(replacing) {
            self.set_message(r);
            return 0;
        }
        let t = &mut self.tabs[i];
        let e: Vec<(std::ops::Range<u64>, String)> = edits
            .iter()
            .map(|e| {
                (
                    clsp::range_offsets(&t.doc, e.range, enc),
                    e.new_text.clone(),
                )
            })
            .collect();
        let n = e.len();
        let mut out = EditorOutput::default();
        if !t.ed.apply_code_edits(&mut t.doc, e, None, &mut out) {
            if let Some(m) = out.message.take() {
                self.set_message(m);
            }
            return 0;
        }
        out.message = None;
        if i == self.active {
            self.editor_output(out);
        } else {
            self.tabs[i].mark_results_stale();
        }
        n
    }

    /// Applies a workspace edit: open documents right away; others inside
    /// the server's workspace `root` are opened in new tabs (left unsaved)
    /// and edited once loaded. Files outside it are never opened, and
    /// edits a tab refuses (read-only, narrowed...) are reported.
    fn code_apply_workspace_edit(
        &mut self,
        we: &WorkspaceEdit,
        enc: PositionEncoding,
        root: &Path,
    ) -> Applied {
        let active_id = self.tabs[self.active].id;
        let mut r = Applied::default();
        for (uri, edits) in &we.changes {
            let Some(path) = myedit_lsp::uri::to_path(uri) else {
                r.refused.push(format!("dirección no válida «{uri}»"));
                continue;
            };
            let idx = self
                .tabs
                .iter()
                .position(|x| x.doc.path().is_some_and(|p| same_path(p, &path)));
            let idx = match idx {
                Some(i) => Some(i),
                None if !inside(root, &path) => {
                    r.refused.push(format!(
                        "«{}» está fuera del área de trabajo ({})",
                        path.display(),
                        root.display()
                    ));
                    continue;
                }
                None => {
                    self.open_path(path.clone());
                    self.tabs
                        .iter()
                        .position(|x| x.doc.path().is_some_and(|p| same_path(p, &path)))
                }
            };
            let Some(i) = idx else {
                r.refused
                    .push(format!("no se pudo abrir «{}»", path.display()));
                continue;
            };
            if matches!(self.tabs[i].doc.load_state(), LoadState::Ready) {
                let n = self.code_edit_tab(i, edits, enc);
                if n == 0 && !edits.is_empty() {
                    let why = self.tabs[i]
                        .lock_reason(false)
                        .map_or_else(|| "cambios rechazados".to_string(), str::to_string);
                    r.refused.push(format!("«{}»: {why}", self.tabs[i].title()));
                }
                r.edits += n;
            } else {
                r.edits += edits.len();
                self.code.pending_edits.push((path, edits.clone(), enc));
            }
        }
        if let Some(i) = self.code_tab_index(active_id) {
            self.active = i;
        }
        if we.skipped > 0 {
            r.refused.push(format!(
                "{} operaciones de archivo (crear, renombrar, borrar) no se han aplicado",
                we.skipped
            ));
        }
        r
    }

    fn code_loc_items(&self, locs: &[types::Location], enc: PositionEncoding) -> Vec<LocItem> {
        let mut cache: Vec<(PathBuf, Option<Vec<String>>)> = Vec::new();
        let mut out = Vec::new();
        for l in locs {
            let Some(path) = myedit_lsp::uri::to_path(&l.uri) else {
                continue;
            };
            let line = l.range.start.line as u64;
            let open = self
                .tabs
                .iter()
                .find(|t| t.doc.path().is_some_and(|p| same_path(p, &path)));
            let preview = match open {
                Some(t) => t
                    .doc
                    .line_slice(line, 0, 400)
                    .map(|s| s.chars().take(200).collect())
                    .unwrap_or_default(),
                None => {
                    if !cache.iter().any(|c| c.0 == path) {
                        cache.push((path.clone(), file_lines(&path)));
                    }
                    cache
                        .iter()
                        .find(|c| c.0 == path)
                        .and_then(|c| c.1.as_ref())
                        .and_then(|v| v.get(line as usize).cloned())
                        .unwrap_or_default()
                }
            };
            out.push(LocItem {
                target: Target {
                    path,
                    pos: l.range.start,
                    end: Some(l.range.end),
                    enc,
                },
                label: None,
                preview,
            });
        }
        out
    }

    /// One location: jump; several: the locations panel (and jump to the
    /// first).
    fn code_show_locations(&mut self, title: &str, items: Vec<LocItem>) {
        match items.len() {
            0 => {}
            1 => {
                let t = items[0].target.clone();
                self.code_jump(t);
            }
            n => {
                self.code.locations = Some(Locations {
                    title: title.to_string(),
                    items,
                    sel: 0,
                });
                self.set_message(format!("{n} resultados: elige uno en el panel «{title}»"));
            }
        }
    }

    fn code_step_location(&mut self, forward: bool) {
        if let Some(t) = self.code.locations.as_mut().and_then(|l| l.step(forward)) {
            self.code_jump(t);
        }
    }

    // ------------------------------------------------------------------
    // Navigation commands
    // ------------------------------------------------------------------

    fn code_word_at_caret(&self) -> Option<(String, std::ops::Range<u64>)> {
        let t = &self.tabs[self.active];
        let c = t.ed.caret();
        let r = crate::text::word_at(&t.doc, c);
        let w = t.doc.text(r.clone()).into_owned();
        (!w.is_empty() && w.chars().all(completion::is_word_char)).then_some((w, r))
    }

    fn code_goto_definition(&mut self) {
        let t = &self.tabs[self.active];
        let (id, caret) = (t.id, t.ed.caret());
        if self.code.lsp.supports(id, "definitionProvider") {
            let params = self.code.lsp.tdp(id, &t.doc, caret);
            let r = self.code.lsp.request(
                id,
                &t.doc,
                "definitionProvider",
                "textDocument/definition",
                params,
                Pending::Definition { tab: id },
            );
            if let Err(e) = r {
                self.set_message(e);
            }
            return;
        }
        if !self.code_definition_from_tags(id) {
            let why = if self.code.lsp.has_server(id) {
                "El servidor de lenguaje aún no está listo"
            } else {
                "Sin servidor de lenguaje ni etiquetas (archivo «tags» o «ctags» en el PATH) para este documento"
            };
            self.set_message(why);
        }
    }

    /// ctags fallback for "go to definition". False when there are no tags.
    fn code_definition_from_tags(&mut self, tab: u64) -> bool {
        let Some((word, _)) = self.code_word_at_caret() else {
            self.set_message("No hay ningún identificador bajo el cursor");
            return true;
        };
        let Some(path) = self.tabs[self.active].doc.path().map(Path::to_path_buf) else {
            return false;
        };
        let then = Then::Definition {
            tab,
            word: word.clone(),
        };
        let all = match self.code.tags.project_tags(&path, Some(then.clone())) {
            Ok(v) => v,
            Err(true) => {
                self.set_message("Cargando el archivo de etiquetas…");
                return true;
            }
            Err(false) => match self.code.tags.file_tags(&path, Some(then)) {
                Some(v) => v,
                None => {
                    if self.code.tags.ctags_exe().is_some() {
                        self.set_message("Ejecutando ctags…");
                        return true;
                    }
                    return false;
                }
            },
        };
        let found = tags::matching(&all, &word, Some(&path));
        if found.is_empty() {
            self.set_message(format!("«{word}» no está en las etiquetas"));
            return true;
        }
        let mut texts = TagTexts::default();
        let items: Vec<LocItem> = found
            .iter()
            .filter_map(|t| {
                let target = self.code_tag_target(t, &mut texts)?;
                Some(LocItem {
                    label: Some(format!("{} ({})", t.name, tag_kind(&t.kind))),
                    preview: String::new(),
                    target,
                })
            })
            .collect();
        self.code_show_locations("Definiciones (etiquetas)", items);
        true
    }

    fn code_tag_target(&self, t: &myedit_lsp::ctags::Tag, texts: &mut TagTexts) -> Option<Target> {
        let line = match t.line {
            Some(n) => n,
            None if texts.file.is_some() && Instant::now() > texts.until => return None,
            None if texts.file.as_ref().is_some_and(|f| f.0 == t.file) => {
                myedit_lsp::ctags::resolve_line(t, texts.file.as_ref()?.1.as_deref()?)?
            }
            None => {
                let open = self
                    .tabs
                    .iter()
                    .find(|x| x.doc.path().is_some_and(|p| same_path(p, &t.file)));
                let text = match open {
                    Some(x) if x.doc.byte_len() <= MAX_PREVIEW_FILE => {
                        Some(x.doc.text(0..x.doc.byte_len()).into_owned())
                    }
                    _ => file_lines(&t.file).map(|l| l.join("\n")),
                };
                let (_, text) = texts.file.insert((t.file.clone(), text));
                myedit_lsp::ctags::resolve_line(t, text.as_deref()?)?
            }
        };
        Some(Target {
            path: t.file.clone(),
            pos: Position::new(line.saturating_sub(1) as u32, 0),
            end: None,
            enc: PositionEncoding::Utf8,
        })
    }

    fn code_tags_ready(&mut self, then: Then) {
        match then {
            Then::Definition { tab, .. } => {
                if self.tabs[self.active].id == tab {
                    self.code_definition_from_tags(tab);
                }
            }
            Then::Picker => {
                if self.code.picker.is_some() {
                    self.code_fill_tag_picker();
                }
            }
            Then::Outline { tab } => {
                if self.code.picker.is_some() && self.tabs[self.active].id == tab {
                    self.code_fill_tag_picker();
                }
            }
        }
    }

    fn code_references(&mut self) {
        let t = &self.tabs[self.active];
        let (id, caret) = (t.id, t.ed.caret());
        let mut params = self.code.lsp.tdp(id, &t.doc, caret);
        params["context"] = json!({"includeDeclaration": true});
        let r = self.code.lsp.request(
            id,
            &t.doc,
            "referencesProvider",
            "textDocument/references",
            params,
            Pending::References { tab: id },
        );
        if let Err(e) = r {
            self.set_message(e);
        }
    }

    fn code_document_symbols(&mut self) {
        let t = &self.tabs[self.active];
        let id = t.id;
        if self.code.lsp.supports(id, "documentSymbolProvider") {
            let params = json!({"textDocument": {"uri": self.code.lsp.uri_of_tab(id)}});
            let version = t.doc.version();
            let mut p = Picker::new("Símbolos del documento", false);
            // Show what we already have while the fresh list arrives.
            if let Some(o) = self.code.outlines.get(&id) {
                let path = t.doc.path().map(Path::to_path_buf).unwrap_or_default();
                let enc = PositionEncoding::Utf8;
                p.set_items(
                    o.symbols
                        .iter()
                        .map(|s| PickItem {
                            label: s.name.clone(),
                            detail: s.detail.clone().unwrap_or_default(),
                            kind: s.kind.to_string(),
                            depth: s.depth,
                            target: Target {
                                path: path.clone(),
                                pos: clsp::position(&t.doc, s.selection.start, enc),
                                end: Some(clsp::position(&t.doc, s.selection.end, enc)),
                                enc,
                            },
                            tag: None,
                        })
                        .collect(),
                );
            }
            p.waiting = true;
            let r = self.code.lsp.request(
                id,
                &t.doc,
                "documentSymbolProvider",
                "textDocument/documentSymbol",
                params,
                Pending::Symbols {
                    tab: id,
                    version,
                    picker: true,
                },
            );
            match r {
                Ok(()) => self.code.picker = Some(p),
                Err(e) => self.set_message(e),
            }
            return;
        }
        if t.doc.path().is_none() {
            self.set_message("El documento no tiene nombre de archivo");
            return;
        }
        self.code.picker = Some(Picker::new("Símbolos del documento (etiquetas)", false));
        self.code_fill_tag_picker();
    }

    /// Fills the (local) picker with the tags of the current file.
    fn code_fill_tag_picker(&mut self) {
        let t = &self.tabs[self.active];
        let id = t.id;
        let Some(path) = t.doc.path().map(Path::to_path_buf) else {
            return;
        };
        let doc_only = self
            .code
            .picker
            .as_ref()
            .is_some_and(|p| p.title.starts_with("Símbolos del documento"));
        let mut tags_list = match self.code.tags.project_tags(&path, Some(Then::Picker)) {
            Ok(v) => Some(v),
            Err(true) => {
                if let Some(p) = &mut self.code.picker {
                    p.waiting = true;
                }
                return;
            }
            Err(false) => None,
        };
        if doc_only && (tags_list.is_none() || t.doc.is_dirty()) {
            tags_list = self
                .code
                .tags
                .file_tags(&path, Some(Then::Outline { tab: id }));
            if tags_list.is_none() {
                if self.code.tags.ctags_exe().is_some() {
                    if let Some(p) = &mut self.code.picker {
                        p.waiting = true;
                    }
                } else {
                    self.code.picker = None;
                    self.set_message("Sin servidor de lenguaje ni etiquetas (archivo «tags» o «ctags» en el PATH)");
                }
                return;
            }
        }
        let Some(all) = tags_list else {
            self.code.picker = None;
            self.set_message(
                "Sin servidor de lenguaje ni etiquetas (archivo «tags» o «ctags» en el PATH)",
            );
            return;
        };
        let items: Vec<PickItem> = all
            .iter()
            .filter(|tg| !doc_only || same_path(&tg.file, &path))
            .take(MAX_TAG_ITEMS)
            .map(|tg| PickItem {
                label: tg.name.clone(),
                detail: if doc_only {
                    tg.scope.clone().unwrap_or_default()
                } else {
                    panels::file_label(&tg.file)
                },
                kind: tag_kind(&tg.kind).to_string(),
                depth: 0,
                target: Target {
                    path: tg.file.clone(),
                    pos: Position::new(tg.line.unwrap_or(1).saturating_sub(1) as u32, 0),
                    end: None,
                    enc: PositionEncoding::Utf8,
                },
                tag: tg.line.is_none().then(|| Box::new(tg.clone())),
            })
            .collect();
        // Outline from ctags, when the server gives none.
        if doc_only && !t.doc.is_dirty() && !self.code.lsp.supports(id, "documentSymbolProvider") {
            let doc = &self.tabs[self.active].doc;
            let mut texts = TagTexts::default();
            let symbols = items
                .iter()
                .filter_map(|it| {
                    let pos = match &it.tag {
                        Some(t) => self.code_tag_target(t, &mut texts)?.pos,
                        None => it.target.pos,
                    };
                    let a = clsp::offset(doc, pos, PositionEncoding::Utf8);
                    let line_end = doc.line_range(pos.line as u64).map_or(a, |r| r.end);
                    Some(OutlineSymbol {
                        name: it.label.clone(),
                        kind: tag_kind_static(&it.kind),
                        detail: None,
                        depth: 0,
                        range: a..line_end,
                        selection: a..line_end,
                    })
                })
                .collect();
            self.code.outlines.insert(
                id,
                Outline {
                    version: doc.version(),
                    symbols,
                    from_ctags: true,
                },
            );
        }
        if let Some(p) = &mut self.code.picker {
            p.set_items(items);
        }
    }

    fn code_workspace_symbols(&mut self) {
        let t = &self.tabs[self.active];
        let id = t.id;
        let server = if self.code.lsp.supports(id, "workspaceSymbolProvider") {
            self.code.lsp.server_of(id)
        } else {
            self.code.lsp.servers.iter().position(|s| {
                s.client.state == myedit_lsp::State::Ready
                    && s.client.caps.has("workspaceSymbolProvider")
            })
        };
        if server.is_some() {
            let mut p = Picker::new("Símbolos del área de trabajo", true);
            p.changed_at = Some(Instant::now());
            self.code.picker = Some(p);
            return;
        }
        if t.doc.path().is_none() {
            self.set_message("Sin servidor de lenguaje ni etiquetas para buscar símbolos");
            return;
        }
        self.code.picker = Some(Picker::new("Símbolos (etiquetas del proyecto)", false));
        self.code_fill_tag_picker();
    }

    /// Workspace symbol queries as the user types (debounced).
    fn code_workspace_query(&mut self, now: Instant) {
        let Some(p) = &mut self.code.picker else {
            return;
        };
        if !p.remote {
            return;
        }
        let Some(at) = p.changed_at else { return };
        if now.duration_since(at).as_millis() < 250 {
            return;
        }
        p.changed_at = None;
        let q = p.query.trim().to_string();
        p.waiting = true;
        let id = self.tabs[self.active].id;
        let server = self
            .code
            .lsp
            .server_of(id)
            .filter(|_| self.code.lsp.supports(id, "workspaceSymbolProvider"))
            .or_else(|| {
                self.code.lsp.servers.iter().position(|s| {
                    s.client.state == myedit_lsp::State::Ready
                        && s.client.caps.has("workspaceSymbolProvider")
                })
            });
        match server {
            Some(s) => self.code.lsp.send(
                s,
                "workspace/symbol",
                json!({"query": q}),
                Pending::WorkspaceSymbols { query: q },
            ),
            None => {
                if let Some(p) = &mut self.code.picker {
                    p.waiting = false;
                }
            }
        }
    }

    fn code_tag_jump(&mut self) {
        let caret = self.tabs[self.active].ed.caret();
        self.code_tag_jump_at(caret);
    }

    /// Tag Jump from byte `caret` of the active document (also Ctrl+click
    /// on a Tag Link, links.rs).
    pub(super) fn code_tag_jump_at(&mut self, caret: u64) {
        let t = &self.tabs[self.active];
        let Some(line) = t.doc.line_of_offset(caret) else {
            return;
        };
        // A window of the line around the caret (not its first 64 KiB), so
        // a reference far into a long line is found too.
        let Some(lr) = t.doc.line_range(line) else {
            return;
        };
        const WINDOW: u64 = 32 << 10;
        let start = t
            .doc
            .floor_char_boundary(lr.start.max(caret.saturating_sub(WINDOW)));
        let end = t.doc.floor_char_boundary(lr.end.min(caret + WINDOW));
        let text = t.doc.text(start..end.max(start)).into_owned();
        let col = (caret.saturating_sub(start) as usize).min(text.len());
        let refs = myedit_lsp::tagjump::find_refs(&text, col);
        if refs.is_empty() {
            self.set_message("No hay ninguna referencia «archivo:línea» en esta línea");
            return;
        }
        let mut bases: Vec<PathBuf> = Vec::new();
        if let Some(d) = t.doc.path().and_then(Path::parent) {
            bases.push(d.to_path_buf());
        }
        for s in &self.code.lsp.servers {
            bases.push(s.client.root.clone());
        }
        if let Ok(d) = std::env::current_dir() {
            bases.push(d);
        }
        for r in &refs {
            let p = PathBuf::from(&r.path);
            // Looking for a file on a server named in the text would already
            // contact it (unless the document comes from that same share).
            if bases
                .iter()
                .all(|b| myedit_lsp::remote::leaves_share(&p, b))
                && myedit_lsp::remote::is_remote(&p)
            {
                continue;
            }
            let mut cands: Vec<PathBuf> = if p.is_absolute() {
                vec![p.clone()]
            } else {
                bases.iter().map(|b| b.join(&p)).collect()
            };
            // An open document with that file name.
            if let Some(x) = self.tabs.iter().find_map(|x| {
                x.doc
                    .path()
                    .filter(|q| q.ends_with(&p) && !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
            }) {
                cands.push(x);
            }
            if let Some(found) = cands.into_iter().find(|c| c.is_file()) {
                let col = r.col.map_or(0, |c| c.saturating_sub(1) as u32);
                self.code_jump(Target {
                    path: found,
                    pos: Position::new(r.line.saturating_sub(1) as u32, col),
                    end: None,
                    enc: PositionEncoding::Utf32,
                });
                return;
            }
        }
        self.set_message(format!("No se encontró el archivo «{}»", refs[0].path));
    }

    pub(super) fn code_problem_rows(&self) -> Vec<panels::ProblemRow> {
        let mut rows = Vec::new();
        for (uri, list) in &self.code.lsp.diagnostics {
            let Some(path) = myedit_lsp::uri::to_path(uri) else {
                continue;
            };
            let enc = self.code.lsp.diag_enc.get(uri).copied().unwrap_or_default();
            for d in list {
                rows.push(panels::ProblemRow {
                    target: Target {
                        path: path.clone(),
                        pos: d.range.start,
                        end: Some(d.range.end),
                        enc,
                    },
                    severity: d.severity,
                    message: d.message.clone(),
                    source: d.source.clone().unwrap_or_default(),
                });
            }
        }
        rows.sort_by(|a, b| {
            a.severity
                .cmp(&b.severity)
                .then(a.target.path.cmp(&b.target.path))
                .then(a.target.pos.cmp(&b.target.pos))
        });
        rows
    }

    fn code_step_problem(&mut self, forward: bool) {
        let t = &mut self.tabs[self.active];
        let enc = self
            .code
            .lsp
            .uri_of_tab(t.id)
            .and_then(|u| self.code.lsp.diag_enc.get(u).copied())
            .unwrap_or_default();
        let mut list: Vec<(std::ops::Range<u64>, String)> = self
            .code
            .lsp
            .diagnostics_of(t.id)
            .iter()
            .map(|d| (clsp::range_offsets(&t.doc, d.range, enc), d.message.clone()))
            .collect();
        if list.is_empty() {
            self.set_message("No hay problemas en este documento");
            return;
        }
        list.sort_by_key(|x| x.0.start);
        let c = t.ed.caret();
        let pick = if forward {
            list.iter().find(|x| x.0.start > c).or(list.first())
        } else {
            list.iter().rev().find(|x| x.0.start < c).or(list.last())
        };
        if let Some((r, m)) = pick.cloned() {
            t.ed.select(&mut t.doc, r);
            self.set_message(m.lines().next().unwrap_or("").to_string());
        }
    }

    // ------------------------------------------------------------------
    // Completion, snippets, signature, hover
    // ------------------------------------------------------------------

    fn code_snippet_items(&mut self, lang: Option<&str>) -> Vec<Item> {
        self.code
            .snippets
            .for_language(lang)
            .into_iter()
            .flat_map(|d| {
                d.prefixes.iter().map(move |p| Item {
                    label: p.clone(),
                    kind: "fragmento".into(),
                    detail: Some(d.name.clone()),
                    documentation: (!d.description.is_empty()).then(|| d.description.clone()),
                    filter: p.clone(),
                    sort: format!("~{p}"),
                    insert: d.body.clone(),
                    snippet: true,
                    replace_start: None,
                    additional: Vec::new(),
                    source: Source::Snippet,
                    preselect: false,
                })
            })
            .collect()
    }

    fn code_word_items(&self, prefix: &str) -> Vec<Item> {
        if prefix.is_empty() {
            return Vec::new();
        }
        let t = &self.tabs[self.active];
        let (near, c) = code::neighbourhood(&t.doc, t.ed.caret());
        let idx = if self.code.settings.palabras {
            self.code.words.indexes()
        } else {
            Vec::new()
        };
        let words =
            myedit_lsp::words::complete(prefix, &near, c, idx.iter().map(|a| a.as_ref()), 200);
        completion::word_items(words)
    }

    /// Opens (or refreshes) the completion popup at the primary caret.
    pub(super) fn code_request_completion(
        &mut self,
        _ctx: &Context,
        explicit: bool,
        trigger: Option<char>,
    ) {
        let t = &self.tabs[self.active];
        let (id, caret) = (t.id, t.ed.caret());
        let start = completion::word_start(&t.doc, caret);
        let prefix = t.doc.text(start..caret).into_owned();
        let lang = code::language_of(&t.doc);
        let lsp_ok = self.code.lsp.supports(id, "completionProvider");
        let mut p = match self.code.completion.take() {
            Some(p) if p.tab == id && p.start == start => p,
            _ => Popup::new(id, start),
        };
        if lsp_ok {
            let mut params = self.code.lsp.tdp(id, &t.doc, caret);
            params["context"] = match trigger {
                Some(c) => json!({"triggerKind": 2, "triggerCharacter": c.to_string()}),
                None => json!({"triggerKind": if p.incomplete { 3 } else { 1 }}),
            };
            let version = t.doc.version();
            if self
                .code
                .lsp
                .request(
                    id,
                    &t.doc,
                    "completionProvider",
                    "textDocument/completion",
                    params,
                    Pending::Completion {
                        tab: id,
                        version,
                        anchor: start,
                    },
                )
                .is_ok()
            {
                p.waiting = true;
            }
        }
        let snippets = if trigger.is_none() {
            self.code_snippet_items(lang)
        } else {
            Vec::new()
        };
        p.set_items(Source::Snippet, snippets);
        let words = if !lsp_ok || (explicit && !prefix.is_empty()) {
            self.code_word_items(&prefix)
        } else {
            Vec::new()
        };
        p.set_items(Source::Word, words);
        p.refilter(&prefix);
        if p.shown.is_empty() && !p.waiting {
            if explicit {
                self.set_message("Sin sugerencias");
            }
            return;
        }
        self.code.completion = Some(p);
    }

    /// Word completion only (no server, no snippets).
    fn code_complete_words(&mut self, _ctx: &Context) {
        let t = &self.tabs[self.active];
        let (id, caret) = (t.id, t.ed.caret());
        let start = completion::word_start(&t.doc, caret);
        let prefix = t.doc.text(start..caret).into_owned();
        if prefix.is_empty() {
            self.set_message("Escribe el principio de una palabra");
            return;
        }
        let items = self.code_word_items(&prefix);
        if items.is_empty() {
            self.set_message("Sin palabras que empiecen así");
            return;
        }
        let mut p = Popup::new(id, start);
        p.set_items(Source::Word, items);
        p.refilter(&prefix);
        self.code.completion = Some(p);
    }

    fn code_close_completion(&mut self, by_user: bool) {
        if let Some(p) = self.code.completion.take() {
            if by_user {
                self.code.dismissed = Some((p.tab, p.start));
            }
            self.code
                .lsp
                .cancel_where(|x| matches!(x, Pending::Completion { .. }));
        }
    }

    fn code_snippet_vars(&self) -> myedit_lsp::snippet::VarContext {
        let t = &self.tabs[self.active];
        let sel = t.ed.selection();
        let selected = if sel.end - sel.start <= 64 << 10 {
            t.doc.text(sel.clone()).into_owned()
        } else {
            String::new()
        };
        let line = t.doc.line_of_offset(t.ed.caret()).unwrap_or(0);
        let lang = code::language_of(&t.doc);
        let (lc, bc) = code::comment_markers(lang);
        let w = crate::text::word_at(&t.doc, t.ed.caret());
        myedit_lsp::snippet::VarContext {
            file_path: t.doc.path().map(Path::to_path_buf),
            selected_text: selected,
            current_line: t
                .doc
                .line_slice(line, 0, 4096)
                .map(|s| s.into_owned())
                .unwrap_or_default(),
            current_word: t.doc.text(w).into_owned(),
            line_index: line,
            clipboard: None,
            now_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
            utc_offset_secs: myedit_lsp::snippet::local_utc_offset(),
            line_comment: lc.map(str::to_owned),
            block_comment: bc.map(|(a, b)| (a.to_string(), b.to_string())),
        }
    }

    /// Inserts a snippet replacing `ranges` (one per caret).
    fn code_insert_snippet(
        &mut self,
        _ctx: &Context,
        ranges: &[std::ops::Range<u64>],
        body: &str,
        extra: Vec<(std::ops::Range<u64>, String)>,
    ) {
        let vars = self.code_snippet_vars();
        let t = &mut self.tabs[self.active];
        let mut out = EditorOutput::default();
        let s = crate::code::snippets::insert(
            &mut t.ed,
            &mut t.doc,
            t.id,
            ranges,
            body,
            &|n| vars.get(n),
            extra,
            &mut out,
        );
        self.code.session = s;
        self.code.deco_state.remove(&self.tabs[self.active].id);
        self.editor_output(out);
    }

    fn code_accept_completion(&mut self, ctx: &Context, row: usize) {
        let Some(p) = self.code.completion.take() else {
            return;
        };
        let Some(item) = p.shown.get(row).map(|&i| p.items[i].clone()) else {
            return;
        };
        self.code
            .lsp
            .cancel_where(|x| matches!(x, Pending::Completion { .. }));
        let t = &self.tabs[self.active];
        let (carets, primary) = t.ed.carets();
        let pc = carets[primary];
        let start = item
            .replace_start
            .filter(|s| *s <= pc && pc - *s <= 1024)
            .unwrap_or(p.start.min(pc));
        let plen = pc - start;
        let ptext = t.doc.text(start..pc).into_owned();
        let ranges: Vec<std::ops::Range<u64>> = carets
            .iter()
            .map(|&c| {
                if c >= plen && t.doc.text(c - plen..c) == ptext.as_str() {
                    c - plen..c
                } else {
                    completion::word_start(&t.doc, c)..c
                }
            })
            .collect();
        let body = if item.snippet {
            item.insert.clone()
        } else {
            item.insert
                .replace('\\', "\\\\")
                .replace('$', "\\$")
                .replace('}', "\\}")
        };
        self.code_insert_snippet(ctx, &ranges, &body, item.additional.clone());
        // Calls often want their parameters next.
        if item.source == Source::Lsp
            && self.tabs[self.active].doc.version() > 0
            && completion::char_before(
                &self.tabs[self.active].doc,
                self.tabs[self.active].ed.caret(),
            ) == Some('(')
        {
            self.code_request_signature(false);
        }
    }

    /// Tab after a snippet prefix. True when a snippet was inserted.
    fn code_try_tab_snippet(&mut self, ctx: &Context) -> bool {
        let t = &self.tabs[self.active];
        let (ranges, _) = t.ed.selection_ranges();
        if ranges.iter().any(|r| r.start != r.end) {
            return false;
        }
        let caret = t.ed.caret();
        let start = completion::word_start(&t.doc, caret);
        if start == caret {
            return false;
        }
        // Only at the end of a word.
        let next = t.doc.text(caret..(caret + 4).min(t.doc.byte_len()));
        if next.chars().next().is_some_and(completion::is_word_char) {
            return false;
        }
        let word = t.doc.text(start..caret).into_owned();
        let lang = code::language_of(&t.doc);
        let Some(def) = self.code.snippets.by_prefix(lang, &word) else {
            return false;
        };
        let t = &self.tabs[self.active];
        let len = word.len() as u64;
        let (carets, _) = t.ed.carets();
        let rs: Vec<std::ops::Range<u64>> = carets
            .iter()
            .filter(|&&c| c >= len && t.doc.text(c - len..c) == word.as_str())
            .map(|&c| c - len..c)
            .collect();
        if rs.len() != carets.len() {
            return false;
        }
        self.code_insert_snippet(ctx, &rs, &def.body, Vec::new());
        true
    }

    fn code_after_edit(&mut self, ctx: &Context) {
        let t = &self.tabs[self.active];
        let (id, caret) = (t.id, t.ed.caret());
        let before = completion::char_before(&t.doc, caret);
        if self
            .code
            .hover
            .as_ref()
            .is_some_and(|h| !h.sticky || h.tab == id)
        {
            self.code.hover = None;
        }
        let caps = self.code.lsp.client_of(id).map(|c| c.caps.clone());
        let is_trigger = |list: &[String], c: Option<char>| {
            c.is_some_and(|c| list.iter().any(|s| s.starts_with(c)))
        };
        // Completion.
        if let Some(p) = &mut self.code.completion {
            let start = p.start;
            let ok = caret >= start
                && t.doc
                    .text(start..caret)
                    .chars()
                    .all(completion::is_word_char);
            if !ok {
                self.code.completion = None;
            } else {
                let prefix = t.doc.text(start..caret).into_owned();
                if p.incomplete && !p.waiting {
                    self.code_request_completion(ctx, false, None);
                } else {
                    p.refilter(&prefix);
                    let words = p.items.iter().any(|i| i.source == Source::Word);
                    if words {
                        let items = self.code_word_items(&prefix);
                        if let Some(p) = &mut self.code.completion {
                            p.set_items(Source::Word, items);
                            p.refilter(&prefix);
                        }
                    }
                    if self
                        .code
                        .completion
                        .as_ref()
                        .is_some_and(|p| p.shown.is_empty() && !p.waiting)
                    {
                        self.code.completion = None;
                    }
                }
            }
        }
        let t = &self.tabs[self.active];
        if self.code.completion.is_none() {
            if let Some(caps) = &caps {
                if is_trigger(&caps.completion_triggers, before) {
                    self.code_request_completion(ctx, false, before);
                } else if self.code.settings.autocompletar
                    && before.is_some_and(completion::is_word_char)
                    && self.code.lsp.supports(id, "completionProvider")
                {
                    let start = completion::word_start(&t.doc, caret);
                    let typed = t.doc.text(start..caret).chars().count();
                    if typed == 1 && self.code.dismissed != Some((id, start)) {
                        self.code_request_completion(ctx, false, None);
                    }
                }
            }
        }
        // Signature help.
        if let Some(caps) = &caps {
            if before == Some(')') {
                self.code.signature = None;
            } else if is_trigger(&caps.signature_triggers, before)
                || (self.code.signature.is_some()
                    && (is_trigger(&caps.signature_retriggers, before) || before == Some(',')))
            {
                self.code_request_signature(false);
            }
        }
    }

    fn code_request_signature(&mut self, explicit: bool) {
        let t = &self.tabs[self.active];
        let (id, caret) = (t.id, t.ed.caret());
        if !self.code.lsp.supports(id, "signatureHelpProvider") {
            if explicit {
                self.set_message("El servidor de lenguaje no ofrece ayuda de parámetros");
            }
            return;
        }
        let mut params = self.code.lsp.tdp(id, &t.doc, caret);
        params["context"] = json!({"triggerKind": if explicit { 1 } else { 2 },
            "isRetrigger": self.code.signature.is_some()});
        let _ = self.code.lsp.request(
            id,
            &t.doc,
            "signatureHelpProvider",
            "textDocument/signatureHelp",
            params,
            Pending::Signature { tab: id },
        );
    }

    fn code_request_hover_at_caret(&mut self) {
        let t = &self.tabs[self.active];
        let (id, caret) = (t.id, t.ed.caret());
        if !self.code.lsp.supports(id, "hoverProvider") {
            self.set_message(
                "Sin servidor de lenguaje con información de símbolos para este documento",
            );
            return;
        }
        let params = self.code.lsp.tdp(id, &t.doc, caret);
        if self
            .code
            .lsp
            .request(
                id,
                &t.doc,
                "hoverProvider",
                "textDocument/hover",
                params,
                Pending::Hover { tab: id, at: caret },
            )
            .is_ok()
        {
            // Placeholder: the answer fills it (sticky = keyboard).
            self.code.hover = Some(Hover {
                tab: id,
                text: String::new(),
                at: egui::Pos2::ZERO,
                range: caret..caret,
                sticky: true,
                rect: None,
            });
        }
    }

    fn code_hover_frame(&mut self, ctx: &Context) {
        let t = &self.tabs[self.active];
        let id = t.id;
        let hovered = t.ed.hovered_offset();
        if let Some(h) = &mut self.code.hover {
            if h.text.is_empty() {
                // Waiting for a keyboard hover answer.
            } else if h.tab != id {
                self.code.hover = None;
            } else if h.sticky {
                if popups::show_hover(ctx, h, self.settings.font_size) {
                    self.code.hover = None;
                }
                return;
            } else {
                let still = hovered.is_some_and(|(o, _)| h.range.start <= o && o <= h.range.end);
                let pointer = ctx.input(|i| i.pointer.hover_pos());
                let over_popup = h
                    .rect
                    .zip(pointer)
                    .is_some_and(|(r, p)| r.expand(8.0).contains(p));
                if still || over_popup {
                    popups::show_hover(ctx, h, self.settings.font_size);
                    return;
                }
                self.code.hover = None;
            }
        }
        if !self.code.settings.info_al_pasar
            || self.code.completion.is_some()
            || !self.code.lsp.supports(id, "hoverProvider")
        {
            return;
        }
        let now = Instant::now();
        let off = hovered.map(|(o, _)| o);
        if let Some(o) = self.code.hover_track.update(off, now) {
            let params = self.code.lsp.tdp(id, &t.doc, o);
            let _ = self.code.lsp.request(
                id,
                &t.doc,
                "hoverProvider",
                "textDocument/hover",
                params,
                Pending::Hover { tab: id, at: o },
            );
        } else if off.is_some() && self.code.hover_track.requested.is_none() {
            ctx.request_repaint_after(std::time::Duration::from_millis(
                popups::HOVER_DELAY_MS as u64 + 20,
            ));
        }
    }

    // ------------------------------------------------------------------
    // Rename, format, code actions
    // ------------------------------------------------------------------

    fn code_start_rename(&mut self) {
        let id = self.tabs[self.active].id;
        if !self.code.lsp.supports(id, "renameProvider") {
            self.set_message(
                "Sin servidor de lenguaje que permita cambiar nombres en este documento",
            );
            return;
        }
        let Some((w, r)) = self.code_word_at_caret() else {
            self.set_message("No hay ningún identificador bajo el cursor");
            return;
        };
        self.code.rename = Some(panels::Rename::new(id, r.start, w));
    }

    pub(super) fn code_do_rename(&mut self, tab: u64, at: u64, name: String) {
        let Some(i) = self.code_tab_index(tab) else {
            return;
        };
        let t = &self.tabs[i];
        let mut params = self.code.lsp.tdp(tab, &t.doc, at);
        params["newName"] = json!(name);
        let r = self.code.lsp.request(
            tab,
            &t.doc,
            "renameProvider",
            "textDocument/rename",
            params,
            Pending::Rename { tab },
        );
        if let Err(e) = r {
            self.set_message(e);
        }
        self.focus_editor = true;
    }

    fn code_format(&mut self, selection: bool) {
        let t = &self.tabs[self.active];
        let id = t.id;
        let provider = if selection {
            "documentRangeFormattingProvider"
        } else {
            "documentFormattingProvider"
        };
        if !self.code.lsp.supports(id, provider) {
            // JSON can be pretty-printed without a server.
            if !selection && code::language_of(&t.doc).is_some_and(|l| l == "json") {
                self.code_format_json();
                return;
            }
            self.set_message("Sin servidor de lenguaje que formatee este documento");
            return;
        }
        let enc = self.code.lsp.encoding_of(id);
        let mut params = json!({
            "textDocument": {"uri": self.code.lsp.uri_of_tab(id)},
            "options": format_options(&t.doc),
        });
        let method = if selection {
            let s = t.ed.selection();
            params["range"] = json!({"start": clsp::position(&t.doc, s.start, enc).to_json(),
                "end": clsp::position(&t.doc, s.end, enc).to_json()});
            "textDocument/rangeFormatting"
        } else {
            "textDocument/formatting"
        };
        let version = t.doc.version();
        let r = self.code.lsp.request(
            id,
            &t.doc,
            provider,
            method,
            params,
            Pending::Format { tab: id, version },
        );
        match r {
            Ok(()) => self.set_message("Formateando…"),
            Err(e) => self.set_message(e),
        }
    }

    fn code_format_json(&mut self) {
        let t = &mut self.tabs[self.active];
        let len = t.doc.byte_len();
        if len > self.code.lsp.settings.max_bytes {
            self.set_message("Documento demasiado grande para formatearlo en el editor");
            return;
        }
        let src = t.doc.bytes(0..len).into_owned();
        let (mut pretty, truncated) = myedit_json::pretty(&src, usize::MAX);
        if truncated {
            return;
        }
        if t.doc.newline() != "\n" {
            pretty = pretty.replace('\n', t.doc.newline());
        }
        let mut out = EditorOutput::default();
        if t.ed.apply_code_edits(
            &mut t.doc,
            vec![(0..len, pretty)],
            Some((std::iter::once(0..0).collect(), 0)),
            &mut out,
        ) {
            out.message = Some("JSON formateado".into());
        }
        self.editor_output(out);
    }

    fn code_request_actions(&mut self) {
        let t = &self.tabs[self.active];
        let id = t.id;
        if !self.code.lsp.supports(id, "codeActionProvider") {
            self.set_message("Sin servidor de lenguaje con acciones de código para este documento");
            return;
        }
        let enc = self.code.lsp.encoding_of(id);
        let s = t.ed.selection();
        let range = myedit_lsp::LspRange {
            start: clsp::position(&t.doc, s.start, enc),
            end: clsp::position(&t.doc, s.end, enc),
        };
        let diags: Vec<Value> = self
            .code
            .lsp
            .diagnostics_of(id)
            .iter()
            .filter(|d| d.range.start <= range.end && range.start <= d.range.end)
            .map(|d| d.raw.clone())
            .collect();
        let params = json!({
            "textDocument": {"uri": self.code.lsp.uri_of_tab(id)},
            "range": range.to_json(),
            "context": {"diagnostics": diags, "triggerKind": 1},
        });
        if let Err(e) = self.code.lsp.request(
            id,
            &t.doc,
            "codeActionProvider",
            "textDocument/codeAction",
            params,
            Pending::CodeActions { tab: id },
        ) {
            self.set_message(e);
        }
    }

    fn code_pick_action(&mut self, p: ActionPick) {
        let Some(a) = self.code.actions.take() else {
            return;
        };
        let ActionPick::Run(i) = p else {
            return;
        };
        let Some(act) = a.list.get(i).cloned() else {
            return;
        };
        if let Some(r) = &act.disabled {
            self.set_message(format!("«{}»: {r}", act.title));
            return;
        }
        let enc = self.code.lsp.servers[a.server].client.caps.encoding;
        let root = self.code.lsp.servers[a.server].client.root.clone();
        if let Some(we) = &act.edit {
            let r = self.code_apply_workspace_edit(we, enc, &root);
            self.set_message(r.message(&format!("{}: {} cambios", act.title, r.edits)));
        }
        if let Some(c) = act.command {
            // `Command` or a code action whose command is nested.
            let c = if c.get("command").is_some_and(Value::is_object) {
                c["command"].clone()
            } else {
                c
            };
            if c.get("command").and_then(Value::as_str).is_some() {
                self.code.lsp.send(
                    a.server,
                    "workspace/executeCommand",
                    json!({"command": c["command"], "arguments": c.get("arguments").cloned().unwrap_or(json!([]))}),
                    Pending::Execute,
                );
            }
        }
        self.focus_editor = true;
    }

    fn code_generate_tags(&mut self) {
        let t = &self.tabs[self.active];
        let Some(path) = t.doc.path() else { return };
        let root = self
            .code
            .lsp
            .client_of(t.id)
            .map(|c| c.root.clone())
            .unwrap_or_else(|| crate::trust::workspace(path, &[]).0);
        // ctags reads its options (`.ctags.d`) from the folder it runs in.
        if self.code.lsp.trust.check(path, &root, true).is_err() {
            self.trust_ask();
            self.set_message(crate::i18n::tr(
                "Para generar las etiquetas tienes que confiar en la carpeta",
            ));
            return;
        }
        match self.code.tags.generate(&root) {
            Ok(()) => self.set_message(format!("Generando etiquetas en {}…", root.display())),
            Err(e) => self.set_message(e),
        }
    }

    // ------------------------------------------------------------------
    // Outline and decorations
    // ------------------------------------------------------------------

    fn code_refresh_outline(&mut self, now: Instant) {
        let t = &self.tabs[self.active];
        let id = t.id;
        let v = t.doc.version();
        if self.code.outlines.get(&id).is_some_and(|o| o.version == v) {
            return;
        }
        if !self.code.lsp.supports(id, "documentSymbolProvider")
            || self.code.lsp.is_waiting(
                |p| matches!(p, Pending::Symbols { tab, picker: false, .. } if *tab == id),
            )
        {
            return;
        }
        match self.code.changed_at {
            Some((tab, ver, at)) if tab == id && ver == v => {
                if now.duration_since(at).as_millis() < 600 {
                    return;
                }
            }
            _ => {
                self.code.changed_at = Some((id, v, now));
                return;
            }
        }
        let params = json!({"textDocument": {"uri": self.code.lsp.uri_of_tab(id)}});
        let _ = self.code.lsp.request(
            id,
            &t.doc,
            "documentSymbolProvider",
            "textDocument/documentSymbol",
            params,
            Pending::Symbols {
                tab: id,
                version: v,
                picker: false,
            },
        );
    }

    /// Diagnostics and snippet placeholders of the active tab, refreshed
    /// when they or the document change.
    fn code_decorations(&mut self) {
        let t = &mut self.tabs[self.active];
        let session = self.code.session.as_ref().filter(|s| s.tab == t.id);
        let key = (self.code.lsp.diag_gen, t.doc.version(), session.is_some());
        if self.code.deco_state.get(&t.id) == Some(&key) && session.is_none() {
            return;
        }
        let enc = self
            .code
            .lsp
            .uri_of_tab(t.id)
            .and_then(|u| self.code.lsp.diag_enc.get(u).copied())
            .unwrap_or_default();
        let mut d: Vec<Decoration> = self
            .code
            .lsp
            .diagnostics_of(t.id)
            .iter()
            .map(|x| Decoration {
                range: clsp::range_offsets(&t.doc, x.range, enc),
                kind: match x.severity {
                    Severity::Error => DecoKind::Error,
                    Severity::Warning => DecoKind::Warning,
                    Severity::Information => DecoKind::Info,
                    Severity::Hint => DecoKind::Hint,
                },
            })
            .collect();
        if let Some(s) = session {
            d.extend(s.decorations());
        }
        if d.is_empty() && t.ed.decorations().is_empty() {
            self.code.deco_state.insert(t.id, key);
            return;
        }
        t.ed.set_decorations(d);
        self.code.deco_state.insert(t.id, key);
    }

    // ------------------------------------------------------------------
    // Language server settings window
    // ------------------------------------------------------------------

    fn code_servers_window(&mut self, ctx: &Context) {
        let mut open = self.code.servers_open;
        let mut s = self.settings.codigo.clone();
        let mut restart = false;
        let mut open_settings = false;
        let configs = self.code.lsp.settings.servers.clone();
        let found: Vec<Option<PathBuf>> = configs
            .iter()
            .map(|c| self.code.lsp.executable(&c.command))
            .collect();
        let running: Vec<(String, PathBuf, String, Vec<String>)> = self
            .code
            .lsp
            .servers
            .iter()
            .map(|x| {
                (
                    x.client.config.name.clone(),
                    x.client.root.clone(),
                    match x.client.state {
                        myedit_lsp::State::Starting => "iniciando".to_string(),
                        myedit_lsp::State::Ready => "en marcha".to_string(),
                        myedit_lsp::State::ShuttingDown => "deteniéndose".to_string(),
                        myedit_lsp::State::Exited => format!(
                            "detenido: {}",
                            x.client.exit_reason.clone().unwrap_or_default()
                        ),
                    },
                    x.client.stderr_tail(),
                )
            })
            .collect();
        egui::Window::new(crate::i18n::tr("Servidores de lenguaje"))
            .open(&mut open)
            .default_size([640.0, 420.0])
            .show(ctx, |ui| {
                ui.checkbox(&mut s.servidores_lenguaje, "Usar servidores de lenguaje (LSP)");
                ui.horizontal(|ui| {
                    ui.label("No enviar documentos de más de");
                    ui.add(egui::DragValue::new(&mut s.limite_mb).range(1..=4096).suffix(" MB"));
                });
                ui.checkbox(&mut s.autocompletar, "Sugerencias al escribir");
                ui.checkbox(&mut s.info_al_pasar, "Información al pasar el ratón");
                ui.checkbox(&mut s.tab_fragmentos, "Tab tras el prefijo de un fragmento lo inserta");
                ui.checkbox(&mut s.palabras, "Completar con palabras de los documentos abiertos");
                ui.separator();
                ui.label(RichText::new("Servidores conocidos (se buscan en el PATH; nunca se descargan)").strong());
                egui::Grid::new("lsp-servers").striped(true).num_columns(4).show(ui, |ui| {
                    for (c, f) in configs.iter().zip(&found) {
                        let mut en = c.enabled;
                        if ui.checkbox(&mut en, &c.name).changed() {
                            set_enabled(&mut s.servidores, &c.name, en);
                        }
                        ui.label(c.languages.join(", "));
                        ui.label(format!("{} {}", c.command, c.args.join(" ")));
                        match f {
                            Some(p) => ui.label(RichText::new("encontrado").color(egui::Color32::from_rgb(60, 160, 60)))
                                .on_hover_text(p.display().to_string()),
                            None => ui.label(RichText::new("no está en el PATH").weak()),
                        };
                        ui.end_row();
                    }
                });
                if !running.is_empty() {
                    ui.separator();
                    ui.label(RichText::new("En ejecución").strong());
                    for (name, root, st, tail) in &running {
                        ui.collapsing(format!("{name} · {} · {st}", root.display()), |ui| {
                            if tail.is_empty() {
                                ui.label(RichText::new("(sin salida de error)").weak());
                            }
                            for l in tail.iter().rev().take(12).rev() {
                                ui.label(RichText::new(l).monospace().small());
                            }
                        });
                    }
                }
                ui.separator();
                ui.label(
                    RichText::new(
                        "Para cambiar órdenes, argumentos u opciones de inicio, edita \"codigo\" › \"servidores\" en settings.json, p. ej.: {\"name\": \"clangd\", \"args\": [\"--background-index\"]} o un servidor nuevo con \"languages\" y \"command\".",
                    )
                    .small(),
                );
                ui.horizontal(|ui| {
                    if ui.button("Reiniciar servidores").clicked() {
                        restart = true;
                    }
                    if ui.button("Abrir settings.json").clicked() {
                        open_settings = true;
                    }
                });
            });
        self.code.servers_open = open;
        if s != self.settings.codigo {
            self.code_set_settings(ctx, s);
        }
        if restart {
            self.code.lsp.restart_all();
            self.code.outlines.clear();
            self.set_message("Servidores de lenguaje reiniciados");
        }
        if open_settings {
            if let Some(d) = crate::settings::config_dir() {
                self.settings.save();
                self.open_path(d.join("settings.json"));
            }
        }
    }
}

fn tag_kind_static(k: &str) -> &'static str {
    [
        "función",
        "método",
        "estructura",
        "clase",
        "enumeración",
        "variable",
        "tipo",
        "interfaz",
        "módulo",
        "macro",
        "constante",
        "implementación",
        "campo",
    ]
    .into_iter()
    .find(|x| *x == k)
    .unwrap_or("etiqueta")
}

/// Sets `enabled` of server `name` in the user's server entries.
fn set_enabled(list: &mut Vec<Value>, name: &str, enabled: bool) {
    match list
        .iter_mut()
        .find(|v| v.get("name").and_then(Value::as_str) == Some(name))
    {
        Some(v) => v["enabled"] = json!(enabled),
        None => list.push(json!({"name": name, "enabled": enabled})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A workspace edit never opens files outside the server's root and
    /// reports every refused part (so `workspace/applyEdit` answers
    /// `applied: false`).
    #[test]
    fn inside_rejects_dot_dot_in_paths_that_do_not_exist() {
        let root = std::env::temp_dir().join(format!("myedit-inside-{}", crate::insert::uuid_v4()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), "x").unwrap();
        assert!(inside(&root, &root.join("a.txt")));
        assert!(inside(&root, &root.join("nuevo.txt")));
        assert!(inside(
            &root,
            &root.join("sub").join("no").join("nuevo.txt")
        ));
        // `..` through folders that do not exist: never trusted.
        assert!(!inside(
            &root,
            &root.join("no").join("..").join("..").join("fuera.txt")
        ));
        assert!(!inside(
            &root,
            &root
                .join("sub")
                .join("no")
                .join("..")
                .join("..")
                .join("..")
                .join("x")
        ));
        // `..` through existing folders resolves (outside here).
        assert!(!inside(
            &root,
            &root.join("sub").join("..").join("..").join("fuera.txt")
        ));
        assert!(inside(&root, &root.join("sub").join("..").join("b.txt")));
        assert!(!inside(&root, &std::env::temp_dir().join("fuera.txt")));
        assert!(!inside(
            &root.join("no-existe"),
            &root.join("no-existe").join("x")
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_edits_stay_in_the_root_and_report_refusals() {
        use myedit_lsp::position::LspRange;
        let base = std::env::temp_dir().join(format!(
            "myedit-wsedit-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        let root = base.join("proyecto");
        std::fs::create_dir_all(base.join("session")).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        crate::session::set_test_root(&base);
        let (open_ro, closed, outside) =
            (root.join("a.rs"), root.join("b.rs"), base.join("fuera.rs"));
        for f in [&open_ro, &closed, &outside] {
            std::fs::write(f, "fn x() {}\n").unwrap();
        }
        let ctx = Context::default();
        let ep = crate::instance::Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
        let mut app = MyEditApp::new(&ctx, crate::instance::Launch::default(), ep);
        assert!(app.open_path_with(open_ro.clone(), None));
        let i = app.active;
        for _ in 0..2000 {
            app.tabs[i].doc.poll();
            if matches!(app.tabs[i].doc.load_state(), LoadState::Ready) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.tabs[i].ws.read_only = true;
        let edit = || {
            vec![TextEdit {
                range: LspRange {
                    start: Position {
                        line: 0,
                        character: 3,
                    },
                    end: Position {
                        line: 0,
                        character: 4,
                    },
                },
                new_text: "y".into(),
            }]
        };
        let uri = |p: &Path| myedit_lsp::uri::from_path(p);
        let all = WorkspaceEdit {
            changes: vec![(uri(&open_ro), edit()), (uri(&outside), edit())],
            skipped: 0,
        };
        let tabs = app.tabs.len();
        let r = app.code_apply_workspace_edit(&all, PositionEncoding::Utf16, &root);
        assert_eq!(r.refused.len(), 2, "{:?}", r.refused);
        assert!(r
            .refused
            .iter()
            .any(|x| x.contains("fuera del área de trabajo")));
        assert_eq!(app.tabs.len(), tabs, "nothing outside the root was opened");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "fn x() {}\n");
        // Inside the root and editable: opened and applied, nothing refused.
        let ok = WorkspaceEdit {
            changes: vec![(uri(&closed), edit())],
            skipped: 0,
        };
        let r = app.code_apply_workspace_edit(&ok, PositionEncoding::Utf16, &root);
        assert!(r.refused.is_empty(), "{:?}", r.refused);
        assert_eq!(app.tabs.len(), tabs + 1);
        app.tabs.clear();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn enabling_servers_edits_user_entries() {
        let mut l = vec![json!({"name": "clangd", "args": ["-x"]})];
        set_enabled(&mut l, "clangd", false);
        set_enabled(&mut l, "gopls", false);
        assert_eq!(l[0]["enabled"], json!(false));
        assert_eq!(l[0]["args"], json!(["-x"]));
        assert_eq!(l[1], json!({"name": "gopls", "enabled": false}));
        let merged = myedit_lsp::config::merge_servers(&l);
        assert!(!merged.iter().find(|c| c.name == "gopls").unwrap().enabled);
    }

    #[test]
    fn tag_kinds_map_to_spanish() {
        assert_eq!(tag_kind("f"), "función");
        assert_eq!(tag_kind("struct"), "estructura");
        assert_eq!(tag_kind_static("función"), "función");
        assert_eq!(tag_kind_static("zzz"), "etiqueta");
    }
}
