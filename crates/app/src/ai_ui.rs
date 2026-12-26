//! The one-shot AI commands (explain, rewrite, translate…): the dialog that
//! asks for the instructions and confirms what will be sent (size, model,
//! destination) and the answer card shown at the top of the "IA" panel
//! (agent_ui.rs). They use the connection made with "Conectar IA", so they
//! work with any provider.
//!
//! Every request is started by the user from a command and confirmed in
//! the dialog; there are no background calls. The API key is read from the
//! key store only when a request is sent and is never shown, logged or
//! written to settings.json.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;

use eframe::egui::{self, Button, Context, RichText, ScrollArea, TextEdit, Ui};
use myedit_ai::{keystore, AiError, Connection, Done, Event, Input, Request, Task};

/// The six AI commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiKind {
    Ask,
    Rewrite,
    Explain,
    Generate,
    Translate,
    Spelling,
}

impl AiKind {
    pub const ALL: [AiKind; 6] = [
        AiKind::Ask,
        AiKind::Rewrite,
        AiKind::Explain,
        AiKind::Generate,
        AiKind::Translate,
        AiKind::Spelling,
    ];

    /// Field asked in the dialog (label, initial value), if any.
    fn field(self) -> Option<(&'static str, &'static str)> {
        match self {
            AiKind::Ask => Some(("Pregunta:", "")),
            AiKind::Rewrite => Some(("Instrucciones:", "")),
            AiKind::Generate => Some(("¿Qué hay que escribir?", "")),
            AiKind::Translate => Some(("Idioma de destino:", "inglés")),
            AiKind::Explain | AiKind::Spelling => None,
        }
    }

    fn task(self, text: &str) -> Task {
        let t = text.to_string();
        match self {
            AiKind::Ask => Task::Ask { question: t },
            AiKind::Rewrite => Task::Rewrite { instructions: t },
            AiKind::Explain => Task::Explain,
            AiKind::Generate => Task::Generate { instructions: t },
            AiKind::Translate => Task::Translate { language: t },
            AiKind::Spelling => Task::Spelling,
        }
    }

    pub fn needs_selection(self) -> bool {
        self != AiKind::Generate
    }
}

/// Where an answer goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Panel,
    /// Replaces `range` of the tab's document, streamed in as one undo step.
    Document,
}

/// The confirmation dialog.
#[derive(Clone, Debug)]
pub struct AskDialog {
    pub kind: AiKind,
    pub text: String,
    pub input: Input,
    pub tab: u64,
    pub range: Range<u64>,
    pub target: Target,
    error: Option<String>,
    focus: bool,
}

/// A request confirmed by the user, ready to send.
#[derive(Clone, Debug)]
pub struct Send {
    pub request: Request,
    pub title: &'static str,
    pub tab: u64,
    pub range: Range<u64>,
    pub target: Target,
}

enum Msg {
    Event(Event),
    Done(Result<Done, AiError>),
}

/// The running request.
pub struct Run {
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    pub target: Target,
}

/// What a poll produced.
#[derive(Default)]
pub struct Polled {
    /// Text to insert into the document (document target).
    pub chunks: Vec<String>,
    /// The request ended: result and a message for the status bar.
    pub finished: Option<(bool, String)>,
}

pub enum AiAction {
    /// Send this request (the app reads the key and starts it).
    Send(Send),
    /// Insert / replace the selection with the panel's text.
    Insert(String),
    /// Open the "Conectar IA" wizard.
    Connect,
    Message(String),
}

pub struct AiUi {
    /// The connection of the "IA" panel (kept in sync by the app).
    pub conn: Option<Connection>,
    /// An answer for the panel started: the app opens the panel.
    pub want_panel: bool,
    /// A key was saved from code (tests): the app connects to Anthropic.
    pub key_saved: bool,
    /// Folder of the key store (`None`: no config folder).
    pub key_dir: Option<PathBuf>,
    /// API base URL (tests point it at a local mock server).
    pub base_url: String,
    pub dialog: Option<AskDialog>,
    /// "Falta la clave" notice.
    pub notice: Option<String>,
    pub run: Option<Run>,
    pub panel_title: String,
    pub panel_text: String,
    pub panel_status: String,
    actions: Vec<AiAction>,
}

