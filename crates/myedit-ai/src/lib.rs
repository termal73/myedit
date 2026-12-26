//! AI layer of My Edit, independent of the UI:
//!
//! * [`chat`]: provider-neutral messages, tool calls and the [`Provider`]
//!   trait, implemented by [`anthropic`] (Claude) and [`openai`] (any
//!   OpenAI-compatible endpoint, also local servers: Ollama, llama.cpp
//!   server, LM Studio). [`connection`] is the user's choice of provider
//!   and model.
//! * [`agent`]: the tool-calling loop (conversation, validation of tool
//!   inputs, result size limits) and a synchronous driver for tests.
//! * [`mcp`]: the optional MCP server that exposes the same tools to
//!   external agents (localhost, token-protected, off by default).
//! * [`keystore`]: API keys and the MCP token, protected per user.
//! * The prompts of the editor's one-shot AI commands ([`Task`]).
//!
//! Every request is started by the user; nothing is sent in the
//! background. Keys only travel in request headers and never appear in
//! errors. Base URLs are parameters so tests use local mock servers.

pub mod agent;
pub mod anthropic;
pub mod chat;
pub mod connection;
mod http;
pub mod keystore;
pub mod mcp;
pub mod openai;
pub mod sse;
#[cfg(test)]
mod testserver;

use std::sync::atomic::{AtomicBool, Ordering};

pub use anthropic::{API_VERSION, DEFAULT_BASE_URL};
pub use chat::{
    Block, ChatRequest, ChatResponse, Message, ModelInfo, Provider, Role, StopReason, StreamEvent,
    ToolCall, ToolSpec,
};
pub use connection::{Connection, ProviderKind, CLAUDE_MODELS as MODELS};

pub const DEFAULT_MODEL: &str = "claude-sonnet-5-5";

/// Largest text (selection plus context) sent in one request.
pub const MAX_INPUT_BYTES: usize = 200 * 1024;

/// Output budget of one answer (streamed, so no HTTP timeout concern).
pub const MAX_TOKENS: u32 = 64_000;

/// The editor's AI commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Task {
    /// "Preguntar a la IA sobre la selección".
    Ask { question: String },
    /// "Reescribir selección con instrucciones".
    Rewrite { instructions: String },
    /// "Explicar código".
    Explain,
    /// "Generar texto en el cursor" (`before`/`after`: text around the
    /// cursor given as context).
    Generate { instructions: String },
    /// "Traducir selección".
    Translate { language: String },
    /// "Corregir ortografía con IA".
    Spelling,
}

impl Task {
    pub fn title(&self) -> &'static str {
        match self {
            Task::Ask { .. } => "Preguntar a la IA sobre la selección",
            Task::Rewrite { .. } => "Reescribir selección con instrucciones",
            Task::Explain => "Explicar código",
            Task::Generate { .. } => "Generar texto en el cursor",
            Task::Translate { .. } => "Traducir selección",
            Task::Spelling => "Corregir ortografía con IA",
        }
    }

    /// The answer is meant to replace the selection / go into the text
    /// (as opposed to an explanation read in the panel).
    pub fn produces_text(&self) -> bool {
        !matches!(self, Task::Ask { .. } | Task::Explain)
    }
}

/// Text sent along with a task.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Input {
    /// The selection (empty for "generar" without selection).
    pub selection: String,
    /// Text before / after the cursor ("generar").
    pub before: String,
    pub after: String,
    /// File name, as a hint of the language.
    pub file_name: Option<String>,
}

impl Input {
    /// Bytes this input sends (the size shown before sending).
    pub fn size(&self) -> usize {
        self.selection.len() + self.before.len() + self.after.len()
    }
}

/// A ready request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub model: String,
    pub system: String,
    pub user: String,
    pub max_tokens: u32,
}

const TEXT_ONLY: &str = "Responde únicamente con el texto resultante, sin explicaciones, sin comentarios y sin envolverlo en bloques de código Markdown. Conserva el formato, la sangría y los saltos de línea del original salvo que las instrucciones pidan otra cosa.";

fn file_hint(input: &Input) -> String {
    input
        .file_name
        .as_ref()
        .map(|n| format!("Archivo: {n}\n"))
        .unwrap_or_default()
}

