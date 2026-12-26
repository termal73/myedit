//! The "IA" side panel: the agent chat (streamed answers, tool calls shown
//! as readable steps, approvals, Stop), the "Conectar IA" wizard and the
//! "Servidor MCP" dialog.
//!
//! Without a connection the panel only shows a friendly "Conectar IA"
//! empty state; nothing else of the AI appears in the UI. The tools run in
//! the app (agent_exec.rs, driven from side_commands.rs); this module owns
//! the conversation and the model requests, which run on a worker thread.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{
    self, Align, Button, Color32, Context, Key, Layout, RichText, ScrollArea, TextEdit, Ui,
};
use myedit_ai::agent::{Conversation, Next, ToolOutput, MAX_TURNS};
use myedit_ai::connection::{
    default_local_candidates, detect_local, LocalServer, CLAUDE_MODELS, OPENAI_PRESETS,
};
use myedit_ai::{
    keystore, AiError, ChatRequest, ChatResponse, Connection, ModelInfo, ProviderKind, StreamEvent,
    ToolCall, ToolSpec,
};

/// One line of the transcript.
#[derive(Clone, Debug)]
pub enum Entry {
    User(String),
    Assistant(String),
    Step {
        title: String,
        /// Started by an external agent (MCP).
        external: bool,
        state: StepState,
        detail: String,
    },
    Notice {
        text: String,
        error: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    Running,
    Waiting,
    Ok,
    Failed,
    Rejected,
}

/// A destructive action waiting for the user.
pub struct ApprovalView {
    pub title: String,
    pub preview: String,
    pub external: bool,
    pub decision: Option<bool>,
}

enum Msg {
    Event(StreamEvent),
    Done(Result<ChatResponse, AiError>),
}

struct ModelRun {
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    /// Entry index of the assistant text being streamed.
    text_entry: Option<usize>,
    status: String,
}

pub enum AgentAction {
    /// Run these tool calls (in order) and report with `add_result`.
    Calls(Vec<ToolCall>),
    /// The user pressed Stop: drop the queued agent calls.
    Stop,
    /// Connection saved / removed: store the settings.
    ConnectionChanged,
    /// MCP server settings changed.
    Mcp(McpChange),
    Message(String),
}

pub enum McpChange {
    Enable(bool),
    Port(u16),
    NewToken,
}

/// What the MCP dialog shows (owned by the glue).
pub struct McpView {
    pub enabled: bool,
    pub port: u16,
    pub url: Option<String>,
    pub token: Option<String>,
    pub error: Option<String>,
    pub exe: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WizStep {
    Provider,
    Details,
    Model,
}

/// The "Conectar IA" wizard.
pub struct Wizard {
    step: WizStep,
    kind: ProviderKind,
    preset: usize,
    base_url: String,
    key: String,
    scan: Option<Receiver<Vec<LocalServer>>>,
    found: Vec<LocalServer>,
    test: Option<Receiver<Result<Vec<ModelInfo>, AiError>>>,
    models: Vec<ModelInfo>,
    model: String,
    filter: String,
    error: Option<String>,
}

impl Wizard {
    fn new(current: Option<&Connection>) -> Wizard {
        let (kind, base, model) = match current {
            Some(c) => (c.kind, c.base_url.clone(), c.model.clone()),
            None => (ProviderKind::Anthropic, String::new(), String::new()),
        };
        let preset = OPENAI_PRESETS
            .iter()
            .position(|p| !p.1.is_empty() && p.1 == base)
            .unwrap_or(if base.is_empty() { 0 } else { 2 });
        Wizard {
            step: WizStep::Provider,
            kind,
            preset,
            base_url: base,
            key: String::new(),
            scan: None,
            found: Vec::new(),
            test: None,
            models: Vec::new(),
            model,
            filter: String::new(),
            error: None,
        }
    }

    /// The endpoint being configured.
    fn endpoint(&self) -> String {
        match self.kind {
            ProviderKind::Anthropic => String::new(),
            ProviderKind::OpenAi if self.preset < 2 => OPENAI_PRESETS[self.preset].1.to_string(),
            _ => self.base_url.trim().trim_end_matches('/').to_string(),
        }
    }
}

pub struct AgentUi {
    pub open: bool,
    pub conn: Option<Connection>,
    pub key_dir: Option<PathBuf>,
    /// Anthropic base URL (tests point it at a mock server).
    pub anthropic_base: String,
    /// Local servers probed by the wizard (tests use mock URLs).
    pub local_candidates: Vec<(String, String)>,
    pub system: String,
    pub tools: Vec<ToolSpec>,
    pub entries: Vec<Entry>,
    pub approval: Option<ApprovalView>,
    pub wizard: Option<Wizard>,
    pub mcp_open: bool,
    conv: Conversation,
    pub input: String,
    focus_input: bool,
    run: Option<ModelRun>,
    turns: usize,
    /// Tool calls of the current turn still without a result.
    awaiting: Vec<String>,
    results: Vec<(String, ToolOutput)>,
    actions: Vec<AgentAction>,
}

const SUGGESTIONS: [&str; 3] = [
    "Resume el documento activo",
    "Busca errores o líneas repetidas",
    "Explica qué puedes hacer en My Edit",
];

impl AgentUi {
    pub fn new(key_dir: Option<PathBuf>) -> AgentUi {
        #[allow(unused_mut)]
        let mut anthropic_base = myedit_ai::DEFAULT_BASE_URL.to_string();
        // Test builds only: point the client at a local mock server.
        #[cfg(feature = "e2e")]
        if let Some(u) = std::env::var("MYEDIT_AI_BASE_URL")
            .ok()
            .filter(|u| !u.is_empty())
        {
            anthropic_base = u;
        }
        AgentUi {
            open: false,
            conn: None,
            key_dir,
            anthropic_base,
            local_candidates: default_local_candidates(),
            system: String::new(),
            tools: Vec::new(),
            entries: Vec::new(),
            approval: None,
            wizard: None,
            mcp_open: false,
            conv: Conversation::default(),
            input: String::new(),
            focus_input: false,
            run: None,
            turns: 0,
            awaiting: Vec::new(),
            results: Vec::new(),
            actions: Vec::new(),
        }
    }

