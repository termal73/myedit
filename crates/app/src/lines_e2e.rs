//! Test-only automation of the line tools (cargo feature `e2e`, never in
//! release builds): filter → extract, folding, bookmark navigation, word
//! markers, counting and narrowing, driven from inside the app on a
//! synthetic file. Shortcuts are egui key events added to this window's own
//! input; screenshots come from egui. No global input, no screen capture.
//!
//! * `MYEDIT_E2E_LINES_DIR`: output folder (enables it): `lines_log.txt`
//!   (`OK`/`FAIL` per check, last line `RESULT: OK` or `RESULT: FAIL`) and
//!   `NN_*.bmp` screenshots.
//! * Start the app with the sample written by `tools/e2e_lines.ps1`:
//!   20 000 blocks of five lines (`bloque N {`, `alfa N`, `beta N`,
//!   `gamma N`, `}`).

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::MyEditApp;
use crate::linefilter::{Combine, Condition};

const BLOCKS: u64 = 20_000;

pub struct LinesE2e {
    dir: PathBuf,
    step: u32,
    at: Instant,
    log: String,
    failed: bool,
    t0: Instant,
    /// A screenshot was just requested: the step's actions wait for it.
    hold: bool,
}

impl LinesE2e {
    pub fn from_env() -> Option<LinesE2e> {
        let d = std::env::var("MYEDIT_E2E_LINES_DIR")
            .ok()
            .filter(|v| !v.is_empty())?;
        Some(LinesE2e {
            dir: PathBuf::from(d),
            step: 0,
            at: Instant::now(),
            log: String::new(),
            failed: false,
            t0: Instant::now(),
            hold: false,
        })
    }

    fn check(&mut self, ok: bool, what: String) {
        self.log += &format!("{} {what}\n", if ok { "OK  " } else { "FAIL" });
        self.failed |= !ok;
    }

    fn next(&mut self) {
        self.hold = false;
        self.step += 1;
        self.at = Instant::now();
    }

    fn waited(&self, ms: u64) -> bool {
        self.at.elapsed() >= Duration::from_millis(ms)
    }

    fn shot(&mut self, ctx: &Context, name: &str) {
        let path = self.dir.join(format!("{name}.bmp"));
        ctx.request_screenshot(move |img| save_bmp(path, &img));
        self.hold = true;
        self.at = Instant::now();
    }
}

fn key(ctx: &Context, k: Key, modifiers: Modifiers) {
    ctx.input_mut(|i| {
        i.events.push(Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        })
    });
}

fn cond(t: &str) -> Condition {
    Condition {
        text: t.into(),
        ..Condition::default()
    }
}

impl MyEditApp {
    fn e2e_caret_line(&self) -> u64 {
        let t = &self.tabs[self.active];
        t.doc.line_of_offset(t.ed.caret()).unwrap_or(u64::MAX)
    }

    fn e2e_goto(&mut self, line: u64) {
        let t = &mut self.tabs[self.active];
        if let Some(off) = t.doc.offset_of_line(line) {
            t.ed.set_caret(&mut t.doc, off, false);
        }
    }

    fn e2e_visible(&self) -> u64 {
        let t = &self.tabs[self.active];
        t.ed.lines.proj.visible_lines(t.doc.line_count().known)
    }

    fn e2e_filter_done(&self) -> bool {
        self.tabs[self.active]
            .ed
            .lines
            .filter
            .as_ref()
            .is_some_and(|f| f.done)
    }

