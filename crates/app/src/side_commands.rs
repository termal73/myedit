//! Glue between the app and the side tools: Git (git_ui.rs), the explorer
//! and projects (explorer.rs), the one-shot AI commands (ai_ui.rs), the AI
//! agent panel (agent_ui.rs, tools in agent_exec.rs) and the MCP server.
//! Registers their commands, runs their per-frame work and applies their
//! actions to the tabs.
//!
//! Child module of `app` so it can use the app's internals; app.rs only
//! calls [`MyEditApp::side_panels`] before the editor, [`show_editor`] for
//! the editor itself and `register` from the command registry.

use std::collections::VecDeque;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};

use eframe::egui::{Context, Rect, Ui, UiBuilder};
use myedit_ai::agent::ToolOutput;
use myedit_ai::mcp::{McpCall, McpServer, ServerInfo};
use myedit_ai::{keystore, Connection, Input, ToolCall};
use myedit_core::{Document, LoadState};

use super::agent_exec::{PendingFn, ToolExec};
use super::app_commands::AppRegistry;
use super::MyEditApp;
use crate::agent_tools::{catalog, describe_call, system_prompt, tool_specs, CommandInfo};
use crate::agent_ui::{AgentAction, AgentUi, McpChange, McpView, StepState};
use crate::ai_ui::{AiAction, AiKind, AiUi, Target};
use crate::commands::{Command, Menu};
use crate::editor::{Editor, EditorOutput, ViewConfig};
use crate::explorer::{Explorer, ExplorerAction, Project};
use crate::git_ui::{GitAction, GitUi, Op, GUTTER_MAX_BYTES};
use crate::trust::Trust;
use myedit_git::RemoteOp;

/// Read-only reason of a "Ver cambios" / commit tab.
pub(super) const LOCK_VIEW: &str = "Vista de solo lectura (cambios de Git)";
/// Read-only reason while an AI answer is written into the document.
pub(super) const LOCK_AI: &str =
    "La IA está escribiendo en el documento; espera a que termine o detén la respuesta";

/// Settings keys (unknown to settings.rs, kept in its `extra` map).
const KEY_ROOT: &str = "explorer_root";
const KEY_PROJECTS: &str = "projects";
const KEY_AI_MODEL: &str = "ai_model";
const KEY_AI_CONNECTION: &str = "ai_connection";
const KEY_MCP_ENABLED: &str = "mcp_enabled";
const KEY_MCP_PORT: &str = "mcp_port";
/// Secret name of the MCP token in the key store.
const MCP_TOKEN: &str = "mcp_token";
const KEY_GIT_GUTTER: &str = "git_gutter";

/// An AI answer being written into a document.
struct AiDoc {
    tab: u64,
    start: u64,
    at: u64,
    /// The replaced selection was not empty (restored if nothing arrives).
    replaced: bool,
}

/// Who asked for a tool call.
enum Origin {
    Agent,
    Mcp(Sender<ToolOutput>),
}

struct Job {
    origin: Origin,
    call: ToolCall,
    /// Its step in the panel transcript.
    step: usize,
}

/// The tool call being run.
enum Current {
    /// With the tab and version of the document the user was shown.
    Approval(Job, Option<String>),
    Pending(Job, PendingFn),
}

pub(super) struct SideTools {
    pub explorer: Explorer,
    pub git: GitUi,
    pub ai: AiUi,
    ai_doc: Option<AiDoc>,
    was_focused: bool,
    /// The agent panel and its conversation.
    pub agent: AgentUi,
    /// What the AI knows about the commands (agent_tools.rs).
    pub agent_cat: Vec<CommandInfo>,
    jobs: VecDeque<Job>,
    current: Option<Current>,
    mcp: Option<McpServer>,
    mcp_tx: Sender<McpCall>,
    mcp_rx: Receiver<McpCall>,
    mcp_enabled: bool,
    mcp_port: u16,
    mcp_error: Option<String>,
    mcp_token: Option<String>,
    /// Failed starts in a row (the port may still be held by a server
    /// being stopped): retried a few times before reporting.
    mcp_retries: u8,
    mcp_retry_at: Option<std::time::Instant>,
}

impl Default for SideTools {
    fn default() -> Self {
        let (mcp_tx, mcp_rx) = channel();
        SideTools {
            explorer: Explorer::default(),
            git: GitUi::new(true, Trust::default()),
            ai: AiUi::new(None),
            ai_doc: None,
            was_focused: true,
            agent: AgentUi::new(None),
            agent_cat: Vec::new(),
            jobs: VecDeque::new(),
            current: None,
            mcp: None,
            mcp_tx,
            mcp_rx,
            mcp_enabled: false,
            mcp_port: myedit_ai::mcp::DEFAULT_PORT,
            mcp_error: None,
            mcp_token: None,
            mcp_retries: 0,
            mcp_retry_at: None,
        }
    }
}

impl SideTools {
    /// Reads the tools' settings.
    pub fn load(&mut self, settings: &crate::settings::Settings) {
        let ex = &settings.extra;
        if let Some(root) = ex.get(KEY_ROOT).and_then(|v| v.as_str()) {
            let p = PathBuf::from(root);
            if p.is_dir() {
                self.explorer.root = Some(p);
            }
        }
        self.explorer.projects = ex
            .get(KEY_PROJECTS)
            .and_then(|v| serde_json::from_value::<Vec<Project>>(v.clone()).ok())
            .unwrap_or_default();
        self.git = GitUi::new(
            ex.get(KEY_GIT_GUTTER)
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            Trust::open(crate::settings::config_dir()),
        );
        let dir = crate::settings::config_dir();
        self.ai = AiUi::new(dir.clone());
        self.agent = AgentUi::new(dir.clone());
        // The saved connection; before "Conectar IA" existed, an Anthropic
        // key alone meant Claude with the chosen model.
        self.agent.conn = ex
            .get(KEY_AI_CONNECTION)
            .and_then(Connection::from_json)
            .or_else(|| {
                dir.as_deref().filter(|d| keystore::has_key(d))?;
                let model = ex
                    .get(KEY_AI_MODEL)
                    .and_then(|v| v.as_str())
                    .filter(|m| myedit_ai::MODELS.iter().any(|x| x.0 == *m))
                    .unwrap_or(myedit_ai::DEFAULT_MODEL);
                Some(Connection::anthropic(model))
            });
        self.mcp_enabled = ex
            .get(KEY_MCP_ENABLED)
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        self.mcp_port = ex
            .get(KEY_MCP_PORT)
            .and_then(|v| v.as_u64())
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p >= 1024)
            .unwrap_or(myedit_ai::mcp::DEFAULT_PORT);
    }

    /// Writes the tools' settings into `settings.extra`.
    fn store(&self, settings: &mut crate::settings::Settings) {
        let ex = &mut settings.extra;
        match &self.explorer.root {
            Some(r) => ex.insert(KEY_ROOT.into(), r.to_string_lossy().into_owned().into()),
            None => ex.remove(KEY_ROOT),
        };
        ex.insert(
            KEY_PROJECTS.into(),
            serde_json::to_value(&self.explorer.projects).unwrap_or_default(),
        );
        match &self.agent.conn {
            Some(c) => ex.insert(KEY_AI_CONNECTION.into(), c.to_json()),
            None => ex.remove(KEY_AI_CONNECTION),
        };
        ex.remove(KEY_AI_MODEL);
        ex.insert(KEY_MCP_ENABLED.into(), self.mcp_enabled.into());
        ex.insert(KEY_MCP_PORT.into(), self.mcp_port.into());
        ex.insert(KEY_GIT_GUTTER.into(), self.git.gutter_enabled.into());
    }

    /// A dialog of a side tool is open (the editor ignores input).
    pub fn modal_open(&self) -> bool {
        self.explorer.modal_open()
            || self.git.modal_open()
            || self.ai.modal_open()
            || self.agent.modal_open()
    }
}

/// Shows the editor of `tab` with the blame column (when on) and paints
/// the Git change markers over its gutter.
pub(super) fn show_editor(
    ui: &mut Ui,
    ed: &mut Editor,
    doc: &mut Document,
    tab_id: u64,
    cfg: &ViewConfig,
    side: &mut SideTools,
) -> EditorOutput {
    let full = ui.available_rect_before_wrap();
    let char_w = ed.painted.char_w.max(cfg.font_size * 0.5);
    let strip_w = if doc.path().is_some() {
        side.git.blame_width(char_w).min(full.width() * 0.5)
    } else {
        0.0
    };
    let strip = Rect::from_min_max(
        full.min,
        eframe::egui::pos2(full.left() + strip_w, full.bottom()),
    );
    let rest = Rect::from_min_max(
        eframe::egui::pos2(full.left() + strip_w, full.top()),
        full.max,
    );
    let out = ui
        .scope_builder(UiBuilder::new().max_rect(rest), |ui| ed.show(ui, doc, cfg))
        .inner;
    let ctx = ui.ctx().clone();
    side.git.update_blame(&ctx, tab_id, doc, &ed.painted);
    side.git
        .paint_overlays(ui, tab_id, &ed.painted, strip, cfg.font_size);
    out
}

// ----------------------------------------------------------------------
// Commands
// ----------------------------------------------------------------------

const GIT_MENU: &str = "Git";
const AI_MENU: &str = "IA";

fn has_file(a: &MyEditApp) -> Result<(), &'static str> {
    if a.tabs[a.active].doc.path().is_some() {
        Ok(())
    } else {
        Err("El documento no tiene archivo")
    }
}

