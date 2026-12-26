//! OpenAI-compatible Chat Completions provider: OpenAI, OpenRouter and any
//! endpoint speaking the same protocol, including local servers (Ollama,
//! llama.cpp server, LM Studio) through their `/v1` API.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use serde_json::{json, Value};

use crate::chat::{
    parse_tool_input, Block, ChatRequest, ChatResponse, ModelInfo, Provider, Role, StopReason,
    StreamEvent,
};
use crate::http::{self, call_error, read_sse};
use crate::AiError;

const SERVICE: &str = "el servidor de IA";

pub struct OpenAi {
    /// Base URL including the version (`https://api.openai.com/v1`,
    /// `http://127.0.0.1:11434/v1`).
    pub base_url: String,
    /// Empty for local servers without authentication.
    pub api_key: String,
}

/// JSON body of `req` (streamed).
pub fn request_body(req: &ChatRequest) -> Value {
    let mut messages = vec![json!({"role": "system", "content": req.system})];
    for m in &req.messages {
        match m.role {
            Role::User => {
                let mut text = String::new();
                for b in &m.content {
                    match b {
                        Block::ToolResult {
                            id,
                            content,
                            is_error,
                        } => {
                            let content = if *is_error {
                                format!("ERROR: {content}")
                            } else {
                                content.clone()
                            };
                            messages.push(
                                json!({"role": "tool", "tool_call_id": id, "content": content}),
                            );
                        }
                        Block::Text(t) => text += t,
                        _ => {}
                    }
                }
                if !text.is_empty() {
                    messages.push(json!({"role": "user", "content": text}));
                }
            }
            Role::Assistant => {
                let text = m.text();
                let calls: Vec<Value> = m
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        Block::ToolUse { id, name, input } => Some(json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": input.to_string()},
                        })),
                        _ => None,
                    })
                    .collect();
                let mut msg = json!({
                    "role": "assistant",
                    "content": if text.is_empty() { Value::Null } else { json!(text) },
                });
                if !calls.is_empty() {
                    msg["tool_calls"] = Value::Array(calls);
                }
                messages.push(msg);
            }
        }
    }
    let mut body = json!({
        "model": req.model,
        "stream": true,
        "messages": messages,
    });
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|t| {
                    json!({"type": "function", "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.schema,
                    }})
                })
                .collect(),
        );
    }
    body
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    args: String,
}

impl OpenAi {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url.trim_end_matches('/'))
    }

    fn auth(&self, r: ureq::Request) -> ureq::Request {
        if self.api_key.is_empty() {
            r
        } else {
            r.set("authorization", &format!("Bearer {}", self.api_key))
        }
    }
}