    pub fn connected(&self) -> bool {
        self.conn.is_some()
    }

    /// A model request or tool calls of the agent are in progress.
    pub fn is_busy(&self) -> bool {
        self.run.is_some() || !self.awaiting.is_empty()
    }

    pub fn modal_open(&self) -> bool {
        self.wizard.is_some() || self.mcp_open
    }

    pub fn open_wizard(&mut self) {
        self.wizard = Some(Wizard::new(self.conn.as_ref()));
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        if self.open {
            self.focus_input = true;
        }
    }

    pub fn new_conversation(&mut self) {
        self.stop();
        self.conv = Conversation::default();
        self.entries.clear();
        self.focus_input = true;
    }

    fn key(&self, kind: ProviderKind) -> Option<String> {
        self.key_dir
            .as_deref()
            .and_then(|d| keystore::load_secret(d, kind.secret_name()))
    }

    /// Sends the user's message (`input` when `text` is `None`).
    pub fn send(&mut self, ctx: &Context, text: Option<String>) {
        let text = text.unwrap_or_else(|| std::mem::take(&mut self.input));
        let text = text.trim().to_string();
        if text.is_empty() || self.is_busy() || self.conn.is_none() {
            return;
        }
        self.conv.push_user(&text);
        self.entries.push(Entry::User(text));
        self.turns = 0;
        self.request(ctx);
    }

    /// Starts the next model request on a worker thread.
    fn request(&mut self, ctx: &Context) {
        let Some(conn) = self.conn.clone() else {
            return;
        };
        self.turns += 1;
        if self.turns > MAX_TURNS {
            self.notice(
                format!("El agente se ha detenido tras {MAX_TURNS} pasos. Pídele que continúe si hace falta."),
                true,
            );
            return;
        }
        let key = self.key(conn.kind);
        if conn.kind.needs_key() && key.is_none() {
            self.notice(
                "Falta la clave de API: vuelve a conectar la IA.".into(),
                true,
            );
            return;
        }
        let provider = conn.provider(&self.anthropic_base, key);
        let req = ChatRequest {
            model: conn.model.clone(),
            system: self.system.clone(),
            messages: self.conv.messages.clone(),
            tools: self.tools.clone(),
            max_tokens: myedit_ai::MAX_TOKENS,
        };
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let tx2 = tx.clone();
            let ctx3 = ctx2.clone();
            let r = provider.chat(&req, &c2, &mut |e| {
                let _ = tx2.send(Msg::Event(e));
                ctx3.request_repaint();
            });
            let _ = tx.send(Msg::Done(r));
            ctx2.request_repaint();
        });
        self.run = Some(ModelRun {
            rx,
            cancel,
            text_entry: None,
            status: "Pensando…".into(),
        });
    }

    fn notice(&mut self, text: String, error: bool) {
        self.entries.push(Entry::Notice { text, error });
    }

    /// Drains the model stream; queues tool calls as an action.
    pub fn poll(&mut self) {
        let Some(run) = &mut self.run else {
            return;
        };
        let mut done = None;
        loop {
            match run.rx.try_recv() {
                Ok(Msg::Event(StreamEvent::Text(t))) => {
                    match run.text_entry {
                        Some(i) => {
                            if let Some(Entry::Assistant(s)) = self.entries.get_mut(i) {
                                *s += &t;
                            }
                        }
                        None => {
                            self.entries.push(Entry::Assistant(t));
                            run.text_entry = Some(self.entries.len() - 1);
                        }
                    }
                    run.status = "Escribiendo…".into();
                }
                Ok(Msg::Event(StreamEvent::Working)) => {}
                Ok(Msg::Event(StreamEvent::ToolInput(name))) => {
                    run.status = format!("Preparando {name}…");
                }
                Ok(Msg::Done(r)) => {
                    done = Some(r);
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    done = Some(Err(AiError("La petición terminó sin respuesta".into())));
                    break;
                }
            }
        }
        let Some(r) = done else {
            return;
        };
        let cancelled = run.cancel.load(Ordering::Relaxed);
        self.run = None;
        match r {
            Ok(resp) if resp.cancelled || cancelled => {}
            Ok(resp) => match self.conv.after_response(resp.content, resp.stop) {
                Next::Tools(calls) => {
                    self.awaiting = calls.iter().map(|c| c.id.clone()).collect();
                    self.results.clear();
                    self.actions.push(AgentAction::Calls(calls));
                }
                Next::Done(stop) => {
                    if let Some(n) = stop.note() {
                        self.notice(n.into(), false);
                    }
                }
            },
            Err(e) => self.notice(e.0, true),
        }
    }

