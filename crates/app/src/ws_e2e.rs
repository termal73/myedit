//! Test-only automation of the file / session features (cargo feature
//! `e2e`, never in release builds). Everything happens inside the app (key
//! events added to egui's own input, screenshots from egui): no global
//! input, no screen capture.
//!
//! * `MYEDIT_E2E_WS_DIR`: output folder (enables the script); writes
//!   `ws_log_<fase>.txt` with one `PASS`/`FAIL` line per check and
//!   `RESULT: PASS|FAIL`, then closes the window (hot exit).
//! * `MYEDIT_E2E_WS_DATA`: folder with `crlf.txt`, `otro.txt`, `mixto.txt`
//!   and `grande.log` (written by tools/e2e_workspace.ps1).
//! * `MYEDIT_E2E_WS_PHASE`: `1` edits and closes with unsaved changes;
//!   `2` (next start) checks they were restored; `2c` (next start after
//!   the script changed `grande.log` on disk) checks its delta is refused.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::{LineEnding, LoadState, UndoKind};

use super::e2e::save_bmp;
use super::ws_ui::WsDialog;
use super::{Dialog, MyEditApp};
use crate::instance::{FileArg, Launch};

pub struct WsE2e {
    dir: PathBuf,
    data: PathBuf,
    phase: String,
    step: u32,
    at: Instant,
    started: Instant,
    log: String,
    failed: bool,
    mark: u64,
}

