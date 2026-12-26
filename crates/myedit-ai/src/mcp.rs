//! MCP server mode: lets external agents (Claude Code, other MCP clients)
//! drive My Edit with the same tools as the built-in agent.
//!
//! * Off by default; started by the user from the app.
//! * Streamable HTTP transport (JSON responses, no SSE) on 127.0.0.1 only,
//!   path `/mcp`, every request must carry `Authorization: Bearer <token>`
//!   (token generated randomly and stored with the key store; it can be
//!   replaced while the server runs). Requests with a non-local `Origin`
//!   or a `Host` other than 127.0.0.1/localhost on the server's port are
//!   refused (DNS rebinding), before the body is read. Headers and
//!   simultaneous connections are capped.
//! * Tool calls are handed to the app's UI thread through a channel; the
//!   app applies the same approvals as for its own agent.
//! * [`stdio_bridge`] relays a stdio MCP client to the HTTP server
//!   (`myedit --mcp-stdio`).

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::agent::{validate, ToolOutput};
use crate::chat::ToolSpec;

pub const DEFAULT_PORT: u16 = 47821;
const MAX_BODY: usize = 8 << 20;
/// Longest request or header line, most header lines, most connections
/// served at once.
const MAX_LINE: u64 = 8 << 10;
const MAX_HEADERS: usize = 64;
const MAX_CONNECTIONS: usize = 16;
/// Connections over the cap answered "busy" at the same time (each on a
/// short thread); beyond this they are just closed.
const MAX_REFUSING: usize = 8;
/// Longest a refused client's unread request is drained, in all.
const DRAIN_FOR: Duration = Duration::from_millis(1500);
/// Longest the whole request head (request line and headers) may take to
/// arrive: a client that trickles header bytes is cut then.
const HEAD_DEADLINE: Duration = Duration::from_secs(10);
/// How long a tool call may wait for the app (approvals included).
const CALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// A tool call for the app to run.
pub struct McpCall {
    pub name: String,
    pub args: Value,
    pub reply: Sender<ToolOutput>,
}

/// What the server exposes.
#[derive(Clone)]
pub struct ServerInfo {
    pub token: String,
    pub tools: Vec<ToolSpec>,
    pub instructions: String,
}

pub struct McpServer {
    pub port: u16,
    stop: Arc<AtomicBool>,
    token: Arc<Mutex<String>>,
    accept: Option<JoinHandle<()>>,
    /// "Busy" replies in progress (bounded by `MAX_REFUSING`).
    #[cfg_attr(not(test), allow(dead_code))]
    refusing: Arc<AtomicUsize>,
}

impl Drop for McpServer {
    /// Stops accepting and waits for the listening socket to be closed, so
    /// the port can be bound again right away.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.accept.take() {
            let _ = t.join();
        }
    }
}