    /// Result of agent call `id`; when the last one arrives the results go
    /// back to the model.
    pub fn add_result(&mut self, ctx: &Context, id: &str, out: ToolOutput) {
        if !self.awaiting.iter().any(|a| a == id) || self.results.iter().any(|r| r.0 == id) {
            return;
        }
        self.results.push((id.to_string(), out));
        if self.results.len() == self.awaiting.len() {
            let mut res = std::mem::take(&mut self.results);
            // Same order as the calls.
            res.sort_by_key(|(id, _)| self.awaiting.iter().position(|a| a == id));
            self.awaiting.clear();
            self.conv.push_results(res);
            self.request(ctx);
        }
    }

    /// Stops the request and the agent's pending calls.
    pub fn stop(&mut self) {
        if let Some(r) = self.run.take() {
            r.cancel.store(true, Ordering::Relaxed);
            self.notice("Detenido.".into(), false);
        }
        if !self.awaiting.is_empty() {
            let mut res = std::mem::take(&mut self.results);
            for id in std::mem::take(&mut self.awaiting) {
                if !res.iter().any(|r| r.0 == id) {
                    res.push((id, Err("Detenido por el usuario".into())));
                }
            }
            self.conv.push_results(res);
            self.notice("Detenido.".into(), false);
            self.actions.push(AgentAction::Stop);
        }
        for e in &mut self.entries {
            if let Entry::Step { state, .. } = e {
                if matches!(state, StepState::Running | StepState::Waiting) {
                    *state = StepState::Rejected;
                }
            }
        }
        if self.approval.as_ref().is_some_and(|a| !a.external) {
            self.approval = None;
        }
    }

    pub fn push_step(&mut self, title: String, external: bool) -> usize {
        self.entries.push(Entry::Step {
            title,
            external,
            state: StepState::Running,
            detail: String::new(),
        });
        self.entries.len() - 1
    }

    pub fn set_step(&mut self, i: usize, st: StepState, detail: Option<&str>) {
        if let Some(Entry::Step {
            state, detail: d, ..
        }) = self.entries.get_mut(i)
        {
            *state = st;
            if let Some(x) = detail {
                *d = x.chars().take(4000).collect();
            }
        }
    }

    pub fn ask(&mut self, title: String, preview: String, external: bool) {
        self.open = true;
        self.approval = Some(ApprovalView {
            title,
            preview,
            external,
            decision: None,
        });
    }

    /// The user's answer to the current approval, once given.
    pub fn take_decision(&mut self) -> Option<bool> {
        let d = self.approval.as_ref()?.decision?;
        self.approval = None;
        Some(d)
    }

    pub fn take_actions(&mut self) -> Vec<AgentAction> {
        std::mem::take(&mut self.actions)
    }

    // ------------------------------------------------------------------
    // Panel
    // ------------------------------------------------------------------