impl WsE2e {
    pub fn from_env() -> Option<WsE2e> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Some(WsE2e {
            dir: PathBuf::from(var("MYEDIT_E2E_WS_DIR")?),
            data: PathBuf::from(var("MYEDIT_E2E_WS_DATA")?),
            phase: var("MYEDIT_E2E_WS_PHASE").unwrap_or_else(|| "1".into()),
            step: 0,
            at: Instant::now(),
            started: Instant::now(),
            log: String::new(),
            failed: false,
            mark: 0,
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
}

fn key(k: Key, modifiers: Modifiers) -> Event {
    Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

impl MyEditApp {
    fn e2e_tab(&self, name: &str) -> Option<usize> {
        self.tabs.iter().position(|t| {
            t.doc
                .path()
                .and_then(|p| p.file_name())
                .is_some_and(|n| n == name)
        })
    }

    /// Whole text of tab `i` (also used by views_e2e.rs).
    pub(super) fn e2e_text(&self, i: usize) -> String {
        let d = &self.tabs[i].doc;
        d.text(0..d.byte_len()).into_owned()
    }

    fn all_loaded(&self) -> bool {
        self.tabs
            .iter()
            .all(|t| t.ws.pending.is_none() && matches!(t.doc.load_state(), LoadState::Ready))
    }

    pub(super) fn ws_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.ws_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        if e.started.elapsed() > Duration::from_secs(150) && e.step < 1000 {
            e.check(false, format!("timeout at step {}", e.step));
            e.step = 1000;
        }
        if e.phase == "1" {
            self.ws_e2e_phase1(ctx, &mut e);
        } else {
            self.ws_e2e_phase2(ctx, &mut e);
        }
        if e.step == 1000 {
            e.log += if e.failed {
                "RESULT: FAIL\n"
            } else {
                "RESULT: PASS\n"
            };
            let _ = fs::create_dir_all(&e.dir);
            let _ = fs::write(e.dir.join(format!("ws_log_{}.txt", e.phase)), &e.log);
            // Unsaved changes stay: closing must not ask (hot exit).
            ctx.send_viewport_cmd(ViewportCommand::Close);
            e.step = 1001;
        }
        if e.step == 1001 && self.dialog.is_some() {
            e.check(false, "a dialog blocked the hot exit");
            let _ = fs::write(e.dir.join(format!("ws_log_{}.txt", e.phase)), &e.log);
            e.step = 1002;
        }
        self.ws_e2e = Some(e);
    }

    fn ws_e2e_phase1(&mut self, ctx: &Context, e: &mut WsE2e) {
        match e.step {
            0 => {
                if self.all_loaded() && e.waited(600) {
                    let i = self.e2e_tab("crlf.txt");
                    e.check(i.is_some(), "crlf.txt open from the command line");
                    let Some(i) = i else {
                        e.step = 1000;
                        return;
                    };
                    self.active = i;
                    let t = &self.tabs[i];
                    e.check(
                        t.doc.line_ending() == LineEnding::CrLf,
                        format!("detected CRLF ({:?})", t.doc.line_ending()),
                    );
                    e.check(self.ws.primary, "first window owns the session endpoint");
                    // Line endings: whole document, one undo step.
                    let r = self.run_command(ctx, "file.eol.lf");
                    let text = self.e2e_text(i);
                    let t = &self.tabs[i];
                    e.check(
                        r.is_ok() && !text.contains('\r') && t.doc.line_ending() == LineEnding::Lf,
                        format!(
                            "file.eol.lf converted: {r:?}, CR left: {}",
                            text.matches('\r').count()
                        ),
                    );
                    let (undo, _) = t.doc.undo_history();
                    e.check(
                        undo.len() == 1 && undo[0].kind == UndoKind::Bulk,
                        format!("one bulk undo step: {undo:?}"),
                    );
                    let _ = self.run_command(ctx, "edit.undo");
                    let back = self.e2e_text(i);
                    e.check(back.contains("\r\n"), "undo brings CRLF back");
                    let _ = self.run_command(ctx, "edit.redo");
                    // Mixed endings to CRLF (status bar action path).
                    let _ = self.run_command(ctx, "file.eol.crlf");
                    let crlf = self.e2e_text(i);
                    e.check(
                        !crlf.replace("\r\n", "").contains(['\r', '\n']),
                        "file.eol.crlf: only CRLF left",
                    );
                    // Copy two selections to the clipboard history.
                    let t = &mut self.tabs[i];
                    let l0 = t.doc.line_range(0).unwrap_or(0..0);
                    t.ed.select(&mut t.doc, l0);
                    let _ = self.run_command(ctx, "edit.copy");
                    e.next();
                }
            }
            1 => {
                let n = self.ws.clip.entries().len();
                e.check(n == 1, format!("clipboard history has the copy ({n})"));
                let i = self.active;
                let t = &mut self.tabs[i];
                let l1 = t.doc.line_range(1).unwrap_or(0..0);
                t.ed.select(&mut t.doc, l1);
                let _ = self.run_command(ctx, "edit.copy");
                e.next();
            }
            2 => {
                let first = self.ws.clip.text(0).map(str::to_string);
                let second = self.ws.clip.text(1).map(str::to_string);
                e.check(
                    first.as_deref().is_some_and(|t| t.contains("linea 2"))
                        && second.as_deref().is_some_and(|t| t.contains("linea 1")),
                    format!("newest first: {first:?} / {second:?}"),
                );
                // Size cap: a huge copy keeps only a preview.
                let big = "x".repeat(crate::clip_history::MAX_ENTRY_BYTES + 10);
                self.ws.clip.push(&big);
                e.check(
                    self.ws.clip.text(0).is_none() && self.ws.clip.kept_bytes() < 64 << 10,
                    format!(
                        "huge copy not kept in full ({} bytes kept)",
                        self.ws.clip.kept_bytes()
                    ),
                );
                self.ws.clip.remove(0);
                // Caret at the end, then paste entry 2 from the dialog.
                let t = &mut self.tabs[self.active];
                let end = t.doc.byte_len();
                t.ed.set_caret(&mut t.doc, end, false);
                e.mark = end;
                ctx.input_mut(|i| {
                    i.events
                        .push(key(Key::V, Modifiers::COMMAND | Modifiers::SHIFT))
                });
                e.next();
            }
            3 => {
                e.check(
                    matches!(
                        self.dialog,
                        Some(Dialog::Workspace(WsDialog::ClipHistory { .. }))
                    ),
                    "Ctrl+Shift+V opened the clipboard history",
                );
                let path = e.dir.join("ws_clip.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                e.next();
            }
            4 if e.waited(500) => {
                ctx.input_mut(|i| i.events.push(key(Key::Num2, Modifiers::NONE)));
                e.next();
            }
            5 => {
                let i = self.active;
                let t = &self.tabs[i];
                let tail = t
                    .doc
                    .text(e.mark.min(t.doc.byte_len())..t.doc.byte_len())
                    .into_owned();
                e.check(
                    self.dialog.is_none() && tail.contains("linea 1"),
                    format!("key 2 pasted the older entry: {tail:?}"),
                );
                // Inserts.
                let before = self.tabs[i].doc.byte_len();
                let _ = self.run_command(ctx, "insert.uuid");
                let after = self.tabs[i].doc.byte_len();
                e.check(
                    after == before + 36,
                    format!("UUID inserted ({before} -> {after})"),
                );
                // Read-only blocks edits.
                let _ = self.run_command(ctx, "file.read_only");
                let n = self.tabs[i].doc.byte_len();
                self.insert_text("NO");
                e.check(
                    self.tabs[i].doc.byte_len() == n && self.tabs[i].ws.read_only,
                    "read-only document ignores edits",
                );
                let _ = self.run_command(ctx, "file.read_only");
                self.insert_text("\r\nFIN-E2E");
                let _ = fs::write(e.dir.join("expected_crlf.txt"), self.e2e_text(i));
                // Single instance: a second launch forwards to this window.
                let ep = self.ws.endpoint.clone();
                let l = Launch {
                    files: vec![FileArg {
                        path: e.data.join("otro.txt"),
                        line: Some(3),
                        col: Some(2),
                    }],
                    read_only: true,
                    new_window: false,
                };
                let r = crate::instance::forward(&ep, &l);
                e.check(r.is_ok(), format!("forward to the running window: {r:?}"));
                e.next();
            }
            6 => {
                let Some(i) = self.e2e_tab("otro.txt") else {
                    if e.waited(5000) {
                        e.check(false, "forwarded file never opened");
                        e.step = 1000;
                    }
                    return;
                };
                if !e.waited(400) {
                    return;
                }
                let t = &mut self.tabs[i];
                let pos = t.ed.line_col(&t.doc);
                e.check(
                    self.active == i && t.ws.read_only && pos == Some((2, 1)),
                    format!(
                        "forwarded otro.txt:3:2 -r -> active {}, ro {}, pos {pos:?}",
                        self.active == i,
                        t.ws.read_only
                    ),
                );
                self.toggle_pin(i);
                e.check(self.tabs[0].ws.pinned, "pinned tab moved first");
                let path = e.dir.join("ws_forward.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                // Big document: background line ending conversion.
                self.open_path(e.data.join("mixto.txt"));
                e.next();
            }
            7 => {
                if !self.all_loaded() || !e.waited(300) {
                    return;
                }
                let r = self.run_command(ctx, "file.eol.lf");
                e.check(
                    r.is_ok() && self.ws.eol_job.is_some(),
                    format!("big document converts in the background: {r:?}"),
                );
                e.next();
            }
            8 => {
                if self.ws.eol_job.is_some() {
                    return;
                }
                let Some(i) = self.e2e_tab("mixto.txt") else {
                    e.check(false, "mixto.txt open");
                    e.step = 1000;
                    return;
                };
                let d = &self.tabs[i].doc;
                let bytes = d.bytes(0..d.byte_len());
                let cr = memchr::memchr(b'\r', &bytes).is_none();
                e.check(
                    cr && d.line_ending() == LineEnding::Lf,
                    format!(
                        "mixed endings converted to LF (CR left: {}, ending {:?}, message {:?})",
                        !cr,
                        d.line_ending(),
                        self.message.as_ref().map(|m| &m.0)
                    ),
                );
                let _ = self.run_command(ctx, "edit.undo");
                let d = &self.tabs[i].doc;
                e.check(!d.is_dirty(), "undo of the conversion restores the file");
                self.close_tab(i);
                // Huge file: edits at both ends (recovered by delta).
                self.open_path(e.data.join("grande.log"));
                e.next();
            }
            9 => {
                if !self.all_loaded() || !e.waited(300) {
                    return;
                }
                let Some(i) = self.e2e_tab("grande.log") else {
                    e.check(false, "grande.log open");
                    e.step = 1000;
                    return;
                };
                self.active = i;
                let t = &mut self.tabs[i];
                t.ed.set_caret(&mut t.doc, 0, false);
                self.insert_text("E2E-CABECERA\r\n");
                let t = &mut self.tabs[i];
                let end = t.doc.byte_len();
                t.ed.set_caret(&mut t.doc, end, false);
                self.insert_text("E2E-COLA\r\n");
                let t = &self.tabs[i];
                e.check(t.doc.is_dirty(), "grande.log edited");
                let _ = fs::write(
                    e.dir.join("expected_big_len.txt"),
                    t.doc.byte_len().to_string(),
                );
                // Preferences dialog (screenshot only).
                let _ = self.run_command(ctx, "tools.preferences");
                e.next();
            }
            10 if e.waited(400) => {
                let path = e.dir.join("ws_prefs.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                e.next();
            }
            11 if e.waited(500) => {
                self.dialog = None;
                e.step = 1000;
            }
            _ => {}
        }
    }

    fn ws_e2e_phase2(&mut self, ctx: &Context, e: &mut WsE2e) {
        match e.step {
            0 => {
                if !self.all_loaded() || !e.waited(800) {
                    return;
                }
                e.check(self.ws.primary, "restarted window owns the session");
                e.check(!self.ws.crashed, "previous run ended cleanly (hot exit)");
                let names: Vec<String> = self.tabs.iter().map(|t| t.title()).collect();
                e.check(
                    names.first().map(String::as_str) == Some("otro.txt"),
                    format!("pinned tab first: {names:?}"),
                );
                if let Some(i) = self.e2e_tab("otro.txt") {
                    let t = &self.tabs[i];
                    e.check(
                        t.ws.pinned && t.ws.read_only,
                        "otro.txt pinned and read-only",
                    );
                } else {
                    e.check(false, "otro.txt restored");
                }
                match self.e2e_tab("crlf.txt") {
                    Some(i) => {
                        let want =
                            fs::read_to_string(e.dir.join("expected_crlf.txt")).unwrap_or_default();
                        let got = self.e2e_text(i);
                        e.check(
                            self.tabs[i].doc.is_dirty() && got == want,
                            format!(
                                "crlf.txt unsaved changes restored ({} / {} bytes)",
                                got.len(),
                                want.len()
                            ),
                        );
                        let caret = self.tabs[i].ed.caret();
                        e.check(caret > 0, format!("caret restored ({caret})"));
                    }
                    None => e.check(false, "crlf.txt restored"),
                }
                let rec_sizes: Vec<u64> = crate::session::session_dir()
                    .and_then(|d| fs::read_dir(d).ok())
                    .map(|rd| {
                        rd.flatten()
                            .filter(|x| x.file_name().to_string_lossy().ends_with(".rec"))
                            .filter_map(|x| x.metadata().ok().map(|m| m.len()))
                            .collect()
                    })
                    .unwrap_or_default();
                match self.e2e_tab("grande.log") {
                    Some(i) if e.phase == "2" => {
                        let want: u64 = fs::read_to_string(e.dir.join("expected_big_len.txt"))
                            .ok()
                            .and_then(|s| s.trim().parse().ok())
                            .unwrap_or(0);
                        let t = &self.tabs[i];
                        let head = t.doc.text(0..14.min(t.doc.byte_len())).into_owned();
                        let len = t.doc.byte_len();
                        let tail = t.doc.text(len.saturating_sub(10)..len).into_owned();
                        e.check(
                            t.doc.is_dirty() && len == want && head == "E2E-CABECERA\r\n" && tail == "E2E-COLA\r\n",
                            format!("grande.log edits restored: len {len} / {want}, head {head:?}, tail {tail:?}"),
                        );
                        let file_len = t
                            .doc
                            .path()
                            .and_then(|p| fs::metadata(p).ok())
                            .map_or(0, |m| m.len());
                        e.check(
                            rec_sizes.iter().all(|&s| s < 64 << 10) && file_len > 8 << 20,
                            format!("recovery files hold deltas only: {rec_sizes:?} for a {file_len}-byte file"),
                        );
                    }
                    Some(i) => {
                        // 2c: the file changed on disk: its delta is refused
                        // and set aside (kept on disk, never deleted).
                        let t = &self.tabs[i];
                        let refused = self.errors.iter().any(|m| {
                            m.contains("No se han aplicado los cambios sin guardar")
                                && m.contains(".rec.rechazado")
                        });
                        e.check(
                            !t.doc.is_dirty() && refused,
                            format!(
                                "changed grande.log: delta refused (dirty {}, errors {:?})",
                                t.doc.is_dirty(),
                                self.errors
                            ),
                        );
                        self.errors.clear();
                    }
                    None => e.check(false, "grande.log restored"),
                }
                let _ = self.run_command(ctx, "tools.search_settings");
                e.next();
            }
            1 if e.waited(300) => {
                ctx.input_mut(|i| i.events.push(Event::Text("sesion".into())));
                e.next();
            }
            2 if e.waited(500) => {
                let ok = matches!(&self.dialog, Some(Dialog::Workspace(WsDialog::Prefs(p))) if p.search == "sesion");
                e.check(ok, "Ctrl+Shift+O: preferences with the search box focused");
                let path = e.dir.join(format!("ws_prefs_{}.bmp", e.phase));
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                e.next();
            }
            3 if e.waited(500) => {
                self.dialog = None;
                e.step = 1000;
            }
            _ => {}
        }
    }
}
