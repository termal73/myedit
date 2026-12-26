//! Language servers of the open documents: which server serves which tab,
//! starting them (one per server and workspace root), keeping the open
//! documents in sync, sending requests and handing back what arrives.
//!
//! Documents above the size limit, still loading, or without a file name
//! are never sent to a server.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use myedit_core::{Document, LoadState};
use myedit_lsp::client::Wake;
use myedit_lsp::config::{self, ServerConfig};
use myedit_lsp::position::{byte_of_units, units_of, Position, PositionEncoding};
use myedit_lsp::sync::{DocSync, Span};
use myedit_lsp::types::{self, Diagnostic, WorkspaceEdit};
use myedit_lsp::{Client, Event, State};
use serde_json::{json, Value};

use crate::trust::{self, Folder, Trust};

/// Servers that only read data and run nothing. The rest look for projects in
/// the subfolders or run programs found there (`build.rs`, the TypeScript of
/// `node_modules`, Python environments...), so without a project file they do
/// not start: trusting a loose file's folder does not cover its subfolders.
/// The user's own servers count as the rest; one without project files
/// starts in repositories.
const READ_ONLY: [&str; 3] = [
    "vscode-json-language-server",
    "vscode-css-language-server",
    "vscode-html-language-server",
];

/// Pause after the last edit before the change is sent (requests flush
/// immediately).
const SYNC_DELAY: Duration = Duration::from_millis(150);

/// Diagnostics kept per document.
const MAX_DIAGNOSTICS: usize = 5000;

/// What a pending request was for.
#[derive(Clone, Debug, PartialEq)]
pub enum Pending {
    Hover {
        tab: u64,
        at: u64,
    },
    Definition {
        tab: u64,
    },
    References {
        tab: u64,
    },
    Symbols {
        tab: u64,
        version: u64,
        picker: bool,
    },
    WorkspaceSymbols {
        query: String,
    },
    Completion {
        tab: u64,
        version: u64,
        anchor: u64,
    },
    Signature {
        tab: u64,
    },
    Format {
        tab: u64,
        version: u64,
    },
    Rename {
        tab: u64,
    },
    CodeActions {
        tab: u64,
    },
    Execute,
}

impl Pending {
    fn tab(&self) -> Option<u64> {
        match self {
            Pending::Hover { tab, .. }
            | Pending::Definition { tab }
            | Pending::References { tab }
            | Pending::Symbols { tab, .. }
            | Pending::Completion { tab, .. }
            | Pending::Signature { tab }
            | Pending::Format { tab, .. }
            | Pending::Rename { tab }
            | Pending::CodeActions { tab } => Some(*tab),
            _ => None,
        }
    }

    /// Kinds where a newer request makes the older one pointless.
    fn replaces(&self, other: &Pending) -> bool {
        matches!(
            (self, other),
            (Pending::Hover { .. }, Pending::Hover { .. })
                | (Pending::Completion { .. }, Pending::Completion { .. })
                | (Pending::Signature { .. }, Pending::Signature { .. })
                | (
                    Pending::WorkspaceSymbols { .. },
                    Pending::WorkspaceSymbols { .. }
                )
        ) || matches!((self, other),
            (Pending::Symbols { tab: a, picker: p, .. }, Pending::Symbols { tab: b, picker: q, .. }) if a == b && p == q)
    }
}

/// Something for the UI.
pub enum Outcome {
    Response {
        pending: Pending,
        server: usize,
        result: Result<Value, String>,
    },
    /// Diagnostics of a document changed.
    Diagnostics,
    /// The server asks to apply an edit (answered by
    /// [`Lsp::answer_apply_edit`]).
    ApplyEdit {
        server: usize,
        id: Value,
        label: Option<String>,
        edit: WorkspaceEdit,
    },
    Message(String),
}

pub struct Slot {
    pub client: Client,
}

struct Link {
    server: usize,
    sync: DocSync,
    synced_version: u64,
    changed_at: Option<Instant>,
    was_dirty: bool,
}

/// User settings for language servers (`settings.json` → `codigo`).
#[derive(Clone, Debug)]
pub struct LspSettings {
    pub enabled: bool,
    pub max_bytes: u64,
    pub servers: Vec<ServerConfig>,
}

