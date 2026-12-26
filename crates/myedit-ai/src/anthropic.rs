//! Anthropic Messages API provider (streaming, tool use, prompt caching,
//! server-side refusal fallback, thinking blocks replayed unchanged).

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use serde_json::{json, Value};

use crate::chat::{
    parse_tool_input, Block, ChatRequest, ChatResponse, Message, ModelInfo, Provider, Role,
    StopReason, StreamEvent,
};
use crate::http::{self, call_error, read_sse};
use crate::AiError;

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const API_VERSION: &str = "2026-10-21";
const SERVICE: &str = "Anthropic";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

pub struct Anthropic {
    pub base_url: String,
    pub api_key: String,
}

/// Whether the model takes the server-side refusal fallback (Sonnet/Opus
/// 5.5; Haiku has none).
pub fn has_fallback(model: &str) -> bool {
    model.starts_with("claude-sonnet-5-5") || model.starts_with("claude-opus-5-5")
}

fn encode_block(b: &Block) -> Option<Value> {
    Some(match b {
        Block::Text(t) if t.is_empty() => return None,
        Block::Text(t) => json!({"type": "text", "text": t}),
        Block::ToolUse { id, name, input } => {
            json!({"type": "tool_use", "id": id, "name": name, "input": input})
        }
        Block::ToolResult {
            id,
            content,
            is_error,
        } => {
            let mut v = json!({"type": "tool_result", "tool_use_id": id, "content": content});
            if *is_error {
                v["is_error"] = json!(true);
            }
            v
        }
        Block::Opaque(v) => v.clone(),
    })
}

fn encode_message(m: &Message) -> Value {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let content: Vec<Value> = m.content.iter().filter_map(encode_block).collect();
    json!({"role": role, "content": content})
}

/// JSON body of `req` (always streamed).
pub fn request_body(req: &ChatRequest) -> Value {
    let messages: Vec<Value> = req.messages.iter().map(encode_message).collect();
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "stream": true,
        "messages": messages,
    });
    if req.tools.is_empty() {
        body["system"] = json!(req.system);
    } else {
        // Tools and system prompt are the stable prefix: cache it, and let
        // the top-level breakpoint follow the growing conversation.
        body["system"] = json!([{
            "type": "text",
            "text": req.system,
            "cache_control": {"type": "ephemeral"},
        }]);
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.schema,
                        "eager_input_streaming": true,
                    })
                })
                .collect(),
        );
        body["cache_control"] = json!({"type": "ephemeral"});
    }
    if has_fallback(&req.model) {
        body["fallbacks"] = json!("default");
    }
    body
}

/// Accumulates the streamed content blocks.
#[derive(Default)]
pub(crate) struct Assembler {
    blocks: BTreeMap<u64, (Value, String)>,
    pub stop: Option<String>,
}

impl Assembler {
    /// Applies one event; `Ok(false)` at `message_stop`.
    pub fn apply(
        &mut self,
        data: &Value,
        kind: &str,
        on: &mut dyn FnMut(StreamEvent),
    ) -> Result<bool, AiError> {
        let index = data["index"].as_u64().unwrap_or(0);
        match kind {
            "content_block_start" => {
                let block = data["content_block"].clone();
                match block["type"].as_str() {
                    Some("text") => {}
                    Some("tool_use") => on(StreamEvent::ToolInput(
                        block["name"].as_str().unwrap_or("").to_string(),
                    )),
                    _ => on(StreamEvent::Working),
                }
                self.blocks.insert(index, (block, String::new()));
            }
            "content_block_delta" => {
                let d = &data["delta"];
                let Some((block, partial)) = self.blocks.get_mut(&index) else {
                    return Ok(true);
                };
                let append = |b: &mut Value, key: &str, s: &str| {
                    let cur = b[key].as_str().unwrap_or("").to_string();
                    b[key] = Value::String(cur + s);
                };
                match d["type"].as_str() {
                    Some("text_delta") => {
                        let t = d["text"].as_str().unwrap_or("");
                        append(block, "text", t);
                        on(StreamEvent::Text(t.to_string()));
                    }
                    Some("input_json_delta") => {
                        *partial += d["partial_json"].as_str().unwrap_or("");
                    }
                    Some("thinking_delta") => {
                        append(block, "thinking", d["thinking"].as_str().unwrap_or(""));
                        on(StreamEvent::Working);
                    }
                    Some("signature_delta") => {
                        append(block, "signature", d["signature"].as_str().unwrap_or(""));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(r) = data["delta"]["stop_reason"].as_str() {
                    self.stop = Some(r.to_string());
                }
            }
            "message_stop" => return Ok(false),
            "error" => {
                let msg = data["error"]["message"]
                    .as_str()
                    .unwrap_or("error desconocido");
                let ty = data["error"]["type"].as_str().unwrap_or("");
                return Err(AiError(if ty == "overloaded_error" {
                    format!("El servicio está sobrecargado; inténtalo más tarde ({msg})")
                } else {
                    format!("Error de la API: {msg}")
                }));
            }
            _ => {}
        }
        Ok(true)
    }

    pub fn finish(self, cancelled: bool) -> ChatResponse {
        let content = self
            .blocks
            .into_values()
            .map(|(b, partial)| match b["type"].as_str() {
                Some("text") => Block::Text(b["text"].as_str().unwrap_or("").to_string()),
                Some("tool_use") => Block::ToolUse {
                    id: b["id"].as_str().unwrap_or("").to_string(),
                    name: b["name"].as_str().unwrap_or("").to_string(),
                    input: if partial.is_empty() {
                        b["input"].clone()
                    } else {
                        parse_tool_input(&partial)
                    },
                },
                _ => Block::Opaque(b),
            })
            .collect();
        ChatResponse {
            content,
            stop: StopReason::from_anthropic(self.stop.as_deref().unwrap_or("end_turn")),
            cancelled,
        }
    }
}

impl Anthropic {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url.trim_end_matches('/'))
    }
}

