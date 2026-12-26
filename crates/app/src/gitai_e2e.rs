//! Test-only automation of Git, the explorer / projects and the AI
//! assistant (cargo feature `e2e`, never in release builds). Everything
//! happens inside the app: no global input, no screen capture. The AI
//! requests go to a mock HTTP server on 127.0.0.1 started here; the real
//! Anthropic API is never contacted.
//!
//! * `MYEDIT_E2E_GITAI_DIR`: output folder (enables the script); writes
//!   `gitai_log.txt` (one `PASS`/`FAIL` line per check, then
//!   `RESULT: PASS` or `RESULT: FAIL`) and closes the window.
//! * `MYEDIT_E2E_GITAI_REPO`: a temporary repository prepared by
//!   tools\e2e_gitai.ps1 (repo-local identity "Prueba E2E"): HEAD has
//!   `a.txt` = "uno\ndos\ntres\n"; on disk it is "uno\nDOS\ntres\ncuatro\n"
//!   and `nuevo.txt` is untracked. The app is started with `a.txt`.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{Context, ViewportCommand};
use myedit_core::LoadState;
use myedit_git::{Mark, MarkKind};

use super::MyEditApp;
use crate::ai_ui::Target;
use crate::explorer::Dialog;
use crate::git_ui::Op;

const KEY: &str = "sk-ant-e2e-0123456789abcdefghijkl";
const ANSWER: &str = "Texto corregido";

pub struct GitAiE2e {
    dir: PathBuf,
    repo: PathBuf,
    step: u32,
    at: Instant,
    log: String,
    failed: bool,
    requests: Arc<Mutex<Vec<String>>>,
}