pub struct Lsp {
    pub settings: LspSettings,
    pub servers: Vec<Slot>,
    docs: HashMap<u64, Link>,
    /// Published diagnostics by URI (also of files that are not open).
    pub diagnostics: BTreeMap<String, Vec<Diagnostic>>,
    /// Position encoding of the server that published each URI's
    /// diagnostics.
    pub diag_enc: HashMap<String, PositionEncoding>,
    /// Bumped whenever diagnostics change.
    pub diag_gen: u64,
    pending: HashMap<(usize, i64), Pending>,
    exe_cache: HashMap<String, Option<PathBuf>>,
    wake: Option<Wake>,
    /// Messages already shown once (too big, server missing...).
    reported: HashSet<String>,
    /// Work-done progress of the servers (`$/progress`), by token.
    pub progress: BTreeMap<String, String>,
    /// Folders where servers may run.
    pub trust: Trust,
    /// Tabs left without a server for lack of trust: file, trust
    /// generation, and the folder to ask about (none for loose files).
    blocked: HashMap<u64, (PathBuf, u64, Option<Folder>)>,
}

/// LSP position of byte `off` in `doc` (indexed documents only).
pub fn position(doc: &Document, off: u64, enc: PositionEncoding) -> Position {
    let off = off.min(doc.byte_len());
    let line = doc.line_of_offset(off).unwrap_or(0);
    let start = doc.offset_of_line(line).unwrap_or(0);
    let prefix = doc.text(start..off.max(start));
    Position::new(line as u32, units_of(&prefix, enc))
}

/// Byte offset of an LSP position in `doc` (clamped to its line).
pub fn offset(doc: &Document, pos: Position, enc: PositionEncoding) -> u64 {
    let line = pos.line as u64;
    let Some(r) = doc.line_range(line) else {
        return doc.byte_len();
    };
    let text = doc.text(r.clone());
    r.start + byte_of_units(&text, pos.character, enc) as u64
}

pub fn range_offsets(
    doc: &Document,
    r: myedit_lsp::LspRange,
    enc: PositionEncoding,
) -> std::ops::Range<u64> {
    let a = offset(doc, r.start, enc);
    let b = offset(doc, r.end, enc);
    a.min(b)..a.max(b)
}

fn uri_of(doc: &Document) -> Option<String> {
    doc.path().map(myedit_lsp::uri::from_path)
}

impl Lsp {
    pub fn new(settings: LspSettings) -> Lsp {
        Lsp {
            settings,
            servers: Vec::new(),
            docs: HashMap::new(),
            diagnostics: BTreeMap::new(),
            diag_enc: HashMap::new(),
            diag_gen: 0,
            pending: HashMap::new(),
            exe_cache: HashMap::new(),
            wake: None,
            reported: HashSet::new(),
            progress: BTreeMap::new(),
            trust: Trust::default(),
            blocked: HashMap::new(),
        }
    }

    pub fn set_wake(&mut self, ctx: &eframe::egui::Context) {
        if self.wake.is_none() {
            let c = ctx.clone();
            self.wake = Some(Arc::new(move || c.request_repaint()));
        }
    }

    /// Full path of a command on PATH (cached; `refresh` forgets it).
    pub fn executable(&mut self, cmd: &str) -> Option<PathBuf> {
        self.exe_cache
            .entry(cmd.to_string())
            .or_insert_with(|| config::find_executable(cmd))
            .clone()
    }

    /// The configured server for `lang` whose executable exists.
    fn config_for(&mut self, lang: &str) -> Option<(ServerConfig, PathBuf)> {
        let cands: Vec<ServerConfig> = self
            .settings
            .servers
            .iter()
            .filter(|s| s.enabled && s.languages.iter().any(|l| l == lang))
            .cloned()
            .collect();
        cands
            .into_iter()
            .find_map(|c| self.executable(&c.command).map(|e| (c, e)))
    }

    fn report_once(&mut self, key: String, msg: String, out: &mut Vec<String>) {
        if self.reported.insert(key) {
            out.push(msg);
        }
    }

    /// Server index of a tab, if it has one.
    pub fn server_of(&self, tab: u64) -> Option<usize> {
        self.docs.get(&tab).map(|l| l.server)
    }