/// Builds the request of `task` on `input`, or an error message (Spanish)
/// when the input is too big or empty.
pub fn build_request(task: &Task, input: &Input, model: &str) -> Result<Request, String> {
    let size = input.size();
    if size > MAX_INPUT_BYTES {
        return Err(format!(
            "El texto ocupa {} KB y el máximo que se envía es {} KB. Selecciona una parte más pequeña.",
            size.div_ceil(1024),
            MAX_INPUT_BYTES / 1024
        ));
    }
    let needs_selection = !matches!(task, Task::Generate { .. });
    if needs_selection && input.selection.trim().is_empty() {
        return Err("Selecciona primero el texto".into());
    }
    let hint = file_hint(input);
    let sel = &input.selection;
    let (system, user) = match task {
        Task::Ask { question } => {
            if question.trim().is_empty() {
                return Err("Escribe la pregunta".into());
            }
            (
                "Eres un asistente integrado en un editor de texto. El usuario pregunta sobre un fragmento de su documento. Responde en español, de forma clara y concisa.".to_string(),
                format!("{hint}Fragmento:\n<fragmento>\n{sel}\n</fragmento>\n\nPregunta: {question}"),
            )
        }
        Task::Rewrite { instructions } => {
            if instructions.trim().is_empty() {
                return Err("Escribe las instrucciones".into());
            }
            (
                format!("Eres un asistente de edición integrado en un editor de texto. Reescribe el fragmento que te da el usuario siguiendo sus instrucciones. {TEXT_ONLY}"),
                format!("{hint}Instrucciones: {instructions}\n\n<fragmento>\n{sel}\n</fragmento>"),
            )
        }
        Task::Explain => (
            "Eres un asistente integrado en un editor de código. Explica en español qué hace el código o el texto que te da el usuario: propósito, funcionamiento paso a paso y posibles problemas. Sé conciso.".to_string(),
            format!("{hint}<codigo>\n{sel}\n</codigo>"),
        ),
        Task::Generate { instructions } => {
            if instructions.trim().is_empty() {
                return Err("Escribe qué hay que generar".into());
            }
            let mut u = format!("{hint}Instrucciones: {instructions}\n\n");
            if !input.before.is_empty() {
                u += &format!("Texto antes del cursor:\n<antes>\n{}\n</antes>\n", input.before);
            }
            if !input.after.is_empty() {
                u += &format!("Texto después del cursor:\n<despues>\n{}\n</despues>\n", input.after);
            }
            if !sel.is_empty() {
                u += &format!("Texto seleccionado (se sustituirá):\n<seleccion>\n{sel}\n</seleccion>\n");
            }
            (
                format!("Eres un asistente de escritura integrado en un editor de texto. Genera el texto que se insertará en la posición del cursor, coherente con el contexto y siguiendo las instrucciones. {TEXT_ONLY}"),
                u,
            )
        }
        Task::Translate { language } => {
            let lang = if language.trim().is_empty() {
                "inglés"
            } else {
                language.trim()
            };
            (
                format!("Eres un traductor integrado en un editor de texto. Traduce el fragmento al idioma indicado manteniendo el significado, el tono y el formato. No traduzcas código, nombres de variables ni URL. {TEXT_ONLY}"),
                format!("Idioma de destino: {lang}\n\n<fragmento>\n{sel}\n</fragmento>"),
            )
        }
        Task::Spelling => (
            format!("Eres un corrector ortográfico y gramatical integrado en un editor de texto. Corrige la ortografía, la gramática y la puntuación del fragmento en su propio idioma, sin cambiar el estilo ni el contenido. {TEXT_ONLY}"),
            format!("<fragmento>\n{sel}\n</fragmento>"),
        ),
    };
    Ok(Request {
        model: model.to_string(),
        system,
        user,
        max_tokens: MAX_TOKENS,
    })
}

/// Something received while streaming.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// More answer text.
    Text(String),
    /// The model is working (thinking, between blocks): no text yet.
    Working,
}

/// How a finished stream ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    /// `end_turn`, `max_tokens`, `refusal`...
    pub stop_reason: Option<String>,
    pub cancelled: bool,
}

/// Error of a request (Spanish messages, never containing the key).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiError(pub String);

impl std::fmt::Display for AiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AiError {}

