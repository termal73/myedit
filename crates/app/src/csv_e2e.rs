//! Test-only automation of the CSV mode (cargo feature `e2e`). Everything
//! happens inside the app: commands run by id, keys and text are added to
//! egui's own input for this window and screenshots come from egui (no
//! global input, no screen capture).
//!
//! * `MYEDIT_E2E_CSV_DIR`: output folder (enables the script): writes
//!   `csv_log.txt` (one `PASS` / `FAIL` line per check, then `RESULT: OK`
//!   or `RESULT: FAIL`) and `csv_grid.bmp`; then closes the window.
//!
//! Expects two files on the command line (tools\e2e_csv.ps1): `datos.csv`
//! (header `id,nombre,ciudad,importe`, CRLF, quoted values with commas and
//! a line break, one row with a missing column) and `ciudades.csv`
//! (`ciudad;provincia`).

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::LoadState;
use myedit_csv::join::{JoinKind, JoinSpec};
use myedit_csv::pivot::{Agg, PivotSpec};
use myedit_csv::sort::{KeyType, SortKeySpec, SortSpec};

use super::e2e::save_bmp;
use super::MyEditApp;
use crate::csvgrid::{read_rows, CellPos};

pub struct CsvE2e {
    dir: PathBuf,
    step: u32,
    at: Instant,
    started: Instant,
    log: String,
    failed: bool,
    original: String,
    data_tab: usize,
    city_tab: usize,
    tabs_before: usize,
    tries: u32,
}

