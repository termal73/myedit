//! Test-only automation of the display features (cargo feature `e2e`,
//! never in release builds). Everything happens inside the app: commands
//! run by id, screenshots come from egui (no global input, no screen
//! capture).
//!
//! * `MYEDIT_E2E_DISPLAY_DIR`: output folder (enables the script). The app
//!   is started with the sample files as arguments (see
//!   `tools/e2e_display.ps1`); every tab is shown in the light, dark and
//!   system themes and saved as `<theme>_<n>_<lang>.bmp`, then checks run
//!   and `display_log.txt` gets one `PASS`/`FAIL` line each and
//!   `RESULT: PASS` or `RESULT: FAIL`; then the window closes.

use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use eframe::egui::{Context, ViewportCommand};
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::MyEditApp;
use crate::highlight::{Kind, LANGUAGES};

struct State {
    dir: PathBuf,
    step: usize,
    at: Instant,
    log: String,
    failed: bool,
    shots: Vec<(&'static str, usize)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

const THEMES: [&str; 3] = ["light", "dark", "system"];

impl State {
    fn check(&mut self, ok: bool, what: String) {
        self.log += &format!("{} {what}\n", if ok { "PASS" } else { "FAIL" });
        self.failed |= !ok;
    }
    fn waited(&self, ms: u64) -> bool {
        self.at.elapsed() >= Duration::from_millis(ms)
    }
    fn next(&mut self) {
        self.step += 1;
        self.at = Instant::now();
    }
}

impl MyEditApp {
    pub(super) fn display_e2e_step(&mut self, ctx: &Context) {
        if !STARTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            if let Some(dir) = std::env::var_os("MYEDIT_E2E_DISPLAY_DIR") {
                let mut shots = Vec::new();
                for t in THEMES {
                    for i in 0..16 {
                        shots.push((t, i));
                    }
                }
                *STATE.lock().unwrap() = Some(State {
                    dir: PathBuf::from(dir),
                    step: 0,
                    at: Instant::now(),
                    log: String::new(),
                    failed: false,
                    shots,
                });
            }
        }
        let mut guard = STATE.lock().unwrap();
        let Some(e) = guard.as_mut() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        let ntabs = self.tabs.len();
        // These checks look at the text view (CSV colouring included): the
        // CSV mode's grid stays off.
        self.settings.csv.auto_mode = false;
        for t in &mut self.tabs {
            t.csv.view = None;
        }
        match e.step {
            // All documents loaded: turn on the decorations shown in the
            // screenshots.
            0 => {
                let ready = self
                    .tabs
                    .iter()
                    .all(|t| matches!(t.doc.load_state(), LoadState::Ready));
                if ready && e.waited(800) {
                    e.shots.retain(|(_, i)| *i < ntabs);
                    for id in ["view.ruler", "view.column_guides", "view.show_whitespace"] {
                        let r = self.run_command(ctx, id);
                        e.check(r.is_ok(), format!("run {id}: {r:?}"));
                    }
                    // Whatever a previous run left in settings.json.
                    let d = &mut self.settings.display;
                    (d.ruler, d.column_guides_on, d.line_numbers) = (true, true, true);
                    self.settings.show_whitespace = true;
                    e.next();
                }
            }
            // Screenshots: one per theme and tab (set, wait, shoot).
            s if s >= 1 && s < 1 + 2 * e.shots.len() => {
                let k = (s - 1) / 2;
                let (theme, tab) = e.shots[k];
                // Wait for the previous screenshot before switching.
                if (s - 1) % 2 == 0 && e.waited(500) {
                    let _ = self.run_command(ctx, &format!("view.theme.{theme}"));
                    self.active = tab;
                    // Caret on a bracket (bracket match + word highlight).
                    let t = &mut self.tabs[tab];
                    let text = t.doc.text(0..t.doc.byte_len().min(4096)).into_owned();
                    if let Some(p) = text.find('{').or_else(|| text.find('(')) {
                        t.ed.set_caret(&mut t.doc, p as u64, false);
                    }
                    e.next();
                } else if (s - 1) % 2 == 1 && e.waited(700) {
                    let t = &self.tabs[tab];
                    let lang = LANGUAGES[t.ed.display.hl.language()].id;
                    let name = format!("{theme}_{tab}_{lang}.bmp");
                    let path = e.dir.join(&name);
                    ctx.request_screenshot(move |img| save_bmp(path, &img));
                    e.next();
                }
            }
            s if s == 1 + 2 * e.shots.len() && e.waited(700) => {
                self.checks(ctx, e);
                self.extra_checks(ctx, e);
                e.next();
            }
            // Screenshot of the extras: custom colours, changed lines,
            // tag pair, wrap by page (dark theme, Rust or XML tab).
            s if s == 2 + 2 * e.shots.len() && e.waited(900) => {
                let path = e.dir.join("extras_dark.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                e.next();
            }
            s if s == 3 + 2 * e.shots.len() && e.waited(700) => {
                let n = self.tabs[self.active].ed.display.changes.unsaved.len();
                e.check(n >= 2, format!("líneas cambiadas sin guardar: {n} rangos"));
                let _ = self.run_command(ctx, "view.theme.light");
                e.next();
            }
            s if s == 4 + 2 * e.shots.len() && e.waited(900) => {
                let path = e.dir.join("extras_light.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                e.next();
            }
            s if s == 5 + 2 * e.shots.len() && e.waited(700) => {
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: PASS\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("display_log.txt"), &e.log);
                // Undo the test edits so closing does not ask to save.
                for t in &mut self.tabs {
                    while t.doc.is_dirty() && t.doc.undo().is_some() {}
                }
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            _ => {}
        }
    }

    /// Tag pairing, change marks, theme colours, wrap by page and tab
    /// sorting; leaves the XML tab active with all of them visible.
    fn extra_checks(&mut self, ctx: &Context, e: &mut State) {
        let find = |a: &MyEditApp, id: &str| {
            a.tabs
                .iter()
                .position(|t| LANGUAGES[t.ed.display.hl.language()].id == id)
        };
        // Sort tabs by name: titles in order, same active document.
        let active_id = self.tabs[self.active].id;
        let r = self.run_command(ctx, "window.sort_tabs.name");
        let titles: Vec<String> = self.tabs.iter().map(|t| t.title().to_lowercase()).collect();
        let mut sorted = titles.clone();
        sorted.sort();
        e.check(
            r.is_ok() && titles == sorted && self.tabs[self.active].id == active_id,
            format!("ordenar pestañas por nombre: {titles:?}"),
        );
        let r = self.run_command(ctx, "window.sort_tabs.type");
        let exts: Vec<String> = self
            .tabs
            .iter()
            .map(|t| {
                t.doc
                    .path()
                    .and_then(|p| p.extension())
                    .map(|x| x.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .collect();
        let mut se = exts.clone();
        se.sort();
        e.check(
            r.is_ok() && exts == se,
            format!("ordenar por tipo: {exts:?}"),
        );
        // Tag pairing on the XML sample.
        if let Some(i) = find(self, "xml") {
            self.active = i;
            let t = &mut self.tabs[i];
            let text = t.doc.text(0..t.doc.byte_len()).into_owned();
            let open = text.find("<config").unwrap() as u64 + 1;
            t.ed.set_caret(&mut t.doc, open, false);
            let r = self.run_command(ctx, "search.goto_bracket");
            let c = self.tabs[i].ed.caret() as usize;
            e.check(
                r.is_ok() && text[..c].ends_with("</"),
                format!("etiqueta pareja: {open} -> {c}"),
            );
            let r = self.run_command(ctx, "search.select_to_bracket");
            let sel = self.tabs[i].ed.selection();
            e.check(
                r.is_ok()
                    && text[sel.start as usize..sel.end as usize].starts_with("<config")
                    && text[..sel.end as usize].ends_with("</config>"),
                format!("seleccionar el elemento: {sel:?}"),
            );
            // Edit two lines: unsaved change marks.
            let t = &mut self.tabs[i];
            let l2 = t.doc.offset_of_line(2).unwrap();
            t.doc.insert(l2 + 1, " ").unwrap();
            let l4 = t.doc.offset_of_line(4).unwrap();
            t.doc.insert(l4, "  ").unwrap();
            let open = text.find("<ruta").unwrap() as u64 + 2 + 1;
            t.ed.set_caret(&mut t.doc, open, false);
        }
        // Custom colours (dark keyword/tag red, light background ivory).
        let c = &mut self.settings.display.colors;
        c.insert("dark.tag".into(), "#FF5050".into());
        c.insert("light.tag".into(), "#C00000".into());
        c.insert("light.background".into(), "#FFFDF0".into());
        c.insert("dark.changed_unsaved".into(), "#FF00FF".into());
        let tc = crate::theme_colors::ThemeColors::new(&self.settings.display.colors);
        e.check(
            tc.syntax(Kind::Tag, true) == eframe::egui::Color32::from_rgb(255, 80, 80),
            "color personalizado de etiquetas".into(),
        );
        // Wrap by page (A4 portrait: 80 columns).
        let r = self.run_command(ctx, "view.wrap.page");
        e.check(
            r.is_ok() && self.settings.word_wrap && self.settings.display.page.columns() == 80,
            "ajustar al ancho de la página (80 columnas)".into(),
        );
        let _ = self.run_command(ctx, "view.theme.dark");
    }

    fn checks(&mut self, ctx: &Context, e: &mut State) {
        // Language per tab and tokens on screen.
        for (i, t) in self.tabs.iter().enumerate() {
            let lang = LANGUAGES[t.ed.display.hl.language()].id;
            let name = t
                .doc
                .path()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let line = t.doc.offset_of_line(0).unwrap_or(0);
            let toks = t.ed.display.hl.spans(0, line).len()
                + t.doc
                    .offset_of_line(1)
                    .map_or(0, |o| t.ed.display.hl.spans(1, o).len());
            e.check(
                lang != "plain" && (toks > 0 || i >= 64),
                format!(
                    "tab {i} {name}: lenguaje {lang}, {toks} tokens en las dos primeras líneas"
                ),
            );
        }
        // Bracket jump on the Rust sample.
        if let Some(i) = self
            .tabs
            .iter()
            .position(|t| LANGUAGES[t.ed.display.hl.language()].id == "rust")
        {
            self.active = i;
            let t = &mut self.tabs[i];
            let text = t.doc.text(0..t.doc.byte_len()).into_owned();
            let open = text.find('{').unwrap_or(0) as u64;
            t.ed.set_caret(&mut t.doc, open, false);
            let r = self.run_command(ctx, "search.goto_bracket");
            let t = &self.tabs[i];
            let c = t.ed.caret() as usize;
            e.check(
                r.is_ok() && text.as_bytes().get(c) == Some(&b'}'),
                format!(
                    "Ctrl+] del {{ en {open} lleva a {c} ({:?})",
                    text.as_bytes().get(c).map(|b| *b as char)
                ),
            );
            let r = self.run_command(ctx, "search.select_to_bracket");
            let sel = self.tabs[i].ed.selection();
            e.check(
                r.is_ok() && sel.start == open && text.as_bytes()[sel.end as usize - 1] == b'}',
                format!("seleccionar hasta la pareja: {sel:?}"),
            );
            // Keyword colour actually reaches the painter's token source.
            let t = &self.tabs[i];
            let has_kw = (0..20u64).any(|l| {
                t.doc.offset_of_line(l).is_some_and(|o| {
                    t.ed.display
                        .hl
                        .spans(l, o)
                        .iter()
                        .any(|s| s.kind == Kind::Keyword)
                })
            });
            e.check(has_kw, "palabras clave de Rust resaltadas".into());
            // Manual language from the palette command, then back to auto.
            let _ = self.run_command(ctx, "view.syntax.plain");
            let manual = self.tabs[i].ed.display.hl.language();
            let _ = self.run_command(ctx, "view.syntax.auto");
            let back = LANGUAGES[self.tabs[i].ed.display.hl.language()].id;
            e.check(
                manual == 0 && back == "rust",
                format!("Resaltado manual/auto: {manual} -> {back}"),
            );
            // Tab width per language.
            let _ = self.run_command(ctx, "view.tab.2");
            let w = self
                .settings
                .display
                .indent_for(self.tabs[i].ed.display.hl.language())
                .0;
            e.check(w == 2, format!("ancho de tabulación de Rust: {w}"));
            let _ = self.run_command(ctx, "view.tab.4");
            // Character code.
            let r = self.run_command(ctx, "view.char_code");
            let msg = self
                .message
                .as_ref()
                .map(|m| m.0.clone())
                .unwrap_or_default();
            e.check(
                r.is_ok() && msg.contains("U+"),
                format!("código del carácter: {msg}"),
            );
        }
        // Toggles round-trip.
        for id in [
            "view.line_numbers",
            "view.relative_numbers",
            "view.indent_guides",
            "view.marks.eol",
            "view.highlight_word",
            "view.bracket_match",
            "view.wrap.indent",
        ] {
            let a = self.run_command(ctx, id);
            let b = self.run_command(ctx, id);
            e.check(a.is_ok() && b.is_ok(), format!("{id} dos veces"));
        }
        e.check(
            self.settings.display.line_numbers && self.settings.display.ruler,
            "números de línea y regla activos".into(),
        );
    }
}