fn has_repo(a: &MyEditApp) -> Result<(), &'static str> {
    if a.side.git.repo.is_some() {
        Ok(())
    } else {
        Err("No hay repositorio Git (abre el panel de Git con un archivo de un repositorio)")
    }
}

fn ai_connected(a: &MyEditApp) -> bool {
    a.side.agent.connected()
}

fn ai_idle(a: &MyEditApp) -> Result<(), &'static str> {
    if a.side.ai.is_running() {
        Err("Ya hay una petición a la IA en curso")
    } else {
        Ok(())
    }
}

fn ai_running(a: &MyEditApp) -> Result<(), &'static str> {
    if a.side.ai.is_running() || a.side.agent.is_busy() {
        Ok(())
    } else {
        Err("No hay ninguna petición a la IA en curso")
    }
}

pub(super) fn register(r: &mut AppRegistry) {
    // --- Explorer / projects ---
    r.add(
        Command::new(
            "explorer.toggle",
            "Explorador de archivos",
            Menu::Ver,
            |a: &mut MyEditApp, _| a.side.explorer.open = !a.side.explorer.open,
        )
        .keys(&["Ctrl+Shift+E"])
        .checked(|a| a.side.explorer.open)
        .menu(15),
    );
    r.add(
        Command::new(
            "explorer.open_folder",
            "Abrir carpeta en el explorador…",
            Menu::Archivo,
            |a: &mut MyEditApp, ctx| {
                if let Some(d) = rfd::FileDialog::new()
                    .set_title("Carpeta del explorador")
                    .pick_folder()
                {
                    a.side.explorer.set_root(d);
                    a.side.explorer.open = true;
                    a.save_side_settings(ctx);
                }
            },
        )
        .menu(10),
    );
    r.add(
        Command::new(
            "explorer.reveal",
            "Mostrar el archivo actual en el explorador",
            Menu::Ver,
            |a: &mut MyEditApp, ctx| {
                if let Some(p) = a.tabs[a.active].doc.path().map(Path::to_path_buf) {
                    a.side.explorer.reveal(&p);
                    a.save_side_settings(ctx);
                }
            },
        )
        .enabled(has_file)
        .menu(15),
    );
    r.add(
        Command::new(
            "explorer.projects",
            "Proyectos",
            Menu::Ver,
            |a: &mut MyEditApp, _| {
                a.side.explorer.open = true;
                a.side.explorer.tab = crate::explorer::SideTab::Proyectos;
            },
        )
        .menu(15),
    );

    // --- Git ---
    r.add(
        Command::new(
            "git.panel",
            "Panel de Git",
            Menu::Ver,
            |a: &mut MyEditApp, _| {
                a.side.git.panel_open = !a.side.git.panel_open;
                a.side.git.invalidate();
            },
        )
        .keys(&["Alt+Shift+G"])
        .checked(|a| a.side.git.panel_open)
        .menu(15),
    );
    r.add(
        Command::new(
            "git.gutter",
            "Marcas de cambios de Git en el margen",
            Menu::Ver,
            |a: &mut MyEditApp, ctx| {
                a.side.git.gutter_enabled = !a.side.git.gutter_enabled;
                a.save_side_settings(ctx);
            },
        )
        .checked(|a| a.side.git.gutter_enabled)
        .tooltip("Barras de color junto a los números de línea: añadido, modificado y borrado respecto a HEAD")
        .in_menu(Menu::Herramientas, 30)
        .submenu(GIT_MENU),
    );
    r.add(
        Command::new(
            "git.blame",
            "Mostrar autoría (blame)",
            Menu::Herramientas,
            |a: &mut MyEditApp, _| a.side.git.blame_on = !a.side.git.blame_on,
        )
        .checked(|a| a.side.git.blame_on)
        .enabled(has_file)
        .menu(30)
        .submenu(GIT_MENU),
    );
    r.add(
        Command::new(
            "git.file_diff",
            "Ver cambios del archivo",
            Menu::Herramientas,
            |a: &mut MyEditApp, ctx| a.git_file_diff(ctx),
        )
        .enabled(has_file)
        .menu(30)
        .submenu(GIT_MENU),
    );
    r.add(
        Command::new(
            "git.commit",
            "Confirmar cambios (commit)…",
            Menu::Herramientas,
            |a: &mut MyEditApp, _| a.side.git.focus_commit(),
        )
        .menu(31)
        .submenu(GIT_MENU),
    );
    r.add(
        Command::new(
            "git.stage_file",
            "Preparar el archivo actual (stage)",
            Menu::Herramientas,
            |a: &mut MyEditApp, ctx| a.git_stage_current(ctx),
        )
        .enabled(has_file)
        .menu(31)
        .submenu(GIT_MENU),
    );
    r.add(
        Command::new(
            "git.history",
            "Historial de commits",
            Menu::Herramientas,
            |a: &mut MyEditApp, _| {
                a.side.git.panel_open = true;
                a.side.git.view = crate::git_ui::View::Historial;
                a.side.git.invalidate();
            },
        )
        .menu(31)
        .submenu(GIT_MENU),
    );
    r.add(
        Command::new(
            "git.branches",
            "Ramas",
            Menu::Herramientas,
            |a: &mut MyEditApp, _| {
                a.side.git.panel_open = true;
                a.side.git.view = crate::git_ui::View::Ramas;
                a.side.git.invalidate();
            },
        )
        .menu(31)
        .submenu(GIT_MENU),
    );
    for (id, name, op) in [
        ("git.fetch", "Fetch", RemoteOp::Fetch),
        ("git.pull", "Pull (solo avance rápido)", RemoteOp::Pull),
        ("git.push", "Push", RemoteOp::Push),
    ] {
        fn run(a: &mut MyEditApp, ctx: &Context, i: usize) {
            let op = [RemoteOp::Fetch, RemoteOp::Pull, RemoteOp::Push][i];
            a.side.git.panel_open = true;
            a.side.git.request(ctx, Op::Remote(op));
        }
        let i = op as usize;
        r.add(
            Command::with_arg(id, name, Menu::Herramientas, run, i)
                .enabled(has_repo)
                .menu(32)
                .submenu(GIT_MENU),
        );
    }
    r.add(
        Command::new(
            "git.refresh",
            "Actualizar el estado de Git",
            Menu::Herramientas,
            |a: &mut MyEditApp, ctx| {
                a.side.git.trust.refresh();
                a.side.git.invalidate();
                if a.side.git.repo.is_some() {
                    a.side.git.request(ctx, Op::Refresh);
                }
            },
        )
        .menu(32)
        .submenu(GIT_MENU),
    );

    // --- AI ---
    for (i, (id, name)) in [
        ("ai.ask", "Preguntar a la IA sobre la selección…"),
        ("ai.rewrite", "Reescribir selección con instrucciones…"),
        ("ai.explain", "Explicar código"),
        ("ai.generate", "Generar texto en el cursor…"),
        ("ai.translate", "Traducir selección…"),
        ("ai.spelling", "Corregir ortografía con IA"),
    ]
    .into_iter()
    .enumerate()
    {
        fn run(a: &mut MyEditApp, _: &Context, i: usize) {
            a.ai_start(AiKind::ALL[i]);
        }
        r.add(
            Command::with_arg(id, name, Menu::Herramientas, run, i)
                .enabled(ai_idle)
                .visible(ai_connected)
                .menu(40)
                .submenu(AI_MENU),
        );
    }
    r.add(
        Command::new(
            "ai.cancel",
            "Detener la IA",
            Menu::Herramientas,
            |a: &mut MyEditApp, _| {
                a.side.ai.cancel();
                a.side.agent.stop();
            },
        )
        .enabled(ai_running)
        .visible(ai_connected)
        .menu(41)
        .submenu(AI_MENU),
    );
    r.add(
        Command::new(
            "ai.panel",
            "Panel de IA",
            Menu::Ver,
            |a: &mut MyEditApp, _| a.side.agent.toggle(),
        )
        .keys(&["Ctrl+Shift+A"])
        .checked(|a| a.side.agent.open)
        .menu(15),
    );
    r.add(
        Command::new(
            "ai.new_chat",
            "Nueva conversación con la IA",
            Menu::Herramientas,
            |a: &mut MyEditApp, _| {
                a.side.agent.new_conversation();
                a.side.agent.open = true;
            },
        )
        .visible(ai_connected)
        .menu(39)
        .submenu(AI_MENU),
    );
    r.add(
        Command::new(
            "ai.connect",
            "Conectar IA…",
            Menu::Herramientas,
            |a: &mut MyEditApp, _| a.side.agent.open_wizard(),
        )
        .tooltip("Claude, un servicio compatible con OpenAI o un modelo local (Ollama, LM Studio, llama.cpp)")
        .menu(42)
        .submenu(AI_MENU),
    );
    r.add(
        Command::new(
            "ai.mcp",
            "Servidor MCP para agentes externos…",
            Menu::Herramientas,
            |a: &mut MyEditApp, _| a.side.agent.mcp_open = true,
        )
        .tooltip("Permite que Claude Code u otros agentes usen My Edit (solo en este equipo)")
        .menu(42)
        .submenu(AI_MENU),
    );
}

// ----------------------------------------------------------------------
// Per-frame work and actions
// ----------------------------------------------------------------------