    /// Draws the panel (when open) and the dialogs. `answer` draws the
    /// one-shot AI commands' answer card (ai_ui.rs) inside the panel.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        mcp: &McpView,
        answer: &mut dyn FnMut(&mut Ui),
    ) -> Vec<AgentAction> {
        self.poll();
        self.wizard_ui(ctx);
        self.mcp_ui(ctx, mcp);
        if self.open {
            egui::Panel::right("agent-panel")
                .resizable(true)
                .default_size(400.0)
                .size_range(300.0..=900.0)
                .show(ui, |ui| self.panel(ui, ctx, mcp, answer));
        }
        if self.run.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        self.take_actions()
    }

    fn panel(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        mcp: &McpView,
        answer: &mut dyn FnMut(&mut Ui),
    ) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("IA").strong().size(15.0));
            if let Some(c) = &self.conn {
                let label = c.label();
                if ui
                    .add(Button::new(RichText::new(&label).small()).frame(false))
                    .on_hover_text("Cambiar la conexión (proveedor y modelo)")
                    .clicked()
                {
                    self.open_wizard();
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .small_button("✕")
                    .on_hover_text("Cerrar el panel")
                    .clicked()
                {
                    self.open = false;
                }
                ui.menu_button("⋯", |ui| {
                    if self.conn.is_some() {
                        if ui.button("Nueva conversación").clicked() {
                            self.new_conversation();
                            ui.close();
                        }
                        if ui.button("Cambiar conexión…").clicked() {
                            self.open_wizard();
                            ui.close();
                        }
                    } else if ui.button("Conectar IA…").clicked() {
                        self.open_wizard();
                        ui.close();
                    }
                    if ui.button("Servidor MCP para agentes externos…").clicked() {
                        self.mcp_open = true;
                        ui.close();
                    }
                    if self.conn.is_some() {
                        ui.separator();
                        if ui.button("Desconectar la IA").clicked() {
                            self.disconnect();
                            ui.close();
                        }
                    }
                });
                if mcp.url.is_some() {
                    ui.label(RichText::new("MCP activo").small().weak())
                        .on_hover_text("Hay un servidor MCP escuchando para agentes externos");
                }
            });
        });
        ui.separator();

        if self.conn.is_none() && self.entries.is_empty() && self.approval.is_none() {
            answer(ui);
            self.empty_state(ui);
            return;
        }

        // Composer at the bottom, transcript in the rest.
        egui::Panel::bottom("agent-composer")
            .show_separator_line(false)
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(0, 6)))
            .show(ui, |ui| self.composer(ui, ctx));
        ScrollArea::vertical()
            .id_salt("agent-transcript")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                answer(ui);
                if self.entries.is_empty() && self.conn.is_some() {
                    self.suggestions(ui, ctx);
                }
                self.transcript(ui);
                self.approval_card(ui);
                if let Some(r) = &self.run {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new(&r.status).weak());
                    });
                }
            });
    }

    fn empty_state(&mut self, ui: &mut Ui) {
        ui.add_space(ui.available_height() * 0.18);
        ui.vertical_centered(|ui| {
            ui.set_max_width(300.0);
            ui.label(RichText::new("Trabaja con tus archivos pidiéndoselo a una IA").strong().size(15.0));
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "La IA usa las mismas herramientas que tú: busca, lee por partes archivos de varios GB, \
                     edita y ejecuta comandos. Cada cambio se deshace con Ctrl+Z, y guardar o cerrar \
                     siempre te pide permiso.",
                )
                .weak(),
            );
            ui.add_space(12.0);
            if ui
                .add(Button::new(RichText::new("Conectar IA…").strong()).min_size(egui::vec2(160.0, 30.0)))
                .clicked()
            {
                self.open_wizard();
            }
            ui.add_space(10.0);
            ui.label(
                RichText::new(
                    "Claude, servicios compatibles con OpenAI o un modelo local (Ollama, LM Studio, llama.cpp). \
                     My Edit funciona igual sin IA.",
                )
                .small()
                .weak(),
            );
        });
    }

    fn suggestions(&mut self, ui: &mut Ui, ctx: &Context) {
        ui.add_space(8.0);
        ui.label(RichText::new("¿Qué quieres hacer?").strong());
        ui.add_space(4.0);
        for s in SUGGESTIONS {
            if ui
                .add(Button::new(RichText::new(s).small()).corner_radius(10.0))
                .clicked()
            {
                self.send(ctx, Some(s.to_string()));
            }
        }
        ui.add_space(8.0);
    }

    fn transcript(&mut self, ui: &mut Ui) {
        let vis = ui.visuals().clone();
        for (i, e) in self.entries.iter().enumerate() {
            match e {
                Entry::User(t) => {
                    ui.add_space(6.0);
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        egui::Frame::NONE
                            .fill(vis.widgets.inactive.weak_bg_fill)
                            .corner_radius(10.0)
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.set_max_width(ui.available_width() * 0.85);
                                ui.add(egui::Label::new(t.as_str()).wrap().selectable(true));
                            });
                    });
                    ui.add_space(4.0);
                }
                Entry::Assistant(t) => {
                    rich_text(ui, t);
                    ui.add_space(2.0);
                }
                Entry::Step {
                    title,
                    external,
                    state,
                    detail,
                } => {
                    ui.horizontal(|ui| {
                        match state {
                            StepState::Running => {
                                ui.add(egui::Spinner::new().size(12.0));
                            }
                            StepState::Ok => {
                                ui.label(RichText::new("✓").color(vis.weak_text_color()));
                            }
                            StepState::Failed => {
                                ui.label(RichText::new("✕").color(vis.error_fg_color));
                            }
                            StepState::Waiting => {
                                ui.label(RichText::new("●").color(vis.warn_fg_color));
                            }
                            StepState::Rejected => {
                                ui.label(RichText::new("–").color(vis.weak_text_color()));
                            }
                        }
                        let mut t = RichText::new(title).small();
                        if *state == StepState::Failed {
                            t = t.color(vis.error_fg_color);
                        }
                        if detail.is_empty() {
                            ui.label(t);
                        } else {
                            egui::CollapsingHeader::new(t)
                                .id_salt(("agent-step", i))
                                .default_open(false)
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(detail).monospace().small().weak(),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                });
                        }
                        if *external {
                            ui.label(RichText::new("agente externo").small().weak());
                        }
                    });
                }
                Entry::Notice { text, error } => {
                    let mut t = RichText::new(text).small();
                    t = if *error {
                        t.color(vis.error_fg_color)
                    } else {
                        t.weak().italics()
                    };
                    ui.add(egui::Label::new(t).wrap());
                }
            }
        }
    }

    fn approval_card(&mut self, ui: &mut Ui) {
        let Some(a) = &mut self.approval else {
            return;
        };
        let vis = ui.visuals().clone();
        ui.add_space(6.0);
        egui::Frame::NONE
            .fill(vis.extreme_bg_color)
            .stroke(egui::Stroke::new(1.0, vis.warn_fg_color))
            .corner_radius(8.0)
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(&a.title).strong());
                if a.external {
                    ui.label(
                        RichText::new("Lo pide un agente externo conectado por MCP.")
                            .small()
                            .weak(),
                    );
                }
                ui.add_space(4.0);
                ScrollArea::vertical()
                    .id_salt("agent-approval")
                    .max_height(240.0)
                    .show(ui, |ui| {
                        for line in a.preview.lines().take(800) {
                            let color = if line.starts_with('+') && !line.starts_with("+++") {
                                Color32::from_rgb(70, 160, 90)
                            } else if line.starts_with('-') && !line.starts_with("---") {
                                vis.error_fg_color
                            } else {
                                vis.text_color()
                            };
                            ui.label(RichText::new(line).monospace().small().color(color));
                        }
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(Button::new(RichText::new("Permitir").strong()))
                        .clicked()
                    {
                        a.decision = Some(true);
                    }
                    if ui.button("Rechazar").clicked() {
                        a.decision = Some(false);
                    }
                });
            });
    }

    fn composer(&mut self, ui: &mut Ui, ctx: &Context) {
        let busy = self.is_busy();
        let enter = ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
        let te = TextEdit::multiline(&mut self.input)
            .id_salt("agent-input")
            .hint_text("Pide algo a la IA… (Intro envía, Mayús+Intro salto de línea)")
            .desired_rows(2)
            .desired_width(f32::INFINITY)
            .return_key(Some(egui::KeyboardShortcut::new(
                egui::Modifiers::SHIFT,
                Key::Enter,
            )));
        let r = ui.add(te);
        if std::mem::take(&mut self.focus_input) {
            r.request_focus();
        }
        let submit = r.has_focus() && enter;
        ui.horizontal(|ui| {
            if busy {
                if ui.button("Detener").clicked() {
                    self.stop();
                }
            } else {
                let can = !self.input.trim().is_empty();
                if ui.add_enabled(can, Button::new("Enviar")).clicked() || (submit && can) {
                    self.send(ctx, None);
                    self.focus_input = true;
                }
            }
            ui.label(
                RichText::new("Cada cambio de la IA se deshace con Ctrl+Z")
                    .small()
                    .weak(),
            );
        });
    }

    fn disconnect(&mut self) {
        self.stop();
        if let (Some(c), Some(d)) = (&self.conn, &self.key_dir) {
            let _ = keystore::delete_secret(d, c.kind.secret_name());
        }
        self.conn = None;
        self.conv = Conversation::default();
        self.entries.clear();
        self.actions.push(AgentAction::ConnectionChanged);
        self.actions.push(AgentAction::Message(
            "IA desconectada y clave borrada".into(),
        ));
    }

    // ------------------------------------------------------------------
    // "Conectar IA" wizard
    // ------------------------------------------------------------------

    fn has_saved_key(&self, kind: ProviderKind) -> bool {
        self.key_dir
            .as_deref()
            .is_some_and(|d| keystore::has_secret(d, kind.secret_name()))
    }

    /// "Probar conexión": lists the models in the background.
    pub fn wizard_test(&mut self, ctx: &Context) {
        let Some(w) = &mut self.wizard else { return };
        let typed = w.key.trim().to_string();
        let kind = w.kind;
        let saved = self
            .key_dir
            .as_deref()
            .and_then(|d| keystore::load_secret(d, kind.secret_name()));
        let key = if typed.is_empty() { saved } else { Some(typed) };
        if kind.needs_key() && key.is_none() {
            w.error = Some("Escribe la clave de API".into());
            return;
        }
        let url = w.endpoint();
        if kind != ProviderKind::Anthropic
            && !(url.starts_with("http://") || url.starts_with("https://"))
        {
            w.error = Some("Escribe la dirección del servidor (http://… o https://…)".into());
            return;
        }
        let base = if kind == ProviderKind::Anthropic {
            self.anthropic_base.clone()
        } else {
            url
        };
        let (tx, rx) = channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            let p = myedit_ai::connection::provider_for(kind, &base, key);
            let _ = tx.send(p.list_models());
            c.request_repaint();
        });
        w.error = None;
        w.test = Some(rx);
    }

    fn wizard_scan(&mut self, ctx: &Context) {
        let Some(w) = &mut self.wizard else { return };
        let cands = self.local_candidates.clone();
        let (tx, rx) = channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(detect_local(&cands, Duration::from_millis(600)));
            c.request_repaint();
        });
        w.found.clear();
        w.scan = Some(rx);
    }

    /// "Guardar y usar".
    pub fn wizard_save(&mut self) -> Result<(), String> {
        let Some(w) = &self.wizard else { return Ok(()) };
        if w.model.trim().is_empty() {
            return Err("Elige un modelo".into());
        }
        let typed = w.key.trim().to_string();
        if !typed.is_empty() {
            let dir = self
                .key_dir
                .clone()
                .ok_or("No se encuentra la carpeta de configuración")?;
            keystore::save_secret(&dir, w.kind.secret_name(), &typed).map_err(|e| {
                match e.kind() {
                    std::io::ErrorKind::InvalidInput => e.to_string(),
                    _ => format!("No se pudo guardar la clave: {e}"),
                }
            })?;
        }
        self.conn = Some(Connection {
            kind: w.kind,
            base_url: w.endpoint(),
            model: w.model.trim().to_string(),
        });
        self.wizard = None;
        self.open = true;
        self.focus_input = true;
        self.actions.push(AgentAction::ConnectionChanged);
        Ok(())
    }

    fn wizard_poll(&mut self) {
        let Some(w) = &mut self.wizard else { return };
        if let Some(rx) = &w.scan {
            if let Ok(found) = rx.try_recv() {
                w.scan = None;
                if w.base_url.is_empty() {
                    if let Some(f) = found.first() {
                        w.base_url = f.base_url.clone();
                    }
                }
                w.found = found;
            }
        }
        if let Some(rx) = &w.test {
            match rx.try_recv() {
                Ok(Ok(models)) => {
                    w.test = None;
                    let mut models = models;
                    if w.kind == ProviderKind::Anthropic {
                        // Recommended models first, with their labels.
                        for (id, label) in CLAUDE_MODELS.iter().rev() {
                            if let Some(i) = models.iter().position(|m| m.id == *id) {
                                let mut m = models.remove(i);
                                m.label = label.to_string();
                                models.insert(0, m);
                            }
                        }
                    }
                    if models.is_empty() {
                        w.error = Some(
                            "La conexión funciona pero el servidor no ofrece ningún modelo".into(),
                        );
                        return;
                    }
                    if !models.iter().any(|m| m.id == w.model) {
                        w.model = models[0].id.clone();
                    }
                    w.models = models;
                    w.step = WizStep::Model;
                }
                Ok(Err(e)) => {
                    w.test = None;
                    w.error = Some(e.0);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => w.test = None,
            }
        }
    }

    fn wizard_ui(&mut self, ctx: &Context) {
        if self.wizard.is_none() {
            return;
        }
        self.wizard_poll();
        let mut close = false;
        let mut test = false;
        let mut scan = false;
        let mut save = false;
        let saved_key = self
            .wizard
            .as_ref()
            .is_some_and(|w| self.has_saved_key(w.kind));
        let Some(w) = &mut self.wizard else { return };
        let r = egui::Modal::new(egui::Id::unique("agent-wizard")).show(ctx, |ui| {
            ui.set_width(500.0);
            ui.heading(crate::i18n::tr("Conectar IA"));
            let step_name = match w.step {
                WizStep::Provider => "1 de 3 · Elige el proveedor",
                WizStep::Details => "2 de 3 · Datos de conexión",
                WizStep::Model => "3 de 3 · Elige el modelo",
            };
            ui.label(RichText::new(step_name).small().weak());
            ui.add_space(8.0);
            match w.step {
                WizStep::Provider => {
                    for k in ProviderKind::ALL {
                        let sel = w.kind == k;
                        let vis = ui.visuals().clone();
                        let resp = egui::Frame::NONE
                            .fill(if sel { vis.selection.bg_fill.gamma_multiply(0.35) } else { vis.extreme_bg_color })
                            .stroke(if sel { vis.selection.stroke } else { vis.widgets.noninteractive.bg_stroke })
                            .corner_radius(8.0)
                            .inner_margin(egui::Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new(k.title()).strong());
                                ui.label(RichText::new(k.blurb()).small().weak());
                            })
                            .response
                            .interact(egui::Sense::click());
                        if resp.clicked() {
                            if w.kind != k {
                                w.base_url.clear();
                                w.models.clear();
                            }
                            w.kind = k;
                        }
                        if resp.double_clicked() {
                            w.step = WizStep::Details;
                            scan = k == ProviderKind::Local;
                        }
                        ui.add_space(4.0);
                    }
                }
                WizStep::Details => {
                    match w.kind {
                        ProviderKind::Anthropic => {
                            ui.label("Clave de API de Anthropic:");
                        }
                        ProviderKind::OpenAi => {
                            ui.horizontal(|ui| {
                                ui.label("Servicio:");
                                egui::ComboBox::from_id_salt("agent-preset")
                                    .selected_text(OPENAI_PRESETS[w.preset].0)
                                    .show_ui(ui, |ui| {
                                        for (i, p) in OPENAI_PRESETS.iter().enumerate() {
                                            ui.selectable_value(&mut w.preset, i, p.0);
                                        }
                                    });
                            });
                            if w.preset == 2 {
                                ui.add(
                                    TextEdit::singleline(&mut w.base_url)
                                        .hint_text("https://servidor/v1")
                                        .desired_width(f32::INFINITY),
                                );
                            } else {
                                ui.label(RichText::new(OPENAI_PRESETS[w.preset].1).small().weak());
                            }
                            ui.add_space(4.0);
                            ui.label("Clave de API:");
                        }
                        ProviderKind::Local => {
                            ui.horizontal(|ui| {
                                ui.label("Servidores en este equipo:");
                                if w.scan.is_some() {
                                    ui.spinner();
                                } else if ui.small_button("Buscar de nuevo").clicked() {
                                    scan = true;
                                }
                            });
                            if w.scan.is_none() && w.found.is_empty() {
                                ui.label(
                                    RichText::new("No se ha encontrado ninguno. Arranca Ollama, LM Studio o llama-server, o escribe su dirección.")
                                        .small()
                                        .weak(),
                                );
                            }
                            for f in &w.found {
                                let label = format!("{} — {} ({} modelos)", f.name, f.base_url, f.models.len());
                                if ui.radio(w.base_url == f.base_url, label).clicked() {
                                    w.base_url = f.base_url.clone();
                                }
                            }
                            ui.add_space(4.0);
                            ui.label("Dirección:");
                            ui.add(
                                TextEdit::singleline(&mut w.base_url)
                                    .hint_text("http://127.0.0.1:11434/v1")
                                    .desired_width(f32::INFINITY),
                            );
                            ui.add_space(4.0);
                            ui.label(RichText::new("Clave (opcional, solo si tu servidor la pide):").small());
                        }
                    }
                    let hint = if saved_key {
                        "Hay una clave guardada; escribe otra para sustituirla"
                    } else if w.kind == ProviderKind::Anthropic {
                        "sk-ant-…"
                    } else {
                        "clave"
                    };
                    let te = ui.add(
                        TextEdit::singleline(&mut w.key)
                            .password(true)
                            .hint_text(hint)
                            .desired_width(f32::INFINITY),
                    );
                    if te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        test = true;
                    }
                    ui.label(
                        RichText::new(if cfg!(windows) {
                            "La clave se guarda cifrada para tu usuario de Windows (DPAPI), nunca en settings.json."
                        } else {
                            "La clave se guarda en el llavero del sistema o, si no hay, en un archivo solo legible por tu usuario; nunca en settings.json."
                        })
                        .small()
                        .weak(),
                    );
                }
                WizStep::Model => {
                    ui.label(format!("Conexión correcta: {} modelos disponibles.", w.models.len()));
                    if w.models.len() > 10 {
                        ui.add(
                            TextEdit::singleline(&mut w.filter)
                                .hint_text("Filtrar modelos…")
                                .desired_width(f32::INFINITY),
                        );
                    }
                    let f = w.filter.to_lowercase();
                    ScrollArea::vertical()
                        .id_salt("agent-models")
                        .max_height(260.0)
                        .show(ui, |ui| {
                            for m in w.models.iter().filter(|m| {
                                f.is_empty() || m.id.to_lowercase().contains(&f) || m.label.to_lowercase().contains(&f)
                            }) {
                                let text = if m.label == m.id {
                                    m.id.clone()
                                } else {
                                    format!("{} — {}", m.label, m.id)
                                };
                                if ui.selectable_label(w.model == m.id, text).clicked() {
                                    w.model = m.id.clone();
                                }
                            }
                        });
                    if w.kind != ProviderKind::Local {
                        ui.label(
                            RichText::new("Cada petición la inicias tú; el proveedor cobra según su tarifa.")
                                .small()
                                .weak(),
                        );
                    }
                }
            }
            if let Some(e) = &w.error {
                ui.add_space(4.0);
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                match w.step {
                    WizStep::Provider => {
                        if ui.add(Button::new(RichText::new("Siguiente").strong())).clicked() {
                            w.step = WizStep::Details;
                            w.error = None;
                            scan = w.kind == ProviderKind::Local;
                        }
                    }
                    WizStep::Details => {
                        let testing = w.test.is_some();
                        if ui
                            .add_enabled(!testing, Button::new(RichText::new("Probar conexión").strong()))
                            .clicked()
                        {
                            test = true;
                        }
                        if testing {
                            ui.spinner();
                        }
                        if ui.button("Atrás").clicked() {
                            w.step = WizStep::Provider;
                            w.error = None;
                        }
                    }
                    WizStep::Model => {
                        if ui.add(Button::new(RichText::new("Guardar y usar").strong())).clicked() {
                            save = true;
                        }
                        if ui.button("Atrás").clicked() {
                            w.step = WizStep::Details;
                        }
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Cancelar").clicked() {
                        close = true;
                    }
                });
            });
        });
        if r.should_close() {
            close = true;
        }
        if close {
            self.wizard = None;
            return;
        }
        if scan {
            self.wizard_scan(ctx);
        }
        if test {
            self.wizard_test(ctx);
        }
        if save {
            if let Err(e) = self.wizard_save() {
                if let Some(w) = &mut self.wizard {
                    w.error = Some(e);
                }
            }
        }
    }

    /// e2e: opens the wizard on "Servidor local" and scans the candidates.
    #[cfg(feature = "e2e")]
    pub fn e2e_local_wizard(&mut self, ctx: &Context) {
        let mut w = Wizard::new(None);
        w.kind = ProviderKind::Local;
        w.step = WizStep::Details;
        self.wizard = Some(w);
        self.wizard_scan(ctx);
    }

    /// e2e: (servers found, chosen URL, models listed, on the model step).
    #[cfg(feature = "e2e")]
    pub fn e2e_wizard_state(&self) -> Option<(usize, String, usize, bool)> {
        let w = self.wizard.as_ref()?;
        Some((
            w.found.len(),
            w.base_url.clone(),
            w.models.len(),
            w.step == WizStep::Model,
        ))
    }

    // ------------------------------------------------------------------
    // MCP dialog
    // ------------------------------------------------------------------

    fn mcp_ui(&mut self, ctx: &Context, mcp: &McpView) {
        if !self.mcp_open {
            return;
        }
        let mut close = false;
        let r = egui::Modal::new(egui::Id::unique("agent-mcp")).show(ctx, |ui| {
            ui.set_width(540.0);
            ui.heading(crate::i18n::tr("Servidor MCP para agentes externos"));
            ui.label(
                RichText::new(
                    "Permite que Claude Code u otro agente compatible con MCP use My Edit con las mismas \
                     herramientas que la IA integrada. Solo escucha en este equipo (127.0.0.1) y exige un token.",
                )
                .small()
                .weak(),
            );
            ui.add_space(8.0);
            let mut on = mcp.enabled;
            if ui.checkbox(&mut on, "Activar el servidor MCP").changed() {
                self.actions.push(AgentAction::Mcp(McpChange::Enable(on)));
            }
            ui.horizontal(|ui| {
                ui.label("Puerto:");
                let mut port = mcp.port.to_string();
                let r = ui.add_enabled(!mcp.enabled, TextEdit::singleline(&mut port).desired_width(70.0));
                if r.changed() {
                    if let Ok(p) = port.trim().parse::<u16>() {
                        if p >= 1024 {
                            self.actions.push(AgentAction::Mcp(McpChange::Port(p)));
                        }
                    }
                }
                if mcp.enabled {
                    ui.label(RichText::new("(desactívalo para cambiarlo)").small().weak());
                }
            });
            if let Some(e) = &mcp.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            if let (Some(url), Some(token)) = (&mcp.url, &mcp.token) {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("Escuchando en {url}")).strong());
                ui.add_space(4.0);
                ui.label("Añádelo a Claude Code (HTTP):");
                let http = format!(
                    "claude mcp add --transport http myedit {url} --header \"Authorization: Bearer {token}\""
                );
                command_row(ui, &http, &http.replace(token.as_str(), "••••••"));
                ui.add_space(4.0);
                ui.label("O por stdio (My Edit debe estar abierto):");
                let stdio = format!("claude mcp add myedit -- \"{}\" --mcp-stdio", mcp.exe);
                command_row(ui, &stdio, &stdio);
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.small_button("Copiar token").clicked() {
                        ui.ctx().copy_text(token.clone());
                    }
                    if ui
                        .small_button("Generar un token nuevo")
                        .on_hover_text("Los agentes configurados con el token anterior dejarán de tener acceso")
                        .clicked()
                    {
                        self.actions.push(AgentAction::Mcp(McpChange::NewToken));
                    }
                });
                ui.label(
                    RichText::new(
                        "Guardar, cerrar, Git y demás acciones con efecto fuera del documento siguen pidiéndote \
                         permiso en el panel de IA.",
                    )
                    .small()
                    .weak(),
                );
            }
            ui.add_space(10.0);
            if ui.button("Cerrar").clicked() {
                close = true;
            }
        });
        if close || r.should_close() {
            self.mcp_open = false;
        }
    }
}