impl AiUi {
    pub fn new(key_dir: Option<PathBuf>) -> AiUi {
        #[allow(unused_mut)]
        let mut base_url = myedit_ai::DEFAULT_BASE_URL.to_string();
        // Test builds only: point the client at a local mock server.
        #[cfg(feature = "e2e")]
        if let Some(u) = std::env::var("MYEDIT_AI_BASE_URL")
            .ok()
            .filter(|u| !u.is_empty())
        {
            base_url = u;
        }
        AiUi {
            conn: None,
            want_panel: false,
            key_saved: false,
            key_dir,
            base_url,
            dialog: None,
            notice: None,
            run: None,
            panel_title: String::new(),
            panel_text: String::new(),
            panel_status: String::new(),
            actions: Vec::new(),
        }
    }

    pub fn connected(&self) -> bool {
        self.conn.is_some()
    }

    pub fn modal_open(&self) -> bool {
        self.dialog.is_some() || self.notice.is_some()
    }

    pub fn is_running(&self) -> bool {
        self.run.is_some()
    }

    fn missing_key(&mut self) {
        self.notice = Some(
            "Para usar la IA primero hay que conectarla: Claude, un servicio compatible con \
             OpenAI o un modelo local en tu equipo.\n\n\
             La clave se guarda protegida para tu usuario y nunca en settings.json."
                .into(),
        );
    }

    /// Opens the confirmation dialog of `kind` for `input` (taken from
    /// `range` of tab `tab`).
    pub fn start(&mut self, kind: AiKind, input: Input, tab: u64, range: Range<u64>) {
        if self.run.is_some() {
            self.actions.push(AiAction::Message(
                "Ya hay una petición a la IA en curso (Herramientas › IA › Detener)".into(),
            ));
            return;
        }
        if !self.connected() {
            self.missing_key();
            return;
        }
        let task = kind.task("x");
        let target = if task.produces_text() {
            Target::Document
        } else {
            Target::Panel
        };
        self.dialog = Some(AskDialog {
            kind,
            text: kind.field().map(|f| f.1.to_string()).unwrap_or_default(),
            input,
            tab,
            range,
            target,
            error: None,
            focus: true,
        });
    }

    /// The dialog's "Enviar": builds the request (or shows why not).
    pub fn confirm(&mut self) {
        let Some(d) = self.dialog.as_mut() else {
            return;
        };
        let task = d.kind.task(&d.text);
        let model = self
            .conn
            .as_ref()
            .map_or("", |c| c.model.as_str())
            .to_string();
        match myedit_ai::build_request(&task, &d.input, &model) {
            Ok(request) => {
                let send = Send {
                    request,
                    title: task.title(),
                    tab: d.tab,
                    range: d.range.clone(),
                    target: d.target,
                };
                self.dialog = None;
                self.actions.push(AiAction::Send(send));
            }
            Err(e) => d.error = Some(e),
        }
    }

