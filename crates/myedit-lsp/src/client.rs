//! A language server process and the JSON-RPC conversation with it.
//!
//! The server runs as a child process talking over stdin/stdout. Three
//! worker threads do the blocking I/O (writer, reader, stderr tail); the UI
//! thread never blocks: it queues requests with [`Client::request`] and
//! picks up what arrived with [`Client::poll`] once per frame. A `wake`
//! callback (the UI's repaint request) runs whenever a message arrives.
//!
//! The `initialize` handshake is part of the client: requests and
//! notifications sent before the server answered it are queued and flushed
//! after `initialized`. Housekeeping requests from the server
//! (`workspace/configuration`, `window/workDoneProgress/create`,
//! `client/registerCapability`...) are answered here; the rest reach the
//! caller as [`Event`]s.

use std::collections::{HashMap, VecDeque};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::ServerConfig;
use crate::jsonrpc::{self, Message, RpcError};
use crate::position::PositionEncoding;

/// Called from the reader thread when something arrives.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// What the caller has to handle.
#[derive(Debug)]
pub enum Event {
    /// Answer to [`Client::request`].
    Response {
        id: i64,
        method: String,
        result: Result<Value, RpcError>,
    },
    /// A notification (`textDocument/publishDiagnostics`,
    /// `window/showMessage`, `$/progress`...).
    Notification { method: String, params: Value },
    /// A request the client does not answer by itself
    /// (`workspace/applyEdit`, `window/showMessageRequest`...): answer with
    /// [`Client::respond`].
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// The handshake finished: the capabilities are known.
    Initialized,
    /// The server stopped (or could not start): reason.
    Exited(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Starting,
    Ready,
    ShuttingDown,
    Exited,
}

/// What the server announced in `initialize`.
#[derive(Clone, Debug, Default)]
pub struct Capabilities {
    pub raw: Value,
    pub encoding: PositionEncoding,
    /// 0 none, 1 full, 2 incremental.
    pub sync_kind: u64,
    pub send_open_close: bool,
    pub save: bool,
    pub completion_triggers: Vec<String>,
    pub signature_triggers: Vec<String>,
    pub signature_retriggers: Vec<String>,
    pub server_name: Option<String>,
}

impl Capabilities {
    pub fn parse(result: &Value) -> Capabilities {
        let caps = result.get("capabilities").cloned().unwrap_or(Value::Null);
        let strs = |v: Option<&Value>| -> Vec<String> {
            v.and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let sync = caps.get("textDocumentSync");
        let (sync_kind, open_close, save) = match sync {
            Some(Value::Number(n)) => (n.as_u64().unwrap_or(1), true, false),
            Some(Value::Object(o)) => (
                o.get("change").and_then(Value::as_u64).unwrap_or(0),
                o.get("openClose").and_then(Value::as_bool).unwrap_or(false),
                o.get("save")
                    .is_some_and(|s| !matches!(s, Value::Bool(false) | Value::Null)),
            ),
            _ => (1, true, false),
        };
        Capabilities {
            encoding: caps
                .get("positionEncoding")
                .and_then(Value::as_str)
                .and_then(PositionEncoding::from_name)
                .unwrap_or_default(),
            sync_kind,
            send_open_close: open_close || sync_kind > 0,
            save,
            completion_triggers: strs(
                caps.get("completionProvider")
                    .and_then(|c| c.get("triggerCharacters")),
            ),
            signature_triggers: strs(
                caps.get("signatureHelpProvider")
                    .and_then(|c| c.get("triggerCharacters")),
            ),
            signature_retriggers: strs(
                caps.get("signatureHelpProvider")
                    .and_then(|c| c.get("retriggerCharacters")),
            ),
            server_name: result
                .get("serverInfo")
                .and_then(|s| s.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            raw: caps,
        }
    }

    /// Whether `provider` (e.g. `"hoverProvider"`) is announced (`true` or
    /// an options object).
    pub fn has(&self, provider: &str) -> bool {
        match self.raw.get(provider) {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(_) => true,
        }
    }
}

enum Out {
    Msg(Value),
    Stop,
}

/// One running language server.
pub struct Client {
    pub config: ServerConfig,
    pub root: PathBuf,
    pub state: State,
    pub caps: Capabilities,
    tx: Sender<Out>,
    rx: Receiver<Value>,
    exit_rx: Receiver<String>,
    child: Arc<Mutex<Option<Child>>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    next_id: i64,
    init_id: i64,
    shutdown_id: Option<i64>,
    pending: HashMap<i64, String>,
    queued: Vec<Value>,
    pub exit_reason: Option<String>,
}

/// Builds the command for `exe` (cfg-gated: no console window on Windows).
fn command(exe: &Path, cfg: &ServerConfig, root: &Path) -> Command {
    let mut c = Command::new(exe);
    c.args(&cfg.args)
        .envs(&cfg.env)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// The `initialize` params: what this client supports.
pub fn initialize_params(root: &Path, init_options: Option<&Value>) -> Value {
    let root_uri = crate::uri::from_path(root);
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.to_string_lossy().into_owned());
    let markup = json!(["markdown", "plaintext"]);
    json!({
        "processId": std::process::id(),
        "clientInfo": { "name": "My Edit", "version": env!("CARGO_PKG_VERSION") },
        "locale": "es",
        "rootPath": root.to_string_lossy(),
        "rootUri": root_uri,
        "workspaceFolders": [{ "uri": root_uri, "name": name }],
        "initializationOptions": init_options.cloned().unwrap_or(Value::Null),
        "capabilities": {
            "general": { "positionEncodings": ["utf-8", "utf-16"] },
            "workspace": {
                "applyEdit": true,
                "workspaceEdit": { "documentChanges": true },
                "configuration": true,
                "workspaceFolders": true,
                "symbol": { "dynamicRegistration": false },
                "executeCommand": { "dynamicRegistration": false },
            },
            "window": { "workDoneProgress": true, "showMessage": {} },
            "textDocument": {
                "synchronization": { "didSave": true, "dynamicRegistration": false },
                "publishDiagnostics": { "relatedInformation": false },
                "completion": {
                    "completionItem": {
                        "snippetSupport": true,
                        "documentationFormat": markup,
                        "insertReplaceSupport": false,
                        "labelDetailsSupport": false,
                    },
                    "contextSupport": true,
                    "completionList": { "itemDefaults": ["editRange", "insertTextFormat"] },
                },
                "hover": { "contentFormat": markup },
                "signatureHelp": {
                    "signatureInformation": {
                        "documentationFormat": markup,
                        "parameterInformation": { "labelOffsetSupport": true },
                        "activeParameterSupport": true,
                    },
                },
                "definition": { "linkSupport": true },
                "declaration": { "linkSupport": true },
                "references": {},
                "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                "formatting": {},
                "rangeFormatting": {},
                "rename": { "prepareSupport": false },
                "codeAction": {
                    "codeActionLiteralSupport": { "codeActionKind": { "valueSet": [
                        "", "quickfix", "refactor", "refactor.extract", "refactor.inline",
                        "refactor.rewrite", "source", "source.organizeImports"] } },
                    "isPreferredSupport": true,
                    "disabledSupport": true,
                },
            },
        },
    })
}

impl Client {
    /// Starts `exe` (already resolved on `PATH`) for workspace `root` and
    /// sends `initialize`. Fails only if the process cannot be spawned.
    pub fn start(
        config: ServerConfig,
        exe: &Path,
        root: &Path,
        wake: Wake,
    ) -> std::io::Result<Client> {
        let mut child = command(exe, &config, root).spawn()?;
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let (tx, out_rx) = mpsc::channel::<Out>();
        let (in_tx, rx) = mpsc::channel::<Value>();
        let (exit_tx, exit_rx) = mpsc::channel::<String>();
        let name = config.name.clone();
        spawn_writer(&name, stdin, out_rx);
        let w = wake.clone();
        let reader_exit = exit_tx.clone();
        let _ = std::thread::Builder::new()
            .name(format!("lsp-read-{name}"))
            .spawn(move || {
                let mut r = BufReader::new(stdout);
                let reason = loop {
                    match jsonrpc::read_message(&mut r) {
                        Ok(Some(v)) => {
                            if in_tx.send(v).is_err() {
                                break String::new();
                            }
                            w();
                        }
                        Ok(None) => break "el servidor cerró la conexión".to_string(),
                        Err(e) => break format!("error de protocolo: {e}"),
                    }
                };
                let _ = reader_exit.send(reason);
                w();
            });
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let t2 = tail.clone();
        let _ = std::thread::Builder::new()
            .name(format!("lsp-err-{name}"))
            .spawn(move || {
                let mut r = BufReader::new(stderr);
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = r.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    while let Some(i) = buf.iter().position(|&b| b == b'\n') {
                        let line = String::from_utf8_lossy(&buf[..i]).trim_end().to_string();
                        buf.drain(..=i);
                        if let Ok(mut t) = t2.lock() {
                            t.push_back(line);
                            while t.len() > 40 {
                                t.pop_front();
                            }
                        }
                    }
                    if buf.len() > 64 << 10 {
                        buf.clear();
                    }
                }
            });
        let mut c = Client {
            config,
            root: root.to_path_buf(),
            state: State::Starting,
            caps: Capabilities::default(),
            tx,
            rx,
            exit_rx,
            child: Arc::new(Mutex::new(Some(child))),
            stderr_tail: tail,
            next_id: 1,
            init_id: 0,
            shutdown_id: None,
            pending: HashMap::new(),
            queued: Vec::new(),
            exit_reason: None,
        };
        let params = initialize_params(root, c.config.init_options.as_ref());
        c.init_id = c.next_id;
        c.next_id += 1;
        c.send_raw(jsonrpc::request(c.init_id, "initialize", params));
        Ok(c)
    }

    fn send_raw(&self, v: Value) {
        let _ = self.tx.send(Out::Msg(v));
    }

    /// Sends (or queues until initialized) a request; returns its id.
    pub fn request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, method.to_string());
        let msg = jsonrpc::request(id, method, params);
        match self.state {
            State::Starting => self.queued.push(msg),
            State::Ready => self.send_raw(msg),
            _ => {}
        }
        id
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        let msg = jsonrpc::notification(method, params);
        match self.state {
            State::Starting => self.queued.push(msg),
            State::Ready => self.send_raw(msg),
            _ => {}
        }
    }