impl McpServer {
    /// Starts listening on 127.0.0.1:`port` (0: any free port). `wake` is
    /// called after a call is queued (repaint the app).
    pub fn start(
        port: u16,
        info: ServerInfo,
        calls: Sender<McpCall>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<McpServer> {
        Self::start_with(port, info, calls, wake, HEAD_DEADLINE)
    }

    /// [`start`](Self::start) with the deadline of a request head.
    fn start_with(
        port: u16,
        info: ServerInfo,
        calls: Sender<McpCall>,
        wake: impl Fn() + Send + Sync + 'static,
        head: Duration,
    ) -> io::Result<McpServer> {
        let l = TcpListener::bind(("127.0.0.1", port))?;
        let port = l.local_addr()?.port();
        l.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let token = Arc::new(Mutex::new(info.token.clone()));
        let tok = token.clone();
        let info = Arc::new(info);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        let active = Arc::new(AtomicUsize::new(0));
        let refusing = Arc::new(AtomicUsize::new(0));
        let busy = refusing.clone();
        let accept = std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match l.accept() {
                    Ok((s, _)) => {
                        if active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                            // Too many "busy" replies already: just closed.
                            if busy.load(Ordering::SeqCst) >= MAX_REFUSING {
                                let _ = s.shutdown(std::net::Shutdown::Both);
                                continue;
                            }
                            // Answered on a short thread (counted): the
                            // unread request is drained, for a bounded
                            // time, so the client gets the reply.
                            busy.fetch_add(1, Ordering::SeqCst);
                            let busy = busy.clone();
                            std::thread::spawn(move || {
                                struct Done(Arc<AtomicUsize>);
                                impl Drop for Done {
                                    fn drop(&mut self) {
                                        self.0.fetch_sub(1, Ordering::SeqCst);
                                    }
                                }
                                let _done = Done(busy);
                                let mut s = s;
                                let _ = s.set_nonblocking(false);
                                let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
                                let mut r = BufReader::new(match s.try_clone() {
                                    Ok(c) => c,
                                    Err(_) => return,
                                });
                                let _ =
                                    refuse(&mut s, &mut r, &reply(503, json!({"error": "busy"})));
                            });
                            continue;
                        }
                        let slot = Slot::take(&active);
                        let (info, calls, wake, tok) =
                            (info.clone(), calls.clone(), wake.clone(), tok.clone());
                        std::thread::spawn(move || {
                            // Released when the thread ends, even by a panic.
                            let _slot = slot;
                            let _ = serve(s, port, head, &tok, &info, &calls, &*wake);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(40))
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(200)),
                }
            }
        });
        Ok(McpServer {
            port,
            stop,
            token,
            accept: Some(accept),
            refusing,
        })
    }

    /// Replaces the access token without stopping the server: requests
    /// with the old one are refused from now on.
    pub fn set_token(&self, token: &str) {
        *self.token.lock().unwrap_or_else(|e| e.into_inner()) = token.to_string();
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }
}

/// Random token (hex) from the operating system's generator.
pub fn new_token() -> io::Result<String> {
    let mut b = [0u8; 24];
    os_random(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

#[cfg(windows)]
fn os_random(buf: &mut [u8]) -> io::Result<()> {
    use windows_sys::Win32::Security::Cryptography::{
        BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    };
    // SAFETY: the buffer is valid for `len` bytes; no algorithm handle is
    // needed with BCRYPT_USE_SYSTEM_PREFERRED_RNG.
    let st = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if st == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("BCryptGenRandom: {st:#x}")))
    }
}

#[cfg(not(windows))]
fn os_random(buf: &mut [u8]) -> io::Result<()> {
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Path a client asks for a proof that this is My Edit, before sending the
/// token: `GET /mcp/proof/<nonce>` answers `HMAC-SHA256(token, nonce)`.
const PROOF_PATH: &str = "/mcp/proof/";

/// `HMAC-SHA256(key, msg)` in hexadecimal.
fn hmac_hex(key: &[u8], msg: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut k = [0u8; 64];
    if key.len() > k.len() {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |x: u8| k.map(|b| b ^ x);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(msg)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The answer to a proof request (`None`: it is not one).
fn proof(method: &str, path: &str, token: &str) -> Option<Reply> {
    let nonce = path.strip_prefix(PROOF_PATH)?;
    let ok = method == "GET"
        && !token.is_empty()
        && (32..=128).contains(&nonce.len())
        && nonce.bytes().all(|b| b.is_ascii_hexdigit());
    Some(if ok {
        reply(
            200,
            json!({"proof": hmac_hex(token.as_bytes(), nonce.as_bytes())}),
        )
    } else {
        reply(400, json!({"error": "bad request"}))
    })
}

/// Whether the program listening at `url` knows `token` (another user of
/// this computer could have taken the port first to collect it).
fn knows_token(agent: &ureq::Agent, url: &str, token: &str) -> Result<bool, Box<ureq::Error>> {
    let nonce = new_token().map_err(|e| Box::new(e.into()))?;
    let base = url.strip_suffix("/mcp").unwrap_or(url);
    let r = match agent.get(&format!("{base}{PROOF_PATH}{nonce}")).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(..)) => return Ok(false),
        Err(e) => return Err(Box::new(e)),
    };
    let mut text = String::new();
    if r.into_reader()
        .take(4096)
        .read_to_string(&mut text)
        .is_err()
    {
        return Ok(false);
    }
    let got = serde_json::from_str::<Value>(&text).unwrap_or_default();
    let want = hmac_hex(token.as_bytes(), nonce.as_bytes());
    Ok(eq_ct(
        got["proof"].as_str().unwrap_or("").as_bytes(),
        want.as_bytes(),
    ))
}

/// An HTTP response: status, body (JSON or empty).
#[derive(Debug, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        body: body.to_string(),
    }
}

