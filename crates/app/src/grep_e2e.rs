//! Test-only driver for "Buscar/Reemplazar en archivos" (cargo feature
//! `e2e`): runs a search (and optionally a replace) over a folder from
//! environment variables, checks the result and writes `grep_e2e_log.txt`.
//!
//! * `MYEDIT_E2E_GREP_DIR`: folder to search (required to enable).
//! * `MYEDIT_E2E_GREP_FIND`: query; `MYEDIT_E2E_GREP_REGEX=1`: regex.
//! * `MYEDIT_E2E_GREP_INCLUDE` / `MYEDIT_E2E_GREP_EXCLUDE`: glob lists.
//! * `MYEDIT_E2E_GREP_EXPECT`: `files:matches` the first search must report.
//! * `MYEDIT_E2E_GREP_REPLACE`: then replace every match with this text and
//!   search again (which must find nothing).
//! * `MYEDIT_E2E_DIR`: folder for the log (default: the searched folder).

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, ViewportCommand};

use super::GrepUi;

pub struct State {
    dir: PathBuf,
    query: String,
    regex: bool,
    include: String,
    exclude: String,
    expect: Option<(u64, u64)>,
    replace: Option<String>,
    out: PathBuf,
    phase: u8,
    log: String,
    ok: bool,
    started: Instant,
}

impl State {
    pub fn from_env() -> Option<State> {
        let var = |k: &str| std::env::var(k).ok();
        let dir = PathBuf::from(var("MYEDIT_E2E_GREP_DIR")?);
        Some(State {
            out: var("MYEDIT_E2E_DIR").map_or_else(|| dir.clone(), PathBuf::from),
            dir,
            query: var("MYEDIT_E2E_GREP_FIND")?,
            regex: var("MYEDIT_E2E_GREP_REGEX").is_some_and(|v| v == "1"),
            include: var("MYEDIT_E2E_GREP_INCLUDE").unwrap_or_default(),
            exclude: var("MYEDIT_E2E_GREP_EXCLUDE").unwrap_or_default(),
            expect: var("MYEDIT_E2E_GREP_EXPECT").and_then(|v| {
                let (a, b) = v.split_once(':')?;
                Some((a.parse().ok()?, b.parse().ok()?))
            }),
            replace: var("MYEDIT_E2E_GREP_REPLACE"),
            phase: 0,
            log: String::new(),
            ok: true,
            started: Instant::now(),
        })
    }
}

impl GrepUi {
    pub(super) fn e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.e2e.take() else { return };
        ctx.request_repaint_after(Duration::from_millis(30));
        match e.phase {
            0 => {
                self.folder = e.dir.to_string_lossy().into_owned();
                self.query = e.query.clone();
                self.regex = e.regex;
                self.include = e.include.clone();
                self.exclude = e.exclude.clone();
                self.replace_mode = e.replace.is_some();
                self.window_open = true;
                self.start_search();
                e.phase = 1;
            }
            1 if self.search.is_none() => {
                let (files, matches) = self
                    .summary
                    .as_ref()
                    .map_or((u64::MAX, u64::MAX), |s| (s.files_matched, s.matches));
                e.log += &format!("search: {files} files, {matches} matches\n");
                for en in &self.entries {
                    e.log += &format!("  {} ({})\n", en.rel, en.r.count);
                }
                if let Some(x) = e.expect {
                    if x != (files, matches) {
                        e.ok = false;
                        e.log += &format!("  expected {}:{}\n", x.0, x.1);
                    }
                }
                if let Some(rep) = e.replace.clone() {
                    self.replacement = rep;
                    self.backup = false;
                    self.start_replace();
                    e.phase = 2;
                } else {
                    e.phase = 9;
                }
            }
            2 if self.replace.is_none() => {
                let s = self.replace_summary.clone().unwrap_or_default();
                e.log += &format!(
                    "replace: {} files, {} replacements, {} failed\n",
                    s.files_replaced, s.replacements, s.files_failed
                );
                e.ok &= s.files_failed == 0 && s.files_replaced > 0;
                self.start_search();
                e.phase = 3;
            }
            3 if self.search.is_none() => {
                let m = self.summary.as_ref().map_or(u64::MAX, |s| s.matches);
                e.log += &format!("after replace: {m} matches\n");
                e.ok &= m == 0;
                e.phase = 9;
            }
            9 => {
                e.log += &format!(
                    "{} ({} ms)\n",
                    if e.ok { "PASS" } else { "FAIL" },
                    e.started.elapsed().as_millis()
                );
                let _ = fs::write(e.out.join("grep_e2e_log.txt"), &e.log);
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.phase = 10;
            }
            _ => {}
        }
        self.e2e = Some(e);
    }
}