impl Provider for Anthropic {
    fn list_models(&self) -> Result<Vec<ModelInfo>, AiError> {
        let r = http::agent(http::SHORT_TIMEOUT)
            .get(&self.url("/v1/models?limit=100"))
            .set("x-api-key", &self.api_key)
            .set("anthropic-version", API_VERSION)
            .call()
            .map_err(|e| call_error(SERVICE, e))?;
        let v: Value = r
            .into_string()
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .ok_or("json")
            .map_err(|e| AiError(format!("Respuesta no válida de {SERVICE}: {e}")))?;
        Ok(v["data"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| {
                        let id = m["id"].as_str()?.to_string();
                        let label = m["display_name"].as_str().unwrap_or(&id).to_string();
                        Some(ModelInfo { id, label })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    fn chat(
        &self,
        req: &ChatRequest,
        cancel: &AtomicBool,
        on: &mut dyn FnMut(StreamEvent),
    ) -> Result<ChatResponse, AiError> {
        let body = request_body(req).to_string();
        let mut call = http::agent(http::STREAM_TIMEOUT)
            .post(&self.url("/v1/messages"))
            .set("x-api-key", &self.api_key)
            .set("anthropic-version", API_VERSION)
            .set("content-type", "application/json")
            .set("accept", "text/event-stream");
        if has_fallback(&req.model) {
            call = call.set("anthropic-beta", FALLBACK_BETA);
        }
        let resp = call
            .send_string(&body)
            .map_err(|e| call_error(SERVICE, e))?;
        let mut asm = Assembler::default();
        let mut stopped = false;
        let cancelled = read_sse(resp.into_reader(), cancel, |ev| {
            let data: Value = serde_json::from_str(&ev.data).unwrap_or(Value::Null);
            let kind = data["type"]
                .as_str()
                .unwrap_or(ev.event.as_str())
                .to_string();
            let more = asm.apply(&data, &kind, on)?;
            stopped |= !more;
            Ok(more)
        })?;
        if !cancelled && !stopped && asm.stop.is_none() {
            return Err(AiError(
                "La respuesta de la API terminó antes de tiempo".into(),
            ));
        }
        Ok(asm.finish(cancelled))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ToolSpec;
    use crate::testserver::{sse, MockServer};

    fn req(tools: bool) -> ChatRequest {
        ChatRequest {
            model: "claude-opus-5-5".into(),
            system: "sistema".into(),
            messages: vec![
                Message::user("hola"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        Block::Opaque(json!({"type":"thinking","thinking":"","signature":"sig"})),
                        Block::Text(String::new()),
                        Block::ToolUse {
                            id: "t1".into(),
                            name: "get_editor_state".into(),
                            input: json!({}),
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![Block::ToolResult {
                        id: "t1".into(),
                        content: "{}".into(),
                        is_error: true,
                    }],
                },
            ],
            tools: if tools {
                vec![ToolSpec {
                    name: "get_editor_state".into(),
                    description: "estado".into(),
                    schema: json!({"type":"object","properties":{}}),
                }]
            } else {
                vec![]
            },
            max_tokens: 1000,
        }
    }

    #[test]
    fn body_encoding() {
        let b = request_body(&req(true));
        assert_eq!(b["stream"], true);
        assert_eq!(b["fallbacks"], "default");
        assert_eq!(b["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(b["cache_control"]["type"], "ephemeral");
        assert_eq!(b["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(b["tools"][0]["eager_input_streaming"], true);
        assert!(b.get("temperature").is_none());
        let asst = &b["messages"][1]["content"];
        // Thinking replayed unchanged, empty text dropped.
        assert_eq!(asst[0]["signature"], "sig");
        assert_eq!(asst.as_array().unwrap().len(), 2);
        assert_eq!(asst[1]["type"], "tool_use");
        let res = &b["messages"][2]["content"][0];
        assert_eq!(res["tool_use_id"], "t1");
        assert_eq!(res["is_error"], true);
        let b = request_body(&ChatRequest {
            model: "claude-haiku-5-5".into(),
            ..req(false)
        });
        assert_eq!(b["system"], "sistema");
        assert!(b.get("tools").is_none() && b.get("fallbacks").is_none());
    }

    #[test]
    fn streams_text_thinking_and_tool_calls_from_mock_server() {
        let events = [
            sse("message_start", r#"{"type":"message_start","message":{"id":"m"}}"#),
            sse("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#),
            sse("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"abc"}}"#),
            sse("content_block_start", r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#),
            sse("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Leo "}}"#),
            sse("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"el archivo"}}"#),
            sse("content_block_start", r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_document","input":{}}}"#),
            sse("content_block_delta", r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"start_line\":"}}"#),
            sse("content_block_delta", r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"1}"}}"#),
            sse("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#),
            sse("message_stop", r#"{"type":"message_stop"}"#),
        ]
        .concat();
        let srv = MockServer::start(vec![(200, "text/event-stream".into(), events)]);
        let p = Anthropic {
            base_url: srv.url.clone(),
            api_key: "sk-ant-test-key-0123456789".into(),
        };
        let mut got = Vec::new();
        let r = p
            .chat(&req(true), &AtomicBool::new(false), &mut |e| got.push(e))
            .unwrap();
        assert_eq!(r.stop, StopReason::ToolUse);
        assert_eq!(
            r.content[0],
            Block::Opaque(json!({"type":"thinking","thinking":"","signature":"abc"}))
        );
        assert_eq!(r.content[1], Block::Text("Leo el archivo".into()));
        let calls = r.tool_calls();
        assert_eq!(calls[0].name, "read_document");
        assert_eq!(calls[0].input["start_line"], 1);
        assert!(got.contains(&StreamEvent::ToolInput("read_document".into())));
        let sent = srv.requests();
        let low = sent[0].to_ascii_lowercase();
        assert!(low.starts_with("post /v1/messages"));
        assert!(low.contains("x-api-key: sk-ant-test-key-0123456789"));
        assert!(low.contains("anthropic-version: 2026-10-21"));
        assert!(low.contains("anthropic-beta: server-side-fallback-2026-07-01"));
        assert!(sent[0].contains("\"eager_input_streaming\":true"));
    }

    #[test]
    fn errors_and_models() {
        let srv = MockServer::start(vec![
            (
                401,
                "application/json".into(),
                r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#.into(),
            ),
            (
                200,
                "application/json".into(),
                r#"{"data":[{"id":"claude-opus-5-5","display_name":"Claude Opus 5.5"}]}"#.into(),
            ),
            (
                200,
                "text/event-stream".into(),
                sse("error", r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#),
            ),
        ]);
        let p = Anthropic {
            base_url: srv.url.clone(),
            api_key: "sk-ant-secret-should-not-leak".into(),
        };
        let e = p.list_models().unwrap_err();
        assert!(e.0.contains("clave de API no es válida"), "{e}");
        assert!(!e.0.contains("should-not-leak"));
        let m = p.list_models().unwrap();
        assert_eq!(m[0].label, "Claude Opus 5.5");
        let e = p
            .chat(&req(false), &AtomicBool::new(false), &mut |_| {})
            .unwrap_err();
        assert!(e.0.contains("sobrecargado"), "{e}");
        assert!(srv.requests()[1].starts_with("GET /v1/models"));
    }
}