    pub fn client_of(&self, tab: u64) -> Option<&Client> {
        self.server_of(tab).map(|i| &self.servers[i].client)
    }

    pub fn encoding_of(&self, tab: u64) -> PositionEncoding {
        self.client_of(tab)
            .map(|c| c.caps.encoding)
            .unwrap_or_default()
    }

    /// Whether the tab's server is ready and announces `provider`.
    pub fn supports(&self, tab: u64, provider: &str) -> bool {
        self.client_of(tab)
            .is_some_and(|c| c.state == State::Ready && c.caps.has(provider))
    }

    pub fn has_server(&self, tab: u64) -> bool {
        self.client_of(tab).is_some_and(Client::is_alive)
    }

    /// Short status for the status bar: server name and state.
    pub fn status_of(&self, tab: u64) -> Option<String> {
        let c = self.client_of(tab)?;
        let name = c
            .caps
            .server_name
            .clone()
            .unwrap_or_else(|| c.config.name.clone());
        Some(match c.state {
            State::Starting => format!("{name}: iniciando…"),
            State::Ready => {
                if let Some(p) = self.progress.values().next() {
                    format!("{name}: {p}")
                } else {
                    name
                }
            }
            State::ShuttingDown => format!("{name}: deteniendo…"),
            State::Exited => format!("{name}: detenido"),
        })
    }

    /// Opens / syncs / closes the document of tab `id` as needed. Messages
    /// for the status bar go to `msgs`.
    pub fn track(&mut self, id: u64, doc: &Document, now: Instant, msgs: &mut Vec<String>) {
        let want = self.settings.enabled
            && matches!(doc.load_state(), LoadState::Ready)
            && doc.path().is_some();
        let uri = uri_of(doc);
        if let Some(l) = self.docs.get(&id) {
            let stale = !want
                || Some(&l.sync.uri) != uri.as_ref()
                || !self.servers[l.server].client.is_alive()
                || doc.byte_len() > self.settings.max_bytes;
            if stale {
                self.close(id);
            }
        }
        if !want {
            return;
        }
        let path = doc.path().unwrap_or(Path::new("")).to_path_buf();
        if !self.docs.contains_key(&id) {
            let Some(lang) = config::language_for_path(&path) else {
                return;
            };
            if doc.byte_len() > self.settings.max_bytes {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.report_once(
                    format!("big:{id}"),
                    format!(
                        "«{name}» ocupa {} MB: no se envía al servidor de lenguaje (límite {} MB)",
                        doc.byte_len() >> 20,
                        self.settings.max_bytes >> 20
                    ),
                    msgs,
                );
                return;
            }
            let Some((cfg, exe)) = self.config_for(lang) else {
                return;
            };
            let generation = self.trust.generation();
            if matches!(self.blocked.get(&id), Some((p, g, _)) if *p == path && *g == generation) {
                return;
            }
            let (root, project) = trust::workspace(&path, &cfg.root_markers);
            // Without project files to look for, a repository will do.
            let project = project || (cfg.root_markers.is_empty() && root.join(".git").exists());
            if !project && !READ_ONLY.contains(&cfg.name.as_str()) {
                self.blocked.insert(id, (path, generation, None));
                return;
            }
            if let Err(folder) = self.trust.check(&path, &root, project) {
                // Loose files do not raise the question by themselves.
                let folder = folder.filter(|f| f.subfolders);
                self.blocked.insert(id, (path, generation, folder));
                return;
            }
            self.blocked.remove(&id);
            let server = match self.servers.iter().position(|s| {
                s.client.config.name == cfg.name && s.client.root == root && s.client.is_alive()
            }) {
                Some(i) => i,
                None => {
                    // A server that died for this root is not restarted
                    // automatically (only by "Reiniciar").
                    if self
                        .servers
                        .iter()
                        .any(|s| s.client.config.name == cfg.name && s.client.root == root)
                    {
                        return;
                    }
                    let wake = self.wake.clone().unwrap_or_else(|| Arc::new(|| {}));
                    match Client::start(cfg.clone(), &exe, &root, wake) {
                        Ok(c) => {
                            msgs.push(format!("Iniciando {} en {}", cfg.name, root.display()));
                            self.servers.push(Slot { client: c });
                            self.servers.len() - 1
                        }
                        Err(e) => {
                            self.report_once(
                                format!("spawn:{}", cfg.name),
                                format!("No se pudo iniciar {}: {e}", cfg.name),
                                msgs,
                            );
                            return;
                        }
                    }
                }
            };
            let text = doc.text(0..doc.byte_len()).into_owned();
            let sync = DocSync::new(uri.unwrap_or_default(), lang.to_string(), text);
            self.servers[server]
                .client
                .notify("textDocument/didOpen", sync.did_open());
            self.docs.insert(
                id,
                Link {
                    server,
                    sync,
                    synced_version: doc.version(),
                    changed_at: None,
                    was_dirty: doc.is_dirty(),
                },
            );
            return;
        }
        let Some(l) = self.docs.get_mut(&id) else {
            return;
        };
        if doc.version() != l.synced_version {
            let t = *l.changed_at.get_or_insert(now);
            if now.duration_since(t) >= SYNC_DELAY {
                self.flush(id, doc);
            }
        }
        let Some(l) = self.docs.get_mut(&id) else {
            return;
        };
        let dirty = doc.is_dirty();
        if l.was_dirty && !dirty && doc.version() == l.synced_version {
            let c = &mut self.servers[l.server].client;
            if c.caps.save {
                c.notify(
                    "textDocument/didSave",
                    json!({"textDocument": {"uri": l.sync.uri}}),
                );
            }
        }
        l.was_dirty = dirty;
    }

