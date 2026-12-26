//! JSON-RPC 2.0 message framing of the base protocol: a `Content-Length`
//! header block, an empty line, then the UTF-8 JSON body.

use std::io::{self, BufRead, Write};

use serde_json::{json, Value};

/// Largest message accepted from a server (a runaway server must not make
/// us allocate gigabytes).
pub const MAX_MESSAGE: usize = 256 << 20;

/// Reads one message. `Ok(None)` at end of stream.
pub fn read_message(r: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let l = line.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            if len.is_some() {
                break;
            }
            // Stray blank line between messages.
            continue;
        }
        if let Some((k, v)) = l.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().ok();
            }
        }
    }
    let n = len.unwrap_or(0);
    if n > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("mensaje demasiado grande ({n} bytes)"),
        ));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Writes one message (and flushes).
pub fn write_message(w: &mut impl Write, msg: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()
}

pub fn request(id: i64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

pub fn response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// What a raw message is.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: Value,
        result: Result<Value, RpcError>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl Message {
    pub fn classify(mut v: Value) -> Option<Message> {
        let method = v.get("method").and_then(Value::as_str).map(str::to_owned);
        let id = v.get_mut("id").map(Value::take);
        let params = v.get_mut("params").map(Value::take).unwrap_or(Value::Null);
        match (method, id) {
            (Some(method), Some(id)) if !id.is_null() => {
                Some(Message::Request { id, method, params })
            }
            (Some(method), _) => Some(Message::Notification { method, params }),
            (None, Some(id)) => {
                let result = match v.get_mut("error") {
                    Some(e) if !e.is_null() => Err(RpcError {
                        code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
                        message: e
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("error")
                            .to_string(),
                    }),
                    _ => Ok(v.get_mut("result").map(Value::take).unwrap_or(Value::Null)),
                };
                Some(Message::Response { id, result })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_round_trip() {
        let mut buf = Vec::new();
        write_message(&mut buf, &request(1, "initialize", json!({"a": "ñ😀"}))).unwrap();
        write_message(&mut buf, &notification("exit", Value::Null)).unwrap();
        let mut r = io::BufReader::new(&buf[..]);
        let m = read_message(&mut r).unwrap().unwrap();
        assert_eq!(m["params"]["a"], "ñ😀");
        let m = Message::classify(read_message(&mut r).unwrap().unwrap()).unwrap();
        assert!(matches!(m, Message::Notification { ref method, .. } if method == "exit"));
        assert!(read_message(&mut r).unwrap().is_none());
    }

    #[test]
    fn extra_headers_and_errors() {
        let body = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32601,"message":"nope"}}"#;
        let raw = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut r = io::BufReader::new(raw.as_bytes());
        let m = Message::classify(read_message(&mut r).unwrap().unwrap()).unwrap();
        match m {
            Message::Response { id, result } => {
                assert_eq!(id, json!(3));
                assert_eq!(result.unwrap_err().code, -32601);
            }
            other => panic!("{other:?}"),
        }
    }
}
