//! The agent loop, provider-neutral: the conversation, what to do after
//! each model response (run tools or stop) and a synchronous driver used by
//! tests and headless callers. The app drives the same steps from its
//! frame loop, running the tools on the UI thread.

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::chat::{
    tool_calls, Block, ChatRequest, Message, Provider, Role, StopReason, StreamEvent, ToolCall,
    ToolSpec, INVALID_JSON,
};
use crate::AiError;

/// Largest tool result sent back to the model (bigger ones are cut with a
/// note so a huge file can never be sent by accident).
pub const MAX_RESULT_BYTES: usize = 48 * 1024;

/// Model turns allowed for one user message.
pub const MAX_TURNS: usize = 40;

/// Result of a tool, as sent back to the model.
pub type ToolOutput = Result<String, String>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Conversation {
    pub messages: Vec<Message>,
}

/// What the loop does after a response.
#[derive(Clone, Debug, PartialEq)]
pub enum Next {
    /// Run these tools and send their results.
    Tools(Vec<ToolCall>),
    /// The turn is over.
    Done(StopReason),
}

impl Conversation {
    /// Calls of the last assistant message that have no result yet.
    fn dangling(&self) -> Vec<String> {
        let Some(last) = self.messages.last() else {
            return Vec::new();
        };
        if last.role != Role::Assistant {
            return Vec::new();
        }
        tool_calls(&last.content)
            .into_iter()
            .map(|c| c.id)
            .collect()
    }

    /// Adds the user's message; calls left unanswered (stopped, refused,
    /// cut) get an error result first so the history stays valid.
    pub fn push_user(&mut self, text: &str) {
        let mut content: Vec<Block> = self
            .dangling()
            .into_iter()
            .map(|id| Block::ToolResult {
                id,
                content: "No se ejecutó: el turno terminó antes.".into(),
                is_error: true,
            })
            .collect();
        content.push(Block::Text(text.to_string()));
        self.messages.push(Message {
            role: Role::User,
            content,
        });
    }

    /// Records a response and decides the next step. Tools are never run
    /// after a refusal or a response cut by the length limit.
    pub fn after_response(&mut self, content: Vec<Block>, stop: StopReason) -> Next {
        let calls = tool_calls(&content);
        let keep = content.iter().any(|b| match b {
            Block::Text(t) => !t.is_empty(),
            _ => true,
        });
        if keep {
            self.messages.push(Message {
                role: Role::Assistant,
                content,
            });
        }
        match stop {
            StopReason::ToolUse if !calls.is_empty() => Next::Tools(calls),
            StopReason::ToolUse => Next::Done(StopReason::EndTurn),
            s => Next::Done(s),
        }
    }

    /// Adds the results of the calls (all in one user message).
    pub fn push_results(&mut self, results: Vec<(String, ToolOutput)>) {
        let content = results
            .into_iter()
            .map(|(id, r)| {
                let (content, is_error) = match r {
                    Ok(s) => (truncate(s), false),
                    Err(e) => (truncate(e), true),
                };
                Block::ToolResult {
                    id,
                    content,
                    is_error,
                }
            })
            .collect();
        self.messages.push(Message {
            role: Role::User,
            content,
        });
    }
}

/// Cuts `s` to [`MAX_RESULT_BYTES`] on a char boundary, with a note.
pub fn truncate(s: String) -> String {
    if s.len() <= MAX_RESULT_BYTES {
        return s;
    }
    let mut end = MAX_RESULT_BYTES;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[… resultado recortado: {} bytes en total; pide un tramo más pequeño]",
        &s[..end],
        s.len()
    )
}

/// Checks `input` against the JSON Schema subset the tools use (object
/// with typed properties, `required`, `enum`, arrays of objects). Returns
/// a message for the model on failure.
pub fn validate(schema: &Value, input: &Value) -> Result<(), String> {
    if let Some(raw) = input.get(INVALID_JSON) {
        return Err(format!(
            "{{\"{INVALID_JSON}\": {}}}: la entrada no es JSON válido; vuelve a llamar a la herramienta",
            raw
        ));
    }
    check(schema, input, "entrada")
}