    /// Starts `s` in the background (the caller writes a document answer
    /// into the document as it arrives).
    pub fn begin(&mut self, ctx: &Context, s: &Send) -> Result<(), ()> {
        let Some(conn) = self.conn.clone() else {
            self.missing_key();
            return Err(());
        };
        let key = self
            .key_dir
            .as_deref()
            .and_then(|d| keystore::load_secret(d, conn.kind.secret_name()));
        if conn.kind.needs_key() && key.is_none() {
            self.missing_key();
            return Err(());
        }
        let provider = conn.provider(&self.base_url, key);
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        let req = s.request.clone();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let tx2 = tx.clone();
            let ctx3 = ctx2.clone();
            let r = myedit_ai::stream(&*provider, &req, &c2, move |e| {
                let _ = tx2.send(Msg::Event(e));
                ctx3.request_repaint();
            });
            drop(provider);
            let _ = tx.send(Msg::Done(r));
            ctx2.request_repaint();
        });
        self.panel_title = s.title.to_string();
        self.panel_status = "Enviado; esperando la respuesta…".into();
        if s.target == Target::Panel {
            self.panel_text.clear();
            self.want_panel = true;
        }
        self.run = Some(Run {
            rx,
            cancel,
            target: s.target,
        });
        Ok(())
    }

    /// Asks the running request to stop.
    pub fn cancel(&mut self) {
        if let Some(r) = &self.run {
            r.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Drains what arrived since the last frame.
    pub fn poll(&mut self) -> Polled {
        let mut out = Polled::default();
        let Some(run) = &self.run else {
            return out;
        };
        loop {
            match run.rx.try_recv() {
                Ok(Msg::Event(Event::Text(t))) => {
                    self.panel_status = "Recibiendo…".into();
                    match run.target {
                        Target::Panel => self.panel_text += &t,
                        Target::Document => out.chunks.push(t),
                    }
                }
                Ok(Msg::Event(Event::Working)) => {
                    if self.panel_status.starts_with("Enviado") {
                        self.panel_status = "Pensando…".into();
                    }
                }
                Ok(Msg::Done(r)) => {
                    let cancelled = run.cancel.load(Ordering::Relaxed);
                    let res = match r {
                        Ok(d) if d.cancelled || cancelled => {
                            (true, "Petición a la IA detenida".to_string())
                        }
                        Ok(d) => match myedit_ai::stop_note(d.stop_reason.as_deref()) {
                            Some(n) => (true, n.to_string()),
                            None => (true, "Respuesta de la IA completa".to_string()),
                        },
                        Err(e) => (false, e.0),
                    };
                    self.panel_status = res.1.clone();
                    out.finished = Some(res);
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    out.finished =
                        Some((false, "La petición a la IA terminó sin respuesta".into()));
                    break;
                }
            }
        }
        if out.finished.is_some() {
            self.run = None;
        }
        out
    }

    /// Draws the dialogs.
    pub fn show(&mut self, ctx: &Context) -> Vec<AiAction> {
        self.dialog_ui(ctx);
        self.notice_ui(ctx);
        std::mem::take(&mut self.actions)
    }

    /// The answer card at the top of the "IA" panel (nothing when there
    /// is no answer).
    pub fn answer_card(&mut self, ui: &mut Ui) {
        if self.panel_title.is_empty() && self.panel_text.is_empty() {
            return;
        }
        let vis = ui.visuals().clone();
        egui::Frame::NONE
            .fill(vis.faint_bg_color)
            .stroke(vis.widgets.noninteractive.bg_stroke)
            .corner_radius(8.0)
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if self.run.is_some() {
                        ui.spinner();
                    }
                    ui.label(RichText::new(&self.panel_title).strong());
                });
                if !self.panel_status.is_empty() {
                    ui.label(RichText::new(&self.panel_status).small().weak());
                }
                if !self.panel_text.is_empty() {
                    ui.add_space(4.0);
                    ScrollArea::vertical()
                        .id_salt("ai-answer")
                        .max_height(320.0)
                        .stick_to_bottom(self.run.is_some())
                        .show(ui, |ui| {
                            ui.add(egui::Label::new(self.panel_text.as_str()).wrap().selectable(true));
                        });
                }
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let running = self.run.is_some();
                    if running && ui.small_button("Detener").clicked() {
                        self.cancel();
                    }
                    let has = !self.panel_text.is_empty() && !running;
                    if ui.add_enabled(has, Button::new("Copiar").small()).clicked() {
                        ui.ctx().copy_text(self.panel_text.clone());
                    }
                    if ui
                        .add_enabled(has, Button::new("Insertar en el documento").small())
                        .on_hover_text(
                            "Sustituye la selección (o inserta en el cursor) en un solo paso de deshacer",
                        )
                        .clicked()
                    {
                        self.actions.push(AiAction::Insert(self.panel_text.clone()));
                    }
                    if ui.add_enabled(!running, Button::new("Quitar").small()).clicked() {
                        self.panel_text.clear();
                        self.panel_title.clear();
                        self.panel_status.clear();
                    }
                });
            });
        ui.add_space(6.0);
    }

    fn dialog_ui(&mut self, ctx: &Context) {
        let Some(mut d) = self.dialog.take() else {
            return;
        };
        let mut result = None;
        let model = self.conn.as_ref().map_or(String::new(), Connection::label);
        let r = egui::Modal::new(egui::Id::unique("ai-ask")).show(ctx, |ui| {
            ui.set_max_width(520.0);
            ui.heading(d.kind.task("").title());
            ui.add_space(4.0);
            if let Some((label, _)) = d.kind.field() {
                ui.label(label);
                let te = ui.add(
                    TextEdit::multiline(&mut d.text)
                        .desired_rows(if d.kind == AiKind::Translate { 1 } else { 3 })
                        .desired_width(500.0),
                );
                if std::mem::take(&mut d.focus) {
                    te.request_focus();
                }
            }
            let size = d.input.size();
            ui.add_space(6.0);
            ui.label(format!("Se enviarán {} a {model}.", human_size(size)));
            if d.input.selection.is_empty() && d.kind == AiKind::Generate {
                ui.label(
                    RichText::new("Contexto: el texto alrededor del cursor.")
                        .small()
                        .weak(),
                );
            }
            if d.kind.task("").produces_text() {
                ui.horizontal(|ui| {
                    ui.label("Resultado:");
                    let doc_label = if d.range.is_empty() {
                        "Insertar en el documento"
                    } else {
                        "Sustituir la selección"
                    };
                    ui.radio_value(&mut d.target, Target::Document, doc_label);
                    ui.radio_value(&mut d.target, Target::Panel, "Mostrar en el panel");
                });
            }
            if let Some(e) = &d.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Enviar").clicked() {
                    result = Some(true);
                }
                if ui.button("Cancelar").clicked() {
                    result = Some(false);
                }
            });
        });
        if r.should_close() {
            result = Some(false);
        }
        self.dialog = Some(d);
        match result {
            Some(true) => self.confirm(),
            Some(false) => self.dialog = None,
            None => {}
        }
    }

    /// Stores the Anthropic key (e2e tests; the app uses "Conectar IA").
    #[cfg_attr(not(any(test, feature = "e2e")), allow(dead_code))]
    pub fn save_key(&mut self, key: &str) -> Result<(), String> {
        let dir = self
            .key_dir
            .clone()
            .ok_or("No se encuentra la carpeta de configuración")?;
        keystore::save_key(&dir, key).map_err(|e| match e.kind() {
            std::io::ErrorKind::InvalidInput => e.to_string(),
            _ => format!("No se pudo guardar la clave: {e}"),
        })?;
        self.key_saved = true;
        Ok(())
    }

    fn notice_ui(&mut self, ctx: &Context) {
        let Some(n) = self.notice.clone() else {
            return;
        };
        let mut close = false;
        let mut connect = false;
        let r = egui::Modal::new(egui::Id::unique("ai-notice")).show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.heading(crate::i18n::tr("Conectar IA"));
            ui.add_space(6.0);
            ui.label(n);
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Conectar IA…").clicked() {
                    connect = true;
                }
                if ui.button("Cerrar").clicked() {
                    close = true;
                }
            });
        });
        if connect {
            self.notice = None;
            self.actions.push(AiAction::Connect);
        } else if close || r.should_close() {
            self.notice = None;
        }
    }
}

