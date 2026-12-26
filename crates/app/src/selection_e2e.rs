//! Test-only automation of the 0.7.0 selection, navigation and line
//! editing commands (cargo feature `e2e`, never in release builds).
//! Everything happens inside the app: key and text events are added to
//! egui's own input for this window; there is no synthetic global input
//! and no screen capture (screenshots come from egui).
//!
//! * `MYEDIT_E2E_SELECTION_DIR`: output folder (enables the script):
//!   writes `selection_log.txt` (`PASS`/`FAIL` lines, then
//!   `RESULT: PASS|FAIL`) and screenshots; then closes the window.
//!
//! The app is started with a synthetic sample (2000 numbered lines, a web
//! address on line 1, a `sample.txt:3` reference on line 2 and a zero-width
//! space on line 4). Checks: Ctrl+L selects the line; "Ir a" with
//! line:column and @byte; Alt+Left / Alt+Right walk the jumps and Ctrl+Q
//! returns to the last edit; Ctrl+X without a selection cuts the line;
//! Tab / Shift+Tab indent and outdent selected lines; Ctrl+Shift+Delete
//! deletes to the line end; Ctrl+' gives á; the selection mode (Ctrl+F8)
//! extends with the arrows until Esc; swap / invert / remove the last
//! selection; links and Tag Links; the character check; UCN escapes.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::nav_commands::{parse_goto, CheckState};
use super::MyEditApp;
use crate::links::{link_at, Link};

pub struct SelectionE2e {
    dir: PathBuf,
    step: u32,
    at: Instant,
    log: String,
    failed: bool,
    /// Line count before the cut.
    lines: u64,
}