impl CsvE2e {
    pub fn from_env() -> Option<CsvE2e> {
        let dir = std::env::var("MYEDIT_E2E_CSV_DIR")
            .ok()
            .filter(|v| !v.is_empty())?;
        Some(CsvE2e {
            dir: PathBuf::from(dir),
            step: 0,
            at: Instant::now(),
            started: Instant::now(),
            log: String::new(),
            failed: false,
            original: String::new(),
            data_tab: 0,
            city_tab: 1,
            tabs_before: 0,
            tries: 0,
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

    fn timed_out(&self) -> bool {
        self.at.elapsed() > Duration::from_secs(30)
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
    fn csv_text(&self, i: usize) -> String {
        let d = &self.tabs[i].doc;
        d.text(0..d.byte_len()).into_owned()
    }

    /// Value of cell (record starting at `line`, `col`) of tab `i`.
    fn csv_cell(&self, i: usize, line: u64, col: usize) -> String {
        let t = &self.tabs[i];
        let d = t.csv.view.as_ref().map(|v| v.dialect).unwrap_or_default();
        read_rows(&t.doc, line, 1, &d)
            .first()
            .map(|r| r.value(col, &d))
            .unwrap_or_default()
    }

    fn csv_header_line(&self, i: usize) -> String {
        self.tabs[i]
            .doc
            .line(0)
            .map(|s| s.into_owned())
            .unwrap_or_default()
    }

    /// Waits for the running CSV job; true when it finished this frame.
    fn csv_job_done(&self) -> bool {
        !self.csv_busy()
    }

    /// Called at the start of each frame.
    pub(super) fn csv_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.csv_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        let push = |ev: Event| ctx.input_mut(|i| i.events.push(ev));
        let undo = |a: &mut MyEditApp, i: usize| {
            let t = &mut a.tabs[i];
            t.doc.undo();
        };
        match e.step {
            0 => {
                let ready = self.tabs.len() >= 2
                    && self
                        .tabs
                        .iter()
                        .all(|t| matches!(t.doc.load_state(), LoadState::Ready));
                if ready && e.waited(600) {
                    e.data_tab = self
                        .tabs
                        .iter()
                        .position(|t| t.title() == "datos.csv")
                        .unwrap_or(0);
                    e.city_tab = 1 - e.data_tab.min(1);
                    let t = &self.tabs[e.data_tab];
                    let v = t.csv.view.as_ref();
                    e.check(
                        v.is_some_and(|v| {
                            v.dialect.delimiter == b',' && v.dialect.header && v.frozen_rows == 1
                        }),
                        "datos.csv opened in CSV mode (comma, header, 1 frozen row)",
                    );
                    let c = &self.tabs[e.city_tab];
                    e.check(
                        c.csv
                            .view
                            .as_ref()
                            .is_some_and(|v| v.dialect.delimiter == b';'),
                        "ciudades.csv opened in CSV mode (semicolon)",
                    );
                    self.active = e.data_tab;
                    self.on_tab_switch();
                    self.focus_editor = true;
                    e.original = self.csv_text(e.data_tab);
                    e.next();
                } else if e.started.elapsed() > Duration::from_secs(60) {
                    e.check(false, "files did not load in 60 s");
                    e.step = 90;
                }
            }
            1 if e.waited(500) => {
                let names = self.tabs[e.data_tab]
                    .csv
                    .view
                    .as_ref()
                    .map(|v| v.names.clone())
                    .unwrap_or_default();
                e.check(
                    names == ["id", "nombre", "ciudad", "importe"],
                    format!("column header bar names {names:?}"),
                );
                let st = self.csv_status().unwrap_or_default();
                e.check(
                    st.contains("Col 1") && st.contains("CSV (coma)"),
                    format!("status: {st}"),
                );
                let path = e.dir.join("csv_grid.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                // Cursor on the first data row, then Tab and Enter.
                if let Some(v) = self.tabs[e.data_tab].csv.view.as_mut() {
                    v.goto(CellPos { line: 1, col: 0 }, false);
                }
                self.focus_editor = true;
                e.next();
            }
            // The grid has the keyboard focus (it uses the editor's id).
            2 if e.waited(300) && !Self::view_focused(ctx) => {
                self.focus_editor = true;
                if e.timed_out() {
                    e.check(false, "the grid never got the keyboard focus");
                    e.step = 90;
                }
            }
            // Navigation keys go straight to the grid's key handling (the
            // synthetic window input of a background window is not
            // reliable for repeated keys); typing below uses real events.
            2 if e.waited(400) => {
                let t = &mut self.tabs[e.data_tab];
                let version = t.doc.version();
                let rep = t.csv.current_report(version).cloned();
                if let Some(v) = t.csv.view.as_mut() {
                    v.press(&mut t.doc, Key::Tab, Modifiers::NONE, rep.as_ref());
                    let c = v.cur;
                    for _ in 0..3 {
                        v.press(&mut t.doc, Key::Enter, Modifiers::NONE, rep.as_ref());
                    }
                    e.check(c.col == 1, format!("Tab moved to the next cell -> {c:?}"));
                }
                e.step = 3;
                e.at = Instant::now();
            }
            3 if e.waited(300) => {
                let cur = self.tabs[e.data_tab].csv.view.as_ref().map(|v| v.cur);
                // Row 3 spans lines 3-4 (a quoted line break): Enter from
                // line 1 goes to 2, 3 and then 5.
                e.check(
                    cur == Some(CellPos { line: 5, col: 1 }),
                    format!("Tab / Enter navigation over a multi-line record -> {cur:?}"),
                );
                e.tries = 0;
                e.next();
            }
            // Typing starts the inline editor.
            4 if e.waited(400) => {
                let t = self.tabs[e.data_tab]
                    .csv
                    .view
                    .as_ref()
                    .and_then(|v| v.editing_text().map(str::to_string));
                if t.is_some() || e.tries >= 8 {
                    e.check(
                        t.as_deref() == Some("Zoé, Sr."),
                        format!("typing opened the cell editor: {t:?}"),
                    );
                    e.tries = 0;
                    e.step = 40;
                    e.at = Instant::now();
                } else {
                    e.tries += 1;
                    self.focus_editor = true;
                    push(Event::Text("Zoé, Sr.".into()));
                    e.at = Instant::now();
                }
            }
            // Enter commits.
            40 if e.waited(400) => {
                let open = self.tabs[e.data_tab]
                    .csv
                    .view
                    .as_ref()
                    .is_some_and(|v| v.editing_text().is_some());
                if !open || e.tries >= 8 {
                    e.tries = 0;
                    e.step = 5;
                    e.at = Instant::now();
                } else {
                    e.tries += 1;
                    push(key(Key::Enter, Modifiers::NONE));
                    e.at = Instant::now();
                }
            }
            5 if e.waited(400) => {
                let v = self.csv_cell(e.data_tab, 5, 1);
                let text = self.csv_text(e.data_tab);
                e.check(
                    v == "Zoé, Sr." && text.contains("\"Zoé, Sr.\""),
                    format!("inline edit quoted the value: cell {v:?}"),
                );
                let cur = self.tabs[e.data_tab].csv.view.as_ref().map(|v| v.cur.line);
                e.check(
                    cur == Some(6),
                    format!("Enter moved down after editing -> {cur:?}"),
                );
                undo(self, e.data_tab);
                e.check(
                    self.csv_text(e.data_tab) == e.original,
                    "cell edit is one undo step",
                );
                // Column tools: select column 1 and duplicate it.
                if let Some(v) = self.tabs[e.data_tab].csv.view.as_mut() {
                    v.select_columns([1].into_iter().collect());
                }
                let r = self.run_command(ctx, "csv.duplicate_columns");
                e.check(r.is_ok(), format!("csv.duplicate_columns -> {r:?}"));
                e.next();
            }
            6 if self.csv_job_done() && e.waited(200) => {
                let h = self.csv_header_line(e.data_tab);
                let v = self.csv_cell(e.data_tab, 2, 2);
                e.check(
                    h == "id,nombre,nombre,ciudad,importe" && v == "Pérez, Luis",
                    format!("duplicated column: {h} / {v:?}"),
                );
                undo(self, e.data_tab);
                e.check(
                    self.csv_text(e.data_tab) == e.original,
                    "duplicate is one undo step",
                );
                if let Some(v) = self.tabs[e.data_tab].csv.view.as_mut() {
                    v.select_columns([2].into_iter().collect());
                }
                let r = self.run_command(ctx, "csv.move_left");
                e.check(r.is_ok(), format!("csv.move_left -> {r:?}"));
                e.next();
            }
            7 if self.csv_job_done() && e.waited(200) => {
                let h = self.csv_header_line(e.data_tab);
                let v = self.csv_cell(e.data_tab, 3, 2);
                e.check(
                    h == "id,ciudad,nombre,importe" && v == "Eva\r\nRuiz",
                    format!("moved column left, multi-line value kept: {h} / {v:?}"),
                );
                undo(self, e.data_tab);
                if let Some(v) = self.tabs[e.data_tab].csv.view.as_mut() {
                    v.select_columns([2].into_iter().collect());
                }
                let r = self.run_command(ctx, "csv.delete_columns");
                e.check(r.is_ok(), format!("csv.delete_columns -> {r:?}"));
                e.next();
            }
            8 if self.csv_job_done() && e.waited(200) => {
                let h = self.csv_header_line(e.data_tab);
                e.check(h == "id,nombre,importe", format!("deleted column: {h}"));
                undo(self, e.data_tab);
                e.check(
                    self.csv_text(e.data_tab) == e.original,
                    "delete is one undo step",
                );
                // Multi-key sort: ciudad ascending, importe descending.
                self.csv_sort(
                    ctx,
                    SortSpec {
                        keys: vec![
                            SortKeySpec {
                                col: 2,
                                ty: KeyType::Text,
                                desc: false,
                            },
                            SortKeySpec {
                                col: 3,
                                ty: KeyType::Number,
                                desc: true,
                            },
                        ],
                        unique: false,
                    },
                );
                e.next();
            }
            9 if self.csv_job_done() && e.waited(200) => {
                let t = &self.tabs[e.data_tab];
                let d = t.csv.view.as_ref().map(|v| v.dialect).unwrap_or_default();
                let rows = read_rows(&t.doc, 1, 1000, &d);
                let keys: Vec<(String, f64)> = rows
                    .iter()
                    .filter(|r| r.spans.len() >= 4)
                    .map(|r| {
                        (
                            r.value(2, &d),
                            myedit_csv::values::parse_number(&r.value(3, &d), false)
                                .unwrap_or(f64::MIN),
                        )
                    })
                    .collect();
                let sorted = keys
                    .windows(2)
                    .all(|w| w[0].0 < w[1].0 || (w[0].0 == w[1].0 && w[0].1 >= w[1].1));
                e.check(
                    sorted && keys.len() > 50,
                    format!("multi-key sort ({} rows) ordered", keys.len()),
                );
                e.check(
                    t.doc.line(0).as_deref() == Some("id,nombre,ciudad,importe"),
                    "header stayed first",
                );
                undo(self, e.data_tab);
                e.check(
                    self.csv_text(e.data_tab) == e.original,
                    "sort is one undo step",
                );
                e.next();
            }
            // Validation report and the problems list.
            10 => {
                let t = &self.tabs[e.data_tab];
                let rep = t.csv.current_report(t.doc.version()).cloned();
                if let Some(r) = rep {
                    e.check(
                        r.total == 1 && r.expected == 4 && r.multiline == 1,
                        format!(
                            "validation: {} problem(s), {} columns, {} multi-line",
                            r.total, r.expected, r.multiline
                        ),
                    );
                    let r = self.run_command(ctx, "csv.next_problem");
                    let cur = self.tabs[e.data_tab].csv.view.as_ref().map(|v| v.cur.line);
                    let bad = self.csv_cell(e.data_tab, cur.unwrap_or(0), 1);
                    e.check(
                        r.is_ok() && bad == "Fila corta",
                        format!("csv.next_problem jumped to line {cur:?} ({bad:?})"),
                    );
                    let r = self.run_command(ctx, "csv.problems");
                    e.check(
                        r.is_ok() && self.csv_problems_shown(),
                        "problems list shown",
                    );
                    e.next();
                } else if e.timed_out() {
                    e.check(false, "validation did not finish");
                    e.next();
                }
            }
            11 if e.waited(300) => {
                // Clicking a column pre-fills the filter bar and the Datos panel.
                if let Some(v) = self.tabs[e.data_tab].csv.view.as_mut() {
                    v.goto(CellPos { line: 1, col: 2 }, false);
                }
                let r = self.run_command(ctx, "csv.filter_column");
                let c = &self.lines.spec.conds[0];
                e.check(
                    r.is_ok()
                        && self.lines.filter_open
                        && c.column == Some(2)
                        && c.text == "Terrassa",
                    format!(
                        "csv.filter_column pre-filled column {:?} text {:?}",
                        c.column, c.text
                    ),
                );
                self.apply_filter();
                let r = self.run_command(ctx, "csv.datos_column");
                e.check(
                    r.is_ok() && self.json.open,
                    "csv.datos_column opened the Datos panel",
                );
                e.next();
            }
            12 if e.waited(800) => {
                let t = &self.tabs[e.data_tab];
                let filtered = t.ed.lines.filter.is_some();
                e.check(filtered, "filter bar filter applied on the CSV column");
                self.clear_filter();
                self.lines.filter_open = false;
                self.json.open = false;
                e.tabs_before = self.tabs.len();
                let r = self.run_command(ctx, "csv.statistics");
                e.check(r.is_ok(), format!("csv.statistics -> {r:?}"));
                e.next();
            }
            13 if self.csv_job_done() && e.waited(300) => {
                let n = self.tabs.len();
                let txt = self.csv_text(self.active);
                e.check(
                    n == e.tabs_before + 1
                        && txt.starts_with("columna,valores,vacías,distintos")
                        && txt.contains("importe,"),
                    format!("statistics in a new document: {:?}", txt.lines().next()),
                );
                e.check(
                    self.tabs[self.active].csv.view.is_some(),
                    "statistics document in CSV mode",
                );
                self.active = e.data_tab;
                self.csv_pivot(
                    ctx,
                    PivotSpec {
                        rows: vec![2],
                        column: None,
                        value: Some(3),
                        agg: Agg::Count,
                        total: false,
                    },
                );
                e.next();
            }
            14 if self.csv_job_done() && e.waited(300) => {
                let txt = self.csv_text(self.active).replace("\r\n", "\n");
                let first = txt.lines().next().unwrap_or("").to_string();
                let lines = txt.lines().count();
                e.check(
                    first == "ciudad,Recuento de importe" && lines == 6,
                    format!("pivot table: {first:?}, {lines} lines"),
                );
                self.active = e.data_tab;
                let other = e.city_tab;
                self.csv_join(
                    ctx,
                    other,
                    JoinSpec {
                        left_keys: vec![2],
                        right_keys: vec![0],
                        kind: JoinKind::Left,
                        ignore_case: false,
                    },
                );
                e.next();
            }
            15 if self.csv_job_done() && e.waited(300) => {
                let txt = self.csv_text(self.active).replace("\r\n", "\n");
                let first = txt.lines().next().unwrap_or("").to_string();
                e.check(
                    first == "id,nombre,ciudad,importe,provincia"
                        && txt.contains(",Barcelona,12,Barcelona\n"),
                    format!("join with ciudades.csv: {first:?}"),
                );
                self.active = e.data_tab;
                // Toggle the mode off and on.
                let r1 = self.run_command(ctx, "csv.toggle");
                let off = self.tabs[e.data_tab].csv.view.is_none();
                let r2 = self.run_command(ctx, "csv.toggle");
                e.check(
                    r1.is_ok() && r2.is_ok() && off && self.tabs[e.data_tab].csv.view.is_some(),
                    "csv.toggle switches the grid off and on",
                );
                e.check(
                    self.csv_text(e.data_tab) == e.original,
                    "document unchanged after the script",
                );
                e.step = 90;
            }
            90 if e.waited(500) => {
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: OK\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("csv_log.txt"), &e.log);
                // Generated documents are not saved.
                for t in &mut self.tabs {
                    t.doc.mark_clean();
                }
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            s if ((6..=9).contains(&s) || (13..=15).contains(&s)) && e.timed_out() => {
                e.check(false, format!("step {s} timed out"));
                e.step = 90;
            }
            _ => {}
        }
        self.csv_e2e = Some(e);
    }
}
