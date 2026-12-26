//! Test-only automation of the AI agent panel and the MCP server (cargo
//! feature `e2e`, never in release builds). Everything happens inside the
//! app: no global input, no screen capture. The "model" is a fake
//! OpenAI-compatible server on 127.0.0.1 started here that replays a fixed
//! script of tool calls; no real AI service is contacted.
//!
//! * `MYEDIT_E2E_AGENT_DIR`: output folder (enables the script); writes
//!   `agent_log.txt` (one `PASS`/`FAIL` line per check, then
//!   `RESULT: PASS` or `RESULT: FAIL`) and closes the window.
//! * The app is started with `notas.txt` = "uno\ndos\ntres\n" (created by
//!   tools\e2e_agent.ps1).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{Context, ViewportCommand};
use myedit_core::LoadState;
use serde_json::{json, Value};

use super::MyEditApp;
use crate::agent_ui::{Entry, McpChange};

const MODEL: &str = "modelo-de-prueba";

pub struct AgentE2e {
    dir: PathBuf,
    step: u32,
    at: Instant,
    log: String,
    failed: bool,
    /// Bodies of the chat requests received by the fake model.
    chats: Arc<Mutex<Vec<String>>>,
    /// Results of the MCP client thread.
    mcp: Arc<Mutex<Vec<(String, bool)>>>,
    mcp_done: Arc<Mutex<bool>>,
}

/// One streamed chat completion with a tool call.
fn tool_chunk(id: &str, name: &str, args: Value) -> String {
    let a = args.to_string();
    let c1 = json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":""}}]}}]});
    let c2 = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":a}}]}}]});
    let c3 = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
    format!("data: {c1}\n\ndata: {c2}\n\ndata: {c3}\n\ndata: [DONE]\n\n")
}

fn text_chunk(t: &str) -> String {
    let c1 = json!({"choices":[{"index":0,"delta":{"role":"assistant","content":t}}]});
    let c2 = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

/// Reads one HTTP request: (request line, body).
fn read_request(s: &TcpStream) -> Option<(String, String)> {
    let mut r = BufReader::new(s.try_clone().ok()?);
    let mut first = String::new();
    r.read_line(&mut first).ok()?;
    let mut len = 0usize;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
        if line == "\r\n" {
            break;
        }
    }
    let mut b = vec![0; len];
    r.read_exact(&mut b).ok()?;
    Some((first, String::from_utf8_lossy(&b).into_owned()))
}

/// POST to the MCP server: (status, body).
fn mcp_post(port: u16, token: Option<&str>, body: &Value) -> (u16, String) {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else {
        return (0, String::new());
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
    let b = body.to_string();
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{b}",
        b.len()
    );
    if s.write_all(req.as_bytes()).is_err() {
        return (0, String::new());
    }
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    let status = out
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = out.split_once("\r\n\r\n").map_or("", |x| x.1).to_string();
    (status, body)
}

impl AgentE2e {
    pub fn from_env() -> Option<AgentE2e> {
        let dir = std::env::var("MYEDIT_E2E_AGENT_DIR")
            .ok()
            .filter(|v| !v.is_empty())?;
        Some(AgentE2e {
            dir: PathBuf::from(dir),
            step: 0,
            at: Instant::now(),
            log: String::new(),
            failed: false,
            chats: Arc::new(Mutex::new(Vec::new())),
            mcp: Arc::new(Mutex::new(Vec::new())),
            mcp_done: Arc::new(Mutex::new(false)),
        })
    }

    fn check(&mut self, ok: bool, what: impl Into<String>) {
        self.log += &format!("{} {}\n", if ok { "PASS" } else { "FAIL" }, what.into());
        self.failed |= !ok;
    }

    fn next(&mut self) {
        self.step += 1;
        self.at = Instant::now();
    }

    fn waited(&self, ms: u64) -> bool {
        self.at.elapsed() >= Duration::from_millis(ms)
    }

    fn wait_for(&mut self, cond: bool, ms: u64, what: &str) -> bool {
        if cond {
            self.check(true, what);
            self.next();
            true
        } else if self.waited(ms) {
            self.check(false, format!("{what} (tiempo agotado)"));
            self.next();
            true
        } else {
            false
        }
    }