impl Provider for OpenAi {
    fn list_models(&self) -> Result<Vec<ModelInfo>, AiError> {
        let r = self
            .auth(http::agent(http::SHORT_TIMEOUT).get(&self.url("/models")))
            .call()
            .map_err(|e| call_error(SERVICE, e))?;
        let v: Value = r
            .into_string()
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .ok_or("json")
            .map_err(|e| AiError(format!("Respuesta no válida del servidor: {e}")))?;
        let mut out: Vec<ModelInfo> = v["data"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| {
                        let id = m["id"].as_str()?.to_string();
                        let label = m["name"].as_str().unwrap_or(&id).to_string();
                        Some(ModelInfo { id, label })
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    fn chat(
        &self,
        req: &ChatRequest,
        cancel: &AtomicBool,
        on: &mut dyn FnMut(StreamEvent),
    ) -> Result<ChatResponse, AiError> {
        let body = request_body(req).to_string();
        let call = self
            .auth(http::agent(http::STREAM_TIMEOUT).post(&self.url("/chat/completions")))
            .set("content-type", "application/json")
            .set("accept", "text/event-stream")
            .set("x-title", "My Edit");
        let resp = call
            .send_string(&body)
            .map_err(|e| call_error(SERVICE, e))?;
        let mut text = String::new();
        let mut calls: BTreeMap<u64, Call> = BTreeMap::new();
        let mut finish: Option<String> = None;
        let mut done = false;
        let cancelled = read_sse(resp.into_reader(), cancel, |ev| {
            if ev.data.trim() == "[DONE]" {
                done = true;
                return Ok(false);
            }
            let v: Value = match serde_json::from_str(&ev.data) {
                Ok(v) => v,
                Err(_) => return Ok(true),
            };
            if let Some(e) = v.get("error") {
                let msg = e["message"].as_str().or(e.as_str()).unwrap_or("error");
                return Err(AiError(format!("Error del servidor de IA: {msg}")));
            }
            let ch = &v["choices"][0];
            let d = &ch["delta"];
            if let Some(t) = d["content"].as_str() {
                if !t.is_empty() {
                    text += t;
                    on(StreamEvent::Text(t.to_string()));
                }
            }
            if d["reasoning_content"].is_string() || d["reasoning"].is_string() {
                on(StreamEvent::Working);
            }
            if let Some(tc) = d["tool_calls"].as_array() {
                for (n, c) in tc.iter().enumerate() {
                    let idx = c["index"].as_u64().unwrap_or(n as u64);
                    let e = calls.entry(idx).or_default();
                    if let Some(id) = c["id"].as_str() {
                        e.id = id.to_string();
                    }
                    if let Some(name) = c["function"]["name"].as_str() {
                        if e.name.is_empty() {
                            on(StreamEvent::ToolInput(name.to_string()));
                        }
                        e.name += name;
                    }
                    match &c["function"]["arguments"] {
                        Value::String(a) => e.args += a,
                        Value::Object(_) => e.args = c["function"]["arguments"].to_string(),
                        _ => {}
                    }
                }
            }
            if let Some(f) = ch["finish_reason"].as_str() {
                finish = Some(f.to_string());
            }
            Ok(true)
        })?;
        if !cancelled && !done && finish.is_none() {
            return Err(AiError(
                "La respuesta del servidor terminó antes de tiempo".into(),
            ));
        }
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(Block::Text(text));
        }
        let has_calls = !calls.is_empty();
        for (i, c) in calls {
            content.push(Block::ToolUse {
                id: if c.id.is_empty() {
                    format!("call_{i}")
                } else {
                    c.id
                },
                name: c.name,
                input: parse_tool_input(&c.args),
            });
        }
        let stop = match finish.as_deref() {
            _ if has_calls && finish.as_deref() != Some("length") => StopReason::ToolUse,
            Some("length") => StopReason::MaxTokens,
            Some("content_filter") => StopReason::Refusal,
            Some("stop") | None => StopReason::EndTurn,
            Some(o) => StopReason::Other(o.to_string()),
        };
        Ok(ChatResponse {
            content,
            stop,
            cancelled,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{Message, ToolSpec};
    use crate::testserver::MockServer;

    fn req() -> ChatRequest {
        ChatRequest {
            model: "llama3".into(),
            system: "sistema".into(),
            messages: vec![
                Message::user("hola"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        Block::Opaque(json!({"type": "thinking"})),
                        Block::ToolUse {
                            id: "c1".into(),
                            name: "search_document".into(),
                            input: json!({"pattern": "x"}),
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![Block::ToolResult {
                        id: "c1".into(),
                        content: "3 resultados".into(),
                        is_error: false,
                    }],
                },
            ],
            tools: vec![ToolSpec {
                name: "search_document".into(),
                description: "buscar".into(),
                schema: json!({"type":"object","properties":{"pattern":{"type":"string"}}}),
            }],
            max_tokens: 1000,
        }
    }

    #[test]
    fn body_encoding() {
        let b = request_body(&req());
        let m = b["messages"].as_array().unwrap();
        assert_eq!(m[0]["role"], "system");
        assert_eq!(m[1]["content"], "hola");
        assert_eq!(m[2]["role"], "assistant");
        assert!(m[2]["content"].is_null());
        assert_eq!(m[2]["tool_calls"][0]["function"]["name"], "search_document");
        assert_eq!(
            m[2]["tool_calls"][0]["function"]["arguments"],
            r#"{"pattern":"x"}"#
        );
        assert_eq!(m[3]["role"], "tool");
        assert_eq!(m[3]["tool_call_id"], "c1");
        assert_eq!(b["tools"][0]["function"]["parameters"]["type"], "object");
        assert_eq!(m.len(), 4, "opaque blocks are dropped");
    }

    #[test]
    fn streams_text_and_tool_calls_from_mock_server() {
        let d = |s: &str| format!("data: {s}\n\n");
        let body = [
            d(r#"{"choices":[{"delta":{"role":"assistant","content":"Busco"}}]}"#),
            d(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"search_document","arguments":"{\"pat"}}]}}]}"#),
            d(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"tern\":\"x\"}"}}]}}]}"#),
            d(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#),
            d("[DONE]"),
        ]
        .concat();
        let srv = MockServer::start(vec![
            (200, "text/event-stream".into(), body),
            (
                200,
                "application/json".into(),
                r#"{"data":[{"id":"zeta"},{"id":"alfa"}]}"#.into(),
            ),
            (
                500,
                "application/json".into(),
                r#"{"error":{"message":"boom"}}"#.into(),
            ),
        ]);
        let p = OpenAi {
            base_url: format!("{}/v1", srv.url),
            api_key: "sk-test-openai-key".into(),
        };
        let mut ev = Vec::new();
        let r = p
            .chat(&req(), &AtomicBool::new(false), &mut |e| ev.push(e))
            .unwrap();
        assert_eq!(r.stop, StopReason::ToolUse);
        assert_eq!(r.content[0], Block::Text("Busco".into()));
        let c = r.tool_calls();
        assert_eq!(c[0].id, "call_a");
        assert_eq!(c[0].input["pattern"], "x");
        assert!(ev.contains(&StreamEvent::ToolInput("search_document".into())));
        let models = p.list_models().unwrap();
        assert_eq!(models[0].id, "alfa");
        let e = p
            .chat(&req(), &AtomicBool::new(false), &mut |_| {})
            .unwrap_err();
        assert!(e.0.contains("HTTP 500") && e.0.contains("boom"), "{e}");
        let sent = srv.requests();
        assert!(sent[0].starts_with("POST /v1/chat/completions"));
        assert!(sent[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-test-openai-key"));
        assert!(sent[1].starts_with("GET /v1/models"));
    }

    #[test]
    fn local_server_without_key_and_stop_without_tool_finish() {
        // Ollama-style: tool calls with finish_reason "stop", no ids.
        let d = |s: &str| format!("data: {s}\n\n");
        let body = [
            d(r#"{"choices":[{"delta":{"tool_calls":[{"function":{"name":"get_editor_state","arguments":{}}}]}}]}"#),
            d(r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#),
            d("[DONE]"),
        ]
        .concat();
        let srv = MockServer::start(vec![(200, "text/event-stream".into(), body)]);
        let p = OpenAi {
            base_url: format!("{}/v1", srv.url),
            api_key: String::new(),
        };
        let r = p
            .chat(&req(), &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        assert_eq!(r.stop, StopReason::ToolUse);
        assert_eq!(r.tool_calls()[0].id, "call_0");
        assert_eq!(r.tool_calls()[0].input, json!({}));
        assert!(!srv.requests()[0]
            .to_ascii_lowercase()
            .contains("authorization:"));
    }
}
