//! Test-only automation (cargo feature `e2e`, never in release builds):
//! runs a "Buscar todas" from environment variables once the document is
//! indexed and saves screenshots of the window while results stream in, so
//! the live panel can be checked without synthetic global input.
//!
//! * `MYEDIT_E2E_FIND`: query; `MYEDIT_E2E_REGEX=1`: regex mode.
//! * `MYEDIT_E2E_DIR`: folder for `shot_NN_<ms>.bmp`.
//! * `MYEDIT_E2E_INTERVAL_MS` (default 150), `MYEDIT_E2E_SHOTS` (default 12).
//! * `MYEDIT_E2E_CLICK_ROW`: after the search, also select this result row
//!   (as a click / Enter would) before the final screenshot.
//! * `MYEDIT_E2E_REPLACE`: afterwards run "Reemplazar todo" with this
//!   replacement (progress shots `replace_NN_<ms>.bmp`, then `replaced.bmp`),
//!   then undo it (`undone.bmp`); timings go to `e2e_log.txt`.
//! * Commands and palette: see `cmd_e2e.rs` (`MYEDIT_E2E_CMD_*`).
//! * `MYEDIT_E2E_UPDATE=1`: install an update as soon as one is announced
//!   (as clicking "Actualizar"): download, verify, replace and restart.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{ColorImage, Context, ViewportCommand};
use myedit_core::LoadState;

use super::MyEditApp;
use crate::results::ResultsAction;

pub struct E2e {
    query: String,
    regex: bool,
    dir: PathBuf,
    interval: Duration,
    shots: u32,
    click_row: Option<u64>,
    started: Option<Instant>,
    taken: u32,
    last: Option<Instant>,
    finished_at: Option<Instant>,
    finals: u32,
    replace: Option<String>,
    phase_at: Option<Instant>,
    log: String,
}

impl E2e {
    pub fn from_env() -> Option<E2e> {
        let var = |k: &str| std::env::var(k).ok();
        Some(E2e {
            query: var("MYEDIT_E2E_FIND")?,
            regex: var("MYEDIT_E2E_REGEX").is_some_and(|v| v == "1"),
            dir: PathBuf::from(var("MYEDIT_E2E_DIR")?),
            interval: Duration::from_millis(
                var("MYEDIT_E2E_INTERVAL_MS")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(150),
            ),
            shots: var("MYEDIT_E2E_SHOTS")
                .and_then(|v| v.parse().ok())
                .unwrap_or(12),
            click_row: var("MYEDIT_E2E_CLICK_ROW").and_then(|v| v.parse().ok()),
            started: None,
            taken: 0,
            last: None,
            finished_at: None,
            finals: 0,
            replace: var("MYEDIT_E2E_REPLACE"),
            phase_at: None,
            log: String::new(),
        })
    }
}

pub(super) fn save_bmp(path: PathBuf, img: &Arc<ColorImage>) {
    let [w, h] = img.size;
    let row = (w * 3).div_ceil(4) * 4;
    let mut out = Vec::with_capacity(54 + row * h);
    let size = (54 + row * h) as u32;
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&size.to_le_bytes());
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

impl MyEditApp {
    /// `MYEDIT_E2E_UPDATE=1`: starts installing the first update announced.
    pub(super) fn e2e_update(&mut self, ctx: &Context) {
        use std::sync::atomic::{AtomicBool, Ordering};
        static STARTED: AtomicBool = AtomicBool::new(false);
        if self.updates.available.is_none()
            || STARTED.load(Ordering::Relaxed)
            || std::env::var_os("MYEDIT_E2E_UPDATE").is_none_or(|v| v != "1")
        {
            return;
        }
        STARTED.store(true, Ordering::Relaxed);
        self.start_update(ctx);
    }

