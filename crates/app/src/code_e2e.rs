//! In-app e2e of code intelligence (cargo feature `e2e`, never in release
//! builds), driven against the bundled fake language server
//! (`myedit-fake-lsp`). Key and text events are added to egui's own input
//! for this window: no global input, no screen capture (screenshots come
//! from egui).
//!
//! * `MYEDIT_E2E_CODE_DIR`: output folder (enables the script); writes
//!   `code_log.txt` (`PASS`/`FAIL` per check, then `RESULT: PASS` or
//!   `RESULT: FAIL`) and `code.bmp`, then closes the window.
//! * `MYEDIT_E2E_CODE_WORK`: folder with the fixtures written by
//!   `tools\e2e_code.ps1`: `main.rs` (opened first), `notes.txt`, `lib.c`
//!   with a `tags` file, `big.rs` (> 16 MB).
//!
//! The settings point the `rust` language at the fake server and disable
//! clangd, so `lib.c` uses the ctags fallback.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::MyEditApp;
use crate::editor::Editor;

const STEP_TIMEOUT: Duration = Duration::from_secs(20);

pub struct CodeE2e {
    dir: PathBuf,
    work: PathBuf,
    step: u32,
    acted: bool,
    at: Instant,
    log: String,
    failed: bool,
    /// Scratch value carried between the act and check of a step.
    mark: u64,
}