/// `off` moved forward to a char boundary.
fn snap_forward(doc: &Document, mut off: u64) -> u64 {
    let len = doc.byte_len();
    while off < len && !doc.is_char_boundary(off) {
        off += 1;
    }
    off.min(len)
}

/// Text around the caret given as context to "Generar texto en el cursor".
const GENERATE_BEFORE: u64 = 4096;
const GENERATE_AFTER: u64 = 1024;

impl MyEditApp {
    /// The side tools' state that [`save_side_settings`] would write (the
    /// AI's settings guard compares it).
    ///
    /// [`save_side_settings`]: Self::save_side_settings
    pub(super) fn side_snapshot(&self) -> serde_json::Value {
        let mut s = crate::settings::Settings::default();
        s.extra.clear();
        self.side.store(&mut s);
        serde_json::Value::Object(s.extra)
    }

    /// Puts back side tools' state taken by [`side_snapshot`] (only what
    /// differs; panels, conversations and connections stay open).
    ///
    /// [`side_snapshot`]: Self::side_snapshot
    pub(super) fn side_restore(&mut self, v: &serde_json::Value) {
        let side = &mut self.side;
        let root = v.get(KEY_ROOT).and_then(|r| r.as_str()).map(PathBuf::from);
        if side.explorer.root != root {
            side.explorer.root = root;
        }
        let projects = v
            .get(KEY_PROJECTS)
            .and_then(|p| serde_json::from_value::<Vec<Project>>(p.clone()).ok())
            .unwrap_or_default();
        if side.explorer.projects != projects {
            side.explorer.projects = projects;
        }
        let conn = v.get(KEY_AI_CONNECTION).and_then(Connection::from_json);
        if side.agent.conn.as_ref().map(|c| c.to_json()) != conn.as_ref().map(|c| c.to_json()) {
            side.agent.conn = conn;
        }
        // The MCP server follows the restored state: stopped at once when
        // it goes off or its port changes, and (re)started by `mcp_sync`
        // on the next frame with a clean error / retry state.
        let mut mcp_changed = false;
        if let Some(on) = v.get(KEY_MCP_ENABLED).and_then(|b| b.as_bool()) {
            mcp_changed |= side.mcp_enabled != on;
            side.mcp_enabled = on;
        }
        if let Some(p) = v
            .get(KEY_MCP_PORT)
            .and_then(|p| p.as_u64())
            .and_then(|p| u16::try_from(p).ok())
        {
            if side.mcp_port != p {
                mcp_changed = true;
                side.mcp = None;
            }
            side.mcp_port = p;
        }
        if mcp_changed {
            if !side.mcp_enabled {
                side.mcp = None;
            }
            side.mcp_error = None;
            side.mcp_retries = 0;
            side.mcp_retry_at = None;
        }
        if let Some(on) = v.get(KEY_GIT_GUTTER).and_then(|b| b.as_bool()) {
            side.git.gutter_enabled = on;
        }
    }

    pub(super) fn save_side_settings(&mut self, ctx: &Context) {
        self.side.store(&mut self.settings);
        self.mark_settings(ctx.input(|i| i.time));
    }

    /// Opens `text` in a new read-only tab titled `title`.
    pub(super) fn open_readonly_tab(&mut self, title: String, text: &str) {
        self.new_tab();
        let tab = self.tabs.last_mut().expect("new tab");
        tab.doc = Document::from_text(text);
        tab.fixed_title = Some(title);
        tab.lock = Some(LOCK_VIEW);
        self.next_untitled -= 1;
    }

    fn git_file_diff(&mut self, ctx: &Context) {
        let t = &self.tabs[self.active];
        let Some(path) = t.doc.path().map(Path::to_path_buf) else {
            return;
        };
        if !matches!(t.doc.load_state(), LoadState::Ready) {
            self.set_message("El documento aún se está cargando");
            return;
        }
        let text = (t.doc.byte_len() <= GUTTER_MAX_BYTES)
            .then(|| t.doc.text(0..t.doc.byte_len()).into_owned());
        self.set_message("Calculando los cambios respecto a HEAD…");
        self.side.git.request_file_diff(ctx, path, text);
    }

    fn git_stage_current(&mut self, ctx: &Context) {
        let Some(path) = self.tabs[self.active].doc.path().map(Path::to_path_buf) else {
            return;
        };
        if self.tabs[self.active].doc.is_dirty() {
            self.set_message("Guarda el archivo antes de prepararlo (stage)");
            return;
        }
        match crate::git_ui::locate(&self.side.git.trust, &path) {
            Some(f) => {
                self.side.git.repo = Some(f.repo.clone());
                self.side.git.panel_open = true;
                self.side.git.request(ctx, Op::Stage(f.rel));
            }
            None => self.set_message(crate::git_ui::no_repo(&self.side.git.trust, &path)),
        }
    }

    /// Collects the input of AI command `kind` and opens its dialog.
    pub(super) fn ai_start(&mut self, kind: AiKind) {
        let t = &self.tabs[self.active];
        if !matches!(t.doc.load_state(), LoadState::Ready) {
            self.set_message("El documento aún se está cargando");
            return;
        }
        let sel = t.ed.selection();
        if kind.needs_selection() && sel.is_empty() {
            self.set_message("Selecciona primero el texto");
            return;
        }
        let max = myedit_ai::MAX_INPUT_BYTES as u64;
        if sel.end - sel.start > max {
            self.set_message(format!(
                "La selección ocupa {} KB y el máximo que se envía a la IA es {} KB",
                (sel.end - sel.start).div_ceil(1024),
                max / 1024
            ));
            return;
        }
        let doc = &t.doc;
        let mut input = Input {
            selection: doc.text(sel.clone()).into_owned(),
            file_name: doc
                .path()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned()),
            ..Default::default()
        };
        if kind == AiKind::Generate {
            let b0 = snap_forward(doc, sel.start.saturating_sub(GENERATE_BEFORE));
            let a1 = (sel.end + GENERATE_AFTER).min(doc.byte_len());
            let mut a1s = a1;
            while a1s > sel.end && !doc.is_char_boundary(a1s) {
                a1s -= 1;
            }
            input.before = doc.text(b0..sel.start).into_owned();
            input.after = doc.text(sel.end..a1s).into_owned();
        }
        let id = t.id;
        self.side.ai.start(kind, input, id, sel);
    }

    /// Sends a confirmed request; a document answer replaces `range`.
    fn ai_send(&mut self, ctx: &Context, s: crate::ai_ui::Send) {
        let Some(idx) = self.tab_index(s.tab) else {
            return;
        };
        if s.target == Target::Document {
            let replacing = self.replace_job.as_ref().is_some_and(|j| j.tab == s.tab);
            if let Some(r) = self.tabs[idx].lock_reason(replacing) {
                self.set_message(r);
                return;
            }
            if s.range.end > self.tabs[idx].doc.byte_len() {
                self.set_message("El documento ha cambiado; vuelve a seleccionar el texto");
                return;
            }
        }
        if self.side.ai.begin(ctx, &s).is_err() {
            return;
        }
        if s.target == Target::Document {
            let tab = &mut self.tabs[idx];
            tab.doc.begin_undo_group();
            if !s.range.is_empty() {
                if let Err(e) = tab.doc.delete(s.range.clone()) {
                    tab.doc.end_undo_group();
                    self.side.ai.cancel();
                    self.set_message(crate::editor::edit_error_text(e));
                    return;
                }
            }
            tab.ed.set_caret(&mut tab.doc, s.range.start, false);
            tab.lock = Some(LOCK_AI);
            tab.clear_matches();
            self.side.ai_doc = Some(AiDoc {
                tab: s.tab,
                start: s.range.start,
                at: s.range.start,
                replaced: !s.range.is_empty(),
            });
        }
        self.set_message("Petición enviada a la IA…");
    }

    /// Streams AI text into its document and finishes the undo step.
    fn ai_poll(&mut self) {
        let polled = self.side.ai.poll();
        if let Some(d) = &mut self.side.ai_doc {
            match self.tabs.iter_mut().find(|t| t.id == d.tab) {
                Some(tab) => {
                    for chunk in &polled.chunks {
                        let text = crate::text::normalize_newlines(chunk, tab.doc.newline());
                        if tab.doc.insert(d.at, &text).is_ok() {
                            d.at += text.len() as u64;
                        }
                    }
                    if !polled.chunks.is_empty() {
                        tab.ed.set_caret(&mut tab.doc, d.at, false);
                    }
                }
                None => {
                    // The tab was closed: stop the request.
                    self.side.ai.cancel();
                    self.side.ai_doc = None;
                }
            }
        }
        let Some((ok, msg)) = polled.finished else {
            return;
        };
        if let Some(d) = self.side.ai_doc.take() {
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == d.tab) {
                tab.doc.end_undo_group();
                tab.lock = None;
                if d.at == d.start && d.replaced {
                    // Nothing arrived: give the selection back.
                    if let Some(r) = tab.doc.undo() {
                        let r: Range<u64> = r;
                        tab.ed.select(&mut tab.doc, r);
                    }
                } else {
                    tab.ed.select(&mut tab.doc, d.start..d.at);
                }
                tab.mark_results_stale();
            }
        }
        if ok {
            self.set_message(msg);
        } else {
            self.errors.push_back(format!("Asistente IA:\n{msg}"));
        }
    }

    /// Replaces the active selection with `text` (one undo step).
    fn ai_insert(&mut self, text: &str) {
        let replacing = self.replace_job.as_ref().map(|j| j.tab);
        let tab = &mut self.tabs[self.active];
        if let Some(r) = tab.lock_reason(replacing == Some(tab.id)) {
            self.set_message(r);
            return;
        }
        let sel = tab.ed.selection();
        let text = crate::text::normalize_newlines(text, tab.doc.newline());
        match tab.doc.replace(sel.clone(), &text) {
            Ok(()) => {
                let end = sel.start + text.len() as u64;
                tab.ed.select(&mut tab.doc, sel.start..end);
                tab.mark_results_stale();
                self.focus_editor = true;
            }
            Err(e) => self.set_message(crate::editor::edit_error_text(e)),
        }
    }

    /// Per-frame work of the side tools and their panels (call before the
    /// central editor panel).
    pub(super) fn side_panels(&mut self, ui: &mut Ui, ctx: &Context, now: f64) {
        // Window focus regained: files may have changed outside.
        let focused = ctx.input(|i| i.focused);
        if focused && !self.side.was_focused {
            self.side.git.trust.refresh();
            self.side.git.invalidate();
        }
        self.side.was_focused = focused;

        let live: Vec<u64> = self.tabs.iter().map(|t| t.id).collect();
        self.side.git.forget_tab(&live);
        {
            let tab = &self.tabs[self.active];
            self.side.git.update_gutter(ctx, tab.id, &tab.doc, now);
            let dir = tab
                .doc
                .path()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .or_else(|| self.side.explorer.root.clone());
            self.side.git.set_context(ctx, dir);
        }
        self.ai_poll();

        // Git panel.
        self.side.git.show(ui, ctx);
        for a in self.side.git.poll(ctx) {
            match a {
                GitAction::Open(p) => self.open_path(p),
                GitAction::DiffTab { title, text } => self.open_readonly_tab(title, &text),
                GitAction::Message(m) => self.set_message(m),
                GitAction::AskTrust => self.trust_ask(),
                GitAction::FilesChanged => {
                    for t in &mut self.tabs {
                        t.check_external();
                    }
                    self.side.git.invalidate();
                }
            }
        }

        // AI: one-shot commands, the agent panel and the MCP server.
        self.agent_frame(ui, ctx);

        // Explorer / projects.
        let open_files: Vec<PathBuf> = self
            .tabs
            .iter()
            .filter_map(|t| t.doc.path().map(Path::to_path_buf))
            .collect();
        let current = self.tabs[self.active].doc.path().map(Path::to_path_buf);
        for a in self
            .side
            .explorer
            .show(ui, ctx, &open_files, current.as_deref())
        {
            match a {
                ExplorerAction::Open(p) => self.open_path(p),
                ExplorerAction::Message(m) => {
                    if !m.is_empty() {
                        self.set_message(m)
                    }
                }
                ExplorerAction::SettingsChanged => self.save_side_settings(ctx),
                ExplorerAction::AddCurrentToProject(i) => {
                    if let Some(p) = current.clone() {
                        self.side.explorer.add_to_project(i, p);
                    }
                }
            }
        }
        if let Some(e) = self.side.git.blame_error() {
            if self.side.git.blame_on && self.message.is_none() {
                let e = e.to_string();
                self.set_message(e);
            }
        }
    }
}