    /// Called at the start of each frame, before the shortcut dispatcher.
    pub(super) fn lines_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.lines_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        let none = Modifiers::NONE;
        match e.step {
            0 => {
                let t = &self.tabs[self.active];
                let ready = matches!(t.doc.load_state(), LoadState::Ready);
                if ready && e.waited(800) {
                    let n = t.doc.line_count().known;
                    e.check(n == BLOCKS * 5 + 1, format!("sample lines {n}"));
                    // Ctrl+Shift+J through the dispatcher opens the bar.
                    key(ctx, Key::J, Modifiers::COMMAND | Modifiers::SHIFT);
                    e.next();
                }
            }
            1 => {
                e.check(
                    self.lines.filter_open,
                    "Ctrl+Shift+J opens the filter bar".into(),
                );
                self.lines.spec.conds = vec![cond("alfa")];
                self.lines.spec.combine = Combine::And;
                self.apply_filter();
                e.t0 = Instant::now();
                e.next();
            }
            2 if self.e2e_filter_done() => {
                let el = e.t0.elapsed();
                let vis = self.e2e_visible();
                e.check(
                    vis == BLOCKS,
                    format!("filter «alfa»: {vis} visible rows in {el:?}"),
                );
                let first = self.tabs[self.active].ed.lines.proj.line_of_row(0);
                e.check(first == Some(1), format!("first visible line {first:?}"));
                e.shot(ctx, "01_filter");
                e.next();
            }
            3 if e.waited(500) => {
                let r = self.run_command(ctx, "filter.extract");
                e.check(r.is_ok(), format!("filter.extract {r:?}"));
                e.next();
            }
            4 if self.lines.extract.is_none() && e.waited(200) => {
                let t = &self.tabs[self.active];
                let n = t.doc.line_count().known;
                let l0 = t.doc.line(0).map(|s| s.into_owned());
                e.check(
                    self.tabs.len() == 2 && n == BLOCKS + 1,
                    format!(
                        "extracted to a new tab: {} tabs, {n} lines",
                        self.tabs.len()
                    ),
                );
                e.check(
                    l0.as_deref() == Some("    alfa 00000"),
                    format!("first extracted line {l0:?}"),
                );
                e.shot(ctx, "02_extract");
                e.next();
            }
            5 if e.waited(500) => {
                let i = self.active;
                self.close_tab(i);
                self.active = 0;
                // Advanced: alfa OR gamma, one line of context after.
                self.lines.spec.conds = vec![cond("alfa"), cond("gamma")];
                self.lines.spec.combine = Combine::Or;
                self.lines.advanced = true;
                self.apply_filter();
                e.next();
            }
            6 if self.e2e_filter_done() && !e.hold => {
                let vis = self.e2e_visible();
                e.check(vis == BLOCKS * 2, format!("filter alfa O gamma: {vis}"));
                e.shot(ctx, "03_filter_or");
            }
            6 if e.hold && e.waited(500) => {
                self.lines.spec.conds = vec![cond("alfa")];
                self.lines.spec.after = 1;
                self.lines.spec.invert = false;
                self.apply_filter();
                e.next();
            }
            7 if self.e2e_filter_done() => {
                let vis = self.e2e_visible();
                e.check(vis == BLOCKS * 2, format!("filter alfa + 1 after: {vis}"));
                self.lines.spec.after = 0;
                self.lines.advanced = false;
                let r = self.run_command(ctx, "filter.clear");
                let id = self.tabs[self.active].ed.lines.proj.is_identity();
                e.check(
                    r.is_ok() && id,
                    format!("filter cleared: {r:?}, identity {id}"),
                );
                self.lines.filter_open = false;
                // Fold the first block at the caret.
                self.e2e_goto(0);
                let r = self.run_command(ctx, "fold.toggle");
                e.check(r.is_ok(), format!("fold.toggle {r:?}"));
                e.next();
            }
            8 if e.waited(600) && !e.hold => {
                let t = &self.tabs[self.active];
                let folded = t.ed.lines.is_folded(0);
                let vis = self.e2e_visible();
                e.check(
                    folded && vis == BLOCKS * 5 + 1 - 3,
                    format!("block 0 folded, {vis} visible rows"),
                );
                e.shot(ctx, "04_fold");
            }
            8 if e.hold && e.waited(500) => {
                // Ctrl+Shift+M toggles: with nothing folded it folds all.
                let _ = self.run_command(ctx, "fold.unfold_all");
                key(ctx, Key::M, Modifiers::COMMAND | Modifiers::SHIFT);
                e.next();
            }
            9 if e.waited(500) => {
                let t = &self.tabs[self.active];
                let n = t.ed.lines.folded_count() as u64;
                let vis = self.e2e_visible();
                e.check(
                    n == BLOCKS && vis == BLOCKS * 2 + 1,
                    format!("fold all: {n} folded, {vis} visible rows"),
                );
                // Alt+PageDown: next block header.
                self.e2e_goto(0);
                key(ctx, Key::PageDown, Modifiers::ALT);
                e.next();
            }
            10 if e.waited(300) && !e.hold => {
                let l = self.e2e_caret_line();
                e.check(l == 5, format!("Alt+PageDown to the next block: line {l}"));
                e.shot(ctx, "05_fold_all");
            }
            10 if e.hold && e.waited(500) => {
                let r = self.run_command(ctx, "fold.unfold_all");
                let id = self.tabs[self.active].ed.lines.proj.is_identity();
                e.check(r.is_ok() && id, format!("unfold all: identity {id}"));
                // Bookmarks: Ctrl+F2 on line 10, then two more by command.
                self.e2e_goto(10);
                key(ctx, Key::F2, Modifiers::COMMAND);
                e.next();
            }
            11 if e.waited(200) => {
                self.e2e_goto(500);
                let _ = self.run_command(ctx, "bookmark.toggle");
                self.e2e_goto(90_000);
                let _ = self.run_command(ctx, "bookmark.toggle");
                let b = self.tabs[self.active].bookmarks.lines().to_vec();
                e.check(b == [10, 500, 90_000], format!("bookmarks {b:?}"));
                self.e2e_goto(0);
                key(ctx, Key::F2, none);
                e.next();
            }
            12 if e.waited(150) => {
                let l = self.e2e_caret_line();
                e.check(l == 10, format!("F2 -> line {l}"));
                key(ctx, Key::F2, none);
                e.next();
            }
            13 if e.waited(150) => {
                let l = self.e2e_caret_line();
                e.check(l == 500, format!("F2 -> line {l}"));
                key(ctx, Key::F2, none);
                e.next();
            }
            14 if e.waited(150) => {
                let l = self.e2e_caret_line();
                e.check(l == 90_000, format!("F2 -> line {l}"));
                key(ctx, Key::F2, none);
                e.next();
            }
            15 if e.waited(150) => {
                let l = self.e2e_caret_line();
                e.check(l == 10, format!("F2 wraps -> line {l}"));
                key(ctx, Key::F2, Modifiers::SHIFT);
                e.next();
            }
            16 if e.waited(150) => {
                let l = self.e2e_caret_line();
                e.check(l == 90_000, format!("Shift+F2 wraps back -> line {l}"));
                // A new line at the top moves every bookmark down.
                let t = &mut self.tabs[self.active];
                let _ = t.doc.insert(0, "nueva\n");
                e.next();
            }
            17 if e.waited(150) => {
                let b = self.tabs[self.active].bookmarks.lines().to_vec();
                e.check(b == [11, 501, 90_001], format!("after an edit {b:?}"));
                let r = self.run_command(ctx, "edit.undo");
                e.check(r.is_ok(), format!("undo {r:?}"));
                e.next();
            }
            18 if e.waited(150) => {
                let b = self.tabs[self.active].bookmarks.lines().to_vec();
                e.check(b == [10, 500, 90_000], format!("after undo {b:?}"));
                let _ = self.run_command(ctx, "view.bookmarks_panel");
                let _ = self.run_command(ctx, "view.markers_panel");
                let _ = self.run_command(ctx, "view.minimap");
                let _ = self.run_command(ctx, "view.outline_panel");
                // Word marker on "alfa" (line 1, column 6).
                let t = &mut self.tabs[self.active];
                if let Some(off) = t.doc.offset_of_line(1) {
                    t.ed.set_caret(&mut t.doc, off + 6, false);
                }
                key(ctx, Key::F9, none);
                e.next();
            }
            19 if e.waited(300) => {
                let m = &self.lines.markers.items;
                let c = m.first().and_then(|m| m.count());
                if c.is_some_and(|c| c.1) || e.waited(15_000) {
                    e.check(
                        m.len() == 1 && c == Some((BLOCKS, true)),
                        format!("word marker «alfa»: {c:?}"),
                    );
                    self.e2e_goto(9);
                    e.next();
                }
            }
            20 if e.waited(600) && !e.hold => {
                let rows = self.lines.outline.as_ref().map_or(0, |o| o.2.len());
                e.check(rows == BLOCKS as usize, format!("outline rows {rows}"));
                e.shot(ctx, "06_bookmarks_markers_minimap");
            }
            20 if e.hold && e.waited(500) => {
                self.search.query = "beta".into();
                self.search.whole_word = false;
                self.search.regex = false;
                let r = self.run_command(ctx, "search.count");
                e.check(r.is_ok(), format!("search.count {r:?}"));
                e.next();
            }
            21 if self.lines.count.is_none() && e.waited(200) => {
                let m = self
                    .message
                    .as_ref()
                    .map(|m| m.0.clone())
                    .unwrap_or_default();
                e.check(
                    m.starts_with("20.000 coincidencias")
                        || m.starts_with("20 000 coincidencias")
                        || m.starts_with("20000 coincidencias"),
                    format!("count: «{m}»"),
                );
                // Narrow to lines 5..10 (block 1).
                let t = &mut self.tabs[self.active];
                let s = t.doc.offset_of_line(5).unwrap_or(0);
                let end = t.doc.offset_of_line(10).unwrap_or(0);
                t.ed.select(&mut t.doc, s..end);
                let r = self.run_command(ctx, "view.narrow");
                e.check(r.is_ok(), format!("view.narrow {r:?}"));
                e.next();
            }
            22 if e.waited(300) && !e.hold => {
                let vis = self.e2e_visible();
                e.check(vis == 5, format!("narrowed to {vis} rows"));
                // Edits outside the narrowed lines are refused.
                let t = &mut self.tabs[self.active];
                t.ed.set_caret(&mut t.doc, 0, false);
                let mut out = crate::editor::EditorOutput::default();
                let len0 = t.doc.byte_len();
                t.ed.paste(&mut t.doc, "x", &mut out);
                e.check(
                    t.doc.byte_len() == len0 && out.message.is_some(),
                    format!("edit outside refused: {:?}", out.message),
                );
                if let Some(off) = t.doc.offset_of_line(6) {
                    t.ed.set_caret(&mut t.doc, off, false);
                }
                e.shot(ctx, "07_narrow");
            }
            22 if e.hold && e.waited(500) => {
                let r = self.run_command(ctx, "view.widen");
                let id = self.tabs[self.active].ed.lines.proj.is_identity();
                e.check(r.is_ok() && id, format!("widen: identity {id}"));
                let _ = self.run_command(ctx, "view.minimap");
                let _ = self.run_command(ctx, "view.outline_panel");
                e.next();
            }
            // --- Escape sequences: a match across a line break. ---
            23 if e.waited(300) => {
                self.search.query = r"alfa 00001\r\n    beta".into();
                self.search.escapes = true;
                self.search.match_case = true;
                let r = self.run_command(ctx, "search.count");
                e.check(r.is_ok(), format!("count with escapes {r:?}"));
                e.next();
            }
            24 if self.lines.count.is_none() && e.waited(200) => {
                let m = self
                    .message
                    .as_ref()
                    .map(|m| m.0.clone())
                    .unwrap_or_default();
                e.check(
                    m.starts_with("1 coincidencias"),
                    format!("escaped \\r\\n count: «{m}»"),
                );
                self.search.escapes = false;
                // --- A second tab for the searches through tabs. ---
                self.new_tab();
                let t = &mut self.tabs[self.active];
                t.doc = myedit_core::Document::from_text("x\naguja en la segunda\n");
                t.ed = crate::editor::Editor::default();
                self.active = 0;
                self.e2e_goto(10);
                self.search.query = "aguja".into();
                self.search.all_tabs = true;
                let r = self.run_command(ctx, "search.find_next");
                e.check(r.is_ok(), format!("find next in all tabs {r:?}"));
                e.next();
            }
            25 if self.lines.tabs_find.is_none() && e.waited(300) => {
                let t = &self.tabs[self.active];
                let sel = t.doc.text(t.ed.selection()).into_owned();
                e.check(
                    self.active == 1 && sel == "aguja",
                    format!("found in tab {} «{sel}»", self.active),
                );
                let r = self.run_command(ctx, "search.find_all");
                e.check(r.is_ok(), format!("find all in all tabs {r:?}"));
                e.next();
            }
            26 if !self.lines.all_tabs_summary && e.waited(300) => {
                let st = self
                    .find_status
                    .as_ref()
                    .map(|s| s.0.clone())
                    .unwrap_or_default();
                let counts: Vec<u64> = self
                    .tabs
                    .iter()
                    .map(|t| t.results.as_ref().map_or(0, |r| r.fa.found()))
                    .collect();
                e.check(
                    counts == [0, 1],
                    format!("find all per tab {counts:?}: «{st}»"),
                );
                self.search.all_tabs = false;
                // --- Bookmarks through tabs: Alt+F2 from the last one. ---
                let _ = self.tabs[1].bookmarks.toggle(1);
                self.active = 0;
                self.e2e_goto(90_000);
                key(ctx, Key::F2, Modifiers::ALT);
                e.next();
            }
            27 if e.waited(200) => {
                let l = self.e2e_caret_line();
                e.check(
                    self.active == 1 && l == 1,
                    format!("Alt+F2 -> tab {} line {l}", self.active),
                );
                key(ctx, Key::F2, Modifiers::ALT | Modifiers::SHIFT);
                e.next();
            }
            28 if e.waited(200) => {
                let l = self.e2e_caret_line();
                e.check(
                    self.active == 0 && l == 90_000,
                    format!("Alt+Shift+F2 -> tab {} line {l}", self.active),
                );
                // --- Statistics. ---
                let r = self.run_command(ctx, "tools.stats");
                e.check(r.is_ok(), format!("tools.stats {r:?}"));
                e.next();
            }
            29 if self.lines.stats.is_some() && !e.hold => {
                let s = &self.lines.stats.as_ref().expect("checked").2;
                let top = s.top_lines.first().cloned();
                let long = s.longest.first().copied();
                e.check(
                    s.lines == BLOCKS * 5 + 1 && top == Some(("}".into(), BLOCKS)),
                    format!("stats: {} lines, top line {top:?}", s.lines),
                );
                e.check(
                    long.map(|x| x.1) == Some(15),
                    format!("longest line {long:?}"),
                );
                e.shot(ctx, "08_stats");
            }
            29 if e.hold && e.waited(500) => {
                self.lines.stats_open = false;
                // --- Regex assistant. ---
                let r = self.run_command(ctx, "tools.regex");
                self.lines.regex.pattern = r"(?<año>\d{4})-(\d{2})".into();
                let n = self.lines.regex.matches(10).map(|m| m.len());
                e.check(r.is_ok() && n == Ok(2), format!("regex assistant: {n:?}"));
                e.next();
            }
            30 if e.waited(400) && !e.hold => {
                e.shot(ctx, "09_regex");
            }
            30 if e.hold && e.waited(500) => {
                self.lines.regex.open = false;
                // --- Outline: move block 1 above block 0, then undo. ---
                let i = self.active;
                if self.tabs.len() > 1 {
                    self.close_tab(1);
                }
                self.active = i.min(self.tabs.len() - 1);
                self.e2e_goto(5);
                let r = self.run_command(ctx, "outline.move_up");
                let t = &self.tabs[self.active];
                let l0 = t.doc.line(0).map(|s| s.into_owned());
                let l5 = t.doc.line(5).map(|s| s.into_owned());
                let caret = self.e2e_caret_line();
                e.check(
                    r.is_ok()
                        && l0.as_deref() == Some("bloque 00001 {")
                        && l5.as_deref() == Some("bloque 00000 {")
                        && caret == 0,
                    format!("outline.move_up: {l0:?} / {l5:?}, caret {caret}"),
                );
                e.next();
            }
            31 if e.waited(300) => {
                let r = self.run_command(ctx, "outline.move_down");
                let t = &self.tabs[self.active];
                let l0 = t.doc.line(0).map(|s| s.into_owned());
                e.check(
                    r.is_ok() && l0.as_deref() == Some("bloque 00000 {"),
                    format!("outline.move_down back: {l0:?}"),
                );
                let _ = self.run_command(ctx, "edit.undo");
                let _ = self.run_command(ctx, "edit.undo");
                let t = &self.tabs[self.active];
                let dirty = t.doc.is_dirty();
                e.check(!dirty, format!("undone, dirty {dirty}"));
                e.step = 40;
                e.at = Instant::now();
            }
            40 if e.waited(500) => {
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: OK\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("lines_log.txt"), &e.log);
                // The sample is unchanged (undo): close without prompts.
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            s if s < 40 && e.at.elapsed() > Duration::from_secs(60) => {
                e.check(false, format!("step {s} timed out"));
                e.step = 40;
            }
            _ => {}
        }
        self.lines_e2e = Some(e);
    }
}
