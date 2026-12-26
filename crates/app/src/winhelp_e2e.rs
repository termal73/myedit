//! Test-only automation of the window / desktop / help features (cargo
//! feature `e2e`, never in release builds). Everything happens inside the
//! app: key events are added to egui's own input for this window; there is
//! no synthetic global input and no screen capture (screenshots come from
//! egui).
//!
//! * `MYEDIT_E2E_WINHELP_DIR`: output folder (enables the script): writes
//!   `winhelp_log.txt` (`PASS`/`FAIL` lines, then `RESULT: PASS|FAIL`),
//!   `out.pdf` and screenshots; then closes the window.
//! * `MYEDIT_E2E_WINHELP_LINE`: line the launch link pointed at (the app
//!   is started with a `myedit://` link to the sample file).
//! * `MYEDIT_E2E_ASSOC_ROOT` (Windows): test registry key
//!   (`Software\MyEditTest\…`) used instead of the real associations; it
//!   is removed at the end.
//!
//! Checks: the launch link opened the file at its line; the integrated
//! title bar; start window; favorites and their bar; Ctrl+P opens the print
//! preview, options lay the job out again, the chosen pages export to a
//! valid PDF; F1 opens the help and its search; the keyboard map tab;
//! `myedit://` active strings; the associations dialog (test key);
//! the feedback dialog; the window geometry is recorded.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::MyEditApp;

pub struct WinHelpE2e {
    dir: PathBuf,
    line: u64,
    step: u32,
    at: Instant,
    log: String,
    failed: bool,
    sample: Option<PathBuf>,
}