/// Sends a one-shot `req` (no tools) to `provider` and streams the answer
/// to `on_event` until it ends, fails or `cancel` is set. Blocking: run it
/// on a background thread.
pub fn stream(
    provider: &dyn Provider,
    req: &Request,
    cancel: &AtomicBool,
    mut on_event: impl FnMut(Event),
) -> Result<Done, AiError> {
    let chat = ChatRequest {
        model: req.model.clone(),
        system: req.system.clone(),
        messages: vec![Message::user(req.user.clone())],
        tools: Vec::new(),
        max_tokens: req.max_tokens,
    };
    let r = provider.chat(&chat, cancel, &mut |e| match e {
        StreamEvent::Text(t) => on_event(Event::Text(t)),
        StreamEvent::Working | StreamEvent::ToolInput(_) => on_event(Event::Working),
    })?;
    let stop_reason = match r.stop {
        StopReason::EndTurn => "end_turn".to_string(),
        StopReason::ToolUse => "tool_use".to_string(),
        StopReason::MaxTokens => "max_tokens".to_string(),
        StopReason::Refusal => "refusal".to_string(),
        StopReason::Other(o) => o,
    };
    Ok(Done {
        stop_reason: Some(stop_reason),
        cancelled: r.cancelled || cancel.load(Ordering::Relaxed),
    })
}

/// Spanish note for a stop reason worth telling the user about.
pub fn stop_note(reason: Option<&str>) -> Option<&'static str> {
    match reason {
        Some("max_tokens") => Some("La respuesta se cortó al llegar al límite de longitud."),
        Some("refusal") => Some("La IA ha rechazado la petición."),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(sel: &str) -> Input {
        Input {
            selection: sel.into(),
            file_name: Some("main.rs".into()),
            ..Default::default()
        }
    }

    #[test]
    fn requests_for_every_task() {
        let tasks = [
            Task::Ask {
                question: "¿Qué hace?".into(),
            },
            Task::Rewrite {
                instructions: "más corto".into(),
            },
            Task::Explain,
            Task::Generate {
                instructions: "un comentario".into(),
            },
            Task::Translate {
                language: "francés".into(),
            },
            Task::Spelling,
        ];
        for t in &tasks {
            let r = build_request(t, &input("fn main() {}"), DEFAULT_MODEL).unwrap();
            assert!(r.user.contains("fn main() {}"), "{t:?}");
            assert_eq!(r.model, "claude-sonnet-5-5");
            assert!(!t.title().is_empty());
        }
        assert!(Task::Spelling.produces_text());
        assert!(!Task::Explain.produces_text());
    }

    #[test]
    fn empty_and_oversized_input_is_refused() {
        assert!(build_request(&Task::Explain, &input("   "), DEFAULT_MODEL).is_err());
        let big = "x".repeat(MAX_INPUT_BYTES + 1);
        let e = build_request(&Task::Explain, &input(&big), DEFAULT_MODEL).unwrap_err();
        assert!(e.contains("200 KB"), "{e}");
        assert!(build_request(
            &Task::Ask {
                question: " ".into()
            },
            &input("x"),
            DEFAULT_MODEL
        )
        .is_err());
        // Generate works without a selection.
        let g = Input {
            before: "Hola".into(),
            ..Default::default()
        };
        assert!(build_request(
            &Task::Generate {
                instructions: "saludo".into()
            },
            &g,
            DEFAULT_MODEL
        )
        .is_ok());
    }

    #[test]
    fn one_shot_stream_through_a_provider() {
        use crate::testserver::{sse, MockServer};
        let body = [
            sse("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
            sse("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hola"}}"#),
            sse("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#),
            sse("message_stop", r#"{"type":"message_stop"}"#),
        ]
        .concat();
        let srv = MockServer::start(vec![(200, "text/event-stream".into(), body)]);
        let p = Connection::anthropic(DEFAULT_MODEL)
            .provider(&srv.url, Some("sk-ant-x-0123456789abcdefghij".into()));
        let r = build_request(&Task::Explain, &input("x"), DEFAULT_MODEL).unwrap();
        let mut text = String::new();
        let d = stream(&*p, &r, &AtomicBool::new(false), |e| {
            if let Event::Text(t) = e {
                text += &t
            }
        })
        .unwrap();
        assert_eq!(text, "hola");
        assert_eq!(d.stop_reason.as_deref(), Some("end_turn"));
        assert!(srv.requests()[0].contains("\"stream\":true"));
    }
}