impl GitAiE2e {
    pub fn from_env() -> Option<GitAiE2e> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Some(GitAiE2e {
            dir: PathBuf::from(var("MYEDIT_E2E_GITAI_DIR")?),
            repo: PathBuf::from(var("MYEDIT_E2E_GITAI_REPO")?),
            step: 0,
            at: Instant::now(),
            log: String::new(),
            failed: false,
            requests: Arc::new(Mutex::new(Vec::new())),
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

    /// Waits for `cond`; after `ms` records a failure and moves on.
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

    /// Mock Messages API: answers every request with a streamed ANSWER.
    fn start_mock(&self) -> String {
        let l = TcpListener::bind("127.0.0.1:0").expect("mock bind");
        let url = format!("http://{}", l.local_addr().expect("addr"));
        let reqs = self.requests.clone();
        std::thread::spawn(move || {
            for s in l.incoming().take(8) {
                let Ok(mut s) = s else { continue };
                let mut r = BufReader::new(s.try_clone().expect("clone"));
                let mut head = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    head += &line;
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut b = vec![0; len];
                let _ = r.read_exact(&mut b);
                reqs.lock()
                    .expect("lock")
                    .push(head + &String::from_utf8_lossy(&b));
                let ev = |e: &str, d: &str| format!("event: {e}\ndata: {d}\n\n");
                let body = [
                    ev("message_start", r#"{"type":"message_start","message":{"id":"m"}}"#),
                    ev(
                        "content_block_start",
                        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                    ),
                    ev(
                        "content_block_delta",
                        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Texto "}}"#,
                    ),
                    ev(
                        "content_block_delta",
                        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"corregido"}}"#,
                    ),
                    ev(
                        "message_delta",
                        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
                    ),
                    ev("message_stop", r#"{"type":"message_stop"}"#),
                ]
                .concat();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        url
    }
}

fn marks_are(m: &[Mark], want: &[(u64, u64, MarkKind)]) -> bool {
    m.len() == want.len()
        && m.iter()
            .zip(want)
            .all(|(m, w)| m.lines == (w.0..w.1) && m.kind == w.2)
}

impl MyEditApp {
    fn e2e_file_tab(&self) -> Option<usize> {
        self.tabs
            .iter()
            .position(|t| t.doc.path().is_some_and(|p| p.ends_with("a.txt")))
    }

    fn e2e_line(&self, idx: usize, n: u64) -> String {
        self.tabs[idx]
            .doc
            .line(n)
            .map(|l| l.trim_end_matches(['\r', '\n']).to_string())
            .unwrap_or_default()
    }

    fn e2e_settings_text(&self) -> String {
        crate::settings::config_dir()
            .and_then(|d| fs::read_to_string(d.join("settings.json")).ok())
            .unwrap_or_default()
    }

    /// Called at the start of each frame.
    pub(super) fn gitai_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.gitai_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        let fi = self.e2e_file_tab();
        match e.step {
            // Document loaded: gutter markers against HEAD.
            0 => {
                let ready =
                    fi.is_some_and(|i| matches!(self.tabs[i].doc.load_state(), LoadState::Ready));
                if ready && e.waited(800) {
                    // Git waits until the folder is trusted.
                    let q = self.trust_question();
                    let quiet = self.side.git.repo.is_none();
                    e.check(q.is_some() && quiet, "pregunta de confianza, Git parado");
                    if let Some(f) = q {
                        self.trust_answer(f, true);
                    }
                    e.next();
                }
            }
            1 => {
                let id = self.tabs[fi.unwrap_or(0)].id;
                let m = self.side.git.marks(id).to_vec();
                let ok = marks_are(&m, &[(1, 2, MarkKind::Modified), (3, 4, MarkKind::Added)]);
                if e.wait_for(ok, 15_000, "gutter: línea 2 modificada y línea 4 añadida") && !ok
                {
                    e.log += &format!("  marcas: {m:?}\n");
                }
            }
            // Git panel: status.
            2 => {
                let r = self.run_command(ctx, "git.panel");
                e.check(
                    r.is_ok() && self.side.git.panel_open,
                    "git.panel abre el panel",
                );
                e.next();
            }
            3 => {
                let g = &self.side.git;
                let ok = g.repo.is_some()
                    && !g.is_busy()
                    && g.status
                        .iter()
                        .any(|s| s.path == "a.txt" && s.is_unstaged())
                    && g.status
                        .iter()
                        .any(|s| s.path == "nuevo.txt" && s.is_untracked())
                    && g.log.len() == 1;
                e.wait_for(
                    ok,
                    20_000,
                    "estado: a.txt modificado, nuevo.txt sin seguimiento, 1 commit",
                );
            }
            4 => {
                self.side.git.request(ctx, Op::Stage("a.txt".into()));
                e.next();
            }
            5 => {
                let g = &self.side.git;
                let ok =
                    !g.is_busy() && g.status.iter().any(|s| s.path == "a.txt" && s.is_staged());
                e.wait_for(ok, 15_000, "stage de a.txt");
            }
            6 => {
                self.side
                    .git
                    .request(ctx, Op::Commit("Commit desde la prueba e2e".into()));
                e.next();
            }
            7 => {
                let g = &self.side.git;
                let ok = !g.is_busy()
                    && g.log.len() == 2
                    && g.log[0].subject == "Commit desde la prueba e2e";
                if e.wait_for(ok, 15_000, "commit con mensaje en el historial") {
                    let author = self.side.git.log.first().map(|c| c.author.clone());
                    e.check(
                        author.as_deref() == Some("Prueba E2E"),
                        format!("identidad del repositorio usada: {author:?}"),
                    );
                }
            }
            // Discard asks for confirmation first.
            8 => {
                let entry = self
                    .side
                    .git
                    .status
                    .iter()
                    .find(|s| s.path == "nuevo.txt")
                    .cloned();
                match entry {
                    Some(en) => {
                        self.side.git.ask_discard(en);
                        e.check(
                            self.side.git.confirm_discard.is_some()
                                && self.side.modal_open()
                                && e.repo.join("nuevo.txt").exists(),
                            "descartar pide confirmación y no toca nada antes",
                        );
                    }
                    None => e.check(false, "nuevo.txt no está en el estado"),
                }
                e.next();
            }
            9 if e.waited(300) => {
                if let Some(en) = self.side.git.confirm_discard.take() {
                    self.side.git.request(ctx, Op::Discard(en));
                }
                e.next();
            }
            10 => {
                let ok = !e.repo.join("nuevo.txt").exists() && !self.side.git.is_busy();
                e.wait_for(
                    ok,
                    15_000,
                    "descartar confirmado borra el archivo sin seguimiento",
                );
            }
            // Blame of the visible lines.
            11 => {
                let r = self.run_command(ctx, "git.blame");
                e.check(
                    r.is_ok() && self.side.git.blame_on,
                    "git.blame activa la autoría",
                );
                e.next();
            }
            12 => {
                let b = self.side.git.blame_line(0).map(|b| b.author.clone());
                if e.wait_for(b.is_some(), 15_000, "autoría de la línea 1") {
                    e.check(
                        b.as_deref() == Some("Prueba E2E"),
                        format!("autor de la línea 1: {b:?}"),
                    );
                    let b1 = self.side.git.blame_line(1).map(|b| b.summary.clone());
                    e.check(
                        b1.as_deref() == Some("Commit desde la prueba e2e"),
                        format!("commit de la línea 2: {b1:?}"),
                    );
                }
            }
            // Unsaved edit: gutter follows the document; "Ver cambios".
            13 => {
                if let Some(i) = fi {
                    self.active = i;
                    let t = &mut self.tabs[i];
                    let _ = t.doc.insert(0, "nuevo inicio\n");
                    t.ed.set_caret(&mut t.doc, 0, false);
                }
                e.next();
            }
            14 => {
                let id = self.tabs[fi.unwrap_or(0)].id;
                let m = self.side.git.marks(id).to_vec();
                let ok = marks_are(&m, &[(0, 1, MarkKind::Added)]);
                if e.wait_for(ok, 10_000, "gutter tras editar: línea 1 añadida") && !ok {
                    e.log += &format!("  marcas: {m:?}\n");
                }
            }
            15 => {
                let r = self.run_command(ctx, "git.file_diff");
                e.check(r.is_ok(), "git.file_diff");
                e.next();
            }
            16 => {
                let t = self
                    .tabs
                    .iter()
                    .find(|t| t.fixed_title.as_deref() == Some("Cambios: a.txt"));
                let ok = t.is_some();
                if e.wait_for(ok, 15_000, "«Ver cambios» abre una pestaña") {
                    if let Some(t) = t {
                        let text = t.doc.text(0..t.doc.byte_len()).into_owned();
                        let ro = t.lock_reason(false).is_some();
                        e.check(
                            text.contains("+nuevo inicio") && text.contains("@@"),
                            "diff unificado con la línea nueva",
                        );
                        e.check(ro, "la pestaña de cambios es de solo lectura");
                    }
                }
            }
            // Branches.
            17 => {
                if let Some(i) = self.e2e_file_tab() {
                    self.active = i;
                }
                self.side
                    .git
                    .request(ctx, Op::CreateBranch("e2e-rama".into()));
                e.next();
            }
            18 => {
                let ok =
                    !self.side.git.is_busy() && self.side.git.branch.as_deref() == Some("e2e-rama");
                if e.wait_for(ok, 15_000, "crear rama y cambiar a ella") {
                    self.side.git.request(ctx, Op::Switch("main".into()));
                }
            }
            19 => {
                let ok =
                    !self.side.git.is_busy() && self.side.git.branch.as_deref() == Some("main");
                e.wait_for(ok, 15_000, "volver a main");
            }
            // Explorer and projects.
            20 => {
                let _ = self.run_command(ctx, "explorer.toggle");
                let r = self.run_command(ctx, "explorer.reveal");
                let a = e.repo.join("a.txt");
                let sel = self.side.explorer.selected.clone();
                let root = self.side.explorer.root.clone();
                e.check(
                    r.is_ok() && self.side.explorer.open,
                    "explorer.reveal abre el explorador",
                );
                e.check(
                    sel.as_deref().and_then(|p| fs::canonicalize(p).ok())
                        == fs::canonicalize(&a).ok(),
                    format!("archivo actual seleccionado: {sel:?}"),
                );
                e.check(
                    root.as_deref().and_then(|p| fs::canonicalize(p).ok())
                        == fs::canonicalize(&e.repo).ok(),
                    format!("raíz del explorador: {root:?}"),
                );
                let dir = root.unwrap_or_else(|| e.repo.clone());
                let open: Vec<PathBuf> = Vec::new();
                let r = self.side.explorer.apply_dialog(
                    &Dialog::NewFile {
                        dir: dir.clone(),
                        name: "desde_explorador.txt".into(),
                    },
                    &open,
                );
                e.check(
                    r.is_ok() && dir.join("desde_explorador.txt").is_file(),
                    "nuevo archivo desde el explorador",
                );
                let p = self.side.explorer.create_project("Proyecto E2E");
                if let Ok(i) = p {
                    self.side.explorer.add_to_project(i, dir);
                }
                e.check(p.is_ok(), "proyecto creado");
                e.next();
            }
            21 if e.waited(600) => {
                // The new file opened in a tab (explorer action).
                let opened = self.tabs.iter().any(|t| {
                    t.doc
                        .path()
                        .is_some_and(|p| p.ends_with("desde_explorador.txt"))
                });
                e.check(opened, "el archivo nuevo se abre en una pestaña");
                self.settings.save();
                let s = self.e2e_settings_text();
                e.check(
                    s.contains("Proyecto E2E") && s.contains("\"projects\""),
                    "el proyecto se guarda en settings.json",
                );
                if let Some(i) = self.e2e_file_tab() {
                    self.active = i;
                }
                e.next();
            }
            // AI: not connected -> friendly notice.
            22 => {
                if let Some(i) = fi {
                    let t = &mut self.tabs[i];
                    t.ed.select(&mut t.doc, 0..12);
                }
                let _ = self.run_command(ctx, "ai.explain");
                e.check(
                    self.side.ai.notice.is_some() && self.side.ai.dialog.is_none(),
                    "sin conexión: aviso que lleva a Conectar IA",
                );
                self.side.ai.notice = None;
                let r = self.side.ai.save_key(KEY);
                e.check(r.is_ok(), format!("guardar la clave: {r:?}"));
                let dir = crate::settings::config_dir().unwrap_or_default();
                let raw = fs::read(myedit_ai::keystore::key_path(&dir)).unwrap_or_default();
                let plain = raw.windows(KEY.len()).any(|w| w == KEY.as_bytes());
                e.check(
                    !raw.is_empty() && (!plain || !cfg!(windows)),
                    "la clave guardada está cifrada (DPAPI)",
                );
                self.settings.save();
                e.check(
                    !self.e2e_settings_text().contains(KEY),
                    "la clave no está en settings.json",
                );
                let url = e.start_mock();
                self.side.ai.base_url = url;
                e.next();
            }
            // "Corregir ortografía" into the document, one undo step.
            23 => {
                if let Some(i) = fi {
                    let t = &mut self.tabs[i];
                    t.ed.select(&mut t.doc, 0..12);
                }
                let _ = self.run_command(ctx, "ai.spelling");
                let d = self.side.ai.dialog.clone();
                e.check(
                    d.as_ref()
                        .is_some_and(|d| d.target == Target::Document && d.input.size() == 12),
                    "diálogo de confirmación con el tamaño (12 bytes) y destino documento",
                );
                self.side.ai.confirm();
                e.next();
            }
            24 => {
                let done = !self.side.ai.is_running()
                    && fi.is_some_and(|i| self.tabs[i].lock.is_none())
                    && e.waited(200);
                if e.wait_for(done, 15_000, "respuesta de la IA recibida") {
                    let i = fi.unwrap_or(0);
                    let l0 = self.e2e_line(i, 0);
                    e.check(
                        l0 == ANSWER,
                        format!("la selección se sustituye por la respuesta: {l0:?}"),
                    );
                    let undone = self.tabs[i].doc.undo().is_some();
                    let l0 = self.e2e_line(i, 0);
                    e.check(
                        undone && l0 == "nuevo inicio",
                        format!("un solo paso de deshacer devuelve el texto: {l0:?}"),
                    );
                    let reqs = e.requests.lock().map(|r| r.clone()).unwrap_or_default();
                    let first = reqs.first().cloned().unwrap_or_default();
                    let low = first.to_ascii_lowercase();
                    e.check(
                        low.contains(&format!("x-api-key: {}", KEY.to_ascii_lowercase()))
                            && low.contains("anthropic-version: 2026-10-21")
                            && first.contains("nuevo inicio")
                            && first.contains("claude-sonnet-5-5")
                            && first.contains("\"stream\":true"),
                        "petición al servidor simulado con clave, versión, modelo y selección",
                    );
                }
            }
            // "Explicar código" into the panel.
            25 => {
                if let Some(i) = fi {
                    let t = &mut self.tabs[i];
                    t.ed.select(&mut t.doc, 13..16);
                }
                let _ = self.run_command(ctx, "ai.explain");
                let d = self.side.ai.dialog.clone();
                e.check(
                    d.as_ref().is_some_and(|d| d.target == Target::Panel),
                    "explicar va al panel",
                );
                self.side.ai.confirm();
                e.next();
            }
            26 => {
                let done = !self.side.ai.is_running() && self.side.ai.panel_text == ANSWER;
                e.wait_for(done, 15_000, "la explicación aparece en el panel");
            }
            27 if e.waited(300) => {
                let n = e.requests.lock().map(|r| r.len()).unwrap_or(0);
                e.check(n == 2, format!("exactamente 2 peticiones a la IA: {n}"));
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: PASS\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("gitai_log.txt"), &e.log);
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            _ => {}
        }
        self.gitai_e2e = Some(e);
    }
}