    /// Sends pending changes of tab `id` now.
    pub fn flush(&mut self, id: u64, doc: &Document) {
        let Some(l) = self.docs.get_mut(&id) else {
            return;
        };
        if doc.version() == l.synced_version {
            return;
        }
        let c = &mut self.servers[l.server].client;
        let incremental = c.caps.sync_kind == 2;
        if c.caps.sync_kind == 0 {
            l.synced_version = doc.version();
            l.changed_at = None;
            return;
        }
        let text = doc.text(0..doc.byte_len()).into_owned();
        // The edits since the last sync come from the document's change log
        // (the text comparison is only the fallback when it does not know).
        let spans: Option<Vec<Span>> = doc.edits_since(l.synced_version).map(|v| {
            v.iter()
                .map(|e| Span {
                    at: e.at as usize,
                    removed: e.removed as usize,
                    inserted: e.inserted as usize,
                })
                .collect()
        });
        if let Some(p) = l
            .sync
            .update_with(text, spans.as_deref(), incremental, c.caps.encoding)
        {
            c.notify("textDocument/didChange", p);
        }
        l.synced_version = doc.version();
        l.changed_at = None;
    }

    /// Closes the document of a tab (closed tab, too big, disabled...).
    pub fn close(&mut self, id: u64) {
        if let Some(l) = self.docs.remove(&id) {
            let c = &mut self.servers[l.server].client;
            if c.is_alive() {
                c.notify(
                    "textDocument/didClose",
                    json!({"textDocument": {"uri": l.sync.uri}}),
                );
            }
            self.pending.retain(|_, p| p.tab() != Some(id));
            self.reported.remove(&format!("big:{id}"));
        }
    }

    /// The folder that must be trusted for tab `id` to get its server.
    pub fn trust_question(&self, id: u64) -> Option<Folder> {
        let (_, _, f) = self.blocked.get(&id)?;
        f.clone()
            .filter(|f| self.settings.enabled && !self.trust.is_denied(&f.path))
    }

    /// Closes the documents of tabs that no longer exist.
    pub fn retain_tabs(&mut self, live: &[u64]) {
        self.blocked.retain(|k, _| live.contains(k));
        let gone: Vec<u64> = self
            .docs
            .keys()
            .copied()
            .filter(|k| !live.contains(k))
            .collect();
        for g in gone {
            self.close(g);
        }
    }

    pub fn uri_of_tab(&self, tab: u64) -> Option<&str> {
        self.docs.get(&tab).map(|l| l.sync.uri.as_str())
    }