    pub(super) fn e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.e2e.take() else { return };
        ctx.request_repaint_after(Duration::from_millis(30));
        let tab = &self.tabs[self.active];
        let ready =
            matches!(tab.doc.load_state(), LoadState::Ready) && tab.doc.line_count().complete;
        match e.started {
            None if ready => {
                self.search.query = e.query.clone();
                self.search.regex = e.regex;
                self.open_find(false);
                self.search.query = e.query.clone();
                self.find_all();
                e.started = Some(Instant::now());
            }
            None => {}
            Some(t0) => {
                let finished = self.tabs[self.active]
                    .results
                    .as_ref()
                    .is_none_or(|r| r.fa.is_finished());
                let due = e.last.is_none_or(|l| l.elapsed() >= e.interval);
                if !finished && due && e.taken < e.shots {
                    let path = e.dir.join(format!(
                        "shot_{:02}_{}ms.bmp",
                        e.taken,
                        t0.elapsed().as_millis()
                    ));
                    ctx.request_screenshot(move |img| save_bmp(path, &img));
                    e.taken += 1;
                    e.last = Some(Instant::now());
                }
                if finished {
                    let at = *e.finished_at.get_or_insert_with(Instant::now);
                    if e.finals == 0 && at.elapsed() > Duration::from_millis(500) {
                        let path = e
                            .dir
                            .join(format!("final_{}ms.bmp", t0.elapsed().as_millis()));
                        ctx.request_screenshot(move |img| save_bmp(path, &img));
                        e.finals = 1;
                        if let Some(row) = e.click_row {
                            let tab = &mut self.tabs[self.active];
                            if let Some(r) = tab.results.as_mut().and_then(|r| {
                                r.selected = Some(row.saturating_sub(1));
                                r.step(0, true)
                            }) {
                                self.results_action(ResultsAction::Jump(r));
                            }
                        }
                    } else if e.finals == 1 && at.elapsed() > Duration::from_millis(1500) {
                        let path = e
                            .dir
                            .join(format!("final_jump_{}ms.bmp", t0.elapsed().as_millis()));
                        ctx.request_screenshot(move |img| save_bmp(path, &img));
                        e.finals = 2;
                    } else if e.finals == 2 && at.elapsed() > Duration::from_millis(2500) {
                        let r = self.tabs[self.active].results.as_ref();
                        e.log += &format!(
                            "find_all: {} matches (core elapsed {:?}), UI saw finish at {} ms\n",
                            r.map_or(0, |r| r.fa.found()),
                            r.and_then(|r| r.fa.elapsed()),
                            (at - t0).as_millis()
                        );
                        if let Some(rep) = e.replace.clone() {
                            self.search.replacement = rep;
                            self.open_find(true);
                            self.replace_all(ctx);
                            e.phase_at = Some(Instant::now());
                            e.taken = 0;
                            e.last = None;
                            e.finals = 10;
                        } else {
                            e.finals = 3;
                        }
                    } else if e.finals == 10 {
                        self.e2e_replace(ctx, &mut e);
                    } else if e.finals == 11
                        && e.phase_at
                            .is_some_and(|p| p.elapsed() > Duration::from_millis(1500))
                    {
                        ctx.request_screenshot({
                            let path = e.dir.join("replaced.bmp");
                            move |img| save_bmp(path, &img)
                        });
                        e.finals = 12;
                        e.phase_at = Some(Instant::now());
                    } else if e.finals == 12
                        && e.phase_at
                            .is_some_and(|p| p.elapsed() > Duration::from_millis(1000))
                    {
                        let tab = &mut self.tabs[self.active];
                        let mut out = crate::editor::EditorOutput::default();
                        let len = tab.doc.byte_len();
                        let caret0 = tab.ed.caret();
                        let u0 = Instant::now();
                        tab.ed.undo(&mut tab.doc, &mut out);
                        let undo = u0.elapsed();
                        if let Some(r) = &mut tab.results {
                            r.stale |= r.fa.doc_version() != tab.doc.version();
                        }
                        e.log += &format!(
                            "undo: {} us, len {} -> {}, can_redo {}, caret {} -> {} (line {})\n",
                            undo.as_micros(),
                            len,
                            tab.doc.byte_len(),
                            tab.doc.can_redo(),
                            caret0,
                            tab.ed.caret(),
                            tab.doc.line_of_offset(tab.ed.caret()).map_or(0, |l| l + 1)
                        );
                        e.finals = 13;
                        e.phase_at = Some(Instant::now());
                    } else if e.finals == 13
                        && e.phase_at
                            .is_some_and(|p| p.elapsed() > Duration::from_millis(1500))
                    {
                        ctx.request_screenshot({
                            let path = e.dir.join("undone.bmp");
                            move |img| save_bmp(path, &img)
                        });
                        e.finals = 14;
                        e.phase_at = Some(Instant::now());
                    } else if e.finals == 14
                        && e.phase_at
                            .is_some_and(|p| p.elapsed() > Duration::from_millis(1000))
                    {
                        e.finals = 3;
                    }
                    if e.finals == 3 {
                        let _ = fs::write(e.dir.join("e2e_log.txt"), &e.log);
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                        e.finals = 4;
                    }
                }
            }
        }
        self.e2e = Some(e);
    }

    /// Replace-all phase: progress shots while the job runs, then logs.
    fn e2e_replace(&mut self, ctx: &Context, e: &mut E2e) {
        let p0 = e.phase_at.unwrap_or_else(Instant::now);
        if self.replace_job.is_some() {
            if e.last.is_none_or(|l| l.elapsed() >= e.interval) && e.taken < e.shots {
                let path = e.dir.join(format!(
                    "replace_{:02}_{}ms.bmp",
                    e.taken,
                    p0.elapsed().as_millis()
                ));
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                e.taken += 1;
                e.last = Some(Instant::now());
            }
            return;
        }
        let tab = &self.tabs[self.active];
        e.log += &format!(
            "replace_all: {} ms, len {}, can_undo {}, status {:?}\n",
            p0.elapsed().as_millis(),
            tab.doc.byte_len(),
            tab.doc.can_undo(),
            self.find_status.as_ref().map(|s| &s.0)
        );
        e.finals = 11;
        e.phase_at = Some(Instant::now());
    }
}
