//! Combined in-app e2e of the 0.4.0 features (cargo feature `e2e`, never in
//! release builds). Key and text events are added to egui's own input for
//! this window: no synthetic global input, no screen capture (the final
//! screenshot comes from egui).
//!
//! * `MYEDIT_E2E_COMBO_DIR`: output folder (enables the script); writes
//!   `combo_log.txt` (`PASS`/`FAIL` per check, then `RESULT: PASS` or
//!   `RESULT: FAIL`) and `combo.bmp`, then closes the window.
//! * `MYEDIT_E2E_COMBO_GREP`: folder for "Buscar en archivos".
//! * `MYEDIT_E2E_COMBO_GREP_FIND` (default `aguja`) and
//!   `MYEDIT_E2E_COMBO_GREP_EXPECT` (`files:matches`, default `2:3`).
//!
//! The document (file argument) must start with:
//!
//! ```text
//! alfa beta gamma
//! foo uno foo dos
//! foo tres
//! ```
//!
//! followed by filler lines `relleno N`, none containing `foo`.
//!
//! Steps: a transform (MAYÚSCULAS) run from the palette (Ctrl+Shift+P) on
//! the first line; three selections with Ctrl+D and typing on them; undo
//! of everything with Ctrl+Z (exactly two steps); go to line and find with
//! the primary selection; replace all and its undo; Ctrl+Shift+F and a
//! find in files over the temp folder; save.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::MyEditApp;
use crate::editor::Editor;

pub struct ComboE2e {
    dir: PathBuf,
    grep_dir: Option<PathBuf>,
    grep_find: String,
    grep_expect: (u64, u64),
    step: u32,
    at: Instant,
    started: Instant,
    original: String,
    presses: u32,
    undos: u32,
    log: String,
    failed: bool,
}