    /// Sends a request about tab `tab` (flushing its changes first).
    /// `provider` is the capability it needs.
    pub fn request(
        &mut self,
        tab: u64,
        doc: &Document,
        provider: &str,
        method: &str,
        params: Value,
        pending: Pending,
    ) -> Result<(), String> {
        let Some(server) = self.server_of(tab) else {
            return Err("No hay servidor de lenguaje para este documento".into());
        };
        let c = &self.servers[server].client;
        match c.state {
            State::Starting => return Err("El servidor de lenguaje aún se está iniciando".into()),
            State::Ready => {}
            _ => return Err("El servidor de lenguaje no está en marcha".into()),
        }
        if !provider.is_empty() && !c.caps.has(provider) {
            return Err(format!(
                "El servidor {} no ofrece esta función",
                c.config.name
            ));
        }
        self.flush(tab, doc);
        self.send(server, method, params, pending);
        Ok(())
    }

    /// Sends a request to a server (no document involved).
    pub fn send(&mut self, server: usize, method: &str, params: Value, pending: Pending) {
        let old: Vec<(usize, i64)> = self
            .pending
            .iter()
            .filter(|(_, p)| pending.replaces(p))
            .map(|(k, _)| *k)
            .collect();
        for k in old {
            self.pending.remove(&k);
            self.servers[k.0].client.cancel(k.1);
        }
        let id = self.servers[server].client.request(method, params);
        self.pending.insert((server, id), pending);
    }

    pub fn is_waiting(&self, f: impl Fn(&Pending) -> bool) -> bool {
        self.pending.values().any(f)
    }

    pub fn cancel_where(&mut self, f: impl Fn(&Pending) -> bool) {
        let ks: Vec<(usize, i64)> = self
            .pending
            .iter()
            .filter(|(_, p)| f(p))
            .map(|(k, _)| *k)
            .collect();
        for k in ks {
            self.pending.remove(&k);
            self.servers[k.0].client.cancel(k.1);
        }
    }

    /// Text document identifier + position params.
    pub fn tdp(&self, tab: u64, doc: &Document, off: u64) -> Value {
        let enc = self.encoding_of(tab);
        json!({
            "textDocument": {"uri": self.uri_of_tab(tab).unwrap_or_default()},
            "position": position(doc, off, enc).to_json(),
        })
    }

    /// Everything that arrived from the servers.
    pub fn poll(&mut self) -> Vec<Outcome> {
        let mut out = Vec::new();
        for i in 0..self.servers.len() {
            let events = self.servers[i].client.poll();
            for ev in events {
                match ev {
                    Event::Response { id, result, .. } => {
                        if let Some(p) = self.pending.remove(&(i, id)) {
                            out.push(Outcome::Response {
                                pending: p,
                                server: i,
                                result: result.map_err(|e| e.message),
                            });
                        }
                    }
                    Event::Notification { method, params } => {
                        self.notification(i, &method, &params, &mut out)
                    }
                    Event::Request { id, method, params } => match method.as_str() {
                        "workspace/applyEdit" => out.push(Outcome::ApplyEdit {
                            server: i,
                            id,
                            label: params
                                .get("label")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            edit: WorkspaceEdit::parse(&params["edit"]),
                        }),
                        "window/showMessageRequest" | "window/showDocument" => {
                            if let Some(m) = params.get("message").and_then(Value::as_str) {
                                out.push(Outcome::Message(m.to_string()));
                            }
                            self.servers[i].client.respond(id, Value::Null);
                        }
                        _ => self.servers[i].client.respond(id, Value::Null),
                    },
                    Event::Initialized => {}
                    Event::Exited(why) => {
                        let name = self.servers[i].client.config.name.clone();
                        if self.servers[i].client.state != State::ShuttingDown {
                            out.push(Outcome::Message(format!(
                                "El servidor de lenguaje {name} se ha detenido: {why}"
                            )));
                        }
                        self.pending.retain(|k, _| k.0 != i);
                        // Its diagnostics are no longer maintained.
                        let uris: Vec<String> = self
                            .docs
                            .values()
                            .filter(|l| l.server == i)
                            .map(|l| l.sync.uri.clone())
                            .collect();
                        for u in uris {
                            self.diagnostics.remove(&u);
                        }
                        self.diag_gen += 1;
                        out.push(Outcome::Diagnostics);
                    }
                }
            }
        }
        out
    }