/// Most tool calls run per frame before waiting for the next one.
const JOBS_PER_FRAME: usize = 8;
/// Failed MCP server starts retried (250 ms apart) before the error shows.
const MCP_RETRIES: u8 = 8;

impl MyEditApp {
    /// Builds the command catalogue, the tools and the system prompt from
    /// the registry (once: commands do not change while running).
    fn agent_catalog_init(&mut self) {
        if !self.side.agent_cat.is_empty() {
            return;
        }
        let transforms: Vec<&str> = crate::transforms_ui::commands()
            .iter()
            .map(|c| c.id)
            .collect();
        let reg = self.cmds.reg.clone();
        let cat = catalog(&reg, |i| self.cmds.shortcut_label(i), &transforms);
        self.side.agent.tools = tool_specs(&cat);
        self.side.agent.system = system_prompt(&cat);
        self.side.agent_cat = cat;
    }

    /// One-shot AI commands, the agent panel, its tool calls and the MCP
    /// server.
    fn agent_frame(&mut self, ui: &mut Ui, ctx: &Context) {
        self.agent_catalog_init();
        // A key saved from code (tests): connect to Claude with it.
        if std::mem::take(&mut self.side.ai.key_saved) && self.side.agent.conn.is_none() {
            self.side.agent.conn = Some(Connection::anthropic(myedit_ai::DEFAULT_MODEL));
            self.save_side_settings(ctx);
        }
        self.side.ai.conn = self.side.agent.conn.clone();
        for a in self.side.ai.show(ctx) {
            match a {
                AiAction::Send(s) => self.ai_send(ctx, s),
                AiAction::Insert(t) => self.ai_insert(&t),
                AiAction::Connect => self.side.agent.open_wizard(),
                AiAction::Message(m) => self.set_message(m),
            }
        }
        if std::mem::take(&mut self.side.ai.want_panel) {
            self.side.agent.open = true;
        }

        self.mcp_sync(ctx);
        self.mcp_take_calls();

        let view = self.mcp_view();
        let side = &mut self.side;
        let actions = side
            .agent
            .show(ui, ctx, &view, &mut |ui| side.ai.answer_card(ui));
        for a in actions {
            match a {
                AgentAction::Calls(calls) => {
                    for call in calls {
                        let title = describe_call(&call.name, &call.input, &self.side.agent_cat);
                        let step = self.side.agent.push_step(title, false);
                        self.side.jobs.push_back(Job {
                            origin: Origin::Agent,
                            call,
                            step,
                        });
                    }
                }
                AgentAction::Stop => {
                    self.side
                        .jobs
                        .retain(|j| matches!(j.origin, Origin::Mcp(_)));
                    let agent_current = match &self.side.current {
                        Some(Current::Approval(j, _) | Current::Pending(j, _)) => {
                            matches!(j.origin, Origin::Agent)
                        }
                        None => false,
                    };
                    if agent_current {
                        self.side.current = None;
                    }
                }
                AgentAction::ConnectionChanged => {
                    self.side.ai.conn = self.side.agent.conn.clone();
                    self.save_side_settings(ctx);
                }
                AgentAction::Mcp(c) => self.mcp_change(ctx, c),
                AgentAction::Message(m) => self.set_message(m),
            }
        }
        self.agent_jobs(ctx);
    }

    /// Runs the queued tool calls until one has to wait.
    fn agent_jobs(&mut self, ctx: &Context) {
        for _ in 0..JOBS_PER_FRAME {
            match self.side.current.take() {
                Some(Current::Approval(job, seen)) => match self.side.agent.take_decision() {
                    None => {
                        if self.side.agent.approval.is_none() {
                            // Dismissed (e.g. Stop): treat as rejected.
                            self.agent_finish(
                                ctx,
                                job,
                                Err("El usuario no lo ha permitido".into()),
                                true,
                            );
                        } else {
                            self.side.current = Some(Current::Approval(job, seen));
                            return;
                        }
                    }
                    Some(false) => {
                        self.agent_finish(ctx, job, Err("El usuario lo ha rechazado".into()), true)
                    }
                    Some(true) => {
                        self.side.agent.set_step(job.step, StepState::Running, None);
                        // The document changed while the card was up: what was
                        // approved is not what would be written. Ask again.
                        let same = seen == self.agent_seen(&job.call);
                        let r = self.agent_tool(ctx, &job.call.name, &job.call.input, same);
                        self.agent_result(ctx, job, r);
                    }
                },
                Some(Current::Pending(job, mut f)) => match f(self) {
                    Some(out) => self.agent_finish(ctx, job, out, false),
                    None => {
                        self.side.current = Some(Current::Pending(job, f));
                        ctx.request_repaint_after(std::time::Duration::from_millis(50));
                        return;
                    }
                },
                None => {
                    let Some(mut job) = self.side.jobs.pop_front() else {
                        return;
                    };
                    let spec = self
                        .side
                        .agent
                        .tools
                        .iter()
                        .find(|t| t.name == job.call.name);
                    let r = match spec {
                        None => ToolExec::Done(Err(format!(
                            "herramienta desconocida «{}»",
                            job.call.name
                        ))),
                        Some(s) => match myedit_ai::agent::validate(&s.schema, &job.call.input) {
                            Err(e) => ToolExec::Done(Err(e)),
                            Ok(()) => {
                                // The tab is fixed now: the user may switch
                                // to another one while the card is up.
                                if s.schema["properties"]["tab"].is_object()
                                    && job.call.input["tab"].is_null()
                                {
                                    if let Some(o) = job.call.input.as_object_mut() {
                                        o.insert("tab".into(), self.tabs[self.active].id.into());
                                    }
                                }
                                self.agent_tool(ctx, &job.call.name, &job.call.input, false)
                            }
                        },
                    };
                    self.agent_result(ctx, job, r);
                }
            }
        }
        ctx.request_repaint();
    }