impl CodeE2e {
    pub fn from_env() -> Option<CodeE2e> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Some(CodeE2e {
            dir: PathBuf::from(var("MYEDIT_E2E_CODE_DIR")?),
            work: PathBuf::from(var("MYEDIT_E2E_CODE_WORK")?),
            step: 0,
            acted: false,
            at: Instant::now(),
            log: String::new(),
            failed: false,
            mark: 0,
        })
    }

    fn check(&mut self, ok: bool, what: impl Into<String>) {
        self.log += &format!(
            "{} [{}] {}\n",
            if ok { "PASS" } else { "FAIL" },
            self.step,
            what.into()
        );
        self.failed |= !ok;
        // Written as it goes, so a hang shows where it stopped.
        let _ = fs::create_dir_all(&self.dir);
        let _ = fs::write(self.dir.join("code_log.txt"), &self.log);
    }

    fn next(&mut self) {
        self.step += 1;
        self.acted = false;
        self.at = Instant::now();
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

fn text(ctx: &Context, t: &str) {
    push(ctx, Event::Text(t.to_string()));
}

const NONE: Modifiers = Modifiers::NONE;
const CTRL: Modifiers = Modifiers::COMMAND;

impl MyEditApp {
    fn code_e2e_text(&self) -> String {
        let d = &self.tabs[self.active].doc;
        d.text(0..d.byte_len()).into_owned()
    }

    fn e2e_find(&self, s: &str) -> u64 {
        self.code_e2e_text().find(s).map_or(0, |i| i as u64)
    }

    fn e2e_caret(&mut self, off: u64) {
        let t = &mut self.tabs[self.active];
        t.ed.set_caret(&mut t.doc, off, false);
    }

    fn e2e_end(&mut self) {
        let t = &mut self.tabs[self.active];
        let n = t.doc.byte_len();
        t.ed.set_caret(&mut t.doc, n, false);
    }

    fn e2e_sel_text(&self) -> String {
        let t = &self.tabs[self.active];
        t.doc.text(t.ed.selection()).into_owned()
    }

    fn e2e_active_is(&self, name: &str) -> bool {
        self.tabs[self.active]
            .doc
            .path()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == name)
    }

    fn e2e_ready(&self) -> bool {
        matches!(self.tabs[self.active].doc.load_state(), LoadState::Ready)
    }

    /// Selects popup row `label` (completion) and presses Enter.
    fn e2e_pick_completion(&mut self, ctx: &Context, label: &str) -> bool {
        let Some(p) = &mut self.code.completion else {
            return false;
        };
        if p.waiting {
            return false;
        }
        let Some(row) = p.shown.iter().position(|&i| p.items[i].label == label) else {
            return false;
        };
        p.sel = row;
        push(ctx, key(Key::Enter, NONE));
        true
    }

    /// Called at the start of each frame, before the shortcut dispatcher.
    pub(super) fn code_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.code_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        let focused = ctx.memory(|m| m.has_focus(Editor::id()));
        if !focused && self.code.picker.is_none() && self.code.rename.is_none() {
            self.focus_editor = true;
        }
        // Small settle time between steps.
        if e.at.elapsed() < Duration::from_millis(250) {
            self.code_e2e = Some(e);
            return;
        }
        if !e.acted {
            if !focused && self.code.picker.is_none() && self.code.rename.is_none() && e.step > 0 {
                self.code_e2e = Some(e);
                return;
            }
            if self.code_e2e_act(&mut e, ctx) {
                e.acted = true;
                e.at = Instant::now();
            } else if e.at.elapsed() > STEP_TIMEOUT {
                let what = format!("step {} could not start", e.step);
                e.check(false, what);
                e.next();
            }
        } else if let Some((ok, what)) = self.code_e2e_check(&mut e, ctx) {
            e.check(ok, what);
            e.next();
        } else if e.at.elapsed() > STEP_TIMEOUT {
            let what = format!("step {} timed out", e.step);
            e.check(false, what);
            e.next();
        }
        self.code_e2e = Some(e);
    }

    /// Does the action of the current step; false = try again next frame.
    fn code_e2e_act(&mut self, e: &mut CodeE2e, ctx: &Context) -> bool {
        match e.step {
            // Document loaded and the fake server ready.
            0 => {
                let id = self.tabs[self.active].id;
                self.e2e_ready() && self.code.lsp.supports(id, "hoverProvider")
            }
            1 => true,
            // Hover (keyboard).
            2 => {
                let off = self.e2e_find("norma();") + 1;
                self.e2e_caret(off);
                push(ctx, key(Key::I, CTRL | Modifiers::SHIFT));
                true
            }
            // Definition.
            3 => {
                self.code.hover = None;
                let off = self.e2e_find("norma();") + 2;
                self.e2e_caret(off);
                push(ctx, key(Key::F12, NONE));
                true
            }
            // References.
            4 => {
                let off = self.e2e_find("norma();") + 1;
                self.e2e_caret(off);
                push(ctx, key(Key::F12, Modifiers::ALT | Modifiers::SHIFT));
                true
            }
            // Document symbols (picker) and the outline API.
            5 => {
                push(ctx, key(Key::O, Modifiers::ALT | Modifiers::SHIFT));
                true
            }
            // Format document.
            6 => {
                if self.code.picker.take().is_some() {
                    // The editor gets the focus back first.
                    self.focus_editor = true;
                    return false;
                }
                push(ctx, key(Key::F, Modifiers::ALT | Modifiers::SHIFT));
                true
            }
            // Code action quick fix on "error".
            7 => {
                let off = self.e2e_find("error") + 1;
                self.e2e_caret(off);
                push(ctx, key(Key::Period, CTRL));
                true
            }
            8 => {
                if self.code.actions.is_none() {
                    return false;
                }
                push(ctx, key(Key::Enter, NONE));
                true
            }
            // LSP completion.
            9 => {
                self.e2e_end();
                text(ctx, "\npri");
                true
            }
            10 => {
                push(ctx, key(Key::Space, CTRL));
                true
            }
            11 => self.e2e_pick_completion(ctx, "principal"),
            // Snippet item from the server, then its tab stops.
            12 => {
                text(ctx, "\nsalud");
                true
            }
            13 => {
                push(ctx, key(Key::Space, CTRL));
                true
            }
            14 => self.e2e_pick_completion(ctx, "saludo"),
            15 => {
                text(ctx, "adiós");
                true
            }
            16 => {
                self.code.completion = None;
                push(ctx, key(Key::Tab, NONE));
                true
            }
            17 => {
                text(ctx, "x");
                true
            }
            18 => {
                self.code.completion = None;
                push(ctx, key(Key::Tab, NONE));
                true
            }
            // Signature help.
            19 => {
                text(ctx, "\nsumar(1, ");
                true
            }
            20 => {
                push(ctx, key(Key::Space, CTRL | Modifiers::SHIFT));
                true
            }
            // Tab-prefix snippet at two carets with mirrored placeholders.
            21 => {
                self.code.signature = None;
                self.code.completion = None;
                self.e2e_end();
                text(ctx, "\n\n");
                true
            }
            22 => {
                let t = &mut self.tabs[self.active];
                let n = t.doc.byte_len();
                t.ed.set_selection_ranges(&mut t.doc, &[n - 1..n - 1, n..n], 0);
                text(ctx, "dbgp");
                true
            }
            23 => {
                self.code.completion = None;
                push(ctx, key(Key::Tab, NONE));
                true
            }
            24 => {
                text(ctx, "v");
                true
            }
            25 => {
                self.code.completion = None;
                push(ctx, key(Key::Tab, NONE));
                true
            }
            // Rename "principal".
            26 => {
                let off = self.e2e_find("principal();") + 2;
                self.e2e_caret(off);
                push(ctx, key(Key::F6, Modifiers::SHIFT));
                true
            }
            27 => {
                let Some(r) = &mut self.code.rename else {
                    return false;
                };
                r.text = "inicio".into();
                let (tab, at) = (r.tab, r.at);
                self.code.rename = None;
                self.code_do_rename(tab, at, "inicio".into());
                true
            }
            // Problems panel and next problem.
            28 => {
                push(ctx, key(Key::M, Modifiers::ALT | Modifiers::SHIFT));
                self.e2e_caret(0);
                let _ = self.run_command(ctx, "code.next_problem");
                true
            }
            // Tag jump from notes.txt.
            29 => {
                self.open_path(e.work.join("notes.txt"));
                if !self.e2e_ready() {
                    return false;
                }
                self.e2e_caret(3);
                push(ctx, key(Key::F10, NONE));
                true
            }
            // Word completion in a document without a server.
            30 => {
                self.open_path(e.work.join("notes.txt"));
                self.e2e_end();
                text(ctx, "\nsinte");
                true
            }
            31 => {
                push(ctx, key(Key::Space, CTRL));
                true
            }
            32 => self.e2e_pick_completion(ctx, "sintetico_largo"),
            // ctags fallback (C without a server).
            33 => {
                self.open_path(e.work.join("lib.c"));
                if !self.e2e_ready() {
                    return false;
                }
                let off = self.e2e_find("ayuda();") + 2;
                self.e2e_caret(off);
                push(ctx, key(Key::F12, NONE));
                true
            }
            // A huge file is never sent to the server.
            34 => {
                self.open_path(e.work.join("big.rs"));
                true
            }
            // Snippets stored under %APPDATA%\MyEdit\snippets.
            35 => {
                let dir = crate::code::snippets_ui::snippets_dir().unwrap();
                let def = myedit_lsp::snippet_file::SnippetDef {
                    name: "Prueba e2e".into(),
                    prefixes: vec!["e2eprueba".into()],
                    body: "// ${1:hola} $CURRENT_YEAR$0".into(),
                    description: "creado por la prueba".into(),
                    languages: vec!["rust".into()],
                };
                let r = myedit_lsp::snippet_file::save_user(&dir, &def, None);
                e.mark = u64::from(r.is_ok());
                self.code.snippets.reload();
                let _ = self.run_command(ctx, "code.snippets");
                true
            }
            36 => {
                let path = e.dir.join("code.bmp");
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                true
            }
            37 => {
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: PASS\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("code_log.txt"), &e.log);
                // The edited documents are left unsaved: quit without asking.
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
                true
            }
            _ => false,
        }
    }

    /// Checks the result of the current step (`None`: not yet).
    fn code_e2e_check(&mut self, e: &mut CodeE2e, _ctx: &Context) -> Option<(bool, String)> {
        let id = self.tabs[self.active].id;
        let s = e.step;
        match s {
            0 => Some((true, "documento cargado y servidor falso listo".into())),
            1 => {
                let n = self.code.lsp.diagnostics_of(id).len();
                let deco: Vec<String> = {
                    let t = &self.tabs[self.active];
                    t.ed.decorations()
                        .iter()
                        .map(|d| t.doc.text(d.range.clone()).into_owned())
                        .collect()
                };
                (n == 2 && deco.len() == 2).then(|| {
                    let ok =
                        deco.contains(&"error".to_string()) && deco.contains(&"TODO".to_string());
                    (
                        ok,
                        format!("diagnósticos subrayados tras emoji y CJK: {deco:?}"),
                    )
                })
            }
            2 => self
                .code
                .hover
                .as_ref()
                .filter(|h| !h.text.is_empty())
                .map(|h| (h.text.contains("**norma**"), format!("hover: {:?}", h.text))),
            3 => {
                let want = self.e2e_find("norma(&self)");
                let sel = self.tabs[self.active].ed.selection();
                (sel.start == want).then(|| {
                    (
                        self.e2e_sel_text() == "norma",
                        format!("definición seleccionada {sel:?}"),
                    )
                })
            }
            4 => self
                .code
                .locations
                .as_ref()
                .map(|l| (l.items.len() == 2, format!("{} referencias", l.items.len()))),
            5 => {
                let p = self.code.picker.as_ref()?;
                if p.waiting || p.items.is_empty() {
                    return None;
                }
                let names: Vec<&str> = p.items.iter().map(|i| i.label.as_str()).collect();
                let outline = self.code.outline(id).map_or(0, |o| o.symbols.len());
                Some((
                    names == ["Punto", "norma", "principal"] && outline == 3,
                    format!("símbolos {names:?}; esquema {outline}"),
                ))
            }
            6 => {
                let t = self.code_e2e_text();
                (!t.contains("TODO   "))
                    .then(|| (true, "formato: espacios finales quitados".into()))
            }
            7 => self.code.actions.as_ref().map(|a| {
                (
                    a.list.len() == 2,
                    format!("{} acciones de código", a.list.len()),
                )
            }),
            8 => {
                let t = self.code_e2e_text();
                (t.contains(" ok TODO"))
                    .then(|| (!t.contains("error"), "acción rápida aplicada".into()))
            }
            9 => Some((
                self.code_e2e_text().ends_with("\npri"),
                "texto escrito".into(),
            )),
            10 => self
                .code
                .completion
                .as_ref()
                .filter(|p| !p.waiting)
                .map(|p| {
                    let has = p.shown.iter().any(|&i| p.items[i].label == "principal");
                    (
                        has,
                        format!("completado LSP con {} sugerencias", p.shown.len()),
                    )
                }),
            11 => {
                let t = self.code_e2e_text();
                (t.ends_with("\nprincipal"))
                    .then(|| (self.code.completion.is_none(), "sugerencia aceptada".into()))
            }
            12 => Some((true, "prefijo del fragmento escrito".into())),
            13 => self
                .code
                .completion
                .as_ref()
                .filter(|p| !p.waiting)
                .map(|p| {
                    let has = p.shown.iter().any(|&i| p.items[i].label == "saludo");
                    (has, "fragmento del servidor ofrecido".into())
                }),
            14 => self.code.session.as_ref().map(|_| {
                (
                    self.e2e_sel_text() == "hola",
                    format!("primer marcador seleccionado: {:?}", self.e2e_sel_text()),
                )
            }),
            15 => self
                .code_e2e_text()
                .contains("println!(\"adiós, {}\"")
                .then(|| (true, "texto en el primer marcador".into())),
            16 => {
                (self.e2e_sel_text() == "nombre").then(|| (true, "Tab al segundo marcador".into()))
            }
            17 => self
                .code_e2e_text()
                .contains("println!(\"adiós, {}\", x);")
                .then(|| (true, "texto en el segundo marcador".into())),
            18 => self
                .code
                .session
                .is_none()
                .then(|| (true, "Tab hasta $0: fragmento completado".into())),
            19 => Some((true, "llamada escrita".into())),
            20 => self.code.signature.as_ref().map(|s| {
                let a = s.help.signatures[s.help.active].active_param;
                (a == Some(1), format!("ayuda de parámetros, activo {a:?}"))
            }),
            21 => Some((true, "líneas vacías".into())),
            22 => Some((
                self.tabs[self.active].ed.selection_count() == 2,
                "dos cursores con el prefijo".into(),
            )),
            23 => {
                let n = self.tabs[self.active].ed.selection_count();
                (self.code.session.is_some() && n == 4).then(|| {
                    (
                        self.e2e_sel_text() == "valor",
                        "fragmento con Tab en dos cursores, 4 marcadores reflejados".into(),
                    )
                })
            }
            24 => {
                let t = self.code_e2e_text();
                let n = t.matches("eprintln!(\"v = {:?}\", v);").count();
                (n == 2).then(|| (true, "los marcadores reflejados cambian juntos".into()))
            }
            25 => self
                .code
                .session
                .is_none()
                .then(|| (true, "Tab hasta $0 termina el fragmento".into())),
            26 => self
                .code
                .rename
                .as_ref()
                .map(|r| (r.old == "principal", "cuadro de cambio de nombre".into())),
            27 => {
                let t = self.code_e2e_text();
                (t.matches("inicio").count() == 3).then(|| {
                    (
                        !t.contains("principal"),
                        "nombre cambiado en 3 sitios".into(),
                    )
                })
            }
            28 => {
                let rows = self.code_problem_rows().len();
                (self.code.problems_open && self.e2e_sel_text() == "TODO").then(|| {
                    (
                        rows == 1,
                        format!("panel de problemas ({rows}) y problema siguiente"),
                    )
                })
            }
            29 => {
                if !self.e2e_active_is("main.rs") {
                    return None;
                }
                let t = &self.tabs[self.active];
                let want = t.doc.offset_of_line(3).unwrap_or(0) + 3;
                (t.ed.caret() == want).then(|| (true, "salto a etiqueta main.rs:4:4".into()))
            }
            30 => self
                .code_e2e_text()
                .ends_with("\nsinte")
                .then(|| (true, "notas: prefijo escrito".into())),
            31 => self.code.completion.as_ref().map(|p| {
                let has = p
                    .shown
                    .iter()
                    .any(|&i| p.items[i].label == "sintetico_largo");
                (has, "completar palabra sin servidor".into())
            }),
            32 => self
                .code_e2e_text()
                .ends_with("\nsintetico_largo")
                .then(|| (true, "palabra completada".into())),
            33 => {
                if !self.e2e_active_is("lib.c") {
                    return None;
                }
                let t = &self.tabs[self.active];
                (t.ed.caret() == 0 && self.code.lsp.server_of(id).is_none()).then(|| {
                    (
                        true,
                        "ir a la definición con el archivo tags (sin servidor)".into(),
                    )
                })
            }
            34 => {
                if !self.e2e_active_is("big.rs") || !self.e2e_ready() {
                    return None;
                }
                let msg = self
                    .message
                    .as_ref()
                    .map(|m| m.0.clone())
                    .unwrap_or_default();
                msg.contains("no se envía").then(|| {
                    (
                        self.code.lsp.server_of(id).is_none(),
                        format!("archivo enorme: {msg}"),
                    )
                })
            }
            35 => {
                let dir = crate::code::snippets_ui::snippets_dir().unwrap_or_default();
                let appdata = std::env::var_os("APPDATA")
                    .map(PathBuf::from)
                    .unwrap_or_default();
                let found = self
                    .code
                    .snippets
                    .by_prefix(Some("rust"), "e2eprueba")
                    .is_some();
                Some((
                    e.mark == 1
                        && found
                        && dir.join("rust.json").is_file()
                        && dir.starts_with(&appdata)
                        && self.code.snippets_window.open,
                    format!("fragmento de usuario guardado en {}", dir.display()),
                ))
            }
            36 => (e.at.elapsed() > Duration::from_millis(800)).then(|| (true, "captura".into())),
            _ => None,
        }
    }
}