/// Checks a request before its body is read: path, `Host` (when `port`
/// is given: 127.0.0.1 or localhost on that port), `Origin`, the bearer
/// `token` and the method. `Some` is the refusal to send.
pub fn check_head(
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    token: &str,
    port: Option<u16>,
) -> Option<Reply> {
    if path.split('?').next() != Some("/mcp") {
        return Some(reply(404, json!({"error": "not found"})));
    }
    if let Some(port) = port {
        let host = headers.get("host").map(|h| h.to_ascii_lowercase());
        let ok = host
            .is_some_and(|h| h == format!("127.0.0.1:{port}") || h == format!("localhost:{port}"));
        if !ok {
            return Some(reply(403, json!({"error": "host not allowed"})));
        }
    }
    if let Some(o) = headers.get("origin") {
        let local = [
            "http://127.0.0.1",
            "http://localhost",
            "https://127.0.0.1",
            "https://localhost",
        ]
        .iter()
        .any(|p| o == p || o.starts_with(&format!("{p}:")));
        if !local {
            return Some(reply(403, json!({"error": "origin not allowed"})));
        }
    }
    let auth = headers
        .get("authorization")
        .map(String::as_str)
        .unwrap_or("");
    let want = format!("Bearer {token}");
    if token.is_empty() || !eq_ct(auth.as_bytes(), want.as_bytes()) {
        return Some(reply(401, json!({"error": "unauthorized"})));
    }
    if method != "POST" {
        return Some(reply(405, json!({"error": "method not allowed"})));
    }
    None
}

/// Handles one HTTP request (method, path, lower-case headers, body);
/// `call` runs a validated tool call. The server itself checks the head
/// ([`check_head`], `Host` included) before reading the body.
pub fn handle_http(
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body: &[u8],
    info: &ServerInfo,
    call: &mut dyn FnMut(&str, &Value) -> ToolOutput,
) -> Reply {
    if let Some(r) = check_head(method, path, headers, &info.token, None) {
        return r;
    }
    handle_body(body, info, call)
}

fn handle_body(
    body: &[u8],
    info: &ServerInfo,
    call: &mut dyn FnMut(&str, &Value) -> ToolOutput,
) -> Reply {
    let msg: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            return reply(
                400,
                json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}),
            )
        }
    };
    match msg {
        Value::Array(batch) => {
            let out: Vec<Value> = batch
                .iter()
                .filter_map(|m| handle_rpc(m, info, call))
                .collect();
            if out.is_empty() {
                Reply {
                    status: 202,
                    body: String::new(),
                }
            } else {
                reply(200, Value::Array(out))
            }
        }
        m => match handle_rpc(&m, info, call) {
            Some(r) => reply(200, r),
            None => Reply {
                status: 202,
                body: String::new(),
            },
        },
    }
}

/// Handles one JSON-RPC message; `None` for notifications.
pub fn handle_rpc(
    msg: &Value,
    info: &ServerInfo,
    call: &mut dyn FnMut(&str, &Value) -> ToolOutput,
) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg["method"].as_str().unwrap_or("");
    let ok = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
    let err = |code: i64, m: &str| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": m}});
    Some(match method {
        "initialize" => {
            let asked = msg["params"]["protocolVersion"].as_str().unwrap_or("");
            let v = PROTOCOLS
                .iter()
                .find(|p| **p == asked)
                .copied()
                .unwrap_or(PROTOCOLS[0]);
            ok(json!({
                "protocolVersion": v,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "myedit", "title": "My Edit", "version": env!("CARGO_PKG_VERSION")},
                "instructions": info.instructions,
            }))
        }
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({
            "tools": info.tools.iter().map(|t| json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.schema,
            })).collect::<Vec<_>>()
        })),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            let args = match &msg["params"]["arguments"] {
                Value::Null => json!({}),
                a => a.clone(),
            };
            let Some(spec) = info.tools.iter().find(|t| t.name == name) else {
                return Some(err(-32602, &format!("Unknown tool: {name}")));
            };
            let r = validate(&spec.schema, &args).and_then(|_| call(name, &args));
            let (text, is_error) = match r {
                Ok(t) => (t, false),
                Err(e) => (e, true),
            };
            ok(json!({"content": [{"type": "text", "text": text}], "isError": is_error}))
        }
        _ => err(-32601, "Method not found"),
    })
}

