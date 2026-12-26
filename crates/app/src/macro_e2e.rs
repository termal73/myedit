//! In-app e2e of macros (cargo feature `e2e`, never in release builds).
//! Key and text events are added to egui's own input for this window: no
//! synthetic global input, no screen capture (the screenshot comes from
//! egui).
//!
//! * `MYEDIT_E2E_MACRO_DIR`: output folder (enables the script); writes
//!   `macro_log.txt` (`PASS`/`FAIL` per check, then `RESULT: PASS` or
//!   `RESULT: FAIL`) and `macro.bmp`, then closes the window.
//!
//! The document (file argument) must be a few short lines of text. Steps:
//! a macro written to the user macro folder shows up as a command and runs
//! (one undo step); recording typed text and caret moves, then replaying
//! the recording with Alt+Shift+P on a copy gives the same text; a
//! runaway macro keeps the UI running and stops with "Detener"; an error
//! is reported with its line; confirm() waits for an answer.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::LoadState;
use serde_json::json;

use super::e2e::save_bmp;
use super::MyEditApp;

pub struct MacroE2e {
    dir: PathBuf,
    step: u32,
    at: Instant,
    original: String,
    recorded: String,
    frames: u64,
    frames_at: u64,
    typing: usize,
    log: String,
    failed: bool,
}

const LINES_MACRO: &str = "// e2e: numera las líneas\n\
var n = document.GetLines();\n\
for (var y = 1; y <= n; y++) {\n\
    document.selection.SetActivePoint(eePosLogical, 1, y);\n\
    document.selection.Text = y + \") \";\n\
}\n\
OutputBar.writeln(\"numeradas: \" + n);\n";

const LOOP_MACRO: &str = "var i = 0;\nfor (;;) { i++; }\n";
const ERROR_MACRO: &str = "var a = 1;\n\nnoDefinida(a);\n";
const CONFIRM_MACRO: &str =
    "var r = confirm(\"¿Seguir?\");\nOutputBar.writeln(\"confirm: \" + r);\n";

impl MacroE2e {
    pub fn from_env() -> Option<MacroE2e> {
        let dir = std::env::var("MYEDIT_E2E_MACRO_DIR")
            .ok()
            .filter(|v| !v.is_empty())?;
        Some(MacroE2e {
            dir: PathBuf::from(dir),
            step: 0,
            at: Instant::now(),
            original: String::new(),
            recorded: String::new(),
            frames: 0,
            frames_at: 0,
            typing: 0,
            log: String::new(),
            failed: false,
        })
    }

    fn check(&mut self, ok: bool, what: String) {
        self.log += &format!("{} {what}\n", if ok { "PASS" } else { "FAIL" });
        self.failed |= !ok;
    }

    fn next(&mut self) {
        self.step += 1;
        self.at = Instant::now();
    }

    fn waited(&self, ms: u64) -> bool {
        self.at.elapsed() >= Duration::from_millis(ms)
    }