/// "12 bytes", "3,4 KB".
pub fn human_size(n: usize) -> String {
    if n < 1024 {
        format!("{n} bytes")
    } else {
        format!("{:.1} KB", n as f64 / 1024.0).replace('.', ",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(human_size(12), "12 bytes");
        assert_eq!(human_size(3482), "3,4 KB");
    }

    #[test]
    fn missing_key_shows_notice_and_never_opens_the_dialog() {
        let dir = std::env::temp_dir().join(format!("myedit-ai-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ai = AiUi::new(Some(dir.clone()));
        ai.start(AiKind::Explain, Input::default(), 1, 0..0);
        assert!(ai.notice.is_some());
        assert!(ai.dialog.is_none());
        ai.notice = None;
        ai.save_key("sk-ant-test-0123456789abcdefghij").unwrap();
        assert!(ai.key_saved);
        ai.conn = Some(Connection::anthropic(myedit_ai::DEFAULT_MODEL));
        ai.start(
            AiKind::Spelling,
            Input {
                selection: "ola".into(),
                ..Default::default()
            },
            1,
            0..3,
        );
        let d = ai.dialog.as_ref().unwrap();
        assert_eq!(d.target, Target::Document);
        ai.confirm();
        assert!(ai.dialog.is_none());
        assert!(
            matches!(ai.actions.first(), Some(AiAction::Send(s)) if s.request.user.contains("ola"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