    /// Fake OpenAI-compatible server (`/v1/models`, `/v1/chat/completions`)
    /// replaying: get_editor_state → read_document → edit_document →
    /// save_file → final text. Returns its base URL.
    fn start_model(&self) -> String {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1", l.local_addr().expect("addr"));
        let chats = self.chats.clone();
        std::thread::spawn(move || {
            for s in l.incoming().take(40) {
                let Ok(mut s) = s else { continue };
                let Some((first, body)) = read_request(&s) else {
                    continue;
                };
                let (ctype, out) = if first.contains("/v1/models") {
                    (
                        "application/json",
                        json!({"object":"list","data":[{"id": MODEL, "object":"model"}]})
                            .to_string(),
                    )
                } else if first.contains("/v1/chat/completions") {
                    let n = {
                        let mut c = chats.lock().expect("lock");
                        c.push(body);
                        c.len()
                    };
                    let sse = match n {
                        1 => tool_chunk("c1", "get_editor_state", json!({})),
                        2 => tool_chunk(
                            "c2",
                            "read_document",
                            json!({"start_line": 1, "line_count": 10}),
                        ),
                        3 => tool_chunk(
                            "c3",
                            "edit_document",
                            json!({"edits": [{"start_line": 1, "end_line": 1, "new_text": "UNO", "expected": "uno"}]}),
                        ),
                        4 => tool_chunk("c4", "save_file", json!({})),
                        _ => text_chunk("Hecho: primera línea en mayúsculas y archivo guardado."),
                    };
                    ("text/event-stream", sse)
                } else {
                    ("application/json", "{}".into())
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{out}",
                    out.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        url
    }

    /// MCP client in a thread (tool calls are answered by the UI thread).
    fn start_mcp_client(&self, port: u16, token: String) {
        let res = self.mcp.clone();
        let done = self.mcp_done.clone();
        std::thread::spawn(move || {
            let push = |what: &str, ok: bool| res.lock().expect("lock").push((what.into(), ok));
            let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"1"}}});
            let (st, _) = mcp_post(port, None, &init);
            push(&format!("MCP sin token: 401 ({st})"), st == 401);
            let (st, _) = mcp_post(port, Some("token-equivocado"), &init);
            push(&format!("MCP con token incorrecto: 401 ({st})"), st == 401);
            let (st, b) = mcp_post(port, Some(&token), &init);
            push(
                &format!("MCP initialize con token ({st})"),
                st == 200 && b.contains("protocolVersion") && b.contains("My Edit"),
            );
            let (st, b) = mcp_post(
                port,
                Some(&token),
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            );
            push(
                "MCP tools/list incluye edit_document y run_command",
                st == 200 && b.contains("edit_document") && b.contains("run_command"),
            );
            let (st, b) = mcp_post(
                port,
                Some(&token),
                &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_document","arguments":{"start_line":1,"line_count":2}}}),
            );
            push(
                &format!(
                    "MCP tools/call read_document devuelve el texto: {}",
                    b.chars().take(160).collect::<String>()
                ),
                st == 200 && b.contains("UNO") && b.contains("\"isError\":false"),
            );
            let (st, b) = mcp_post(
                port,
                Some(&token),
                &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"save_file","arguments":{}}}),
            );
            push(
                "MCP save_file rechazado por el usuario es un error",
                st == 200 && b.contains("\"isError\":true") && b.contains("rechazado"),
            );
            *done.lock().expect("lock") = true;
        });
    }
}

impl MyEditApp {
    fn agent_e2e_tab(&self) -> Option<usize> {
        self.tabs
            .iter()
            .position(|t| t.doc.path().is_some_and(|p| p.ends_with("notas.txt")))
    }

    fn agent_e2e_line(&self, idx: usize, n: u64) -> String {
        self.tabs[idx]
            .doc
            .line(n)
            .map(|l| l.trim_end_matches(['\r', '\n']).to_string())
            .unwrap_or_default()
    }

    fn agent_e2e_visible(&self, id: &str) -> bool {
        let reg = self.cmds.reg.clone();
        reg.get(id).is_some_and(|c| c.is_visible(self))
    }

