//! Test-only automation of the search modes and sort tools (cargo feature
//! `e2e`, never in release builds), driven from inside the app on a
//! synthetic file. Screenshots come from egui; no global input, no screen
//! capture.
//!
//! * `MYEDIT_E2E_SS_DIR`: output folder (enables it): `ss_log.txt`
//!   (`OK`/`FAIL` per check, last line `RESULT: OK` or `RESULT: FAIL`) and
//!   `NN_*.bmp` screenshots.
//! * Start the app with the sample written by `tools/e2e_searchsort.ps1`:
//!   1000 lines `precio P ip 10.0.A.B W codI` (P = i % 250, A = i % 7,
//!   B = i % 200, W `kolor` for
//!   even i and `color` for odd i, a U+200B after the code of line 500),
//!   then 50 lines `duplicada J` (J = j % 10).

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, ViewportCommand};
use myedit_core::transform::SortKey;
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::searchsort_ui::{BatchRow, FieldKind, KeyRow};
use super::MyEditApp;
use crate::find::{FindKind, Search};

const LINES: u64 = 1050;

pub struct SsE2e {
    dir: PathBuf,
    step: u32,
    at: Instant,
    log: String,
    failed: bool,
    hold: bool,
}

impl SsE2e {
    pub fn from_env() -> Option<SsE2e> {
        let d = std::env::var("MYEDIT_E2E_SS_DIR")
            .ok()
            .filter(|v| !v.is_empty())?;
        Some(SsE2e {
            dir: PathBuf::from(d),
            step: 0,
            at: Instant::now(),
            log: String::new(),
            failed: false,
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

impl MyEditApp {
    fn ss_results(&self) -> Option<u64> {
        let r = self.tabs[self.active].results.as_ref()?;
        r.fa.is_finished().then(|| r.fa.found())
    }

    fn ss_text(&self) -> String {
        let d = &self.tabs[self.active].doc;
        d.text(0..d.byte_len()).into_owned()
    }

    fn ss_line(&self, n: u64) -> String {
        let d = &self.tabs[self.active].doc;
        d.line(n).map(|s| s.into_owned()).unwrap_or_default()
    }

    fn ss_find_all(&mut self, s: Search) {
        self.tabs[self.active].results = None;
        self.find_all_with(s);
    }

    fn ss_undo(&mut self, ctx: &Context, n: usize) {
        for _ in 0..n {
            let _ = self.run_command(ctx, "edit.undo");
        }
    }

    /// Called at the start of each frame, before the shortcut dispatcher.
    pub(super) fn ss_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.ss_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        let none = Search::default();
        match e.step {
            0 => {
                let t = &self.tabs[self.active];
                if matches!(t.doc.load_state(), LoadState::Ready) && e.waited(800) {
                    let n = t.doc.line_count().known;
                    e.check(n == LINES + 1, format!("sample lines {n}"));
                    self.ss_find_all(Search {
                        query: "100..199".into(),
                        kind: FindKind::NumberRange,
                        ..none
                    });
                    e.next();
                }
            }
            1 => {
                if let Some(n) = self.ss_results() {
                    e.check(n == 400, format!("number range 100..199: {n} matches"));
                    self.ss_find_all(Search {
                        query: "color".into(),
                        kind: FindKind::Fuzzy,
                        fuzzy_edits: 1,
                        ..none
                    });
                    e.next();
                }
            }
            2 => {
                if let Some(n) = self.ss_results() {
                    e.check(n == 1000, format!("fuzzy «color» ±1: {n} matches"));
                    self.ss_find_all(Search {
                        query: r"(?<=precio )1\d\d\b".into(),
                        regex: true,
                        advanced: true,
                        ..none
                    });
                    e.next();
                }
            }
            3 if !e.hold => {
                if let Some(n) = self.ss_results() {
                    e.check(n == 400, format!("advanced regex look-behind: {n} matches"));
                    self.search.kind = FindKind::Fuzzy;
                    self.search.query = "color".into();
                    self.open_find(false);
                    e.shot(ctx, "01_find_modes");
                }
            }
            3 if e.hold && e.waited(500) => {
                self.search = Search::default();
                let t = &mut self.tabs[self.active];
                t.ed.set_caret(&mut t.doc, 0, false);
                let r = self.run_command(ctx, "search.next_warning");
                e.check(r.is_ok(), format!("search.next_warning {r:?}"));
                e.next();
            }
            4 if self.find_job.is_none() && e.waited(100) => {
                let t = &self.tabs[self.active];
                let sel = t.ed.selection();
                let line = t.doc.line_of_offset(sel.start);
                let txt = t.doc.text(sel).into_owned();
                let msg = self
                    .message
                    .as_ref()
                    .map(|m| m.0.clone())
                    .unwrap_or_default();
                e.check(
                    txt == "\u{200B}" && line == Some(500) && msg.starts_with("U+200B"),
                    format!("warning char at line {line:?}: {txt:?}, «{msg}»"),
                );
                let r = self.run_command(ctx, "search.all_warnings");
                e.check(r.is_ok(), format!("search.all_warnings {r:?}"));
                e.next();
            }
            5 => {
                if let Some(n) = self.ss_results() {
                    e.check(n == 1, format!("all warnings: {n}"));
                    self.ss.batch = vec![
                        BatchRow {
                            find: "kolor".into(),
                            replace: "color".into(),
                            regex: false,
                        },
                        BatchRow {
                            find: r"\bcolor\b".into(),
                            replace: "COLOR".into(),
                            regex: true,
                        },
                    ];
                    self.ss.batch_case = true;
                    let r = self.run_command(ctx, "search.batch");
                    e.check(r.is_ok() && self.ss.batch_open, "batch window".into());
                    e.next();
                }
            }
            6 if e.waited(300) && !e.hold => e.shot(ctx, "02_batch"),
            6 if e.hold && e.waited(500) => {
                let r = self.start_batch_replace();
                e.check(r.is_ok(), format!("batch replace started {r:?}"));
                e.next();
            }
            7 if self.ss.batch_queue.is_empty() && self.replace_job.is_none() && e.waited(300) => {
                let t = self.ss_text();
                let upper = t.matches("COLOR").count();
                let k = t.matches("kolor").count();
                e.check(
                    upper == 1000 && k == 0,
                    format!("batch: {upper} COLOR, {k} kolor"),
                );
                self.ss_undo(ctx, 2);
                let t = self.ss_text();
                e.check(
                    t.matches("kolor").count() == 500 && !self.tabs[self.active].doc.is_dirty(),
                    "batch undone (two steps)".into(),
                );
                self.ss.batch_open = false;
                // Sort by frequency, most frequent first: «duplicada» lines.
                let t = &mut self.tabs[self.active];
                t.ed.set_caret(&mut t.doc, 0, false);
                let r = self.run_command(ctx, "sort.frequency_desc");
                e.check(r.is_ok(), format!("sort.frequency_desc {r:?}"));
                e.next();
            }
            8 if self.transform_job.is_none() && e.waited(300) => {
                let l0 = self.ss_line(0);
                e.check(
                    l0.starts_with("duplicada "),
                    format!("frequency sort first line «{l0}»"),
                );
                self.ss_undo(ctx, 1);
                let r = self.run_command(ctx, "sort.ipv4_desc");
                e.check(r.is_ok(), format!("sort.ipv4_desc {r:?}"));
                e.next();
            }
            9 if self.transform_job.is_none() && e.waited(300) => {
                let l0 = self.ss_line(0);
                e.check(
                    l0.contains(" ip 10.0.6.198 "),
                    format!("IPv4 descending first line «{l0}»"),
                );
                self.ss_undo(ctx, 1);
                // Advanced: 2nd word numeric descending, then the code.
                self.ss.keys = vec![
                    KeyRow {
                        key: SortKey::Numeric,
                        field: FieldKind::Word,
                        index: 2,
                        descending: true,
                        ..KeyRow::default()
                    },
                    KeyRow {
                        key: SortKey::Natural,
                        field: FieldKind::Word,
                        index: 6,
                        ..KeyRow::default()
                    },
                ];
                let r = self.run_command(ctx, "sort.advanced");
                e.check(r.is_ok() && self.ss.sort_open, "sort window".into());
                e.next();
            }
            10 if e.waited(300) && !e.hold => e.shot(ctx, "03_advanced_sort"),
            10 if e.hold && e.waited(500) => {
                self.run_advanced_sort(ctx);
                e.next();
            }
            11 if self.transform_job.is_none() && e.waited(300) => {
                let (l0, l1) = (self.ss_line(0), self.ss_line(1));
                e.check(
                    l0.starts_with("precio 249 ")
                        && l0.ends_with("cod249")
                        && l1.starts_with("precio 249 ")
                        && l1.ends_with("cod499"),
                    format!("advanced sort: «{l0}» / «{l1}»"),
                );
                self.ss_undo(ctx, 1);
                self.ss.sort_open = false;
                let r = self.run_command(ctx, "sort.duplicates_advanced");
                e.check(r.is_ok() && self.ss.dups_open, "duplicates window".into());
                e.next();
            }
            12 if e.waited(300) && !e.hold => e.shot(ctx, "04_duplicates"),
            12 if e.hold && e.waited(500) => {
                self.tabs[self.active].bookmarks.clear();
                let r = self.run_command(ctx, "sort.bookmark_duplicates");
                e.check(r.is_ok(), format!("sort.bookmark_duplicates {r:?}"));
                e.next();
            }
            13 if self.ss.dup_job.is_none() && e.waited(200) => {
                let b = self.tabs[self.active].bookmarks.lines().to_vec();
                e.check(
                    b.len() == 40 && b.first() == Some(&1010),
                    format!("duplicate bookmarks {} first {:?}", b.len(), b.first()),
                );
                self.tabs[self.active].bookmarks.clear();
                self.ss.sort.dups.keep_last = true;
                let r = self.run_command(ctx, "sort.dedupe_options");
                e.check(r.is_ok(), format!("sort.dedupe_options {r:?}"));
                e.next();
            }
            14 if self.transform_job.is_none() && e.waited(300) => {
                let n = self.tabs[self.active].doc.line_count().known;
                let last = self.ss_line(1000);
                e.check(
                    n == LINES - 40 + 1 && last == "duplicada 0",
                    format!("dedupe keeping the last: {n} lines, line 1000 «{last}»"),
                );
                self.ss_undo(ctx, 1);
                let dirty = self.tabs[self.active].doc.is_dirty();
                e.check(!dirty, format!("undone, dirty {dirty}"));
                self.ss.dups_open = false;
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
                let _ = fs::write(e.dir.join("ss_log.txt"), &e.log);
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
        self.ss_e2e = Some(e);
    }
}