    /// What the card of a call was about, when the user can change it while
    /// the card is up: the documents it writes or drops, the address it opens.
    fn agent_seen(&self, call: &ToolCall) -> Option<String> {
        match call.input["id"].as_str() {
            Some("web.open_selection") => {
                return Some(format!("{:?}", self.url_at_caret()));
            }
            Some("file.save_all") => {
                let all = self.tabs.iter().map(|t| (t.id, t.doc.version()));
                return Some(format!("{:?}", all.collect::<Vec<_>>()));
            }
            _ => {}
        }
        let writes = call.name == "save_file"
            || matches!(
                call.input["id"].as_str(),
                Some("file.save" | "file.close_tab")
            );
        let i = self.tab_index(call.input["tab"].as_u64()?)?;
        writes.then(|| format!("{} {}", self.tabs[i].id, self.tabs[i].doc.version()))
    }

    fn agent_result(&mut self, ctx: &Context, job: Job, r: ToolExec) {
        match r {
            ToolExec::Done(out) => self.agent_finish(ctx, job, out, false),
            ToolExec::Approval(a) => {
                let external = matches!(job.origin, Origin::Mcp(_));
                self.side.agent.set_step(job.step, StepState::Waiting, None);
                self.side.agent.ask(a.title, a.preview, external);
                let seen = self.agent_seen(&job.call);
                self.side.current = Some(Current::Approval(job, seen));
            }
            ToolExec::Pending(f) => self.side.current = Some(Current::Pending(job, f)),
        }
    }

    fn agent_finish(&mut self, ctx: &Context, job: Job, out: ToolOutput, rejected: bool) {
        let out = out
            .map(myedit_ai::agent::truncate)
            .map_err(myedit_ai::agent::truncate);
        let (state, detail) = match &out {
            _ if rejected => (StepState::Rejected, "Rechazado".to_string()),
            Ok(t) => (StepState::Ok, t.clone()),
            Err(e) => (StepState::Failed, e.clone()),
        };
        self.side.agent.set_step(job.step, state, Some(&detail));
        match job.origin {
            Origin::Agent => self.side.agent.add_result(ctx, &job.call.id, out),
            Origin::Mcp(reply) => {
                let _ = reply.send(out);
            }
        }
    }

    // ------------------------------------------------------------------
    // MCP server
    // ------------------------------------------------------------------

    /// Queues the calls the MCP server received (same path, approvals
    /// included, as the built-in agent's).
    fn mcp_take_calls(&mut self) {
        while let Ok(c) = self.side.mcp_rx.try_recv() {
            let title = describe_call(&c.name, &c.args, &self.side.agent_cat);
            let step = self.side.agent.push_step(title, true);
            self.side.jobs.push_back(Job {
                origin: Origin::Mcp(c.reply),
                call: ToolCall {
                    id: String::new(),
                    name: c.name,
                    input: c.args,
                },
                step,
            });
        }
    }

    fn mcp_token(&mut self) -> Option<String> {
        if self.side.mcp_token.is_none() {
            let dir = crate::settings::config_dir()?;
            let t = match keystore::load_secret(&dir, MCP_TOKEN) {
                Some(t) => t,
                None => {
                    let t = myedit_ai::mcp::new_token().ok()?;
                    keystore::save_secret(&dir, MCP_TOKEN, &t).ok()?;
                    t
                }
            };
            self.side.mcp_token = Some(t);
        }
        self.side.mcp_token.clone()
    }

