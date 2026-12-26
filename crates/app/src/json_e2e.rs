//! Test-only automation of the "Datos" panel (JSON, CSV, SQL dumps; cargo
//! feature `e2e`, off by default): drives the panel from inside the app and
//! saves screenshots through egui, without synthetic global input or screen
//! capture.
//!
//! * `MYEDIT_E2E_JSON_DIR`: folder for the `.bmp` screenshots (enables it).
//! * `MYEDIT_E2E_JSON_FIELD`: field to select in the tree (its parents are
//!   expanded); its most frequent value becomes the first filter row.
//! * `MYEDIT_E2E_JSON_ROW`: extra builder row as `path|op|value`, op one of
//!   `== != > >= < <= contains`.
//! * `MYEDIT_E2E_JSON_QUERY`: use this text query instead of the builder
//!   (native syntax or SQL, detected as when typing).
//! * `MYEDIT_E2E_JSON_TABLE`: SQL dumps: select this table first.
//! * `MYEDIT_E2E_JSON_EXPORT=1`: export the results as JSON Lines at the end.
//! * `MYEDIT_E2E_JSON_RESULT`: file where the outcome is written as
//!   `format=… table=… records=… matched=… listed=… selected_start=…`
//!   lines, for the test runner to assert on.
//!
//! Screenshots: `01_analyzing`, `02_structure`, `03_builder`, `04_live_NN`,
//! `05_results`, `06_record`, `07_export`; then the window closes.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{ColorImage, Context, ViewportCommand};
use myedit_core::Document;
use myedit_json::{parse_path, ExportFormat, Path, Source, Stage};

use super::{BOp, JsonAction, JsonPanel};

#[derive(Default)]
pub struct State {
    init: bool,
    script: Option<Script>,
}

struct Script {
    dir: PathBuf,
    field: Option<Path>,
    row: Option<(String, BOp, String)>,
    query: Option<String>,
    table: Option<String>,
    result: Option<PathBuf>,
    export: bool,
    step: u32,
    at: Instant,
    shots: u32,
}

fn save_bmp(path: PathBuf, img: &Arc<ColorImage>) {
    let [w, h] = img.size;
    let row = (w * 3).div_ceil(4) * 4;
    let mut out = Vec::with_capacity(54 + row * h);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + row * h) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for y in (0..h).rev() {
        let start = out.len();
        for x in 0..w {
            let c = img.pixels[y * w + x];
            out.extend_from_slice(&[c.b(), c.g(), c.r()]);
        }
        out.resize(start + row, 0);
    }
    if let Ok(mut f) = fs::File::create(path) {
        let _ = f.write_all(&out);
    }
}

fn op(s: &str) -> BOp {
    match s {
        "!=" => BOp::Ne,
        ">" => BOp::Gt,
        ">=" => BOp::Ge,
        "<" => BOp::Lt,
        "<=" => BOp::Le,
        "contains" => BOp::Contains,
        _ => BOp::Eq,
    }
}

impl Script {
    fn shot(&mut self, ctx: &Context, name: &str) {
        let path = self.dir.join(format!("{name}.bmp"));
        ctx.request_screenshot(move |img| save_bmp(path, &img));
        self.shots += 1;
    }

    fn next(&mut self) {
        self.step += 1;
        self.at = Instant::now();
    }
}