    fn notification(&mut self, server: usize, method: &str, p: &Value, out: &mut Vec<Outcome>) {
        match method {
            "textDocument/publishDiagnostics" => {
                if let Some((uri, mut list)) = types::parse_publish_diagnostics(p) {
                    list.truncate(MAX_DIAGNOSTICS);
                    // Match the URI spelling of the open document.
                    let key = self
                        .docs
                        .values()
                        .find(|l| myedit_lsp::uri::same(&l.sync.uri, &uri))
                        .map(|l| l.sync.uri.clone())
                        .unwrap_or(uri);
                    let enc = self.servers[server].client.caps.encoding;
                    self.diag_enc.insert(key.clone(), enc);
                    if list.is_empty() {
                        self.diagnostics.remove(&key);
                    } else {
                        self.diagnostics.insert(key, list);
                    }
                    self.diag_gen += 1;
                    out.push(Outcome::Diagnostics);
                }
            }
            "window/showMessage" => {
                let ty = p.get("type").and_then(Value::as_u64).unwrap_or(4);
                if ty <= 2 {
                    if let Some(m) = p.get("message").and_then(Value::as_str) {
                        out.push(Outcome::Message(m.to_string()));
                    }
                }
            }
            "$/progress" => {
                let token = match &p["token"] {
                    Value::String(s) => s.clone(),
                    v => v.to_string(),
                };
                let v = &p["value"];
                match v.get("kind").and_then(Value::as_str) {
                    Some("begin") | Some("report") => {
                        let title = v
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| self.progress.get(&token).cloned())
                            .unwrap_or_default();
                        let title = title.split(" — ").next().unwrap_or("").to_string();
                        let msg = v.get("message").and_then(Value::as_str).unwrap_or("");
                        let pct = v
                            .get("percentage")
                            .and_then(Value::as_u64)
                            .map(|n| format!(" {n}%"))
                            .unwrap_or_default();
                        let text = if msg.is_empty() {
                            format!("{title}{pct}")
                        } else {
                            format!("{title} — {msg}{pct}")
                        };
                        self.progress.insert(token, text);
                    }
                    Some("end") => {
                        self.progress.remove(&token);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Answers a `workspace/applyEdit`.
    pub fn answer_apply_edit(
        &mut self,
        server: usize,
        id: Value,
        applied: bool,
        why: Option<String>,
    ) {
        if let Some(s) = self.servers.get_mut(server) {
            let mut r = json!({"applied": applied});
            if let Some(w) = why {
                r["failureReason"] = json!(w);
            }
            s.client.respond(id, r);
        }
    }

    /// Diagnostics of an open tab.
    pub fn diagnostics_of(&self, tab: u64) -> &[Diagnostic] {
        self.uri_of_tab(tab)
            .and_then(|u| self.diagnostics.get(u))
            .map_or(&[], Vec::as_slice)
    }

    /// Stops every server (they restart when documents need them).
    pub fn restart_all(&mut self) {
        for s in &mut self.servers {
            s.client.shutdown();
        }
        self.servers.clear();
        self.docs.clear();
        self.pending.clear();
        self.diagnostics.clear();
        self.progress.clear();
        self.reported.clear();
        self.exe_cache.clear();
        self.diag_gen += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_positions_with_emoji_and_cjk() {
        let mut doc = Document::from_text("a😀b\r\n漢字x\nz");
        while !matches!(doc.load_state(), LoadState::Ready) {
            doc.poll();
        }
        let enc = PositionEncoding::Utf16;
        let x = "a😀b\r\n漢字".len() as u64;
        assert_eq!(position(&doc, x, enc), Position::new(1, 2));
        assert_eq!(offset(&doc, Position::new(1, 2), enc), x);
        assert_eq!(position(&doc, 5, enc), Position::new(0, 3));
        assert_eq!(
            offset(&doc, Position::new(0, 2), enc),
            1,
            "inside the surrogate pair"
        );
        assert_eq!(
            offset(&doc, Position::new(0, 99), enc),
            6,
            "clamped to the line"
        );
        assert_eq!(offset(&doc, Position::new(9, 0), enc), doc.byte_len());
        assert_eq!(
            position(&doc, x, PositionEncoding::Utf8),
            Position::new(1, 6)
        );
    }

    /// Trusting the folder of a loose file does not cover the projects below
    /// it, which rust-analyzer would find and build.
    #[test]
    fn loose_files_get_only_servers_that_run_nothing() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("loose");
        std::fs::create_dir_all(dir.join("extracted")).unwrap();
        std::fs::write(dir.join("extracted/Cargo.toml"), "").unwrap();
        let exe = d.path().join(if cfg!(windows) { "ls.cmd" } else { "ls" });
        std::fs::write(
            &exe,
            if cfg!(windows) {
                "@rem\r\n"
            } else {
                "#!/bin/sh\n"
            },
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let user: Vec<_> = config::default_servers()
            .iter()
            .map(|s| json!({"name": s.name, "command": exe.to_string_lossy()}))
            .collect();
        for (name, starts) in [
            ("a.rs", false),
            ("a.go", false),
            ("a.ts", false),
            ("a.py", false),
            ("a.c", false),
            ("a.json", true),
        ] {
            let mut lsp = Lsp::new(LspSettings {
                enabled: true,
                max_bytes: 1 << 20,
                servers: config::merge_servers(&user),
            });
            lsp.trust.allow(Folder {
                path: std::fs::canonicalize(&dir).unwrap(),
                subfolders: false,
            });
            std::fs::write(dir.join(name), "x\n").unwrap();
            let mut doc = Document::open(dir.join(name)).unwrap();
            while !matches!(doc.load_state(), LoadState::Ready) {
                doc.poll();
            }
            lsp.track(1, &doc, Instant::now(), &mut Vec::new());
            assert_eq!(!lsp.servers.is_empty(), starts, "{name}");
            assert!(lsp.trust_question(1).is_none());
            lsp.restart_all();
        }
    }

    #[test]
    fn no_server_starts_in_a_project_without_trust() {
        let d = tempfile::tempdir().unwrap();
        let (proj, bin) = (d.path().join("proj"), d.path().join("bin"));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(proj.join("Cargo.toml"), "").unwrap();
        std::fs::write(proj.join("a.rs"), "fn main() {}\n").unwrap();
        // A "server" that leaves a file in the project when it runs.
        #[cfg(windows)]
        let exe = {
            let p = bin.join("ls.cmd");
            std::fs::write(&p, "@echo x> started\r\n").unwrap();
            p
        };
        #[cfg(unix)]
        let exe = {
            use std::os::unix::fs::PermissionsExt;
            let p = bin.join("ls");
            std::fs::write(&p, "#!/bin/sh\necho x > started\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let mut lsp = Lsp::new(LspSettings {
            enabled: true,
            max_bytes: 1 << 20,
            servers: config::merge_servers(&[
                json!({"name": "rust-analyzer", "command": exe.to_string_lossy()}),
            ]),
        });
        let mut doc = Document::open(proj.join("a.rs")).unwrap();
        while !matches!(doc.load_state(), LoadState::Ready) {
            doc.poll();
        }
        let mut msgs = Vec::new();
        lsp.track(1, &doc, Instant::now(), &mut msgs);
        assert!(lsp.servers.is_empty() && msgs.is_empty());
        let q = lsp.trust_question(1).expect("the project is asked about");
        assert_eq!(q.path, std::fs::canonicalize(&proj).unwrap());
        lsp.trust.deny(&q.path);
        lsp.track(1, &doc, Instant::now(), &mut msgs);
        assert!(lsp.servers.is_empty() && lsp.trust_question(1).is_none());
        assert!(!proj.join("started").exists());
        lsp.trust.allow(q);
        lsp.track(1, &doc, Instant::now(), &mut msgs);
        assert_eq!(lsp.servers.len(), 1);
        let t0 = Instant::now();
        while !proj.join("started").exists() {
            assert!(t0.elapsed() < Duration::from_secs(20), "{msgs:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        lsp.restart_all();
        // A loose file gets no server and raises no question.
        std::fs::remove_file(proj.join("Cargo.toml")).unwrap();
        lsp.trust.forget(&std::fs::canonicalize(&proj).unwrap());
        lsp.track(1, &doc, Instant::now(), &mut msgs);
        assert!(lsp.servers.is_empty() && lsp.trust_question(1).is_none());
    }
}
