//! Test-only automation of the panels and web content features (cargo
//! feature `e2e`, never in release builds). Everything happens inside the
//! app (commands run through the registry, key events added to egui's own
//! input, screenshots from egui): no global input, no screen capture, no
//! network (the web panel loads local `file:` pages).
//!
//! * `MYEDIT_E2E_PANELS_DIR`: output folder (enables the script); writes
//!   `panels_log.txt` with one `PASS`/`FAIL` line per check and
//!   `RESULT: PASS|FAIL`, then closes the window.
//! * `MYEDIT_E2E_PANELS_DATA`: folder with `doc.md`, `app.log`,
//!   `otro.txt`, `borrar.txt`, `pagina1.html` and `pagina2.html` (written
//!   by tools/e2e_panels.ps1; the first four are opened on the command
//!   line).

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::panels::{markup_kind, Markup};
use super::ws_app::PasteMode;
use super::ws_ui::{Prefs, Section, WsDialog};
use super::{Dialog, MyEditApp};

pub struct PanelsE2e {
    dir: PathBuf,
    data: PathBuf,
    step: u32,
    at: Instant,
    started: Instant,
    log: String,
    failed: bool,
}

impl PanelsE2e {
    pub fn from_env() -> Option<PanelsE2e> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Some(PanelsE2e {
            dir: PathBuf::from(var("MYEDIT_E2E_PANELS_DIR")?),
            data: PathBuf::from(var("MYEDIT_E2E_PANELS_DATA")?),
            step: 0,
            at: Instant::now(),
            started: Instant::now(),
            log: String::new(),
            failed: false,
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

impl MyEditApp {
    fn pe_tab(&self, name: &str) -> Option<usize> {
        self.tabs.iter().position(|t| {
            t.doc
                .path()
                .and_then(|p| p.file_name())
                .is_some_and(|n| n == name)
        })
    }

    fn pe_activate(&mut self, name: &str) -> bool {
        match self.pe_tab(name) {
            Some(i) => {
                self.active = i;
                true
            }
            None => false,
        }
    }

    fn pe_text(&self) -> String {
        let d = &self.tabs[self.active].doc;
        d.text(0..d.byte_len()).into_owned()
    }

    fn pe_loaded(&self) -> bool {
        self.tabs
            .iter()
            .all(|t| matches!(t.doc.load_state(), LoadState::Ready))
    }

    fn pe_run(&mut self, ctx: &Context, e: &mut PanelsE2e, id: &str) {
        if let Err(m) = self.run_command(ctx, id) {
            e.check(false, format!("{id}: {m}"));
        }
    }

    pub(super) fn panels_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.panels_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        if e.started.elapsed() > Duration::from_secs(120) && e.step < 1000 {
            e.check(false, format!("timeout at step {}", e.step));
            e.step = 999;
        }
        self.panels_e2e_run(ctx, &mut e);
        if e.step == 999 {
            // Leave nothing to ask about when closing.
            self.panels.tails.clear();
            self.dialog = None;
            for t in &mut self.tabs {
                t.doc.mark_clean();
            }
            e.step = 1000;
        }
        if e.step == 1000 {
            e.log += if e.failed {
                "RESULT: FAIL\n"
            } else {
                "RESULT: PASS\n"
            };
            let _ = fs::create_dir_all(&e.dir);
            let _ = fs::write(e.dir.join("panels_log.txt"), &e.log);
            ctx.send_viewport_cmd(ViewportCommand::Close);
            e.step = 1001;
        }
        self.panels_e2e = Some(e);
    }

    fn panels_e2e_run(&mut self, ctx: &Context, e: &mut PanelsE2e) {
        match e.step {
            // --- Markdown editing and conversions ---
            0 if self.tabs.len() >= 4 && self.pe_loaded() && e.waited(600) => {
                let ok = self.pe_activate("doc.md");
                e.check(ok, "doc.md is open");
                let t = &self.tabs[self.active];
                e.check(
                    markup_kind(t) == Some(Markup::Markdown),
                    "doc.md is Markdown",
                );
                let text = self.pe_text();
                let at = text.find("palabra").unwrap_or(0) as u64;
                let t = &mut self.tabs[self.active];
                t.ed.select(&mut t.doc, at..at + 7);
                self.pe_run(ctx, e, "markup.bold");
                let text = self.pe_text();
                e.check(text.contains("**palabra**"), "Negrita wraps the selection");
                let t = &mut self.tabs[self.active];
                t.ed.set_caret(&mut t.doc, 0, false);
                self.pe_run(ctx, e, "markup.heading.2");
                e.check(
                    self.pe_text().starts_with("## Titulo"),
                    "Título 2 turns the first line into a heading",
                );
                self.pe_run(ctx, e, "edit.undo");
                e.check(
                    self.pe_text().starts_with("Titulo"),
                    "the heading is one undo step",
                );
                // A table at the end of the document.
                let pipes = self.pe_text().matches('|').count();
                let t = &mut self.tabs[self.active];
                let end = t.doc.byte_len();
                t.ed.set_caret(&mut t.doc, end, false);
                self.pe_run(ctx, e, "markup.table");
                let text = self.pe_text();
                e.check(
                    text.matches('|').count() >= pipes + 16 && text.contains("Columna 3"),
                    "Insertar tabla adds a 3-column table",
                );
                // Whole document Markdown -> HTML and back with undo.
                self.pe_run(ctx, e, "convert.md_to_html");
                let html = self.pe_text();
                e.check(
                    html.contains("<strong>palabra</strong>") && html.contains("<table>"),
                    "Markdown a HTML converts the document",
                );
                e.check(
                    markup_kind(&self.tabs[self.active]) == Some(Markup::Html),
                    "the converted document is highlighted as HTML",
                );
                // HTML editing: bold of the HTML selection.
                let at = html.find("Titulo").unwrap_or(0) as u64;
                let t = &mut self.tabs[self.active];
                t.ed.select(&mut t.doc, at..at + 6);
                self.pe_run(ctx, e, "markup.bold");
                e.check(
                    self.pe_text().contains("<strong>Titulo</strong>"),
                    "Negrita on HTML uses <strong>",
                );
                self.pe_run(ctx, e, "edit.undo");
                self.pe_run(ctx, e, "edit.undo");
                e.check(
                    self.pe_text().contains("**palabra**") && !self.pe_text().contains("<p>"),
                    "the conversion is undone in one step",
                );
                let md = crate::highlight::language_index("markdown");
                self.set_tab_language(self.active, md);
                e.next();
            }
            // --- Preview ---
            1 => {
                self.pe_run(ctx, e, "view.preview");
                e.check(
                    self.settings.panels.preview_open,
                    "Vista previa opens the side panel",
                );
                e.next();
            }
            2 if e.waited(500) => {
                let t = &self.tabs[self.active];
                let key = Some((t.id, t.doc.version()));
                let p = &self.panels.preview;
                e.check(
                    p.key == key
                        && p.kind == Some(Markup::Markdown)
                        && p.text.contains("**palabra**"),
                    format!(
                        "the preview renders the active document (empty: {:?})",
                        p.empty
                    ),
                );
                e.shot(ctx, "panels_preview.bmp");
                self.pe_run(ctx, e, "view.open_docs");
                e.next();
            }
            3 if e.waited(500) => {
                e.check(
                    self.settings.panels.open_docs_open,
                    "Documentos abiertos opens",
                );
                e.shot(ctx, "panels_docs.bmp");
                // --- Tail ---
                let ok = self.pe_activate("app.log");
                e.check(ok, "app.log is open");
                self.pe_run(ctx, e, "file.follow");
                e.check(self.is_following(), "Seguir el final del archivo is on");
                let p = e.data.join("app.log");
                let r = fs::OpenOptions::new()
                    .append(true)
                    .open(&p)
                    .and_then(|mut f| f.write_all(b"nueva linea 1\nnueva linea 2\n"));
                e.check(r.is_ok(), "appended to app.log");
                e.next();
            }
            4 if self.pe_text().ends_with("nueva linea 2\n") && e.waited(200) => {
                let t = &self.tabs[self.active];
                e.check(
                    !t.doc.is_dirty(),
                    "followed appends leave the document clean",
                );
                e.check(
                    t.ed.caret() == t.doc.byte_len(),
                    "the caret follows the end of the file",
                );
                let r = fs::remove_file(e.data.join("borrar.txt"));
                e.check(r.is_ok(), "deleted borrar.txt on disk");
                e.next();
            }
            5 if self
                .panels
                .notes
                .iter()
                .any(|n| n.text.contains("borrar.txt") && n.text.contains("borrado")) =>
            {
                let n = self
                    .panels
                    .notes
                    .iter()
                    .find(|n| n.text.contains("borrar.txt"))
                    .cloned();
                e.check(
                    n.as_ref()
                        .is_some_and(|n| n.warn && n.deleted_tab.is_some() && !n.seen),
                    "the notification bar warns that borrar.txt was deleted",
                );
                e.shot(ctx, "panels_notes.bmp");
                e.next();
            }
            // --- Bookmarks kept after closing ---
            6 if e.waited(400) => {
                let ok = self.pe_activate("otro.txt");
                e.check(ok, "otro.txt is open");
                let t = &mut self.tabs[self.active];
                let at = t.doc.offset_of_line(2).unwrap_or(0);
                t.ed.set_caret(&mut t.doc, at, false);
                self.pe_run(ctx, e, "bookmark.toggle");
                e.check(
                    self.tabs[self.active].bookmarks.lines() == [2],
                    "bookmark on line 3",
                );
                self.pe_run(ctx, e, "file.close_tab");
                e.check(self.pe_tab("otro.txt").is_none(), "otro.txt closed");
                let store = crate::bookmark_store::store_path();
                e.check(
                    store.as_ref().is_some_and(|p| {
                        fs::read_to_string(p).is_ok_and(|s| s.contains("otro.txt"))
                    }),
                    format!("bookmarks.json keeps the bookmarks ({store:?})"),
                );
                self.open_path(e.data.join("otro.txt"));
                e.next();
            }
            7 if self.pe_loaded() && e.waited(400) => {
                let i = self.pe_tab("otro.txt");
                e.check(
                    i.is_some_and(|i| self.tabs[i].bookmarks.lines() == [2]),
                    "reopening otro.txt brings its bookmark back",
                );
                // --- New and paste variants ---
                self.paste_transformed(PasteMode::NewHtml, "# T\n\ntexto");
                e.check(
                    self.pe_text().contains("<h1>T</h1>")
                        && markup_kind(&self.tabs[self.active]) == Some(Markup::Html),
                    "Nuevo y pegar como HTML",
                );
                self.paste_transformed(PasteMode::NewMarkdown, "<p>a <b>b</b></p>");
                e.check(
                    self.pe_text().contains("**b**")
                        && markup_kind(&self.tabs[self.active]) == Some(Markup::Markdown),
                    format!("Nuevo y pegar como Markdown ({:?})", self.pe_text()),
                );
                self.paste_transformed(PasteMode::NewQuoted, "x\ny");
                let q = self.pe_text();
                e.check(
                    q.starts_with("> x") && q.contains("> y"),
                    "Nuevo y pegar como cita",
                );
                let n = self.tabs.len();
                self.new_with_encoding(myedit_core::Encoding::Utf16Le);
                e.check(
                    self.tabs.len() == n + 1
                        && self.tabs[self.active].doc.encoding() == myedit_core::Encoding::Utf16Le,
                    "Nuevo con codificación",
                );
                self.pe_run(ctx, e, "file.new_menu");
                e.check(
                    self.panels.new_menu.is_some(),
                    "Ctrl+Alt+N opens the Nuevo menu",
                );
                e.next();
            }
            8 if e.waited(400) => {
                e.shot(ctx, "panels_newmenu.bmp");
                e.next();
            }
            9 if e.waited(300) => {
                ctx.input_mut(|i| {
                    i.events.push(Event::Key {
                        key: Key::Escape,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    })
                });
                e.next();
            }
            10 if e.waited(200) => {
                e.check(self.panels.new_menu.is_none(), "Esc closes the Nuevo menu");
                // --- Web panel (local pages only) ---
                let u = url::Url::from_file_path(e.data.join("pagina1.html"))
                    .map(|u| u.to_string())
                    .unwrap_or_default();
                self.web_navigate(ctx, u, true);
                e.next();
            }
            11 if self.panels.web.page.is_some() => {
                let p = self
                    .panels
                    .web
                    .page
                    .clone()
                    .unwrap_or_else(|| unreachable!());
                e.check(
                    p.title == "Pagina uno" && p.markdown.contains("**importante**"),
                    format!("the web panel shows pagina1.html ({:?})", p.title),
                );
                // A click on its relative link.
                self.follow_links(ctx, Some(&p.url), vec!["pagina2.html".into()]);
                e.next();
            }
            12 if self
                .panels
                .web
                .page
                .as_ref()
                .is_some_and(|p| p.title == "Pagina dos") =>
            {
                e.check(true, "following a link loads pagina2.html in the panel");
                e.check(
                    self.panels.web.history.can_back(),
                    "the history can go back",
                );
                if let Some(u) = self.panels.web.history.back() {
                    self.web_navigate(ctx, u, false);
                }
                e.next();
            }
            13 if self
                .panels
                .web
                .page
                .as_ref()
                .is_some_and(|p| p.title == "Pagina uno") =>
            {
                e.check(self.panels.web.history.can_forward(), "back keeps forward");
                e.shot(ctx, "panels_web.bmp");
                // --- Smooth scrolling and limits ---
                self.pe_run(ctx, e, "view.smooth_scroll");
                e.next();
            }
            14 if e.waited(100) => {
                e.check(
                    !crate::editor::SMOOTH_SCROLL.load(Ordering::Relaxed),
                    "Desplazamiento suave off",
                );
                self.pe_run(ctx, e, "view.smooth_scroll");
                self.settings.panels.find_all_millions = 3;
                self.settings.panels.undo_memory_mb = 50;
                e.next();
            }
            15 if e.waited(100) => {
                e.check(
                    crate::editor::SMOOTH_SCROLL.load(Ordering::Relaxed),
                    "Desplazamiento suave back on",
                );
                e.check(
                    crate::panel_settings::find_all_cap() == 3_000_000,
                    "the Buscar todas limit applies",
                );
                e.check(
                    self.tabs.iter().all(|t| t.doc.undo_limit() == 50 << 20),
                    "the undo limit applies to every tab",
                );
                self.settings.panels = Default::default();
                self.dialog = Some(Dialog::Workspace(WsDialog::Prefs(Prefs {
                    section: Section::Paneles,
                    ..Default::default()
                })));
                e.next();
            }
            16 if e.waited(500) => {
                e.shot(ctx, "panels_prefs.bmp");
                e.next();
            }
            17 if e.waited(400) => {
                self.dialog = None;
                e.check(
                    crate::panel_settings::find_all_cap() == myedit_core::DEFAULT_RESULT_CAP,
                    "limits back to their defaults",
                );
                e.step = 999;
            }
            _ => {}
        }
    }
}