fn command_row(ui: &mut Ui, copy: &str, shown: &str) {
    ui.horizontal(|ui| {
        egui::Frame::NONE
            .fill(ui.visuals().extreme_bg_color)
            .corner_radius(4.0)
            .inner_margin(egui::Margin::symmetric(6, 4))
            .show(ui, |ui| {
                ui.set_max_width(440.0);
                ui.add(egui::Label::new(RichText::new(shown).monospace().small()).wrap());
            });
        if ui.small_button("Copiar").clicked() {
            ui.ctx().copy_text(copy.to_string());
        }
    });
}

/// Assistant text with fenced code blocks in monospace.
fn rich_text(ui: &mut Ui, text: &str) {
    let mut in_code = false;
    let mut buf = String::new();
    let flush = |ui: &mut Ui, buf: &mut String, code: bool| {
        let t = buf.trim_matches('\n');
        if t.is_empty() {
            buf.clear();
            return;
        }
        if code {
            egui::Frame::NONE
                .fill(ui.visuals().extreme_bg_color)
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(6, 4))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(egui::Label::new(RichText::new(t).monospace()).selectable(true));
                });
        } else {
            ui.add(egui::Label::new(t).wrap().selectable(true));
        }
        buf.clear();
    };
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            flush(ui, &mut buf, in_code);
            in_code = !in_code;
            continue;
        }
        buf.push_str(line);
    }
    flush(ui, &mut buf, in_code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wizard_endpoints() {
        let mut w = Wizard::new(None);
        assert_eq!(w.endpoint(), "");
        w.kind = ProviderKind::OpenAi;
        w.preset = 1;
        assert_eq!(w.endpoint(), "https://openrouter.ai/api/v1");
        w.preset = 2;
        w.base_url = " http://x:1/v1/ ".into();
        assert_eq!(w.endpoint(), "http://x:1/v1");
        let c = Connection {
            kind: ProviderKind::OpenAi,
            base_url: "https://openrouter.ai/api/v1".into(),
            model: "m".into(),
        };
        let w = Wizard::new(Some(&c));
        assert_eq!(w.preset, 1);
        assert_eq!(w.model, "m");
    }

    #[test]
    fn stop_closes_pending_calls_and_unconnected_send_is_ignored() {
        let ctx = Context::default();
        let mut a = AgentUi::new(None);
        a.input = "hola".into();
        a.send(&ctx, None);
        assert!(a.entries.is_empty(), "no connection: nothing is sent");
        // Simulate a turn waiting for two calls.
        a.conv.push_user("x");
        a.conv.after_response(
            vec![
                myedit_ai::Block::ToolUse {
                    id: "1".into(),
                    name: "a".into(),
                    input: serde_json::json!({}),
                },
                myedit_ai::Block::ToolUse {
                    id: "2".into(),
                    name: "b".into(),
                    input: serde_json::json!({}),
                },
            ],
            myedit_ai::StopReason::ToolUse,
        );
        a.awaiting = vec!["1".into(), "2".into()];
        a.add_result(&ctx, "1", Ok("ok".into()));
        assert!(a.is_busy());
        a.stop();
        assert!(!a.is_busy());
        assert!(matches!(a.take_actions().as_slice(), [AgentAction::Stop]));
        let last = a.conv.messages.last().unwrap();
        assert_eq!(last.content.len(), 2, "both calls answered");
        assert!(matches!(
            &last.content[1],
            myedit_ai::Block::ToolResult { is_error: true, .. }
        ));
    }
}