impl WinHelpE2e {
    pub fn from_env() -> Option<WinHelpE2e> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Some(WinHelpE2e {
            dir: PathBuf::from(var("MYEDIT_E2E_WINHELP_DIR")?),
            line: var("MYEDIT_E2E_WINHELP_LINE")
                .and_then(|v| v.parse().ok())
                .unwrap_or(7),
            step: 0,
            at: Instant::now(),
            log: String::new(),
            failed: false,
            sample: None,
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

impl MyEditApp {
    pub(super) fn winhelp_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.winhelp_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        match e.step {
            // The link of the command line opened the sample at its line.
            0 => {
                let t = &mut self.tabs[self.active];
                let ready = matches!(t.doc.load_state(), LoadState::Ready);
                if ready && e.waited(1000) {
                    let pos = t.ed.line_col(&t.doc);
                    e.sample = t.doc.path().map(|p| p.to_path_buf());
                    e.check(
                        e.sample.is_some(),
                        format!("launch link opened {:?}", e.sample),
                    );
                    e.check(
                        pos.map(|p| p.0 + 1) == Some(e.line),
                        format!("caret on line {} of the link: {pos:?}", e.line),
                    );
                    e.check(!self.wh.start_open, "no start window when files were given");
                    e.check(
                        self.wh.titlebar_drawn == super::CUSTOM_FRAME,
                        format!("integrated title bar drawn: {}", self.wh.titlebar_drawn),
                    );
                    let free = self.wh.titlebar_free;
                    e.check(free > 200.0, format!("draggable title bar area: {free} pt"));
                    #[cfg(windows)]
                    e.check(
                        crate::win_frame::installed(),
                        "system caption removed, frame kept",
                    );
                    e.shot(ctx, "window.bmp");
                    e.next();
                }
            }
            1 if e.waited(500) => {
                let r = self.run_command(ctx, "window.start");
                e.check(
                    r.is_ok() && self.wh.start_open,
                    "window.start opens the start window",
                );
                e.next();
            }
            2 if e.waited(400) => {
                e.check(self.wh.start_open, "start window stays open with files");
                e.shot(ctx, "start.bmp");
                e.next();
            }
            3 if e.waited(400) => {
                ctx.input_mut(|i| i.events.push(key(Key::Escape, Modifiers::NONE)));
                e.next();
            }
            // Favorites and their bar.
            4 => {
                e.check(!self.wh.start_open, "Escape closes the start window");
                let r = self.run_command(ctx, "favorites.add");
                let fav = self.settings.favorites.first().cloned();
                e.check(
                    r.is_ok() && fav.is_some() && fav == e.sample,
                    format!("favorites.add -> {fav:?}"),
                );
                let _ = self.run_command(ctx, "favorites.add");
                e.check(self.settings.favorites.len() == 1, "no duplicate favorite");
                let _ = self.run_command(ctx, "view.favorites_bar");
                e.check(self.settings.window.favorites_bar, "favorites bar on");
                e.next();
            }
            5 if e.waited(400) => {
                e.shot(ctx, "favorites.bmp");
                e.next();
            }
            // Ctrl+P through the shortcut dispatcher.
            6 if e.waited(500) => {
                let _ = self.run_command(ctx, "view.favorites_bar");
                ctx.input_mut(|i| i.events.push(key(Key::P, Modifiers::COMMAND)));
                e.next();
            }
            7 => {
                let d = self.wh.print.as_ref();
                let pages = d.and_then(|d| d.job_pages());
                e.check(
                    d.is_some() && self.cmds.last_run == Some("file.print"),
                    format!("Ctrl+P opened the print preview ({:?})", self.cmds.last_run),
                );
                e.check(
                    pages.is_some_and(|n| n >= 2),
                    format!("pages of the job: {pages:?}"),
                );
                // Line numbers: the job is laid out again.
                self.settings.print.line_numbers = true;
                if let Some(d) = self.wh.print.as_mut() {
                    d.set_dirty();
                    d.set_pages("1-2");
                }
                e.next();
            }
            8 if e.waited(500) => {
                e.check(
                    self.wh.print.as_ref().is_some_and(|d| d.job_gutter() > 0),
                    "line numbers widen the gutter",
                );
                e.shot(ctx, "print.bmp");
                e.next();
            }
            9 if e.waited(500) => {
                match self.print_dialog_render() {
                    Ok(r) => {
                        let pdf = e.dir.join("out.pdf");
                        let ok = self.write_pdf(&r, &pdf);
                        let bytes = fs::read(&pdf).unwrap_or_default();
                        let s = String::from_utf8_lossy(&bytes);
                        e.check(
                            ok && bytes.starts_with(b"%PDF-1.4") && s.contains("/Count 2"),
                            format!("PDF of pages 1-2 ({} bytes)", bytes.len()),
                        );
                        e.check(r.pages[0].0.rows[0].number == Some(1), "numbered rows");
                    }
                    Err(err) => e.check(false, format!("render: {err}")),
                }
                ctx.input_mut(|i| i.events.push(key(Key::Escape, Modifiers::NONE)));
                e.next();
            }
            // F1: help and its search.
            10 if e.waited(400) => {
                e.check(self.wh.print.is_none(), "Escape closes the print preview");
                ctx.input_mut(|i| i.events.push(key(Key::F1, Modifiers::NONE)));
                e.next();
            }
            11 if e.waited(300) => {
                e.check(
                    self.wh.help.is_some() && self.cmds.last_run == Some("help.contents"),
                    "F1 opens the help",
                );
                if let Some(h) = self.wh.help.as_mut() {
                    h.set_query("imprimir pdf");
                }
                e.next();
            }
            12 if e.waited(500) => {
                let title = self.wh.help.as_ref().and_then(|h| h.current_title());
                e.check(
                    title.as_deref().is_some_and(|t| t.contains("Imprimir")),
                    format!("help search found {title:?}"),
                );
                e.shot(ctx, "help.bmp");
                e.next();
            }
            // Keyboard map tab.
            13 if e.waited(500) => {
                self.wh.help = None;
                let r = self.run_command(ctx, "help.keymap");
                let t = &self.tabs[self.active];
                let text = t.doc.text(0..t.doc.byte_len()).into_owned();
                e.check(
                    r.is_ok() && t.title() == "Mapa de teclado",
                    format!("keymap tab: {}", t.title()),
                );
                e.check(
                    text.contains("| Imprimir… | Ctrl+P |") && text.contains("## Ayuda"),
                    "keymap lists Ctrl+P and the menus",
                );
                e.next();
            }
            // myedit:// active string back to the sample.
            14 if e.waited(300) => {
                let sample = e.sample.clone().unwrap_or_default();
                let link = myedit_shell::uri::make(&sample, Some(3), Some(2));
                self.new_tab();
                self.insert_text(&format!("ver {link} ahora"));
                let t = &mut self.tabs[self.active];
                t.ed.set_caret(&mut t.doc, 8, false);
                let r = self.run_command(ctx, "edit.open_active_string");
                let now = self.tabs[self.active].doc.path().map(|p| p.to_path_buf());
                e.check(
                    r.is_ok() && now == e.sample,
                    format!("active string opened {now:?}"),
                );
                e.next();
            }
            15 if e.waited(800) => {
                let t = &mut self.tabs[self.active];
                let pos = t.ed.line_col(&t.doc);
                e.check(
                    pos == Some((2, 1)),
                    format!("active string position {pos:?}"),
                );
                let r = self.run_command(ctx, "file.copy_link");
                e.check(r.is_ok(), "file.copy_link");
                e.next();
            }
            // Associations on the test key (Windows) / dialog (Linux).
            16 if e.waited(300) => {
                let _ = self.run_command(ctx, "tools.associate");
                e.check(self.wh.assoc.is_some(), "associations dialog");
                #[cfg(windows)]
                {
                    let test_key = std::env::var("MYEDIT_E2E_ASSOC_ROOT").unwrap_or_default();
                    let roots = Self::assoc_roots();
                    if roots.classes.contains("MyEditTest") && !test_key.is_empty() {
                        if let Some(d) = self.wh.assoc.as_mut() {
                            d.set("txt", true, true);
                            d.set("log", true, false);
                            d.set_uri(true);
                        }
                        let res = self.wh.assoc.as_ref().map(Self::apply_assoc);
                        let txt = myedit_shell::assoc::ext_state(&roots, "txt");
                        let log = myedit_shell::assoc::ext_state(&roots, "log");
                        e.check(
                            matches!(res, Some(Ok(_))) && txt.associated && txt.default,
                            format!("apply on the test key: {res:?} txt={txt:?}"),
                        );
                        e.check(log.associated && !log.default, format!("log={log:?}"));
                        e.check(
                            myedit_shell::assoc::uri_scheme(&roots),
                            "myedit:// registered",
                        );
                    } else {
                        e.check(false, "MYEDIT_E2E_ASSOC_ROOT is not a test key");
                    }
                }
                e.next();
            }
            17 if e.waited(400) => {
                e.shot(ctx, "assoc.bmp");
                e.next();
            }
            18 if e.waited(400) => {
                self.wh.assoc = None;
                #[cfg(windows)]
                {
                    let roots = Self::assoc_roots();
                    if roots.classes.contains("MyEditTest") {
                        let _ = myedit_shell::assoc::remove_all(&roots);
                    }
                }
                let _ = self.run_command(ctx, "help.feedback");
                e.check(self.wh.feedback.is_some(), "feedback dialog");
                e.next();
            }
            19 if e.waited(400) => {
                e.shot(ctx, "feedback.bmp");
                e.next();
            }
            20 if e.waited(300) => {
                self.wh.feedback = None;
                let w = &self.settings.window;
                e.check(
                    // The first start opens at the default size: the
                    // removed caption must not make the window grow.
                    w.size.is_some_and(|s| {
                        (s[0] - crate::winhelp::DEFAULT_WINDOW[0]).abs() <= 2.0
                            && (s[1] - crate::winhelp::DEFAULT_WINDOW[1]).abs() <= 2.0
                    }),
                    format!("window geometry recorded: {:?} {:?}", w.pos, w.size),
                );
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: PASS\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("winhelp_log.txt"), &e.log);
                // Scratch tabs only: close without questions.
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            _ => {}
        }
        self.winhelp_e2e = Some(e);
    }
}