    fn timed_out(&self, ms: u64) -> bool {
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
    fn active_text(&self) -> String {
        let d = &self.tabs[self.active].doc;
        d.text(0..d.byte_len()).into_owned()
    }

    fn write_macro(&mut self, name: &str, text: &str) -> PathBuf {
        let dir = self.macros.config.user_folder().unwrap_or_default();
        let _ = fs::create_dir_all(&dir);
        let p = dir.join(name);
        let _ = fs::write(&p, text);
        p
    }

    /// Called at the start of each frame, before the shortcut dispatcher.
    pub(super) fn macro_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.macros.e2e.take() else {
            return;
        };
        e.frames += 1;
        ctx.request_repaint_after(Duration::from_millis(20));
        let running = self.macros.is_running();
        match e.step {
            // Document loaded: a macro in the user folder becomes a command.
            0 => {
                let ready = matches!(self.tabs[self.active].doc.load_state(), LoadState::Ready);
                if ready && e.waited(800) {
                    e.original = self.active_text();
                    let folder = self.macros.config.user_folder().unwrap_or_default();
                    let sandbox = std::env::var_os("APPDATA").map(PathBuf::from);
                    e.check(
                        sandbox.is_some_and(|s| folder.starts_with(s)),
                        format!("user macro folder in the sandbox: {}", folder.display()),
                    );
                    self.write_macro("e2e_lineas.jsee", LINES_MACRO);
                    self.refresh_macros();
                    let id = "macro.user.e2e_lineas";
                    e.check(
                        self.cmds.reg.get(id).is_some(),
                        format!("dynamic command {id} registered"),
                    );
                    e.check(
                        self.cmds.reg.get("macro.run").is_some_and(|c| {
                            c.keys == [crate::commands::Chord::parse("Alt+Shift+P").unwrap()]
                        }) && self.cmds.reg.get("macro.record").is_some(),
                        "Macros menu commands with Alt+Shift+P / Ctrl+Shift+R".into(),
                    );
                    let r = self.run_command(ctx, id);
                    e.check(
                        r.is_ok() && self.macros.is_running(),
                        format!("run {id}: {r:?}"),
                    );
                    e.next();
                }
            }
            // A few frames later: the editor's "macro running" lock is lifted.
            1 if !running && e.waited(300) => {
                let text = self.active_text();
                let mut want: String = e
                    .original
                    .split_inclusive('\n')
                    .enumerate()
                    .map(|(i, l)| format!("{}) {l}", i + 1))
                    .collect();
                if e.original.ends_with('\n') {
                    // The empty last line is a line too (GetLines).
                    want += &format!("{}) ", e.original.lines().count() + 1);
                }
                e.check(
                    text == want,
                    format!("lines numbered: {text:?} (want {want:?})"),
                );
                let out = self.macros.output_text();
                e.check(out.contains("numeradas: "), format!("OutputBar: {out:?}"));
                // One undo step for the whole macro.
                let _ = self.run_command(ctx, "edit.undo");
                let back = self.active_text();
                e.check(
                    back == e.original,
                    format!("one Ctrl+Z undoes the whole macro: {back:?}"),
                );
                // Record: typing and caret moves, one event per frame.
                let _ = self.run_command(ctx, "macro.record");
                e.check(self.macros.recorder.is_some(), "recording started".into());
                self.focus_editor = true;
                e.next();
            }
            2 if e.waited(200) => {
                let script: Vec<Event> = vec![
                    key(Key::End, Modifiers::NONE),
                    Event::Text(" fin".into()),
                    key(Key::Enter, Modifiers::NONE),
                    Event::Text("nueva línea".into()),
                    key(Key::ArrowUp, Modifiers::NONE),
                    key(Key::Home, Modifiers::NONE),
                    key(Key::ArrowRight, Modifiers::SHIFT),
                    key(Key::ArrowRight, Modifiers::SHIFT),
                    Event::Text("XY".into()),
                    key(Key::ArrowDown, Modifiers::NONE),
                    key(Key::Backspace, Modifiers::NONE),
                ];
                if e.typing < script.len() {
                    let ev = script[e.typing].clone();
                    ctx.input_mut(|i| i.events.push(ev));
                    e.typing += 1;
                } else {
                    e.next();
                }
            }
            3 if e.waited(300) => {
                // Stop recording with its shortcut (through the dispatcher).
                ctx.input_mut(|i| {
                    i.events
                        .push(key(Key::R, Modifiers::COMMAND | Modifiers::SHIFT))
                });
                e.next();
            }
            4 if e.waited(300) => {
                e.recorded = self.active_text();
                let rec = self.recorded_path().unwrap_or_default();
                let script = fs::read_to_string(&rec).unwrap_or_default();
                e.check(
                    self.macros.recorder.is_none()
                        && script.contains("document.selection.Text = \" fin\";"),
                    format!(
                        "recording saved to {} ({} lines)",
                        rec.display(),
                        script.lines().count()
                    ),
                );
                e.check(
                    e.recorded != e.original,
                    "recording edited the document".into(),
                );
                // Replay on a copy of the original text with Alt+Shift+P.
                self.new_tab();
                let o = e.original.clone();
                let t = &mut self.tabs[self.active];
                let _ = t.doc.insert(0, &o);
                t.ed.set_caret(&mut t.doc, 0, false);
                self.focus_editor = true;
                e.next();
            }
            5 if e.waited(300) => {
                ctx.input_mut(|i| {
                    i.events
                        .push(key(Key::P, Modifiers::ALT | Modifiers::SHIFT))
                });
                e.next();
            }
            6 if e.waited(500) && !running => {
                let text = self.active_text();
                e.check(
                    text == e.recorded,
                    format!("replay == recording: {text:?} vs {:?}", e.recorded),
                );
                // A runaway macro: the UI keeps drawing frames.
                let p = self.write_macro("e2e_bucle.jsee", LOOP_MACRO);
                let r = self.run_macro_file(&p);
                e.check(r.is_ok(), format!("run_macro_file: {r:?}"));
                e.frames_at = e.frames;
                e.next();
            }
            7 if e.waited(1500) => {
                let frames = e.frames - e.frames_at;
                e.check(running, "runaway macro still running".into());
                e.check(
                    frames >= 20,
                    format!("UI responsive: {frames} frames in 1.5 s"),
                );
                let path = e.dir.join("macro.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                let r = self.run_command(ctx, "macro.stop");
                e.check(r.is_ok(), format!("macro.stop: {r:?}"));
                e.next();
            }
            8 if !running => {
                let out = self.macros.output_text();
                e.check(out.contains("detenida"), "stopped macro reported".into());
                let p = self.write_macro("e2e_error.jsee", ERROR_MACRO);
                let _ = self.run_macro_file(&p);
                e.next();
            }
            9 if !running => {
                let out = self.macros.output_text();
                e.check(
                    out.contains("e2e_error.jsee(3)") && out.contains("noDefinida"),
                    format!("error with line: {:?}", out.lines().last()),
                );
                let p = self.write_macro("e2e_confirm.jsee", CONFIRM_MACRO);
                let _ = self.run_macro_file(&p);
                e.next();
            }
            10 if e.waited(500) => {
                e.check(
                    self.macros.modal_open() && self.macros.is_running(),
                    "confirm() waits for the user".into(),
                );
                self.macros.e2e_answer(json!(false));
                e.next();
            }
            11 if !running => {
                let out = self.macros.output_text();
                e.check(out.contains("confirm: false"), "confirm answered".into());
                e.next();
            }
            12 if e.waited(400) => {
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: PASS\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("macro_log.txt"), &e.log);
                // Leave without the unsaved-changes prompt.
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            _ => {
                if e.step < 12 && e.timed_out(30_000) {
                    e.check(false, format!("step {} timed out", e.step));
                    e.step = 12;
                }
            }
        }
        self.macros.e2e = Some(e);
    }
}