    /// Starts or stops the server to match the settings.
    fn mcp_sync(&mut self, ctx: &Context) {
        let want = self.side.mcp_enabled;
        let running = self.side.mcp.is_some();
        if want == running || (want && self.side.mcp_error.is_some()) {
            return;
        }
        if self
            .side
            .mcp_retry_at
            .is_some_and(|t| std::time::Instant::now() < t)
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        self.side.mcp = None;
        if !want {
            return;
        }
        let Some(token) = self.mcp_token() else {
            self.side.mcp_error = Some("No se pudo crear el token de acceso".into());
            return;
        };
        let info = ServerInfo {
            token,
            tools: self.side.agent.tools.clone(),
            instructions: self.side.agent.system.clone(),
        };
        let c = ctx.clone();
        match McpServer::start(
            self.side.mcp_port,
            info,
            self.side.mcp_tx.clone(),
            move || c.request_repaint(),
        ) {
            Ok(s) => {
                self.side.mcp_error = None;
                self.side.mcp = Some(s);
                self.side.mcp_retries = 0;
                self.side.mcp_retry_at = None;
            }
            Err(_) if self.side.mcp_retries < MCP_RETRIES => {
                self.side.mcp_retries += 1;
                self.side.mcp_retry_at =
                    Some(std::time::Instant::now() + std::time::Duration::from_millis(250));
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
            Err(e) => {
                self.side.mcp_retries = 0;
                self.side.mcp_retry_at = None;
                self.side.mcp_error = Some(format!(
                    "No se pudo escuchar en el puerto {}: {e}",
                    self.side.mcp_port
                ))
            }
        }
    }

    pub(super) fn mcp_change(&mut self, ctx: &Context, c: McpChange) {
        match c {
            McpChange::Enable(on) => {
                self.side.mcp_enabled = on;
                self.side.mcp_error = None;
                self.side.mcp_retries = 0;
                self.side.mcp_retry_at = None;
            }
            McpChange::Port(p) => {
                self.side.mcp_port = p;
                self.side.mcp_error = None;
                self.side.mcp_retries = 0;
                self.side.mcp_retry_at = None;
            }
            McpChange::NewToken => {
                let saved = crate::settings::config_dir().and_then(|dir| {
                    let t = myedit_ai::mcp::new_token().ok()?;
                    keystore::save_secret(&dir, MCP_TOKEN, &t).ok()?;
                    Some(t)
                });
                match saved {
                    Some(t) => {
                        // Replaced inside the running server: it keeps its
                        // port, and the old token stops working at once.
                        if let Some(s) = &self.side.mcp {
                            s.set_token(&t);
                        }
                        self.side.mcp_token = Some(t);
                        self.set_message(if self.side.mcp.is_some() {
                            "Token MCP nuevo generado: copia de nuevo la configuración (se muestra en Servidor MCP) en tus agentes"
                        } else {
                            "Token MCP nuevo generado: se usará al activar el servidor"
                        });
                    }
                    None => self.set_message("No se pudo generar o guardar el token MCP nuevo"),
                }
            }
        }
        self.save_side_settings(ctx);
    }

    pub(super) fn mcp_view(&self) -> McpView {
        McpView {
            enabled: self.side.mcp_enabled,
            port: self
                .side
                .mcp
                .as_ref()
                .map_or(self.side.mcp_port, |s| s.port),
            url: self.side.mcp.as_ref().map(McpServer::url),
            token: self.side.mcp.as_ref().and(self.side.mcp_token.clone()),
            error: self.side.mcp_error.clone(),
            exe: std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "myedit".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::path::PathBuf;
    use std::time::Duration;

    use eframe::egui::Context;
    use serde_json::{json, Value};

    use super::*;
    use crate::instance::{Endpoint, Launch};
    use crate::session;

    struct T {
        app: MyEditApp,
        ctx: Context,
        root: PathBuf,
    }

    impl Drop for T {
        fn drop(&mut self) {
            self.app.side.mcp = None;
            self.app.tabs.clear();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn start(name: &str) -> T {
        let root = std::env::temp_dir().join(format!(
            "myedit-side-{name}-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        std::fs::create_dir_all(root.join("session")).unwrap();
        session::set_test_root(&root);
        let ctx = Context::default();
        let ep = Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
        let mut app = MyEditApp::new(&ctx, Launch::default(), ep);
        app.agent_catalog_init();
        T { app, ctx, root }
    }

    /// The systemic backstop: while an AI command without approval runs
    /// and for the frames after it, settings are never written (saves,
    /// marks and recent files are refused and counted), any change is
    /// undone when the guard ends, and a save the user had pending waits.
    #[test]
    fn unapproved_agent_commands_never_persist_settings() {
        use eframe::egui::RawInput;
        let mut t = start("guard");
        t.app.settings.check_updates = false;
        t.app.settings.save();
        let path = crate::settings::settings_path().unwrap();
        let saved = std::fs::read(&path).unwrap();
        let before = t.app.settings.clone();
        crate::settings::take_refused();
        // Through the agent: an allowed command runs frozen.
        let ctx = t.ctx.clone();
        let mut out = ctx.run_ui(RawInput::default(), |ui| {
            let r = t
                .app
                .tool_command(ui.ctx(), &json!({"id": "file.new"}), false);
            assert!(!matches!(r, ToolExec::Approval(_)));
        });
        out.textures_delta.clear();
        assert!(t.app.agent_guard.is_some());
        // What any code path might do meanwhile.
        t.app.settings.add_recent(&t.root.join("x.txt"));
        t.app.settings.word_wrap = !t.app.settings.word_wrap;
        t.app.settings.save();
        t.app.mark_settings(0.0);
        assert_eq!(crate::settings::take_refused(), 3);
        assert_eq!(t.app.settings.recent, before.recent);
        for _ in 0..super::super::AGENT_GUARD_FRAMES {
            let mut out = ctx.run_ui(RawInput::default(), |ui| {
                crate::app::Window::frame(&mut t.app, ui, None);
            });
            out.textures_delta.clear();
        }
        assert!(t.app.agent_guard.is_none(), "guard ended");
        assert!(
            crate::settings::take_refused() >= 1,
            "the change was undone"
        );
        assert!(t.app.settings == before);
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        // Thawed: settings save again.
        t.app.settings.word_wrap = !t.app.settings.word_wrap;
        t.app.settings.save();
        assert_ne!(std::fs::read(&path).unwrap(), saved);
        assert_eq!(crate::settings::take_refused(), 0);
        // An approved command is not guarded.
        let mut out = ctx.run_ui(RawInput::default(), |ui| {
            let _ = t
                .app
                .tool_command(ui.ctx(), &json!({"id": "file.new"}), true);
        });
        out.textures_delta.clear();
        assert!(t.app.agent_guard.is_none());
    }

    /// The guard undoes only what the AI changed: a setting, the side
    /// tools' state written by `save_side_settings` and the code settings
    /// in use go back, while a change the user made in a frame of their
    /// own (with input, no AI command) stays and is saved.
    #[test]
    fn the_guard_keeps_user_changes_and_undoes_the_agents() {
        use eframe::egui::RawInput;
        let mut t = start("guard-user");
        t.app.settings.check_updates = false;
        let ctx = t.ctx.clone();
        let before = t.app.settings.clone();
        let gutter = t.app.side.git.gutter_enabled;
        let code_before = t.app.code.settings.clone();
        let mut out = ctx.run_ui(RawInput::default(), |ui| {
            let r = t
                .app
                .tool_command(ui.ctx(), &json!({"id": "file.new"}), false);
            assert!(!matches!(r, ToolExec::Approval(_)));
        });
        out.textures_delta.clear();
        assert!(t.app.agent_guard.is_some());
        // Late effects of the AI's command (no user input).
        t.app.side.git.gutter_enabled = !gutter;
        t.app.save_side_settings(&ctx);
        let mut cs = code_before.clone();
        cs.limite_mb += 7;
        t.app.code_set_settings(&ctx, cs);
        t.app.settings.minimap = !before.minimap;
        // A frame with the user's input: they turn word wrap over.
        t.app.agent_guard_frame_start();
        t.app.settings.word_wrap = !before.word_wrap;
        t.app.agent_guard_tick(true, 1.0);
        let mut n = 0;
        while t.app.agent_guard.is_some() {
            t.app.agent_guard_frame_start();
            t.app.agent_guard_tick(false, 2.0);
            n += 1;
            assert!(n < 10);
        }
        assert_eq!(t.app.settings.word_wrap, !before.word_wrap, "user kept");
        assert_eq!(t.app.settings.minimap, before.minimap, "AI undone");
        assert_eq!(t.app.settings.codigo, before.codigo);
        assert_eq!(t.app.settings.extra, before.extra);
        assert_eq!(t.app.side.git.gutter_enabled, gutter, "side state back");
        assert_eq!(t.app.code.settings, code_before, "code settings back");
        assert!(t.app.settings_dirty.is_some(), "the user's change is saved");
        assert!(crate::settings::take_refused() >= 1);
    }

    /// Restoring the side state starts and stops the MCP server with it.
    #[test]
    fn restoring_the_mcp_flag_starts_and_stops_the_server() {
        let mut t = start("guard-mcp");
        let ctx = t.ctx.clone();
        t.app.side.mcp_port = 0;
        let off = t.app.side_snapshot();
        t.app.side.mcp_enabled = true;
        let on = t.app.side_snapshot();
        t.app.mcp_sync(&ctx);
        assert!(t.app.side.mcp.is_some(), "running");
        t.app.side_restore(&off);
        assert!(!t.app.side.mcp_enabled);
        assert!(t.app.side.mcp.is_none(), "stopped at once");
        t.app.side.mcp_error = Some("viejo".into());
        t.app.side_restore(&on);
        assert!(t.app.side.mcp_error.is_none());
        t.app.mcp_sync(&ctx);
        assert!(t.app.side.mcp.is_some(), "started again");
        t.app.side_restore(&off);
        assert!(t.app.side.mcp.is_none());
    }

    /// Clicks act on the release: a frame with only a release (or a drag
    /// in progress) is the user's, so their setting change is kept.
    #[test]
    fn releases_and_drags_count_as_user_input() {
        use eframe::egui::{Event, Modifiers, PointerButton, Pos2, RawInput};
        let ctx = Context::default();
        let frame = |events: Vec<Event>| {
            let mut got = false;
            let mut out = ctx.run_ui(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ui| got = super::super::frame_has_user_input(ui.ctx()),
            );
            out.textures_delta.clear();
            got
        };
        let pos = Pos2::new(10.0, 10.0);
        let button = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        assert!(!frame(vec![]));
        assert!(!frame(vec![Event::PointerMoved(pos)]), "hover only");
        assert!(frame(vec![button(true)]), "press");
        assert!(frame(vec![Event::PointerMoved(pos)]), "drag while held");
        assert!(frame(vec![button(false)]), "release (the click)");
        assert!(!frame(vec![Event::PointerMoved(pos)]));
    }

    /// A button held over a text pane is not the user's settings change
    /// (0.7.0 review): only buttons away from the text count.
    #[test]
    fn buttons_over_the_text_are_not_user_input() {
        use eframe::egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Sense};
        let ctx = Context::default();
        let text = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(100.0, 100.0));
        let frame = |events: Vec<Event>| {
            let mut got = false;
            let mut out = ctx.run_ui(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    // The text pane (its id is what the check looks up).
                    ui.interact(text, crate::editor::Editor::pane_id(0), Sense::drag());
                    got = super::super::frame_has_user_input(ui.ctx());
                },
            );
            out.textures_delta.clear();
            got
        };
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let inside = Pos2::new(10.0, 10.0);
        let outside = Pos2::new(300.0, 300.0);
        frame(vec![Event::PointerMoved(inside)]);
        assert!(!frame(vec![button(inside, true)]), "press on the text");
        assert!(
            !frame(vec![Event::PointerMoved(inside)]),
            "held on the text"
        );
        assert!(!frame(vec![button(inside, false)]), "release on the text");
        frame(vec![Event::PointerMoved(outside)]);
        assert!(frame(vec![button(outside, true)]), "press elsewhere");
        assert!(frame(vec![Event::PointerMoved(outside)]), "held elsewhere");
        assert!(frame(vec![button(outside, false)]), "release elsewhere");
        // Keys count anywhere.
        frame(vec![Event::PointerMoved(inside)]);
        assert!(frame(vec![Event::Text("a".into())]));
    }

    /// `run_transform` goes through the same gate as `run_command`: the
    /// settings guard runs without approval.
    #[test]
    fn transforms_run_by_the_ai_are_guarded() {
        use eframe::egui::RawInput;
        let mut t = start("guard-transform");
        t.app.tabs[0].doc.insert(0, "abc\n").unwrap();
        let ctx = t.ctx.clone();
        let mut out = ctx.run_ui(RawInput::default(), |ui| {
            let r = t.app.tool_transform(
                ui.ctx(),
                &json!({"id": "convert.upper", "scope": "document"}),
                false,
            );
            assert!(matches!(r, ToolExec::Done(Ok(_))), "{:?}", r_text(&r));
        });
        out.textures_delta.clear();
        assert!(t.app.agent_guard.is_some(), "guarded");
        assert_eq!(t.app.tabs[0].doc.text(0..4), "ABC\n");
        while t.app.agent_guard.is_some() {
            t.app.agent_guard_tick(false, 0.0);
        }
    }

    fn r_text(r: &ToolExec) -> String {
        match r {
            ToolExec::Done(Ok(s)) | ToolExec::Done(Err(s)) => s.clone(),
            ToolExec::Approval(_) => "approval".into(),
            _ => "pending".into(),
        }
    }

    /// Starts the MCP server on a free port.
    fn mcp_on(t: &mut T) -> u16 {
        t.app.side.mcp_port = 0;
        t.app.side.mcp_enabled = true;
        t.app.mcp_sync(&t.ctx.clone());
        t.app.side.mcp.as_ref().expect("server started").port
    }

    /// A `tools/call` of `run_command` over HTTP, answered on another
    /// thread: the JSON-RPC reply once the app answers.
    fn mcp_call(port: u16, token: &str, cmd: &str) -> std::thread::JoinHandle<Value> {
        let token = token.to_string();
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "run_command", "arguments": {"id": cmd}}})
        .to_string();
        std::thread::spawn(move || {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
            write!(
                s,
                "POST /mcp HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\nauthorization: Bearer {token}\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            let json = out.split("\r\n\r\n").nth(1).unwrap_or("null");
            serde_json::from_str(json).unwrap_or(Value::Null)
        })
    }

    /// Runs the queued tool calls until one asks for approval.
    fn until_approval(t: &mut T) -> (String, bool) {
        for _ in 0..2000 {
            t.app.mcp_take_calls();
            t.app.agent_jobs(&t.ctx.clone());
            if let Some(a) = &t.app.side.agent.approval {
                return (a.title.clone(), a.external);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("no approval card");
    }

    fn reject(t: &mut T) {
        t.app.side.agent.approval.as_mut().unwrap().decision = Some(false);
        t.app.agent_jobs(&t.ctx.clone());
        assert!(t.app.side.current.is_none());
    }

    /// `run_command file.save_all` and `macro.run` stop at an
    /// approval card both from the built-in agent and through the MCP
    /// server; nothing runs when the user says no (H3).
    #[test]
    fn writes_and_macros_need_approval_from_agent_and_mcp() {
        let mut t = start("approval");
        let port = mcp_on(&mut t);
        let token = t.app.side.mcp_token.clone().unwrap();
        for (cmd, name) in [
            ("file.save_all", "Guardar todo"),
            ("macro.run", "Ejecutar la macro actual"),
        ] {
            // Built-in agent.
            let step = t.app.side.agent.push_step(cmd.into(), false);
            t.app.side.jobs.push_back(Job {
                origin: Origin::Agent,
                call: ToolCall {
                    id: "1".into(),
                    name: "run_command".into(),
                    input: json!({ "id": cmd }),
                },
                step,
            });
            let (title, external) = until_approval(&mut t);
            assert!(title.contains(name), "{title}");
            assert!(!external);
            reject(&mut t);
            // MCP.
            let reply = mcp_call(port, &token, cmd);
            let (title, external) = until_approval(&mut t);
            assert!(title.contains(name), "{title}");
            assert!(external, "MCP calls are marked external");
            reject(&mut t);
            let r = reply.join().unwrap();
            assert_eq!(r["result"]["isError"], true, "{r}");
            assert!(r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("rechazado"));
        }
    }

    /// The states the allow-list test runs every allowed command in, so
    /// that commands enabled only with a file, in CSV mode, during a
    /// comparison, with the side panels shown, in the hex view, with
    /// bookmarks / a filter / several carets / a split window / something
    /// to redo, or on JSON data are exercised too.
    const FIXTURES: [&str; 8] = [
        "plain", "edited", "file", "csv", "compare", "panels", "json", "hex",
    ];

    /// A fresh app (state of earlier commands never leaks) in `fixture`
    /// (see [`FIXTURES`]).
    fn fixture(t: &mut T, fixture: &str) {
        let ep = Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
        t.app.tabs.clear();
        // Whole frames save the session: the next fixture starts clean,
        // not from the last one's hot exit.
        let session = t.root.join("session");
        let _ = std::fs::remove_dir_all(&session);
        std::fs::create_dir_all(&session).unwrap();
        t.app = MyEditApp::new(&t.ctx, Launch::default(), ep);
        t.app.agent_catalog_init();
        // Whole frames run in this test: never an update check.
        t.app.settings.check_updates = false;
        let text = "nombre,edad\nana,30\nluis,41\n";
        // A new folder each time: closed documents may still hold their
        // files open for a moment (Windows).
        let dir = t.root.join("files").join(crate::insert::uuid_v4());
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = t.ctx.clone();
        let open = |t: &mut T, name: &str, body: &str| {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            assert!(t.app.open_path_with(p, None), "{name}");
            for _ in 0..2000 {
                let d = &mut t.app.tabs[t.app.active].doc;
                d.poll();
                if matches!(d.load_state(), myedit_core::LoadState::Ready) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!("{name} did not load");
        };
        let run = |t: &mut T, id: &str| t.app.run_command(&ctx, id).unwrap();
        match fixture {
            "plain" => {
                t.app.tabs[0].doc.insert(0, text).unwrap();
            }
            "edited" => {
                let tab = &mut t.app.tabs[0];
                tab.doc.insert(0, text).unwrap();
                tab.doc.insert(0, "x").unwrap();
                tab.doc.undo();
                t.app.find_open = true;
                run(t, "bookmark.toggle");
                run(t, "filter.word");
                run(t, "window.split_vertical");
                t.app.code.locations = Some(crate::code::panels::Locations {
                    title: "Referencias".into(),
                    items: Vec::new(),
                    sel: 0,
                });
                let i = t.app.active;
                let tab = &mut t.app.tabs[i];
                tab.ed.set_caret(&mut tab.doc, 0, false);
                run(t, "edit.add_caret_below");
                return;
            }
            "file" => open(t, "doc.txt", text),
            "csv" => {
                open(t, "datos.csv", text);
                if t.app.tabs[t.app.active].csv.view.is_none() {
                    t.app.csv_toggle();
                }
                assert!(t.app.tabs[t.app.active].csv.view.is_some());
                return;
            }
            "compare" => {
                open(t, "a.txt", "uno\ndos\ntres\n");
                open(t, "b.txt", "uno\nDOS\ntres\ncuatro\n");
                t.app.active = 0;
                run(t, "compare.with_tab");
                for k in 0..2000 {
                    if t.app
                        .compare
                        .session
                        .as_ref()
                        .is_some_and(|s| s.diff().is_some())
                    {
                        break;
                    }
                    assert!(k < 1999, "comparison did not finish");
                    t.app.compare_frame(&ctx, k as f64 * 0.01);
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            "panels" => {
                open(t, "doc.txt", text);
                t.app.side.explorer.open = true;
                t.app.side.explorer.root = Some(dir.clone());
            }
            "json" => {
                open(t, "datos.json", "{\"a\": [1, 2, {\"b\": \"c\"}]}\n");
                // The data panel detects the format while drawing.
                let live: Vec<u64> = t.app.tabs.iter().map(|t| t.id).collect();
                for k in 0..200 {
                    let mut out = ctx.run_ui(Default::default(), |ui| {
                        let tab = &mut t.app.tabs[t.app.active];
                        let _ = t.app.json.show(ui, tab.id, &mut tab.doc, &live);
                    });
                    out.textures_delta.clear();
                    if crate::app::app_commands::json_detected(&t.app).is_ok() {
                        break;
                    }
                    assert!(k < 199, "JSON not detected");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            "hex" => {
                open(t, "doc.txt", text);
                run(t, "view.hex");
            }
            _ => unreachable!(),
        }
        // A selection, so that selection commands are enabled.
        let i = t.app.active;
        let tab = &mut t.app.tabs[i];
        let len = tab.doc.byte_len().min(9);
        tab.ed.select(&mut tab.doc, 0..len);
    }

    /// The commands the AI may run without asking (`compare.with_file` and
    /// `insert.file` aside: they open the system file picker, which would
    /// block a test, and the user chooses the file).
    fn allowed_ids(t: &T) -> Vec<&'static str> {
        t.app
            .cmds
            .reg
            .commands()
            .iter()
            .map(|c| c.id)
            .filter(|id| !crate::agent_tools::is_blocked(id))
            .filter(|id| !crate::agent_tools::needs_approval(id))
            .filter(|id| !["compare.with_file", "insert.file"].contains(id))
            .collect()
    }

    /// Structural guarantee for the allow-list: every command the AI may
    /// run without asking leaves the settings (in memory and on disk) as
    /// they were and does not ask for the clipboard, in every fixture; and
    /// every one of them really ran (was enabled) in at least one fixture,
    /// so a command the fixtures never enable fails here instead of being
    /// silently skipped (finding 3).
    #[test]
    fn allowed_commands_keep_settings_and_clipboard() {
        use eframe::egui::{RawInput, ViewportCommand};
        let mut t = start("allowed");
        let ids = allowed_ids(&t);
        assert!(ids.len() > 100, "{} allowed commands", ids.len());
        let file = crate::settings::settings_path().unwrap();
        let on_disk = |f: &std::path::Path| std::fs::read(f).ok();
        let mut bad = Vec::new();
        let mut ran = std::collections::HashSet::new();
        for fx in FIXTURES {
            for &id in &ids {
                fixture(&mut t, fx);
                let reg = t.app.cmds.reg.clone();
                let c = &reg.commands()[reg.index_of(id).unwrap()];
                if c.is_enabled(&t.app).is_err() {
                    continue;
                }
                // The first fixture that runs it also runs the frames
                // after it (whole frames are slow in debug builds).
                let first = ran.insert(id);
                let before = t.app.settings.clone();
                let file_before = on_disk(&file);
                t.app.settings_dirty = None;
                let ctx = t.ctx.clone();
                crate::settings::take_refused();
                // Through the agent's own path (as the AI runs it), then
                // the whole frames its settings guard lasts, so effects
                // that land on a later frame (replies, timers, window
                // geometry) are seen too.
                let mut paste = false;
                let frames = if first {
                    1 + super::super::AGENT_GUARD_FRAMES
                } else {
                    1
                };
                for k in 0..frames {
                    let mut out = ctx.run_ui(RawInput::default(), |ui| {
                        if k == 0 {
                            let r = t.app.tool_command(ui.ctx(), &json!({ "id": id }), false);
                            assert!(!matches!(r, ToolExec::Approval(_)), "{id} asked");
                        } else {
                            crate::app::Window::frame(&mut t.app, ui, None);
                        }
                    });
                    out.textures_delta.clear();
                    paste |= out.viewport_output.values().any(|v| {
                        v.commands
                            .iter()
                            .any(|c| matches!(c, ViewportCommand::RequestPaste))
                    });
                }
                let refused = crate::settings::take_refused();
                if refused > 0 {
                    bad.push(format!(
                        "{id} ({fx}): {refused} settings writes refused by the guard"
                    ));
                }
                if t.app.settings != before {
                    bad.push(format!("{id} ({fx}): changes the settings"));
                }
                if t.app.settings_dirty.is_some() || on_disk(&file) != file_before {
                    bad.push(format!("{id} ({fx}): saves the settings"));
                }
                if paste {
                    bad.push(format!("{id} ({fx}): reads the clipboard"));
                }
                t.app.settings = before;
                t.app.settings_dirty = None;
            }
        }
        t.app.tabs.clear();
        let never: Vec<&str> = ids.iter().copied().filter(|id| !ran.contains(id)).collect();
        assert!(
            bad.is_empty() && never.is_empty(),
            "allowed without approval:\n{}\n\nnever enabled in any fixture (add a fixture or require approval):\n{}",
            bad.join("\n"),
            never.join("\n")
        );
    }

    /// The app's source files (tests and e2e drivers left out), by path.
    fn app_sources() -> Vec<(String, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                let name = p.to_string_lossy().replace('\\', "/");
                if p.is_dir() {
                    walk(&p, out);
                } else if name.ends_with(".rs")
                    && !name.ends_with("_e2e.rs")
                    && !name.ends_with("tests.rs")
                {
                    let mut t = std::fs::read_to_string(&p).unwrap();
                    if let Some(i) = t.find("#[cfg(test)]\nmod tests") {
                        t.truncate(i);
                    }
                    out.push((name, t));
                }
            }
        }
        let mut out = Vec::new();
        walk(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut out,
        );
        out
    }

    /// End (exclusive) of the bracket opened at `i`.
    fn closing(t: &str, i: usize) -> usize {
        let b = t.as_bytes();
        let (open, close) = match b[i] {
            b'(' => (b'(', b')'),
            b'[' => (b'[', b']'),
            _ => (b'{', b'}'),
        };
        let mut depth = 0;
        for (k, &c) in b.iter().enumerate().skip(i) {
            if c == open {
                depth += 1;
            } else if c == close {
                depth -= 1;
                if depth == 0 {
                    return k + 1;
                }
            }
        }
        t.len()
    }

    /// Commands found by the static scan whose flagged path is never taken
    /// for them (checked by the fixtures of the dynamic test), with why.
    const SCAN_REVIEWED: [(&str, &str); 2] = [
        // start_compare opens a file only for CompareTarget::File
        // (compare.with_file, which needs approval).
        ("compare.with_tab", "open_path_now"),
        ("compare.with_saved", "open_path_now"),
    ];

    /// Static backstop for the allow-list: from the registration of every
    /// allowed command, the functions it can reach (calls of the app's
    /// methods and free functions, at any depth) never ask for the
    /// clipboard, mark or save the settings, or change a setting.
    ///
    /// Limits (by design; the runtime guard of `agent_guard_tick`, checked
    /// by `allowed_commands_keep_settings_and_clipboard`, covers them): a
    /// name defined more than once (`new`, `show`...) is not followed
    /// (following every definition flags nearly every command), nor are
    /// methods of other values (`self.x.method()`), closures stored
    /// elsewhere, or work done later from a reply (LSP, jobs). A hit is
    /// either a command that must need approval or a reviewed false
    /// positive.
    #[test]
    fn allowed_commands_reach_no_settings_or_clipboard_code() {
        use regex::Regex;
        let t = start("scan");
        let ids = allowed_ids(&t);
        let transforms: Vec<&str> = crate::transforms_ui::commands()
            .iter()
            .map(|c| c.id)
            .collect();
        let files = app_sources();
        let strings = Regex::new(r#""(?:[^"\\]|\\.)*""#).unwrap();
        let fn_def = Regex::new(r"\bfn ([a-z_][a-z0-9_]*)\b").unwrap();
        let ident = Regex::new(r"\b[a-z_][a-z0-9_]*\b").unwrap();
        // Names `body` calls (or, at the registration, also names as
        // function references): free functions and the app's methods
        // (`a.` / `self.` / `app.`), not methods of other values.
        let called = |body: &str, refs: bool| -> Vec<String> {
            let mut out = Vec::new();
            for m in ident.find_iter(body) {
                let before = &body[..m.start()];
                let method = before.ends_with('.');
                if method
                    && !["a.", "self.", "app."].iter().any(|r| {
                        before.ends_with(r)
                            && !before[..before.len() - r.len()]
                                .ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '.')
                    })
                {
                    continue;
                }
                let after = body[m.end()..].trim_start();
                if after.starts_with('(') || (refs && !after.starts_with(':')) {
                    out.push(m.as_str().to_string());
                }
            }
            out
        };
        let bad = Regex::new(
            r"RequestPaste|mark_settings|save_side_settings|settings\.save\(\)|settings_dirty|arboard|settings\.[\w.]+\s*(?:=[^=]|\+=|-=)|settings\.[\w.]*\.?(?:add_|push|insert|remove|clear|set_)\w*\(",
        )
        .unwrap();
        // Function bodies by name (strings blanked).
        let mut defs: std::collections::HashMap<&str, Vec<String>> = Default::default();
        for (_, t) in &files {
            for m in fn_def.captures_iter(t) {
                let start = m.get(0).unwrap().start();
                let (Some(brace), semi) = (t[start..].find('{'), t[start..].find(';')) else {
                    continue;
                };
                if semi.is_some_and(|s| s < brace) {
                    continue;
                }
                let body = &t[start..closing(t, start + brace)];
                defs.entry(m.get(1).unwrap().as_str())
                    .or_default()
                    .push(strings.replace_all(body, "\"\"").into_owned());
            }
        }
        let body_of = |name: &str| {
            defs.get(name)
                .filter(|d| d.len() == 1)
                .map(|d| d[0].clone())
        };
        // The registration of `id`: the call or literal its id is written
        // in; generated ids: their generic registration.
        let registration = |id: &str| -> Vec<String> {
            let lit = format!("\"{id}\"");
            let mut out = Vec::new();
            for (_, t) in &files {
                for (at, _) in t.match_indices(&lit) {
                    let b = t.as_bytes();
                    let (mut k, mut depth) = (at, 0i32);
                    while k > 0 {
                        k -= 1;
                        match b[k] {
                            b')' | b'}' | b']' => depth += 1,
                            b'(' | b'{' | b'[' if depth == 0 => break,
                            b'(' | b'{' | b'[' => depth -= 1,
                            _ => {}
                        }
                    }
                    out.push(
                        strings
                            .replace_all(&t[k..closing(t, k)], "\"\"")
                            .into_owned(),
                    );
                }
            }
            // Generated ids: their generic registration too.
            if id.starts_with("view.syntax.") {
                out.extend(body_of("run_lang"));
            }
            if transforms.contains(&id) {
                out.extend(body_of("register_transforms"));
            }
            out
        };
        let scan = |id: &str| -> Vec<String> {
            let mut hits = Vec::new();
            let regs = registration(id);
            if regs.is_empty() {
                hits.push(format!("{id}: registration not found (teach this scan)"));
                return hits;
            }
            let mut seen = std::collections::HashSet::new();
            // Breadth first: each function is first reached at its least
            // depth.
            let mut stack: std::collections::VecDeque<(String, usize, Vec<String>)> =
                regs.into_iter().map(|r| (r, 0, vec![])).collect();
            while let Some((body, depth, path)) = stack.pop_front() {
                if let Some(m) = bad.find(&body) {
                    let via = path.last().map_or("", |s| s.as_str());
                    if !SCAN_REVIEWED.contains(&(id, via)) {
                        hits.push(format!("{id}: {} via {}", m.as_str(), path.join(" > ")));
                    }
                    continue;
                }
                // No depth limit: `seen` stops cycles and repeats.

                for name in called(&body, depth == 0) {
                    let name = name.as_str();
                    if !seen.insert(name.to_string()) {
                        continue;
                    }
                    if let Some(b) = body_of(name) {
                        let mut p = path.clone();
                        p.push(name.to_string());
                        stack.push_back((b, depth + 1, p));
                    }
                }
            }
            hits
        };
        // The scanner finds the leaks the verifier reported.
        for id in [
            "explorer.reveal",
            "csv.paste_columns",
            "edit.paste",
            "view.word_wrap",
        ] {
            assert!(!scan(id).is_empty(), "the scan misses {id}");
        }
        let hits: Vec<String> = ids.iter().flat_map(|id| scan(id)).collect();
        assert!(
            hits.is_empty(),
            "allowed commands that reach settings or clipboard code:\n{}",
            hits.join("\n")
        );
    }

    /// "Nuevo token" replaces the token inside the running server: same
    /// port, old token refused, new one accepted and shown (M7).
    #[test]
    fn new_mcp_token_keeps_the_server_running() {
        let mut t = start("token");
        let port = mcp_on(&mut t);
        let old = t.app.side.mcp_token.clone().unwrap();
        t.app.mcp_change(&t.ctx.clone(), McpChange::NewToken);
        t.app.mcp_sync(&t.ctx.clone());
        let view = t.app.mcp_view();
        let new = view.token.clone().expect("new token shown");
        assert_ne!(new, old);
        assert_eq!(view.port, port);
        assert!(view.error.is_none(), "{:?}", view.error);
        assert!(view.url.is_some());
        // Old token: refused by the server itself (never reaches the app).
        let r = mcp_call(port, &old, "edit.undo").join().unwrap();
        assert_eq!(r, json!({"error": "unauthorized"}));
        // New token: reaches the app.
        let reply = mcp_call(port, &new, "file.save_all");
        until_approval(&mut t);
        reject(&mut t);
        assert_eq!(reply.join().unwrap()["result"]["isError"], true);
    }

    /// A port still held when the server starts is retried a few times
    /// before the error is shown.
    #[test]
    fn mcp_start_retries_a_busy_port() {
        let mut t = start("retry");
        let busy = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = busy.local_addr().unwrap().port();
        t.app.side.mcp_port = port;
        t.app.side.mcp_enabled = true;
        t.app.mcp_sync(&t.ctx.clone());
        assert!(t.app.side.mcp.is_none());
        assert!(t.app.side.mcp_error.is_none(), "first failure is retried");
        drop(busy);
        for _ in 0..100 {
            t.app.mcp_sync(&t.ctx.clone());
            if t.app.side.mcp.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(t.app.side.mcp.as_ref().map(|s| s.port), Some(port));
    }
}
