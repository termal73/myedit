//! Test-only automation of the command infrastructure (cargo feature
//! `e2e`, never in release builds). Everything happens inside the app: key
//! and text events are added to egui's own input for this window, there is
//! no synthetic global input and no screen capture (screenshots come from
//! egui).
//!
//! * `MYEDIT_E2E_CMD_DIR`: output folder (enables the script): writes
//!   `cmd_log.txt` (one `PASS`/`FAIL` line per check, then `RESULT: PASS`
//!   or `RESULT: FAIL`) and `palette.bmp` / `done.bmp`; then closes.
//! * `MYEDIT_E2E_CMD_RUN`: comma-separated command ids run by id first
//!   (e.g. `view.zoom_out,view.show_whitespace`).
//! * `MYEDIT_E2E_CMD_PALETTE`: text typed in the palette (default
//!   `acercar`); `MYEDIT_E2E_CMD_EXPECT`: id that Enter must run (default
//!   `view.zoom_in`).
//!
//! Palette check: Ctrl+Shift+P goes through the shortcut dispatcher, the
//! palette must open, the query is typed, Enter must run the expected
//! command and close the palette.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::MyEditApp;

pub struct CmdE2e {
    dir: PathBuf,
    run: Vec<String>,
    query: String,
    expect: String,
    step: u32,
    at: Instant,
    font0: f32,
    log: String,
    failed: bool,
}

impl CmdE2e {
    pub fn from_env() -> Option<CmdE2e> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Some(CmdE2e {
            dir: PathBuf::from(var("MYEDIT_E2E_CMD_DIR")?),
            run: var("MYEDIT_E2E_CMD_RUN")
                .map(|v| {
                    v.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            query: var("MYEDIT_E2E_CMD_PALETTE").unwrap_or_else(|| "acercar".into()),
            expect: var("MYEDIT_E2E_CMD_EXPECT").unwrap_or_else(|| "view.zoom_in".into()),
            step: 0,
            at: Instant::now(),
            font0: 0.0,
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

impl MyEditApp {
    /// Called at the start of each frame, before the shortcut dispatcher.
    pub(super) fn cmd_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.cmd_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        match e.step {
            // Document loaded and the window settled: commands by id.
            0 => {
                let ready = matches!(self.tabs[self.active].doc.load_state(), LoadState::Ready);
                if ready && e.waited(800) {
                    for id in e.run.clone() {
                        let font = self.settings.font_size;
                        let r = self.run_command(ctx, &id);
                        let ran = self.cmds.last_run == Some(id.as_str());
                        e.check(
                            r.is_ok() && ran,
                            format!(
                                "run_by_id {id} -> {r:?} (font {font} -> {})",
                                self.settings.font_size
                            ),
                        );
                    }
                    let bad = self.run_command(ctx, "no.such.command");
                    e.check(bad.is_err(), format!("unknown id rejected: {bad:?}"));
                    e.next();
                }
            }
            // Ctrl+Shift+P through the shortcut dispatcher.
            1 if e.waited(300) => {
                e.font0 = self.settings.font_size;
                ctx.input_mut(|i| {
                    i.events
                        .push(key(Key::P, Modifiers::COMMAND | Modifiers::SHIFT))
                });
                e.next();
            }
            2 => {
                e.check(
                    self.cmds.palette.is_some(),
                    format!(
                        "palette opened by Ctrl+Shift+P (last command {:?})",
                        self.cmds.last_run
                    ),
                );
                let q = e.query.clone();
                ctx.input_mut(|i| i.events.push(Event::Text(q)));
                e.next();
            }
            3 if e.waited(500) => {
                let q = self.cmds.palette.as_ref().map(|p| p.query.clone());
                e.check(
                    q.as_deref() == Some(e.query.as_str()),
                    format!("query typed: {q:?}"),
                );
                let path = e.dir.join("palette.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                e.next();
            }
            4 if e.waited(500) => {
                ctx.input_mut(|i| i.events.push(key(Key::Enter, Modifiers::NONE)));
                e.next();
            }
            5 => {
                e.check(
                    self.cmds.palette.is_none(),
                    "palette closed after Enter".into(),
                );
                e.check(
                    self.cmds.last_run == Some(e.expect.as_str()),
                    format!("Enter ran {:?} (expected {})", self.cmds.last_run, e.expect),
                );
                if e.expect == "view.zoom_in" {
                    e.check(
                        self.settings.font_size > e.font0,
                        format!("font size {} -> {}", e.font0, self.settings.font_size),
                    );
                }
                e.check(
                    self.settings.recent_commands.first().map(String::as_str)
                        == Some(e.expect.as_str()),
                    format!("recently used: {:?}", self.settings.recent_commands.first()),
                );
                e.next();
            }
            6 if e.waited(600) => {
                let path = e.dir.join("done.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                e.next();
            }
            7 if e.waited(600) => {
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: PASS\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("cmd_log.txt"), &e.log);
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            _ => {}
        }
        self.cmd_e2e = Some(e);
    }
}