    /// Called at the start of each frame.
    pub(super) fn agent_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.agent_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        let fi = self.agent_e2e_tab();
        let path = fi.and_then(|i| self.tabs[i].doc.path().map(PathBuf::from));
        let disk = || {
            path.as_ref()
                .and_then(|p| fs::read_to_string(p).ok())
                .unwrap_or_default()
        };
        match e.step {
            0 => {
                let ready =
                    fi.is_some_and(|i| matches!(self.tabs[i].doc.load_state(), LoadState::Ready));
                if ready && e.waited(300) {
                    e.next();
                }
            }
            // Without AI: nothing of the AI but the panel and "Conectar IA".
            1 => {
                e.check(!self.side.agent.connected(), "sin conexión al empezar");
                e.check(
                    !self.agent_e2e_visible("ai.explain")
                        && !self.agent_e2e_visible("ai.new_chat")
                        && !self.agent_e2e_visible("ai.cancel"),
                    "sin conexión los comandos de IA no aparecen en menús ni paleta",
                );
                e.check(
                    self.agent_e2e_visible("ai.connect") && self.agent_e2e_visible("ai.panel"),
                    "«Conectar IA…» y «Panel de IA» siempre visibles",
                );
                let r = self.run_command(ctx, "ai.panel");
                e.check(
                    r.is_ok() && self.side.agent.open,
                    "Ctrl+Shift+A (ai.panel) abre el panel",
                );
                e.check(
                    self.side.agent.entries.is_empty() && self.side.agent.approval.is_none(),
                    "panel vacío con la invitación a conectar",
                );
                let url = e.start_model();
                self.side.agent.local_candidates = vec![("Servidor de prueba".into(), url)];
                let r = self.run_command(ctx, "ai.connect");
                e.check(
                    r.is_ok() && self.side.agent.wizard.is_some(),
                    "Conectar IA abre el asistente",
                );
                self.side.agent.e2e_local_wizard(ctx);
                e.next();
            }
            // Wizard: auto-detect the local server, test, pick the model.
            2 => {
                let st = self.side.agent.e2e_wizard_state();
                let found = st
                    .as_ref()
                    .is_some_and(|s| s.0 == 1 && s.1.ends_with("/v1"));
                if e.wait_for(found, 10_000, "el asistente detecta el servidor local") {
                    self.side.agent.wizard_test(ctx);
                }
            }
            3 => {
                let st = self.side.agent.e2e_wizard_state();
                let ok = st.as_ref().is_some_and(|s| s.3 && s.2 == 1);
                if e.wait_for(ok, 10_000, "probar conexión lista los modelos") {
                    let r = self.side.agent.wizard_save();
                    e.check(r.is_ok(), format!("guardar y usar: {r:?}"));
                }
            }
            4 if e.waited(200) => {
                let conn = self.side.agent.conn.clone();
                e.check(
                    conn.as_ref().is_some_and(|c| c.model == MODEL),
                    format!("conectado: {:?}", conn.map(|c| c.label())),
                );
                e.check(
                    self.agent_e2e_visible("ai.explain") && self.agent_e2e_visible("ai.new_chat"),
                    "con conexión aparecen los comandos de IA",
                );
                self.settings.save();
                let st = crate::settings::config_dir()
                    .and_then(|d| fs::read_to_string(d.join("settings.json")).ok())
                    .unwrap_or_default();
                e.check(
                    st.contains("ai_connection") && st.contains(MODEL),
                    "la conexión se guarda en settings.json",
                );
                self.side.agent.input = "Pon la primera línea en mayúsculas y guarda".into();
                self.side.agent.send(ctx, None);
                e.check(self.side.agent.is_busy(), "mensaje enviado al modelo");
                e.next();
            }
            // The agent edits and asks before saving.
            5 => {
                let asked = self.side.agent.approval.is_some();
                if e.wait_for(asked, 20_000, "guardar pide permiso al usuario") {
                    let i = fi.unwrap_or(0);
                    let preview = self
                        .side
                        .agent
                        .approval
                        .as_ref()
                        .map(|a| a.preview.clone())
                        .unwrap_or_default();
                    e.check(
                        preview.contains("-uno") && preview.contains("+UNO"),
                        format!("la vista previa muestra el diff: {preview:?}"),
                    );
                    let l0 = self.agent_e2e_line(i, 0);
                    e.check(l0 == "UNO", format!("la IA editó la línea 1: {l0:?}"));
                    e.check(
                        disk() == "uno\ndos\ntres\n",
                        "el archivo no se guarda antes del permiso",
                    );
                    let steps = self
                        .side
                        .agent
                        .entries
                        .iter()
                        .filter(|x| matches!(x, Entry::Step { .. }))
                        .count();
                    e.check(steps == 4, format!("4 pasos visibles en el panel: {steps}"));
                    let chats = e.chats.lock().map(|c| c.clone()).unwrap_or_default();
                    e.check(
                        chats.len() == 4
                            && chats[0].contains("\"tools\"")
                            && chats[0].contains("edit_document")
                            && chats[0].contains(MODEL)
                            && chats[1].contains("notas.txt")
                            && chats[2].contains("uno")
                            && chats[3].contains("un solo paso de deshacer"),
                        format!(
                            "el modelo recibe herramientas y resultados ({} peticiones)",
                            chats.len()
                        ),
                    );
                    if let Some(a) = &mut self.side.agent.approval {
                        a.decision = Some(true);
                    }
                }
            }
            6 => {
                let done = !self.side.agent.is_busy()
                    && matches!(self.side.agent.entries.last(), Some(Entry::Assistant(t)) if t.starts_with("Hecho"));
                if e.wait_for(done, 20_000, "el agente termina con su respuesta") {
                    let i = fi.unwrap_or(0);
                    let saved = disk();
                    e.check(
                        saved == "UNO\ndos\ntres\n" && !self.tabs[i].doc.is_dirty(),
                        format!("archivo guardado tras el permiso: {saved:?}"),
                    );
                    let undone = self.tabs[i].doc.undo().is_some();
                    let l0 = self.agent_e2e_line(i, 0);
                    let l1 = self.agent_e2e_line(i, 1);
                    e.check(
                        undone && l0 == "uno" && l1 == "dos",
                        format!("un solo Ctrl+Z deshace el cambio de la IA: {l0:?}"),
                    );
                    let _ = self.tabs[i].doc.redo();
                    // MCP server for external agents.
                    self.mcp_change(ctx, McpChange::Enable(true));
                }
            }
            7 => {
                let v = self.mcp_view();
                let up = v.url.is_some() && v.token.is_some();
                if e.wait_for(up, 5_000, "el servidor MCP arranca en 127.0.0.1") {
                    e.check(
                        v.url
                            .as_deref()
                            .is_some_and(|u| u.starts_with("http://127.0.0.1:")),
                        format!("solo escucha en localhost: {:?}", v.url),
                    );
                    let st = crate::settings::config_dir()
                        .and_then(|d| fs::read_to_string(d.join("settings.json")).ok())
                        .unwrap_or_default();
                    let token = v.token.clone().unwrap_or_default();
                    e.check(
                        !token.is_empty() && !st.contains(&token),
                        "el token MCP no está en settings.json",
                    );
                    e.start_mcp_client(v.port, token);
                }
            }
            // The MCP client asks to save: the user rejects it.
            8 => {
                let asked = self
                    .side
                    .agent
                    .approval
                    .as_ref()
                    .is_some_and(|a| a.external);
                if e.wait_for(asked, 20_000, "una acción por MCP también pide permiso") {
                    if let Some(a) = &mut self.side.agent.approval {
                        a.decision = Some(false);
                    }
                }
            }
            9 => {
                let done = *e.mcp_done.lock().expect("lock");
                if e.wait_for(done, 20_000, "el cliente MCP termina") {
                    let res = e.mcp.lock().map(|r| r.clone()).unwrap_or_default();
                    for (what, ok) in res {
                        e.check(ok, what);
                    }
                    e.check(
                        disk() == "UNO\ndos\ntres\n",
                        "el rechazo no toca el archivo",
                    );
                }
            }
            10 if e.waited(200) => {
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: PASS\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("agent_log.txt"), &e.log);
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            _ => {}
        }
        self.agent_e2e = Some(e);
    }
}