fn check(schema: &Value, v: &Value, at: &str) -> Result<(), String> {
    let ty = schema["type"].as_str().unwrap_or("");
    let ok = match ty {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        "boolean" => v.is_boolean(),
        _ => true,
    };
    if !ok {
        return Err(format!("«{at}» debe ser de tipo {ty}"));
    }
    if let Some(e) = schema["enum"].as_array() {
        if !e.contains(v) {
            return Err(format!("«{at}» tiene un valor no permitido: {v}"));
        }
    }
    if let Some(min) = schema["minimum"].as_i64() {
        if v.as_i64().is_some_and(|n| n < min) {
            return Err(format!("«{at}» debe ser como mínimo {min}"));
        }
    }
    match ty {
        "object" => {
            if let Some(req) = schema["required"].as_array() {
                for k in req.iter().filter_map(Value::as_str) {
                    if v.get(k).is_none_or(Value::is_null) {
                        return Err(format!("falta el campo obligatorio «{k}»"));
                    }
                }
            }
            if let (Some(props), Some(obj)) = (schema["properties"].as_object(), v.as_object()) {
                for (k, val) in obj {
                    match props.get(k) {
                        Some(s) if !val.is_null() => check(s, val, k)?,
                        Some(_) => {}
                        None if schema["additionalProperties"] == Value::Bool(false) => {
                            return Err(format!("campo desconocido «{k}»"))
                        }
                        None => {}
                    }
                }
            }
        }
        "array" => {
            for (i, item) in v.as_array().into_iter().flatten().enumerate() {
                check(&schema["items"], item, &format!("{at}[{i}]"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Runs the loop on the calling thread until the model ends its turn:
/// `exec` runs each (validated) tool call. Used by the tests with a
/// scripted provider; the app drives the same steps asynchronously.
#[allow(clippy::too_many_arguments)]
pub fn run_sync(
    provider: &dyn Provider,
    model: &str,
    system: &str,
    tools: &[ToolSpec],
    conv: &mut Conversation,
    cancel: &AtomicBool,
    exec: &mut dyn FnMut(&ToolCall) -> ToolOutput,
    on: &mut dyn FnMut(StreamEvent),
) -> Result<StopReason, AiError> {
    for _ in 0..MAX_TURNS {
        let req = ChatRequest {
            model: model.to_string(),
            system: system.to_string(),
            messages: conv.messages.clone(),
            tools: tools.to_vec(),
            max_tokens: crate::MAX_TOKENS,
        };
        let resp = provider.chat(&req, cancel, on)?;
        if resp.cancelled || cancel.load(Ordering::Relaxed) {
            return Ok(StopReason::Other("cancelled".into()));
        }
        match conv.after_response(resp.content, resp.stop) {
            Next::Done(s) => return Ok(s),
            Next::Tools(calls) => {
                let results = calls
                    .iter()
                    .map(|c| {
                        let r = match tools.iter().find(|t| t.name == c.name) {
                            None => Err(format!("herramienta desconocida «{}»", c.name)),
                            Some(t) => validate(&t.schema, &c.input).and_then(|_| exec(c)),
                        };
                        (c.id.clone(), r)
                    })
                    .collect();
                conv.push_results(results);
            }
        }
    }
    Err(AiError(format!(
        "El agente se detuvo tras {MAX_TURNS} pasos sin terminar"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatResponse, ModelInfo};
    use serde_json::json;
    use std::sync::Mutex;

    /// Fake model: returns scripted responses and records the requests.
    struct Scripted {
        turns: Mutex<Vec<ChatResponse>>,
        seen: Mutex<Vec<ChatRequest>>,
    }

    impl Scripted {
        fn new(mut turns: Vec<ChatResponse>) -> Scripted {
            turns.reverse();
            Scripted {
                turns: Mutex::new(turns),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl Provider for Scripted {
        fn list_models(&self) -> Result<Vec<ModelInfo>, AiError> {
            Ok(vec![])
        }
        fn chat(
            &self,
            req: &ChatRequest,
            _: &AtomicBool,
            on: &mut dyn FnMut(StreamEvent),
        ) -> Result<ChatResponse, AiError> {
            self.seen.lock().unwrap().push(req.clone());
            let r = self.turns.lock().unwrap().pop().expect("script exhausted");
            for b in &r.content {
                if let Block::Text(t) = b {
                    on(StreamEvent::Text(t.clone()));
                }
            }
            Ok(r)
        }
    }

    fn call(id: &str, name: &str, input: Value) -> Block {
        Block::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        }
    }

    fn resp(content: Vec<Block>, stop: StopReason) -> ChatResponse {
        ChatResponse {
            content,
            stop,
            cancelled: false,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "read".into(),
                description: "".into(),
                schema: json!({"type":"object","properties":{"line":{"type":"integer","minimum":1}},"required":["line"]}),
            },
            ToolSpec {
                name: "edit".into(),
                description: "".into(),
                schema: json!({"type":"object","properties":{"edits":{"type":"array","items":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}},"required":["edits"],"additionalProperties":false}),
            },
        ]
    }

    #[test]
    fn scripted_loop_runs_tools_and_feeds_results_back() {
        let p = Scripted::new(vec![
            resp(
                vec![
                    Block::Text("Leo".into()),
                    call("a", "read", json!({"line": 1})),
                    call("b", "read", json!({"line": 0})),
                ],
                StopReason::ToolUse,
            ),
            resp(
                vec![
                    call("c", "edit", json!({"edits": [{"text": "x"}]})),
                    call("d", "nope", json!({})),
                    call("e", "edit", json!({INVALID_JSON: "{\"ed"})),
                ],
                StopReason::ToolUse,
            ),
            resp(vec![Block::Text("Hecho".into())], StopReason::EndTurn),
        ]);
        let mut conv = Conversation::default();
        conv.push_user("cambia la línea 1");
        let mut ran = Vec::new();
        let mut text = String::new();
        let stop = run_sync(
            &p,
            "m",
            "sys",
            &tools(),
            &mut conv,
            &AtomicBool::new(false),
            &mut |c| {
                ran.push(c.name.clone());
                Ok(format!("ok {}", c.id))
            },
            &mut |e| {
                if let StreamEvent::Text(t) = e {
                    text += &t;
                }
            },
        )
        .unwrap();
        assert_eq!(stop, StopReason::EndTurn);
        // "b" fails validation (minimum), "d" is unknown, "e" invalid JSON:
        // only "a" and "c" run.
        assert_eq!(ran, ["read", "edit"]);
        assert_eq!(text, "LeoHecho");
        let seen = p.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        // Second request carries both results of the first turn in ONE
        // user message, errors flagged.
        let m = seen[1].messages.last().unwrap();
        assert_eq!(m.role, Role::User);
        assert!(
            matches!(&m.content[0], Block::ToolResult { id, is_error: false, .. } if id == "a")
        );
        assert!(
            matches!(&m.content[1], Block::ToolResult { id, is_error: true, content } if id == "b" && content.contains("mínimo"))
        );
        let m = seen[2].messages.last().unwrap();
        assert!(
            matches!(&m.content[1], Block::ToolResult { is_error: true, content, .. } if content.contains("desconocida"))
        );
        assert!(
            matches!(&m.content[2], Block::ToolResult { is_error: true, content, .. } if content.contains(INVALID_JSON))
        );
        assert_eq!(seen[0].system, "sys");
        assert_eq!(seen[0].tools.len(), 2);
    }

    #[test]
    fn refusal_and_cut_responses_never_run_tools() {
        for stop in [StopReason::Refusal, StopReason::MaxTokens] {
            let p = Scripted::new(vec![resp(
                vec![call("a", "read", json!({"line": 1}))],
                stop.clone(),
            )]);
            let mut conv = Conversation::default();
            conv.push_user("x");
            let r = run_sync(
                &p,
                "m",
                "s",
                &tools(),
                &mut conv,
                &AtomicBool::new(false),
                &mut |_| panic!("no tool may run"),
                &mut |_| {},
            );
            assert_eq!(r.unwrap(), stop);
            // The next user message answers the dangling call first.
            conv.push_user("sigue");
            let last = conv.messages.last().unwrap();
            assert!(matches!(
                &last.content[0],
                Block::ToolResult { is_error: true, .. }
            ));
            assert!(matches!(&last.content[1], Block::Text(t) if t == "sigue"));
        }
    }

    #[test]
    fn turn_limit_stops_a_looping_model() {
        let turns = (0..MAX_TURNS)
            .map(|i| {
                resp(
                    vec![call(&i.to_string(), "read", json!({"line": 1}))],
                    StopReason::ToolUse,
                )
            })
            .collect();
        let p = Scripted::new(turns);
        let mut conv = Conversation::default();
        conv.push_user("x");
        let e = run_sync(
            &p,
            "m",
            "s",
            &tools(),
            &mut conv,
            &AtomicBool::new(false),
            &mut |_| Ok(String::new()),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(e.0.contains("pasos"));
    }

    #[test]
    fn schema_validation_and_truncation() {
        let s = &tools()[1].schema;
        assert!(validate(s, &json!({"edits": [{"text": "a"}]})).is_ok());
        assert!(validate(s, &json!({"edits": [{}]}))
            .unwrap_err()
            .contains("text"));
        assert!(validate(s, &json!({"edits": [], "x": 1}))
            .unwrap_err()
            .contains("desconocido"));
        assert!(validate(s, &json!({"edits": "no"})).is_err());
        assert!(validate(&json!({"type":"string","enum":["a"]}), &json!("b")).is_err());
        let big = "é".repeat(MAX_RESULT_BYTES);
        let t = truncate(big);
        assert!(t.len() < MAX_RESULT_BYTES + 200 && t.contains("recortado"));
        assert_eq!(truncate("corto".into()), "corto");
    }
}
