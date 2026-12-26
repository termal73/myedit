//! Provider-neutral chat model: messages with text, tool calls and tool
//! results, the [`Provider`] trait every backend implements (Anthropic,
//! OpenAI-compatible endpoints, local servers) and the streamed events.

use std::sync::atomic::AtomicBool;

use serde_json::Value;

use crate::AiError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// One piece of a message.
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Text(String),
    /// A tool call made by the model.
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    /// The answer to a tool call (user side).
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
    /// Provider-specific block replayed verbatim on the next request
    /// (Anthropic `thinking` / `redacted_thinking` blocks). Other providers
    /// drop it.
    Opaque(Value),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Block>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Message {
        Message {
            role: Role::User,
            content: vec![Block::Text(text.into())],
        }
    }

    /// The text blocks joined.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| match b {
                Block::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }
}

/// A tool the model may call (JSON Schema of its input).
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

/// A call extracted from an assistant message.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

/// Key under which an input that was not valid JSON is kept.
pub const INVALID_JSON: &str = "INVALID_JSON";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Refusal,
    Other(String),
}

impl StopReason {
    pub fn from_anthropic(s: &str) -> StopReason {
        match s {
            "end_turn" | "stop_sequence" => StopReason::EndTurn,
            "tool_use" => StopReason::ToolUse,
            "max_tokens" => StopReason::MaxTokens,
            "refusal" => StopReason::Refusal,
            o => StopReason::Other(o.to_string()),
        }
    }

    /// Spanish note worth showing, if any.
    pub fn note(&self) -> Option<&'static str> {
        match self {
            StopReason::MaxTokens => Some("La respuesta se cortó al llegar al límite de longitud."),
            StopReason::Refusal => Some("La IA ha rechazado la petición."),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatResponse {
    pub content: Vec<Block>,
    pub stop: StopReason,
    pub cancelled: bool,
}

impl ChatResponse {
    pub fn tool_calls(&self) -> Vec<ToolCall> {
        tool_calls(&self.content)
    }
}

pub fn tool_calls(content: &[Block]) -> Vec<ToolCall> {
    content
        .iter()
        .filter_map(|b| match b {
            Block::ToolUse { id, name, input } => Some(ToolCall {
                id: id.clone(),
                name: name.clone(),
                input: input.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// Something received while a response streams in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    Text(String),
    /// Thinking / between blocks: no visible text yet.
    Working,
    /// The model started writing a call of this tool.
    ToolInput(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    pub label: String,
}

/// A chat backend. Blocking calls: run them on a worker thread.
pub trait Provider: Send + Sync {
    /// Models offered by the endpoint (also the "probar conexión" check).
    fn list_models(&self) -> Result<Vec<ModelInfo>, AiError>;

    /// Sends `req` with streaming and returns the complete response, or
    /// what arrived before `cancel` was set (`cancelled: true`).
    fn chat(
        &self,
        req: &ChatRequest,
        cancel: &AtomicBool,
        on: &mut dyn FnMut(StreamEvent),
    ) -> Result<ChatResponse, AiError>;
}

/// Parses the accumulated JSON of a tool input; invalid or truncated JSON
/// is kept as `{"INVALID_JSON": raw}` so the call can be answered with an
/// error instead of being run.
pub fn parse_tool_input(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Default::default());
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(v @ Value::Object(_)) => v,
        _ => serde_json::json!({ INVALID_JSON: raw }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_input_parsing() {
        assert_eq!(parse_tool_input(""), serde_json::json!({}));
        assert_eq!(parse_tool_input(r#"{"a":1}"#)["a"], 1);
        assert_eq!(parse_tool_input(r#"{"a":"#)[INVALID_JSON], r#"{"a":"#);
        assert_eq!(parse_tool_input("[1]")[INVALID_JSON], "[1]");
    }

    #[test]
    fn stop_reasons() {
        assert_eq!(StopReason::from_anthropic("tool_use"), StopReason::ToolUse);
        assert!(StopReason::from_anthropic("refusal").note().is_some());
        assert!(StopReason::EndTurn.note().is_none());
    }
}