impl SelectionE2e {
    pub fn from_env() -> Option<SelectionE2e> {
        let dir = std::env::var("MYEDIT_E2E_SELECTION_DIR")
            .ok()
            .filter(|v| !v.is_empty())?;
        Some(SelectionE2e {
            dir: PathBuf::from(dir),
            step: 0,
            at: Instant::now(),
            log: String::new(),
            failed: false,
            lines: 0,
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

    fn shot(&self, ctx: &Context, name: &str) {
        let path = self.dir.join(name);
        ctx.request_screenshot(move |img| save_bmp(path, &img));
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
    /// Text of line `n` (0-based) of the active document, without its end.
    fn sel_e2e_line(&self, n: u64) -> String {
        let d = &self.tabs[self.active].doc;
        d.line_range(n)
            .map(|r| d.text(r).into_owned())
            .unwrap_or_default()
    }

    fn sel_e2e_pos(&mut self) -> Option<(u64, u64)> {
        let t = &mut self.tabs[self.active];
        t.ed.line_col(&t.doc)
    }

    fn sel_e2e_caret_to(&mut self, line: u64) {
        let t = &mut self.tabs[self.active];
        if let Some(off) = t.doc.offset_of_line(line) {
            t.ed.set_caret(&mut t.doc, off, false);
        }
    }

    pub(super) fn selection_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.selection_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        let shift = Modifiers::SHIFT;
        let ctrl = Modifiers::COMMAND;
        let ctrl_shift = Modifiers::COMMAND | Modifiers::SHIFT;
        match e.step {
            0 => {
                let t = &self.tabs[self.active];
                if matches!(t.doc.load_state(), LoadState::Ready) && e.waited(800) {
                    e.check(t.doc.path().is_some(), "sample opened");
                    self.sel_e2e_caret_to(10);
                    self.focus_editor = true;
                    e.next();
                }
            }
            // Ctrl+L selects the caret's line; again adds the next one.
            1 if e.waited(300) => {
                push(ctx, key(Key::L, ctrl));
                e.next();
            }
            2 => {
                let t = &self.tabs[self.active];
                let s = t.ed.selection();
                let want =
                    t.doc.offset_of_line(10).unwrap_or(0)..t.doc.offset_of_line(11).unwrap_or(0);
                e.check(
                    s == want,
                    format!("Ctrl+L selects line 11: {s:?} == {want:?}"),
                );
                push(ctx, key(Key::L, ctrl));
                e.next();
            }
            3 => {
                let t = &self.tabs[self.active];
                let s = t.ed.selection();
                let end = t.doc.offset_of_line(12).unwrap_or(0);
                e.check(s.end == end, "Ctrl+L again adds the next line");
                // "Ir a" with line:column and with a byte offset.
                match parse_goto("5:3") {
                    Ok(g) => self.goto_target(g),
                    Err(m) => e.check(false, m),
                }
                e.next();
            }
            4 => {
                let pos = self.sel_e2e_pos();
                e.check(pos == Some((4, 2)), format!("Ir a 5:3 -> {pos:?}"));
                if let Ok(g) = parse_goto("@0x10") {
                    self.goto_target(g);
                }
                let c = self.tabs[self.active].ed.caret();
                e.check(c == 16, format!("Ir a @0x10 -> byte {c}"));
                self.sel_e2e_caret_to(20);
                e.next();
            }
            // Jumps: 20 -> 1500 -> 900, then back twice and forward once.
            5 => {
                if let Ok(g) = parse_goto("1500") {
                    self.goto_target(g);
                }
                e.next();
            }
            6 => {
                if let Ok(g) = parse_goto("900") {
                    self.goto_target(g);
                }
                e.next();
            }
            7 => {
                push(ctx, key(Key::ArrowLeft, Modifiers::ALT));
                e.next();
            }
            8 => {
                let l = self.sel_e2e_pos().map(|p| p.0);
                e.check(
                    l == Some(1499),
                    format!("Alt+Left back to line 1500: {l:?}"),
                );
                push(ctx, key(Key::ArrowLeft, Modifiers::ALT));
                e.next();
            }
            9 => {
                let l = self.sel_e2e_pos().map(|p| p.0);
                e.check(l == Some(20), format!("Alt+Left back to line 21: {l:?}"));
                push(ctx, key(Key::ArrowRight, Modifiers::ALT));
                e.next();
            }
            10 => {
                let l = self.sel_e2e_pos().map(|p| p.0);
                e.check(
                    l == Some(1499),
                    format!("Alt+Right forward to line 1500: {l:?}"),
                );
                // An edit on line 1500, then away and Ctrl+Q.
                push(ctx, Event::Text("X".into()));
                e.next();
            }
            11 => {
                e.check(
                    self.sel_e2e_line(1499).starts_with('X'),
                    "typed on line 1500",
                );
                self.sel_e2e_caret_to(30);
                e.next();
            }
            12 => {
                push(ctx, key(Key::Q, ctrl));
                e.next();
            }
            13 => {
                let l = self.sel_e2e_pos().map(|p| p.0);
                e.check(
                    l == Some(1499),
                    format!("Ctrl+Q back to the last edit: {l:?}"),
                );
                // Ctrl+X with nothing selected cuts the line.
                e.lines = self.tabs[self.active].doc.line_count().known;
                self.sel_e2e_caret_to(1499);
                push(ctx, key(Key::X, ctrl));
                e.next();
            }
            14 => {
                let n = self.tabs[self.active].doc.line_count().known;
                e.check(
                    n + 1 == e.lines,
                    format!("Ctrl+X cut the line: {} -> {n}", e.lines),
                );
                e.check(
                    !self.sel_e2e_line(1499).starts_with('X'),
                    "the edited line is gone",
                );
                let _ = self.run_command(ctx, "edit.undo");
                e.next();
            }
            // Tab / Shift+Tab on selected lines.
            15 => {
                let n = self.tabs[self.active].doc.line_count().known;
                e.check(n == e.lines, "undo restores the line");
                let t = &mut self.tabs[self.active];
                let a = t.doc.offset_of_line(100).unwrap_or(0);
                let b = t.doc.offset_of_line(103).unwrap_or(0);
                t.ed.select(&mut t.doc, a..b);
                push(ctx, key(Key::Tab, Modifiers::NONE));
                e.next();
            }
            16 => {
                let ind = (100..103).all(|l| {
                    let s = self.sel_e2e_line(l);
                    s.starts_with('\t') || s.starts_with(' ')
                });
                e.check(
                    ind,
                    format!("Tab indents lines 101-103: {:?}", self.sel_e2e_line(100)),
                );
                e.check(
                    !self.sel_e2e_line(103).starts_with([' ', '\t']),
                    "line 104 untouched",
                );
                push(ctx, key(Key::Tab, shift));
                e.next();
            }
            17 => {
                let back = (100..103).all(|l| self.sel_e2e_line(l).starts_with("linea"));
                e.check(
                    back,
                    format!("Shift+Tab outdents: {:?}", self.sel_e2e_line(100)),
                );
                // Ctrl+Shift+Delete from column 6 of line 201.
                self.sel_e2e_caret_to(200);
                let t = &mut self.tabs[self.active];
                let c = t.ed.caret() + 5;
                t.ed.set_caret(&mut t.doc, c, false);
                push(ctx, key(Key::Delete, ctrl_shift));
                e.next();
            }
            18 => {
                let l = self.sel_e2e_line(200);
                e.check(
                    l == "linea",
                    format!("Ctrl+Shift+Delete to the line end: {l:?}"),
                );
                // Ctrl+' then "e" gives é.
                push(ctx, key(Key::Quote, ctrl));
                e.next();
            }
            19 => {
                e.check(
                    self.tabs[self.active].ed.accent().is_some(),
                    "Ctrl+' waits for a letter",
                );
                push(ctx, Event::Text("e".into()));
                e.next();
            }
            20 => {
                let l = self.sel_e2e_line(200);
                e.check(l == "lineaé", format!("acute accent: {l:?}"));
                // Selection mode: arrows extend until Esc.
                self.sel_e2e_caret_to(300);
                push(ctx, key(Key::F8, ctrl));
                e.next();
            }
            21 => {
                push(ctx, key(Key::ArrowDown, Modifiers::NONE));
                push(ctx, key(Key::ArrowDown, Modifiers::NONE));
                e.next();
            }
            22 => {
                let t = &self.tabs[self.active];
                let s = t.ed.selection();
                let (a, b) = (t.doc.offset_of_line(300), t.doc.offset_of_line(302));
                e.check(
                    Some(s.start) == a && Some(s.end) == b,
                    format!("Ctrl+F8 then two Down select two lines: {s:?}"),
                );
                push(ctx, key(Key::Escape, Modifiers::NONE));
                e.next();
            }
            23 => {
                e.check(
                    self.tabs[self.active].ed.sel_mode().is_none(),
                    "Esc ends the selection mode",
                );
                push(ctx, key(Key::ArrowDown, Modifiers::NONE));
                e.next();
            }
            24 => {
                let t = &self.tabs[self.active];
                e.check(t.ed.selection().is_empty(), "Down moves again after Esc");
                // Swap and invert.
                let t = &mut self.tabs[self.active];
                t.ed.select(&mut t.doc, 10..20);
                let _ = self.run_command(ctx, "edit.swap_selection_ends");
                let c = self.tabs[self.active].ed.caret();
                e.check(c == 10, format!("swap moves the caret to the start: {c}"));
                let _ = self.run_command(ctx, "edit.invert_selection");
                let (r, _) = self.tabs[self.active].ed.selection_ranges();
                let len = self.tabs[self.active].doc.byte_len();
                let got: Vec<_> = r
                    .iter()
                    .map(|r| (r.start.min(r.end), r.start.max(r.end)))
                    .collect();
                e.check(
                    got == vec![(0, 10), (20, len)],
                    format!("invert selection: {got:?}"),
                );
                let _ = self.run_command(ctx, "edit.deselect_last");
                let (r, _) = self.tabs[self.active].ed.selection_ranges();
                e.check(r.len() == 1, "remove the last selection");
                e.shot(ctx, "selection.bmp");
                e.next();
            }
            // Links: the web address is found (not opened), the Tag Link
            // opens line 3 of the sample.
            25 if e.waited(300) => {
                let t = &self.tabs[self.active];
                let l0 = t.doc.offset_of_line(0).unwrap_or(0);
                let l1 = t.doc.offset_of_line(1).unwrap_or(0);
                let url = t
                    .doc
                    .line_range(0)
                    .map(|r| t.doc.text(r).into_owned())
                    .and_then(|s| s.find("https").map(|i| l0 + i as u64 + 3));
                let found = url.and_then(|o| link_at(&t.doc, o));
                e.check(
                    found == Some(Link::Url("https://example.com/manual".into())),
                    format!("web address under the caret: {found:?}"),
                );
                let tag = t
                    .doc
                    .line_range(1)
                    .map(|r| t.doc.text(r).into_owned())
                    .and_then(|s| s.find("sample.txt").map(|i| l1 + i as u64 + 2));
                match tag.and_then(|o| link_at(&t.doc, o)) {
                    Some(l @ Link::Tag(_)) => self.open_link(l),
                    other => e.check(false, format!("Tag Link: {other:?}")),
                }
                e.next();
            }
            26 if e.waited(400) => {
                let l = self.sel_e2e_pos().map(|p| p.0);
                e.check(l == Some(2), format!("Tag Link opened line 3: {l:?}"));
                let _ = self.run_command(ctx, "search.character_check");
                e.next();
            }
            27 => {
                if let Some(CheckState::Done { report, .. }) = &self.nav.check {
                    let n = report.total();
                    let first = report.samples.first().map(|s| s.what.clone());
                    e.check(n == 1, format!("character check found {n}: {first:?}"));
                    e.check(
                        first.is_some_and(|w| w.starts_with("U+200B")),
                        "zero-width space reported",
                    );
                    e.shot(ctx, "charcheck.bmp");
                    e.next();
                } else if e.waited(10_000) {
                    e.check(false, "character check finished");
                    e.next();
                }
            }
            28 if e.waited(400) => {
                self.nav.check = None;
                // UCN escapes of a selected word.
                let t = &mut self.tabs[self.active];
                let a = t.doc.offset_of_line(3).unwrap_or(0);
                let r = t.doc.line_range(3).unwrap_or(a..a);
                t.ed.select(&mut t.doc, r);
                let _ = self.run_command(ctx, "convert.ucn_encode");
                e.next();
            }
            29 if e.waited(300) => {
                let l = self.sel_e2e_line(3);
                e.check(
                    l.contains("\\u200B") && l.contains("\\u00F1"),
                    format!("UCN escapes: {l:?}"),
                );
                let _ = self.run_command(ctx, "convert.ucn_decode");
                e.next();
            }
            30 if e.waited(300) => {
                let l = self.sel_e2e_line(3);
                e.check(l.contains('\u{200B}') && l.contains('ñ'), "UCN back");
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: PASS\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("selection_log.txt"), &e.log);
                // The sample is a throwaway copy: close without questions.
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            _ => {}
        }
        self.selection_e2e = Some(e);
    }
}