impl ComboE2e {
    pub fn from_env() -> Option<ComboE2e> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Some(ComboE2e {
            dir: PathBuf::from(var("MYEDIT_E2E_COMBO_DIR")?),
            grep_dir: var("MYEDIT_E2E_COMBO_GREP").map(PathBuf::from),
            grep_find: var("MYEDIT_E2E_COMBO_GREP_FIND").unwrap_or_else(|| "aguja".into()),
            grep_expect: var("MYEDIT_E2E_COMBO_GREP_EXPECT")
                .and_then(|v| {
                    let (a, b) = v.split_once(':')?;
                    Some((a.parse().ok()?, b.parse().ok()?))
                })
                .unwrap_or((2, 3)),
            step: 0,
            at: Instant::now(),
            started: Instant::now(),
            original: String::new(),
            presses: 0,
            undos: 0,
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

fn push(ctx: &Context, ev: Event) {
    ctx.input_mut(|i| i.events.push(ev));
}

impl MyEditApp {
    fn combo_text(&self) -> String {
        let d = &self.tabs[self.active].doc;
        d.text(0..d.byte_len()).into_owned()
    }

    fn combo_line(&self, n: u64) -> String {
        let d = &self.tabs[self.active].doc;
        let r = d.line_range(n).unwrap_or(0..0);
        d.text(r).trim_end_matches(['\r', '\n']).to_string()
    }

    /// Called at the start of each frame, before the shortcut dispatcher.
    pub(super) fn combo_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.combo_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        let cmd = Modifiers::COMMAND;
        match e.step {
            // Loaded: select the first line for the transform.
            0 => {
                let ready = matches!(self.tabs[self.active].doc.load_state(), LoadState::Ready);
                if ready && e.waited(800) {
                    e.original = self.combo_text();
                    e.check(
                        e.original.lines().next() == Some("alfa beta gamma"),
                        "synthetic document loaded".into(),
                    );
                    let t = &mut self.tabs[self.active];
                    t.ed.select(&mut t.doc, 0..15);
                    self.focus_editor = true;
                    e.next();
                }
            }
            // A transform through the command palette.
            1 if e.waited(300) => {
                push(ctx, key(Key::P, cmd | Modifiers::SHIFT));
                e.next();
            }
            2 => {
                e.check(
                    self.cmds.palette.is_some(),
                    "Ctrl+Shift+P opened the palette".into(),
                );
                push(ctx, Event::Text("MAYÚSCULAS".into()));
                e.next();
            }
            3 if e.waited(400) => {
                push(ctx, key(Key::Enter, Modifiers::NONE));
                e.next();
            }
            4 if e.waited(400) => {
                e.check(
                    self.cmds.last_run == Some("convert.upper"),
                    format!("palette ran {:?}", self.cmds.last_run),
                );
                let l0 = self.combo_line(0);
                e.check(
                    l0 == "ALFA BETA GAMMA",
                    format!("line 1 transformed: {l0:?}"),
                );
                // Caret inside the first "foo" for Ctrl+D.
                let t = &mut self.tabs[self.active];
                let off = t.doc.offset_of_line(1).unwrap_or(0) + 1;
                t.ed.set_caret(&mut t.doc, off, false);
                self.focus_editor = true;
                e.next();
            }
            // Three Ctrl+D: word, then two more occurrences.
            5 if e.waited(300) => {
                if e.presses == 0 {
                    let window = ctx.input(|i| i.focused);
                    let focused = ctx.memory(|m| m.has_focus(Editor::id()));
                    e.check(
                        window && focused,
                        format!("editor has the keyboard focus (window focused {window})"),
                    );
                }
                push(ctx, key(Key::D, cmd));
                e.presses += 1;
                e.at = Instant::now();
                if e.presses == 3 {
                    e.next();
                }
            }
            6 if e.waited(400) => {
                // Text goes to the focused widget: make sure it is the
                // editor (the OS may have moved the focus meanwhile).
                let keyboard =
                    ctx.input(|i| i.focused) && ctx.memory(|m| m.has_focus(Editor::id()));
                if !keyboard && e.presses < 20 {
                    self.focus_editor = true;
                    e.presses += 1;
                    e.at = Instant::now();
                    self.combo_e2e = Some(e);
                    return;
                }
                let t = &self.tabs[self.active];
                let (sels, _) = t.ed.selection_ranges();
                let texts: Vec<String> = sels
                    .iter()
                    .map(|r| {
                        t.doc
                            .text(r.start.min(r.end)..r.start.max(r.end))
                            .into_owned()
                    })
                    .collect();
                e.check(
                    sels.len() == 3 && texts.iter().all(|s| s == "foo"),
                    format!("Ctrl+D x3 -> {} selections {texts:?}", sels.len()),
                );
                push(ctx, Event::Text("Z".into()));
                e.next();
            }
            7 if e.waited(400) => {
                let (l1, l2) = (self.combo_line(1), self.combo_line(2));
                e.check(
                    l1 == "Z uno Z dos" && l2 == "Z tres",
                    format!(
                        "typed on 3 carets: {l1:?} / {l2:?} (focus {}, window focused {}, message {:?})",
                        ctx.memory(|m| m.has_focus(Editor::id())),
                        ctx.input(|i| i.focused),
                        self.message.as_ref().map(|m| &m.0)
                    ),
                );
                push(ctx, key(Key::Z, cmd));
                e.undos = 1;
                e.next();
            }
            // Undo everything: typing (1 step) + transform (1 step).
            8 if e.waited(300) => {
                if self.combo_text() == e.original {
                    e.check(
                        e.undos == 2,
                        format!("back to the original after {} undos", e.undos),
                    );
                    e.next();
                } else if e.undos < 6 {
                    push(ctx, key(Key::Z, cmd));
                    e.undos += 1;
                    e.at = Instant::now();
                } else {
                    e.check(false, "undo did not restore the original text".into());
                    e.next();
                }
            }
            // Go to line, then find with the primary selection.
            9 => {
                self.goto_line(100);
                let t = &self.tabs[self.active];
                let line = t.doc.line_of_offset(t.ed.caret());
                e.check(
                    line == Some(100),
                    format!("go to line 101 -> line {line:?}"),
                );
                let t = &mut self.tabs[self.active];
                t.ed.set_caret(&mut t.doc, 0, false);
                self.search.query = "beta".into();
                self.find(ctx, false);
                e.next();
            }
            10 if self.find_job.is_none() && e.waited(200) => {
                let t = &self.tabs[self.active];
                let sel = t.ed.selection();
                let got = t.doc.text(sel.clone()).into_owned();
                e.check(
                    got == "beta" && t.ed.selection_count() == 1,
                    format!("find selects the match: {sel:?} {got:?}"),
                );
                self.search.query = "relleno".into();
                self.search.replacement = "R".into();
                self.replace_all(ctx);
                e.next();
            }
            11 if self.replace_job.is_none() && e.waited(200) => {
                let t = self.combo_text();
                e.check(
                    !t.contains("relleno") && t.lines().any(|l| l == "R 1"),
                    "replace all done".into(),
                );
                let r = self.run_command(ctx, "edit.undo");
                e.check(
                    r.is_ok() && self.combo_text() == e.original,
                    format!("one undo restores the replace all ({r:?})"),
                );
                e.next();
            }
            // Find in files.
            12 if e.waited(200) => {
                push(ctx, key(Key::F, cmd | Modifiers::SHIFT));
                e.next();
            }
            13 if e.waited(300) => {
                e.check(
                    self.cmds.last_run == Some("grep.find") && self.grep.is_open(),
                    format!(
                        "Ctrl+Shift+F opened Buscar en archivos ({:?})",
                        self.cmds.last_run
                    ),
                );
                match e.grep_dir.clone() {
                    Some(d) => {
                        let q = e.grep_find.clone();
                        self.grep.e2e_search(&d, &q);
                    }
                    None => e.check(false, "MYEDIT_E2E_COMBO_GREP not set".into()),
                }
                e.next();
            }
            14 if e.waited(200) => {
                if let Some(s) = self.grep.e2e_summary() {
                    e.check(
                        s == e.grep_expect,
                        format!("find in files: {s:?} (expected {:?})", e.grep_expect),
                    );
                    self.save_tab(self.active, false);
                    e.next();
                } else if e.at.elapsed() > Duration::from_secs(30) {
                    e.check(false, "find in files did not finish".into());
                    e.next();
                }
            }
            15 if !self.tabs[self.active].doc.is_saving() && e.waited(300) => {
                let t = &self.tabs[self.active];
                e.check(!t.doc.is_dirty(), "saved".into());
                let path = e.dir.join("combo.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                e.next();
            }
            16 if e.waited(600) => {
                e.log += &format!("({} ms)\n", e.started.elapsed().as_millis());
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: PASS\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("combo_log.txt"), &e.log);
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            _ => {}
        }
        self.combo_e2e = Some(e);
    }
}