    /// Answers a server request.
    pub fn respond(&mut self, id: Value, result: Value) {
        self.send_raw(jsonrpc::response(id, result));
    }

    pub fn cancel(&mut self, id: i64) {
        if self.pending.remove(&id).is_some() && self.state == State::Ready {
            self.send_raw(jsonrpc::notification(
                "$/cancelRequest",
                json!({ "id": id }),
            ));
        }
    }

    pub fn is_pending(&self, id: i64) -> bool {
        self.pending.contains_key(&id)
    }

    /// The last lines the server wrote to stderr.
    pub fn stderr_tail(&self) -> Vec<String> {
        self.stderr_tail
            .lock()
            .map(|t| t.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Everything that arrived since the last call (never blocks).
    pub fn poll(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(v) = self.rx.try_recv() {
            let Some(m) = Message::classify(v) else {
                continue;
            };
            match m {
                Message::Response { id, result } => {
                    let Some(id) = id.as_i64() else { continue };
                    if id == self.init_id && self.state == State::Starting {
                        match result {
                            Ok(r) => {
                                self.caps = Capabilities::parse(&r);
                                self.state = State::Ready;
                                self.send_raw(jsonrpc::notification("initialized", json!({})));
                                for q in std::mem::take(&mut self.queued) {
                                    self.send_raw(q);
                                }
                                out.push(Event::Initialized);
                            }
                            Err(e) => {
                                let why = format!("«initialize» falló: {e}");
                                self.kill();
                                self.state = State::Exited;
                                self.exit_reason = Some(why.clone());
                                out.push(Event::Exited(why));
                            }
                        }
                        continue;
                    }
                    if Some(id) == self.shutdown_id {
                        self.send_raw(jsonrpc::notification("exit", Value::Null));
                        let _ = self.tx.send(Out::Stop);
                        continue;
                    }
                    if let Some(method) = self.pending.remove(&id) {
                        out.push(Event::Response { id, method, result });
                    }
                }
                Message::Notification { method, params } => {
                    out.push(Event::Notification { method, params })
                }
                Message::Request { id, method, params } => {
                    if let Some(r) = self.auto_answer(&method, &params) {
                        self.respond(id, r);
                    } else {
                        out.push(Event::Request { id, method, params });
                    }
                }
            }
        }
        if self.state != State::Exited {
            if let Ok(reason) = self.exit_rx.try_recv() {
                let status = self
                    .child
                    .lock()
                    .ok()
                    .and_then(|mut c| c.as_mut().and_then(|c| c.try_wait().ok().flatten()));
                let mut why = reason;
                if let Some(s) = status {
                    why = format!("{why} ({s})");
                }
                if self.state != State::ShuttingDown {
                    if let Some(last) = self.stderr_tail().last() {
                        why = format!("{why}: {last}");
                    }
                }
                self.state = State::Exited;
                self.exit_reason = Some(why.clone());
                self.pending.clear();
                out.push(Event::Exited(why));
            }
        }
        out
    }

    /// Answers the requests that need no user decision.
    fn auto_answer(&self, method: &str, params: &Value) -> Option<Value> {
        match method {
            "workspace/configuration" => {
                let items = params.get("items").and_then(Value::as_array);
                let n = items.map_or(0, Vec::len);
                let settings = self.config.settings.as_ref();
                let vals: Vec<Value> = (0..n)
                    .map(|i| {
                        let sec = items
                            .and_then(|a| a[i].get("section"))
                            .and_then(Value::as_str);
                        lookup_section(settings, sec)
                    })
                    .collect();
                Some(Value::Array(vals))
            }
            "window/workDoneProgress/create"
            | "client/registerCapability"
            | "client/unregisterCapability" => Some(Value::Null),
            "workspace/workspaceFolders" => {
                let uri = crate::uri::from_path(&self.root);
                Some(json!([{ "uri": uri, "name": self.root.file_name()
                    .map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() }]))
            }
            _ => None,
        }
    }

    /// Polite stop: `shutdown`, then `exit`; the process is killed if it
    /// is still alive after a moment (on a background thread).
    pub fn shutdown(&mut self) {
        match self.state {
            State::Ready => {
                let id = self.next_id;
                self.next_id += 1;
                self.shutdown_id = Some(id);
                self.send_raw(jsonrpc::request(id, "shutdown", Value::Null));
                self.state = State::ShuttingDown;
            }
            State::Starting => {
                self.kill();
                self.state = State::Exited;
                return;
            }
            _ => return,
        }
        let child = self.child.clone();
        let _ = std::thread::Builder::new()
            .name("lsp-reaper".into())
            .spawn(move || {
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_secs(2) {
                    if let Ok(mut c) = child.lock() {
                        match c.as_mut().map(|c| c.try_wait()) {
                            Some(Ok(Some(_))) | None => return,
                            _ => {}
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if let Ok(mut c) = child.lock() {
                    if let Some(c) = c.as_mut() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
            });
    }

    fn kill(&mut self) {
        let _ = self.tx.send(Out::Stop);
        if let Ok(mut c) = self.child.lock() {
            if let Some(c) = c.as_mut() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    pub fn is_alive(&self) -> bool {
        matches!(self.state, State::Starting | State::Ready)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.is_alive() {
            self.shutdown();
        }
    }
}

fn spawn_writer(name: &str, mut stdin: ChildStdin, rx: Receiver<Out>) {
    let _ = std::thread::Builder::new()
        .name(format!("lsp-write-{name}"))
        .spawn(move || {
            while let Ok(Out::Msg(m)) = rx.recv() {
                if jsonrpc::write_message(&mut stdin, &m).is_err() {
                    break;
                }
            }
            // Dropping stdin closes the pipe: servers exit on EOF.
        });
}

/// Value of a dotted `section` in the user's settings for the server.
fn lookup_section(settings: Option<&Value>, section: Option<&str>) -> Value {
    let Some(mut v) = settings else {
        return Value::Null;
    };
    if let Some(sec) = section {
        if let Some(direct) = v.get(sec) {
            return direct.clone();
        }
        for part in sec.split('.') {
            match v.get(part) {
                Some(x) => v = x,
                None => return Value::Null,
            }
        }
    }
    v.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_parse_variants() {
        let c = Capabilities::parse(&json!({"capabilities": {
            "positionEncoding": "utf-8",
            "textDocumentSync": {"openClose": true, "change": 2, "save": {"includeText": false}},
            "completionProvider": {"triggerCharacters": [".", ":"]},
            "hoverProvider": true, "renameProvider": {"prepareProvider": true},
            "definitionProvider": false}, "serverInfo": {"name": "x"}}));
        assert_eq!(c.encoding, PositionEncoding::Utf8);
        assert_eq!(c.sync_kind, 2);
        assert!(c.save && c.send_open_close);
        assert_eq!(c.completion_triggers, [".", ":"]);
        assert!(c.has("hoverProvider") && c.has("renameProvider"));
        assert!(!c.has("definitionProvider") && !c.has("referencesProvider"));
        let c = Capabilities::parse(&json!({"capabilities": {"textDocumentSync": 1}}));
        assert_eq!((c.sync_kind, c.encoding), (1, PositionEncoding::Utf16));
    }

    #[test]
    fn configuration_sections() {
        let s = json!({"python": {"analysis": {"typeCheckingMode": "strict"}}, "rust-analyzer": {"a": 1}});
        assert_eq!(
            lookup_section(Some(&s), Some("python.analysis")),
            json!({"typeCheckingMode": "strict"})
        );
        assert_eq!(
            lookup_section(Some(&s), Some("rust-analyzer")),
            json!({"a": 1})
        );
        assert_eq!(lookup_section(Some(&s), Some("nope")), Value::Null);
        assert_eq!(lookup_section(None, Some("x")), Value::Null);
    }
}