/// One counted connection slot, released when dropped (a panicking
/// connection thread cannot leak it).
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(active: &Arc<AtomicUsize>) -> Slot {
        active.fetch_add(1, Ordering::SeqCst);
        Slot(active.clone())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Reads a socket with one overall deadline (while `end` is set): each
/// read waits at most until then, and fails with `TimedOut` after it.
struct Deadline {
    s: TcpStream,
    end: Option<Instant>,
}

impl Read for Deadline {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(end) = self.end {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "request head too slow",
                ));
            }
            self.s.set_read_timeout(Some(left))?;
        }
        self.s.read(buf)
    }
}

/// One line of the request head, at most [`MAX_LINE`] bytes (`None`: too
/// long).
fn read_head_line(r: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut line = String::new();
    r.by_ref().take(MAX_LINE).read_line(&mut line)?;
    if line.len() as u64 >= MAX_LINE && !line.ends_with('\n') {
        return Ok(None);
    }
    Ok(Some(line))
}

fn serve(
    s: TcpStream,
    port: u16,
    head: Duration,
    token: &Mutex<String>,
    info: &ServerInfo,
    calls: &Sender<McpCall>,
    wake: &(dyn Fn() + Send + Sync),
) -> io::Result<()> {
    s.set_nonblocking(false)?;
    // The whole head within `head` (`HEAD_DEADLINE`); the body, 30 s per
    // read.
    let mut r = BufReader::new(Deadline {
        s: s.try_clone()?,
        end: Some(Instant::now() + head),
    });
    let mut out = s;
    let too_big = || reply(431, json!({"error": "request header fields too large"}));
    // Refusals drain with their own deadline.
    let refuse = |out: &mut TcpStream, r: &mut BufReader<Deadline>, rep: &Reply| {
        r.get_mut().end = None;
        refuse(out, r, rep)
    };
    let Some(first) = read_head_line(&mut r)? else {
        return refuse(&mut out, &mut r, &too_big());
    };
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = HashMap::new();
    let mut count = 0;
    loop {
        let Some(line) = read_head_line(&mut r)? else {
            return refuse(&mut out, &mut r, &too_big());
        };
        if line.is_empty() || line == "\r\n" || line == "\n" {
            break;
        }
        count += 1;
        if count > MAX_HEADERS {
            return refuse(&mut out, &mut r, &too_big());
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    // Refused before reading (or waiting for) any of the body.
    let current = token.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(rep) = proof(&method, &path, &current) {
        return refuse(&mut out, &mut r, &rep);
    }
    if let Some(rep) = check_head(&method, &path, &headers, &current, Some(port)) {
        return refuse(&mut out, &mut r, &rep);
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if len > MAX_BODY {
        return refuse(&mut out, &mut r, &reply(413, json!({"error": "too large"})));
    }
    r.get_mut().end = None;
    out.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    let mut run = |name: &str, args: &Value| -> ToolOutput {
        let (tx, rx) = channel();
        calls
            .send(McpCall {
                name: name.to_string(),
                args: args.clone(),
                reply: tx,
            })
            .map_err(|_| "My Edit ya no acepta llamadas".to_string())?;
        wake();
        rx.recv_timeout(CALL_TIMEOUT)
            .map_err(|_| "My Edit no respondió a tiempo".to_string())?
    };
    let rep = handle_body(&body, info, &mut run);
    write_reply(&mut out, &rep)
}

/// Answers a request refused before it was read whole, then reads (and
/// drops) what the client still sends for a moment before closing: closing
/// with unread data resets the connection, and the client may lose the
/// reply.
fn refuse(s: &mut TcpStream, unread: &mut impl Read, r: &Reply) -> io::Result<()> {
    write_reply(s, r)?;
    let _ = s.shutdown(std::net::Shutdown::Write);
    // Drained up to 1 MiB, for at most `DRAIN_FOR` in all (a client that
    // trickles bytes cannot keep the connection).
    let end = Instant::now() + DRAIN_FOR;
    let mut left: usize = 1 << 20;
    let mut buf = [0u8; 8192];
    while left > 0 {
        let now = Instant::now();
        if now >= end {
            break;
        }
        let wait = (end - now).min(Duration::from_millis(250));
        let _ = s.set_read_timeout(Some(wait.max(Duration::from_millis(1))));
        let n = buf.len().min(left);
        match unread.read(&mut buf[..n]) {
            Ok(0) => break,
            Ok(k) => left -= k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    Ok(())
}

fn write_reply(s: &mut TcpStream, r: &Reply) -> io::Result<()> {
    let reason = match r.status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\ncontent-length: {}\r\nconnection: close\r\n",
        r.status,
        r.body.len()
    );
    if !r.body.is_empty() {
        head += "content-type: application/json\r\n";
    }
    if r.status == 401 {
        head += "www-authenticate: Bearer\r\n";
    }
    if r.status == 405 {
        head += "allow: POST\r\n";
    }
    s.write_all(head.as_bytes())?;
    s.write_all(b"\r\n")?;
    s.write_all(r.body.as_bytes())?;
    s.flush()
}

/// Relays newline-delimited JSON-RPC from `input` to the HTTP server at
/// `url` and writes the answers to `output` (stdio MCP transport).
pub fn stdio_bridge(
    url: &str,
    token: &str,
    input: impl BufRead,
    mut output: impl Write,
) -> io::Result<()> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(CALL_TIMEOUT + Duration::from_secs(30))
        .build();
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let id = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|v| v.get("id").cloned());
        let r = match knows_token(&agent, url, token) {
            Ok(true) => agent
                .post(url)
                .set("authorization", &format!("Bearer {token}"))
                .set("content-type", "application/json")
                .set("accept", "application/json, text/event-stream")
                .send_string(&line)
                .map_err(Box::new),
            // Not My Edit, or the token changed: it is not sent.
            Ok(false) => ureq::Response::new(401, "Unauthorized", "")
                .and_then(|r| Err(ureq::Error::Status(401, r)))
                .map_err(Box::new),
            Err(e) => Err(e),
        };
        let text = match r {
            Ok(resp) => resp.into_string().unwrap_or_default(),
            Err(e) => match id {
                Some(id) => {
                    let why = match *e {
                        ureq::Error::Status(401, _) => {
                            "My Edit rechazó el token (vuelve a copiar la configuración desde Herramientas › IA › Servidor MCP)"
                        }
                        _ => "My Edit no está abierto o su servidor MCP está desactivado (Herramientas › IA › Servidor MCP)",
                    };
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": why}})
                        .to_string()
                }
                None => String::new(),
            },
        };
        if !text.trim().is_empty() {
            writeln!(output, "{}", text.trim())?;
            output.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> ServerInfo {
        ServerInfo {
            token: "secreto".into(),
            tools: vec![ToolSpec {
                name: "read_document".into(),
                description: "Lee".into(),
                schema: json!({"type":"object","properties":{"start_line":{"type":"integer"}},"required":["start_line"]}),
            }],
            instructions: "Eres My Edit".into(),
        }
    }

    fn h(auth: Option<&str>, origin: Option<&str>) -> HashMap<String, String> {
        let mut m = HashMap::new();
        if let Some(a) = auth {
            m.insert("authorization".into(), a.into());
        }
        if let Some(o) = origin {
            m.insert("origin".into(), o.into());
        }
        m
    }

    #[test]
    fn auth_origin_and_methods() {
        let i = info();
        let mut never = |_: &str, _: &Value| -> ToolOutput { panic!("no call") };
        let body = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        assert_eq!(
            handle_http("POST", "/mcp", &h(None, None), body, &i, &mut never).status,
            401
        );
        assert_eq!(
            handle_http(
                "POST",
                "/mcp",
                &h(Some("Bearer otro"), None),
                body,
                &i,
                &mut never
            )
            .status,
            401
        );
        let ok = h(Some("Bearer secreto"), None);
        assert_eq!(
            handle_http("POST", "/x", &ok, body, &i, &mut never).status,
            404
        );
        assert_eq!(
            handle_http("GET", "/mcp", &ok, b"", &i, &mut never).status,
            405
        );
        assert_eq!(
            handle_http(
                "POST",
                "/mcp",
                &h(Some("Bearer secreto"), Some("https://evil.example")),
                body,
                &i,
                &mut never
            )
            .status,
            403
        );
        assert_eq!(
            handle_http(
                "POST",
                "/mcp",
                &h(Some("Bearer secreto"), Some("http://localhost:3000")),
                body,
                &i,
                &mut never
            )
            .status,
            200
        );
        assert_eq!(
            handle_http("POST", "/mcp", &ok, b"{", &i, &mut never).status,
            400
        );
        let n = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert_eq!(
            handle_http("POST", "/mcp", &ok, n, &i, &mut never).status,
            202
        );
        let empty_token = ServerInfo {
            token: String::new(),
            ..info()
        };
        assert_eq!(
            handle_http(
                "POST",
                "/mcp",
                &h(Some("Bearer "), None),
                body,
                &empty_token,
                &mut never
            )
            .status,
            401
        );
    }

    #[test]
    fn rpc_methods() {
        let i = info();
        let mut calls = Vec::new();
        let mut run = |n: &str, a: &Value| -> ToolOutput {
            calls.push((n.to_string(), a.clone()));
            Ok("línea 1".into())
        };
        let r = handle_rpc(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
            &i,
            &mut run,
        )
        .unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["instructions"], "Eres My Edit");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        let r = handle_rpc(
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            &i,
            &mut run,
        )
        .unwrap();
        assert_eq!(r["result"]["tools"][0]["name"], "read_document");
        assert_eq!(
            r["result"]["tools"][0]["inputSchema"]["required"][0],
            "start_line"
        );
        let r = handle_rpc(
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_document","arguments":{"start_line":1}}}),
            &i,
            &mut run,
        )
        .unwrap();
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(r["result"]["content"][0]["text"], "línea 1");
        // Invalid input: reported as a tool error, never run.
        let r = handle_rpc(
            &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_document","arguments":{}}}),
            &i,
            &mut run,
        )
        .unwrap();
        assert_eq!(r["result"]["isError"], true);
        let r = handle_rpc(
            &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"nope"}}),
            &i,
            &mut run,
        )
        .unwrap();
        assert_eq!(r["error"]["code"], -32602);
        let r = handle_rpc(
            &json!({"jsonrpc":"2.0","id":6,"method":"x/y"}),
            &i,
            &mut run,
        )
        .unwrap();
        assert_eq!(r["error"]["code"], -32601);
        assert!(handle_rpc(
            &json!({"jsonrpc":"2.0","method":"notifications/x"}),
            &i,
            &mut run
        )
        .is_none());
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn server_and_stdio_bridge_over_localhost() {
        let (tx, rx) = channel::<McpCall>();
        let srv = McpServer::start(0, info(), tx, || {}).unwrap();
        // The "app": answers calls on another thread.
        std::thread::spawn(move || {
            for c in rx {
                let _ = c
                    .reply
                    .send(Ok(format!("leído desde {}", c.args["start_line"])));
            }
        });
        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_document","arguments":{"start_line":7}}}"#,
        ]
        .join("\n");
        let mut out = Vec::new();
        stdio_bridge(&srv.url(), "secreto", input.as_bytes(), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert_eq!(lines[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(lines[1]["result"]["content"][0]["text"], "leído desde 7");
        // Wrong token through the bridge: a JSON-RPC error, not a hang.
        let mut out = Vec::new();
        stdio_bridge(
            &srv.url(),
            "malo",
            r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#.as_bytes(),
            &mut out,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert!(v["error"]["message"].as_str().unwrap().contains("token"));
        let port = srv.port;
        drop(srv);
        std::thread::sleep(Duration::from_millis(150));
        // Stopped: the bridge reports that My Edit is not listening.
        let mut out = Vec::new();
        let url = format!("http://127.0.0.1:{port}/mcp");
        stdio_bridge(
            &url,
            "secreto",
            r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#.as_bytes(),
            &mut out,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no está abierto"));
        assert_eq!(new_token().unwrap().len(), 48);
        assert_ne!(new_token().unwrap(), new_token().unwrap());
    }

    /// Raw HTTP request to the server; returns the status code.
    fn raw(port: u16, head: &str, body: &str) -> u16 {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let _ = s.write_all(head.as_bytes());
        let _ = s.write_all(body.as_bytes());
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out.split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0)
    }

    fn post(port: u16, host: &str, token: &str) -> u16 {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        raw(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nhost: {host}\r\nauthorization: Bearer {token}\r\ncontent-length: {}\r\n\r\n",
                body.len()
            ),
            body,
        )
    }

    /// The token changes inside the running server ("Nuevo token" never
    /// stops it); Host, header limits and authentication come before the
    /// body; a stopped server frees its port at once.
    #[test]
    fn token_rotation_host_and_limits() {
        let (tx, _rx) = channel::<McpCall>();
        let srv = McpServer::start(0, info(), tx, || {}).unwrap();
        let p = srv.port;
        let host = format!("127.0.0.1:{p}");
        assert_eq!(post(p, &host, "secreto"), 200);
        assert_eq!(post(p, &format!("localhost:{p}"), "secreto"), 200);
        srv.set_token("nuevo");
        assert_eq!(post(p, &host, "secreto"), 401, "old token refused");
        assert_eq!(post(p, &host, "nuevo"), 200, "new token accepted");
        // DNS rebinding: a foreign Host, or another port, is refused.
        assert_eq!(post(p, "evil.example", "nuevo"), 403);
        assert_eq!(
            post(p, &format!("127.0.0.1:{}", p.wrapping_add(1)), "nuevo"),
            403
        );
        // Refused before the body: a huge announced body is never awaited.
        let head = format!(
            "POST /mcp HTTP/1.1\r\nhost: {host}\r\nauthorization: Bearer malo\r\ncontent-length: 5000000\r\n\r\n"
        );
        assert_eq!(raw(p, &head, ""), 401);
        // Header count and size.
        let many: String = (0..100).map(|i| format!("x-h{i}: 1\r\n")).collect();
        assert_eq!(
            raw(
                p,
                &format!("POST /mcp HTTP/1.1\r\nhost: {host}\r\n{many}\r\n"),
                ""
            ),
            431
        );
        let long = "a".repeat(20_000);
        assert_eq!(
            raw(
                p,
                &format!("POST /mcp HTTP/1.1\r\nhost: {host}\r\nx: {long}\r\n\r\n"),
                ""
            ),
            431
        );
        // Simultaneous connections are capped.
        let idle: Vec<TcpStream> = (0..MAX_CONNECTIONS)
            .map(|_| TcpStream::connect(("127.0.0.1", p)).unwrap())
            .collect();
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(post(p, &host, "nuevo"), 503);
        drop(idle);
        let mut code = 0;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            code = post(p, &host, "nuevo");
            if code == 200 {
                break;
            }
        }
        assert_eq!(code, 200, "slots freed when the clients go away");
        // Stopped: the same port can be bound again right away.
        drop(srv);
        let (tx, _rx) = channel::<McpCall>();
        let again = McpServer::start(p, info(), tx, || {}).expect("port freed on drop");
        assert_eq!(post(p, &host, "secreto"), 200);
        drop(again);
    }

    /// Refusing a client over the connection cap is bounded: a client
    /// that trickles bytes is cut after the drain deadline, and a burst of
    /// excess connections never has more than `MAX_REFUSING` reply threads
    /// (the rest are closed at once).
    #[test]
    fn refusals_are_bounded_in_time_and_threads() {
        let (tx, _rx) = channel::<McpCall>();
        let srv = McpServer::start(0, info(), tx, || {}).unwrap();
        let p = srv.port;
        let idle: Vec<TcpStream> = (0..MAX_CONNECTIONS)
            .map(|_| TcpStream::connect(("127.0.0.1", p)).unwrap())
            .collect();
        std::thread::sleep(Duration::from_millis(400));
        // Trickling client: one byte every 150 ms, for 6 s.
        let mut slow = TcpStream::connect(("127.0.0.1", p)).unwrap();
        let trickle = std::thread::spawn(move || {
            for _ in 0..40 {
                if slow.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        });
        let t0 = Instant::now();
        while srv.refusing.load(Ordering::SeqCst) == 0 && t0.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            srv.refusing.load(Ordering::SeqCst),
            1,
            "reply thread started"
        );
        while srv.refusing.load(Ordering::SeqCst) > 0 {
            assert!(
                t0.elapsed() < DRAIN_FOR + Duration::from_millis(1500),
                "a trickling client is cut after the drain deadline"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // Burst of excess connections that never send anything.
        let t1 = Instant::now();
        let mut burst = Vec::new();
        let mut peak = 0;
        for _ in 0..60 {
            burst.push(TcpStream::connect(("127.0.0.1", p)).unwrap());
            peak = peak.max(srv.refusing.load(Ordering::SeqCst));
        }
        for mut c in burst {
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut sink = Vec::new();
            let _ = c.read_to_end(&mut sink); // reply then EOF, or closed
            peak = peak.max(srv.refusing.load(Ordering::SeqCst));
        }
        assert!(peak <= MAX_REFUSING, "peak {peak} reply threads");
        assert!(t1.elapsed() < Duration::from_secs(5), "{:?}", t1.elapsed());
        while srv.refusing.load(Ordering::SeqCst) > 0 {
            assert!(t1.elapsed() < Duration::from_secs(8));
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(idle);
        trickle.join().unwrap();
        drop(srv);
    }

    /// A client that sends its request head a few bytes at a time (each
    /// read well inside the per-read timeout) is cut when the whole head
    /// is late, and its slot is freed.
    #[test]
    fn a_slow_request_head_is_cut_at_the_overall_deadline() {
        let (tx, _rx) = channel::<McpCall>();
        let head = Duration::from_millis(800);
        let srv = McpServer::start_with(0, info(), tx, || {}, head).unwrap();
        let p = srv.port;
        let mut c = TcpStream::connect(("127.0.0.1", p)).unwrap();
        let t0 = Instant::now();
        c.write_all(b"POST /mcp HTTP/1.1\r\n").unwrap();
        let mut cut = false;
        for i in 0..60 {
            std::thread::sleep(Duration::from_millis(100));
            if c.write_all(format!("x-h{i}: 1\r\n").as_bytes()).is_err() {
                cut = true;
                break;
            }
            c.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
            let mut b = [0u8; 16];
            let closed = match c.read(&mut b) {
                Ok(0) => true,
                Ok(_) => false,
                Err(e) => !matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ),
            };
            if closed {
                cut = true;
                break;
            }
        }
        assert!(cut, "the connection was not closed");
        let took = t0.elapsed();
        assert!(
            took >= head && took < head + Duration::from_secs(2),
            "{took:?}"
        );
        // The slot is free: a normal request is served.
        assert_eq!(post(p, &format!("127.0.0.1:{p}"), "secreto"), 200);
        drop(srv);
    }

    /// A connection slot is given back even when its thread panics.
    #[test]
    fn connection_slots_are_released_on_panic() {
        let active = Arc::new(AtomicUsize::new(0));
        let slot = Slot::take(&active);
        assert_eq!(active.load(Ordering::SeqCst), 1);
        let r = std::thread::spawn(move || {
            let _slot = slot;
            panic!("boom");
        })
        .join();
        assert!(r.is_err());
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn check_head_host_rules() {
        let mut hd = h(Some("Bearer t"), None);
        assert_eq!(
            check_head("POST", "/mcp", &hd, "t", Some(80))
                .unwrap()
                .status,
            403
        );
        hd.insert("host".into(), "LOCALHOST:80".into());
        assert!(check_head("POST", "/mcp", &hd, "t", Some(80)).is_none());
        hd.insert("host".into(), "localhost".into());
        assert_eq!(
            check_head("POST", "/mcp", &hd, "t", Some(80))
                .unwrap()
                .status,
            403
        );
    }
}