impl JsonPanel {
    pub(super) fn e2e_step(
        &mut self,
        ctx: &Context,
        tab: u64,
        doc: &mut Document,
    ) -> Option<JsonAction> {
        if !self.e2e.init {
            self.e2e.init = true;
            let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
            self.e2e.script = var("MYEDIT_E2E_JSON_DIR").map(|dir| Script {
                dir: PathBuf::from(dir),
                field: var("MYEDIT_E2E_JSON_FIELD").and_then(|f| parse_path(&f).ok()),
                row: var("MYEDIT_E2E_JSON_ROW").and_then(|r| {
                    let mut it = r.splitn(3, '|');
                    Some((
                        it.next()?.to_string(),
                        op(it.next()?),
                        it.next()?.to_string(),
                    ))
                }),
                query: var("MYEDIT_E2E_JSON_QUERY"),
                table: var("MYEDIT_E2E_JSON_TABLE"),
                result: var("MYEDIT_E2E_JSON_RESULT").map(PathBuf::from),
                export: var("MYEDIT_E2E_JSON_EXPORT").is_some_and(|v| v == "1"),
                step: 0,
                at: Instant::now(),
                shots: 0,
            });
        }
        let s = self.e2e.script.as_mut()?;
        ctx.request_repaint_after(Duration::from_millis(30));
        let waited = s.at.elapsed();
        let mut action = None;
        match s.step {
            // Wait for detection, then open the panel.
            0 => {
                if s.at.elapsed() < Duration::from_millis(50) {
                    ctx.send_viewport_cmd(ViewportCommand::InnerSize(eframe::egui::vec2(
                        1500.0, 940.0,
                    )));
                }
                if self.tabs.get(&tab).is_some_and(|t| t.format().is_some()) {
                    self.open = true;
                    s.next();
                }
            }
            // A partial structure while the analysis runs.
            1 if waited > Duration::from_millis(350) => {
                s.shot(ctx, "01_analyzing");
                s.next();
            }
            2 => {
                let an = self.tabs.get_mut(&tab)?.analysis.as_mut()?;
                if let Some(t) = s.table.take() {
                    // Wait for the layout, then switch to the table.
                    match an.job.layout() {
                        Some(l) => {
                            if let Some(i) = l.sql().and_then(|(q, _)| q.table(&t)) {
                                an.select_table(ctx, i);
                            }
                        }
                        None => s.table = Some(t),
                    }
                    return None;
                }
                if an.job.stage() == Stage::Done && an.schema.as_ref().is_some_and(|x| x.complete) {
                    if let Some(f) = &s.field {
                        for n in 1..f.0.len() {
                            an.expanded.insert(Path(f.0[..n].to_vec()).to_string());
                        }
                        an.field = Some(f.clone());
                    }
                    s.next();
                }
            }
            3 if waited > Duration::from_millis(400) => {
                s.shot(ctx, "02_structure");
                let an = self.tabs.get_mut(&tab)?.analysis.as_mut()?;
                if let Some(q) = &s.query {
                    an.query = q.clone();
                    an.sync_builder_from_query();
                } else {
                    if let (Some(f), Some(schema)) = (&s.field, an.schema.clone()) {
                        if let Some(top) = schema.node(f).and_then(|n| n.stats.top_values(1).pop())
                        {
                            an.add_row(f, BOp::Eq, super::lit_input(&top.literal));
                        }
                    }
                    if let Some((p, o, v)) = &s.row {
                        if let Ok(p) = parse_path(p) {
                            an.add_row(&p, *o, v.clone());
                        }
                    }
                }
                s.next();
            }
            4 if waited > Duration::from_millis(400) => {
                s.shot(ctx, "03_builder");
                self.tabs.get_mut(&tab)?.analysis.as_mut()?.run_filter(ctx);
                s.next();
            }
            // Live results while the filter streams.
            5 => {
                let running = self
                    .tabs
                    .get(&tab)?
                    .analysis
                    .as_ref()?
                    .run
                    .as_ref()
                    .is_some_and(|r| !r.job.is_finished());
                if running && waited > Duration::from_millis(120) && s.shots < 12 {
                    let n = s.shots;
                    s.shot(ctx, &format!("04_live_{n:02}"));
                    s.at = Instant::now();
                } else if !running {
                    s.next();
                }
            }
            6 if waited > Duration::from_millis(400) => {
                s.shot(ctx, "05_results");
                let an = self.tabs.get_mut(&tab)?.analysis.as_mut()?;
                if let Some(path) = &s.result {
                    let run = an.run.as_ref();
                    let layout = an.job.layout();
                    // FROM switches the table: the plan names it.
                    let table = run
                        .and_then(|r| r.plan.table.clone())
                        .or_else(|| {
                            layout
                                .as_ref()
                                .and_then(|l| l.sql().map(|(q, t)| q.tables[t].name.clone()))
                        })
                        .unwrap_or_default();
                    let first = run.and_then(|r| r.matches.first());
                    let first_text = first
                        .map(|m| {
                            String::from_utf8_lossy(&an.snap.read(m.range.clone()))
                                .replace('\n', "\\n")
                        })
                        .unwrap_or_default();
                    let out = format!(
                        "format={}\ntable={table}\nrecords={}\nmatched={}\nlisted={}\naggregate_rows={}\nsql_mode={}\nquery={}\nerror={}\nfirst_start={}\nfirst_line={}\nfirst_record={first_text}\n",
                        an.format.name(),
                        an.schema.as_ref().map_or(0, |x| x.records),
                        run.map_or(0, |r| r.job.matched()),
                        run.map_or(0, |r| r.matches.len()),
                        run.and_then(|r| r.job.table()).map_or(0, |t| t.rows.len()),
                        an.sql_mode,
                        an.query,
                        an.query_error.clone().or_else(|| run.and_then(|r| r.job.error())).unwrap_or_default(),
                        first.map_or(String::new(), |m| m.range.start.to_string()),
                        first.map_or(String::new(), |m| (m.line + 1).to_string()),
                    );
                    let _ = fs::write(path, out);
                }
                let pick = an.run.as_ref().map_or(0, |r| r.matches.len().min(3));
                if pick > 0 {
                    an.selected = Some(pick - 1);
                    action = an
                        .run
                        .as_ref()
                        .map(|r| JsonAction::Select(r.matches[pick - 1].range.clone()));
                }
                s.next();
            }
            7 if waited > Duration::from_millis(700) => {
                s.shot(ctx, "06_record");
                if s.export {
                    self.tabs.get_mut(&tab)?.analysis.as_mut()?.start_export(
                        ctx,
                        doc,
                        ExportFormat::JsonLines,
                    );
                }
                s.next();
            }
            8 if !s.export
                || waited > Duration::from_millis(400)
                    && self
                        .tabs
                        .get(&tab)
                        .and_then(|t| t.analysis.as_ref())
                        .is_none_or(|a| a.export.is_none()) =>
            {
                if waited > Duration::from_millis(1500) || !s.export {
                    if s.export {
                        s.shot(ctx, "07_export");
                    }
                    s.next();
                }
            }
            9 if waited > Duration::from_millis(800) => {
                ctx.send_viewport_cmd(ViewportCommand::Close);
                s.next();
            }
            _ => {}
        }
        action
    }
}
