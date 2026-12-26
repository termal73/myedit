//! Panels and web content (child module of `app`): Markdown / HTML
//! preview, the integrated web panel, the open documents panel, the
//! notification bar, following a growing file (tail) with deletion
//! warnings, bookmarks kept per file after their tab closes, the "Nuevo"
//! pop-up menu and new-and-paste variants, and the memory / thread limits
//! of Preferencias › Paneles y memoria.
//!
//! The text logic lives in `markup.rs`, `web.rs`, `tail.rs`,
//! `bookmark_store.rs` and `panel_settings.rs`; commands are registered
//! in `panels_commands.rs`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use eframe::egui::{
    self, Align, Button, Context, Id, Key, Layout, OutputCommand, RichText, ScrollArea, TextEdit,
    Ui,
};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use myedit_core::{Document, Encoding, LoadState};

use super::{MyEditApp, Tab};
use crate::bookmark_store::Persisted;
use crate::editor::{edit_error_text, EditorOutput};
use crate::highlight::LANGUAGES;
use crate::markup::{self, Inline};
use crate::panel_settings::{self, PanelSettings};
use crate::tail::{Reload, Step, Tail};
use crate::web::{self, History, Loading, Page};

/// Notifications kept by the bar.
const MAX_NOTES: usize = 50;
/// Seconds between the checks for deleted files.
const GONE_EVERY: f64 = 2.0;
/// Largest text the Markdown / HTML editing commands rewrite at once.
const MAX_MARKUP_EDIT: u64 = 16 << 20;
/// Largest text converted by Convertir › Markdown y HTML.
const MAX_CONVERT: u64 = 32 << 20;
/// Previews up to this size scroll with the editor (bigger ones render
/// only their visible part).
const SYNC_PREVIEW: usize = 256 << 10;
/// Seconds between preview rebuilds while typing.
const PREVIEW_DEBOUNCE: f64 = 0.25;

/// A markup language the preview and the editing commands know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Markup {
    Markdown,
    Html,
}

/// What the side panel shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Side {
    #[default]
    Preview,
    Web,
}

/// One message of the notification bar.
#[derive(Clone, Debug)]
pub(super) struct Note {
    pub text: String,
    pub warn: bool,
    pub seen: bool,
    /// A file deleted under this tab (offers Guardar / Cerrar).
    pub deleted_tab: Option<u64>,
}

#[derive(Default)]
pub(super) struct PreviewState {
    /// Tab id and document version the text was built from.
    pub key: Option<(u64, u64)>,
    /// Markdown rendered (an HTML document converted).
    pub text: String,
    pub kind: Option<Markup>,
    /// Why there is nothing to render.
    pub empty: Option<String>,
    built: f64,
    cache: CommonMarkCache,
    content_h: f32,
    view_h: f32,
    last_top: Option<(u64, u64)>,
}

#[derive(Default)]
pub(super) struct WebState {
    pub history: History,
    pub page: Option<Page>,
    pub loading: Option<Loading>,
    pub error: Option<String>,
    pub address: String,
    pub focus: bool,
    cache: CommonMarkCache,
    to_top: bool,
}

#[derive(Default)]
pub(super) struct PanelsState {
    /// Followed tabs (by id).
    pub tails: HashMap<u64, Tail>,
    next_tail_poll: f64,
    /// Tabs whose file is gone (already notified).
    gone: HashSet<u64>,
    next_gone_check: f64,
    /// Bookmarks of closed files.
    pub store: Persisted,
    /// Tabs that may get their bookmarks from the store once loaded.
    pub recall: HashSet<u64>,
    pub notes: VecDeque<Note>,
    /// Settings whose limits are in force.
    applied: Option<PanelSettings>,
    undo_applied: HashSet<u64>,
    pub side: Side,
    pub preview: PreviewState,
    pub web: WebState,
    pub docs_filter: String,
    /// Where the "Nuevo" pop-up menu is open.
    pub new_menu: Option<egui::Pos2>,
}

/// The markup language of `t` (highlighting language, else content).
pub(super) fn markup_kind(t: &Tab) -> Option<Markup> {
    let mut id = LANGUAGES[t.ed.display.hl.language()].id;
    if t.ed.display.hl.manual().is_none() {
        // Detection by extension may not have run yet (tab never drawn).
        let ext = t
            .doc
            .path()
            .and_then(Path::extension)
            .map(|e| e.to_string_lossy().to_ascii_lowercase());
        if let Some(l) = ext.and_then(|e| {
            LANGUAGES
                .iter()
                .find(|l| matches!(l.id, "markdown" | "html") && l.exts.contains(&e.as_str()))
        }) {
            id = l.id;
        }
    }
    match id {
        "markdown" => Some(Markup::Markdown),
        "html" => Some(Markup::Html),
        _ if t.doc.path().is_none() && t.doc.byte_len() > 0 => {
            let n = t.doc.byte_len().min(4096);
            markup::looks_like_html(&t.doc.text(0..n)).then_some(Markup::Html)
        }
        _ => None,
    }
}

/// Whole lines covered by `r` (a selection ending at a line start leaves
/// that line out), without the last line's break.
fn line_span(doc: &Document, r: Range<u64>) -> Option<Range<u64>> {
    let l0 = doc.line_of_offset(r.start)?;
    let mut l1 = doc.line_of_offset(r.end)?;
    if r.end > r.start && l1 > l0 && doc.offset_of_line(l1) == Some(r.end) {
        l1 -= 1;
    }
    Some(doc.offset_of_line(l0)?..doc.line_range(l1)?.end)
}

/// The run of table lines (`|...`) around the caret's line.
fn table_around(doc: &Document, caret: u64) -> Option<Range<u64>> {
    let is_row = |l: u64| {
        doc.line_range(l)
            .is_some_and(|r| doc.text(r).trim_start().starts_with('|'))
    };
    let at = doc.line_of_offset(caret)?;
    if !is_row(at) {
        return None;
    }
    let (mut a, mut b) = (at, at);
    while a > 0 && at - a < 10_000 && is_row(a - 1) {
        a -= 1;
    }
    while b - at < 10_000 && is_row(b + 1) {
        b += 1;
    }
    Some(doc.offset_of_line(a)?..doc.line_range(b)?.end)
}

/// The `file:` URL of a document's path (base of its relative links).
fn file_url(p: &Path) -> Option<String> {
    url::Url::from_file_path(p).ok().map(|u| u.to_string())
}

/// What a click on a link of the preview or the web panel does.
enum LinkTarget {
    Web(String),
    File(PathBuf),
    Ignore,
}

/// Deepest nesting the preview shows (the viewer calls itself per level).
const MAX_MD_DEPTH: usize = 64;

fn md_depth_over(text: &str, max: usize) -> bool {
    use pulldown_cmark::{Event, Options, Parser};
    let mut depth = 0usize;
    Parser::new_ext(text, Options::all()).any(|e| {
        match e {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        depth > max
    })
}

fn link_target(base: Option<&str>, href: &str) -> LinkTarget {
    let followable = |u: &String| u.starts_with("http") || u.starts_with("file:");
    let Some(u) = web::resolve(base, href).or_else(|| web::normalize(href).filter(followable))
    else {
        return LinkTarget::Ignore;
    };
    if base.is_some_and(|b| web::same_page(b, &u)) {
        return LinkTarget::Ignore;
    }
    if u.starts_with("file:") {
        // A web page never opens files of this computer (or of a share).
        if base.is_some_and(|b| b.starts_with("http")) {
            return LinkTarget::Ignore;
        }
        let parsed = url::Url::parse(&u).ok();
        return match parsed.and_then(|p| p.to_file_path().ok()) {
            Some(p) => LinkTarget::File(p),
            None => LinkTarget::Ignore,
        };
    }
    LinkTarget::Web(u)
}

impl MyEditApp {
    // ------------------------------------------------------------------
    // Per frame
    // ------------------------------------------------------------------

    /// Settings, limits, followed files, deleted files, bookmarks of
    /// reopened files, the web panel's loads. Early in the frame.
    pub(super) fn panels_before_frame(&mut self, ctx: &Context, now: f64) {
        if self.panels.applied.as_ref() != Some(&self.settings.panels) {
            let s = self.settings.panels.clone();
            panel_settings::apply_limits(&s);
            crate::editor::SMOOTH_SCROLL.store(s.smooth_scroll, Ordering::Relaxed);
            self.panels.undo_applied.clear();
            self.panels.applied = Some(s);
        }
        let (mem, disk) = (
            self.settings.panels.undo_memory_bytes(),
            self.settings.panels.undo_disk_bytes(),
        );
        for t in &mut self.tabs {
            if self.panels.undo_applied.insert(t.id) {
                t.doc.set_undo_limit(mem);
                t.doc.set_undo_disk_limit(disk);
            }
        }
        self.panels_poll_tails(ctx, now);
        self.panels_check_gone(ctx, now);
        self.panels_recall_bookmarks();
        self.panels_poll_web();
    }

    fn panels_poll_tails(&mut self, ctx: &Context, now: f64) {
        if self.panels.tails.is_empty() {
            return;
        }
        let every = f64::from(self.settings.panels.tail_interval_ms) / 1000.0;
        if now < self.panels.next_tail_poll {
            ctx.request_repaint_after(Duration::from_secs_f64(self.panels.next_tail_poll - now));
            return;
        }
        self.panels.next_tail_poll = now + every;
        ctx.request_repaint_after(Duration::from_secs_f64(every));
        let ids: Vec<u64> = self.panels.tails.keys().copied().collect();
        for id in ids {
            let Some(i) = self.tab_index(id) else {
                self.panels.tails.remove(&id);
                continue;
            };
            let Some(path) = self.tabs[i].doc.path().map(Path::to_path_buf) else {
                self.panels.tails.remove(&id);
                continue;
            };
            let tab = &mut self.tabs[i];
            let at_end = tab.ed.caret() == tab.doc.byte_len();
            let Some(tail) = self.panels.tails.get_mut(&id) else {
                continue;
            };
            let step = tail.poll(&mut tab.doc, &path);
            if step != Step::Gone && self.panels.gone.remove(&id) {
                let name = tab.title();
                self.panels_note(
                    format!("«{name}» ha vuelto a aparecer en disco"),
                    false,
                    None,
                );
            }
            match step {
                Step::Appended { .. } => {
                    let tab = &mut self.tabs[i];
                    tab.mark_results_stale();
                    tab.ext_changed = false;
                    if at_end {
                        let end = tab.doc.byte_len();
                        tab.ed.set_caret(&mut tab.doc, end, false);
                    }
                }
                Step::Reload(why) => {
                    let name = self.tabs[i].title();
                    if self.reload_tab(i) {
                        if let Some(t) = self.panels.tails.get_mut(&id) {
                            t.note_reloaded(&path);
                        }
                        let tab = &mut self.tabs[i];
                        if at_end {
                            tab.ed.set_caret(&mut tab.doc, u64::MAX, false);
                        }
                        let what = match why {
                            Reload::Truncated => "se ha vaciado o acortado",
                            Reload::Rotated => "se ha sustituido (rotación)",
                            Reload::Large => "ha crecido mucho de golpe",
                            Reload::Changed => "ha cambiado",
                        };
                        if why != Reload::Changed && why != Reload::Large {
                            self.panels_note(
                                format!("«{name}» {what}: se ha vuelto a cargar"),
                                false,
                                None,
                            );
                        }
                    } else {
                        self.panels.tails.remove(&id);
                    }
                }
                Step::Gone => {
                    if self.panels.gone.insert(id) {
                        let name = self.tabs[i].title();
                        self.panels_note(
                            format!("«{name}» se ha borrado o movido en disco; el seguimiento espera a que vuelva a existir"),
                            true,
                            Some(id),
                        );
                    }
                }
                Step::Dirty => {
                    self.panels.tails.remove(&id);
                    let name = self.tabs[i].title();
                    self.panels_note(
                        format!("Seguimiento de «{name}» detenido: el documento tiene cambios sin guardar"),
                        true,
                        None,
                    );
                }
                Step::Idle | Step::NotReady => {}
            }
        }
    }

    /// Explicit warning when the file of an open tab disappears.
    fn panels_check_gone(&mut self, ctx: &Context, now: f64) {
        if now < self.panels.next_gone_check {
            return;
        }
        self.panels.next_gone_check = now + GONE_EVERY;
        ctx.request_repaint_after(Duration::from_secs_f64(GONE_EVERY));
        let mut notes = Vec::new();
        for t in &self.tabs {
            if self.panels.tails.contains_key(&t.id) {
                continue; // reported by the tail
            }
            let Some(p) = t.doc.path() else { continue };
            if p.exists() {
                if self.panels.gone.remove(&t.id) {
                    notes.push((
                        format!("«{}» ha vuelto a aparecer en disco", t.title()),
                        false,
                        None,
                    ));
                }
            } else if self.panels.gone.insert(t.id) {
                notes.push((
                    format!(
                        "«{}» se ha borrado o movido en disco (Guardar lo vuelve a crear)",
                        t.title()
                    ),
                    true,
                    Some(t.id),
                ));
            }
        }
        let live: HashSet<u64> = self.tabs.iter().map(|t| t.id).collect();
        self.panels.gone.retain(|id| live.contains(id));
        for (n, w, tab) in notes {
            self.panels_note(n, w, tab);
        }
    }

    /// Bookmarks saved when a file's tab was closed come back when it is
    /// reopened (unless the session already restored some).
    fn panels_recall_bookmarks(&mut self) {
        if self.panels.recall.is_empty() {
            return;
        }
        let days = self.settings.panels.bookmark_days;
        let ids: Vec<u64> = self.panels.recall.iter().copied().collect();
        for id in ids {
            let Some(i) = self.tab_index(id) else {
                self.panels.recall.remove(&id);
                continue;
            };
            let t = &self.tabs[i];
            if !matches!(t.doc.load_state(), LoadState::Ready)
                || t.ws.restore.is_some()
                || t.ws.pending.is_some()
            {
                continue;
            }
            self.panels.recall.remove(&id);
            if !t.bookmarks.is_empty() {
                continue;
            }
            let Some(path) = t.doc.path().map(Path::to_path_buf) else {
                continue;
            };
            if let Some(saved) = self.panels.store.recall(&path, days) {
                let t = &mut self.tabs[i];
                let rep = t.bookmarks.restore(&t.doc, &saved);
                let name = t.title();
                self.set_message(format!(
                    "«{name}»: {} marcadores recuperados de la última vez",
                    rep.placed + rep.moved
                ));
            }
        }
        self.panels.store.flush();
    }

    /// A tab is about to close: its bookmarks are kept for next time.
    pub(super) fn panels_tab_closing(&mut self, idx: usize) {
        let t = &self.tabs[idx];
        self.panels.tails.remove(&t.id);
        self.panels.gone.remove(&t.id);
        self.panels.recall.remove(&t.id);
        self.panels.undo_applied.remove(&t.id);
        self.panels_remember(idx);
        self.panels.store.flush();
    }

    fn panels_remember(&mut self, idx: usize) {
        let t = &self.tabs[idx];
        let days = self.settings.panels.bookmark_days;
        if let (Some(p), true) = (
            t.doc.path(),
            matches!(t.doc.load_state(), LoadState::Ready) && !t.doc.is_dirty(),
        ) {
            let marks = t.bookmarks.save(&t.doc);
            self.panels.store.remember(p, marks, days);
        }
    }

    /// Window closing: the bookmarks of every open file are kept too.
    pub(super) fn panels_on_exit(&mut self) {
        for i in 0..self.tabs.len() {
            self.panels_remember(i);
        }
        self.panels.store.flush();
    }

    /// A new tab of a file was opened.
    pub(super) fn panels_after_open(&mut self, idx: usize) {
        if self.settings.panels.bookmark_days > 0 {
            self.panels.recall.insert(self.tabs[idx].id);
        }
    }

    pub(super) fn panels_note(&mut self, text: String, warn: bool, deleted_tab: Option<u64>) {
        self.panels.notes.push_back(Note {
            text,
            warn,
            seen: false,
            deleted_tab,
        });
        while self.panels.notes.len() > MAX_NOTES {
            self.panels.notes.pop_front();
        }
    }

    // ------------------------------------------------------------------
    // Following (tail)
    // ------------------------------------------------------------------

    pub(super) fn is_following(&self) -> bool {
        self.panels.tails.contains_key(&self.tabs[self.active].id)
    }

    pub(super) fn toggle_follow(&mut self) {
        let t = &self.tabs[self.active];
        let (id, name) = (t.id, t.title());
        if self.panels.tails.remove(&id).is_some() {
            self.set_message(format!("Seguimiento de «{name}» desactivado"));
            return;
        }
        if t.doc.is_dirty() {
            self.set_message("Guarda o descarta los cambios antes de seguir el archivo");
            return;
        }
        // A mapped file cannot be written by others: follow a local copy.
        if !t.doc.is_local_copy() {
            self.tabs[self.active].doc.set_force_local_copy(true);
            if !self.reload_tab(self.active) {
                return;
            }
        }
        self.panels.tails.insert(id, Tail::default());
        self.panels.next_tail_poll = 0.0;
        let t = &mut self.tabs[self.active];
        let end = t.doc.byte_len();
        t.ed.set_caret(&mut t.doc, end, false);
        self.set_message(format!(
            "Siguiendo «{name}»: lo que se añada al archivo aparece al final"
        ));
    }

    // ------------------------------------------------------------------
    // Markdown / HTML editing
    // ------------------------------------------------------------------

    /// Rewrites the selection (`lines`: its whole lines) with `f(text, nl,
    /// kind)`, which returns the new text and where the caret goes in it
    /// (`None`: the new text stays selected). One undo step.
    pub(super) fn markup_edit(
        &mut self,
        lines: bool,
        f: impl FnOnce(&str, &str, Markup) -> (String, Option<usize>),
    ) {
        let replacing = self
            .replace_job
            .as_ref()
            .is_some_and(|j| j.tab == self.tabs[self.active].id);
        let tab = &mut self.tabs[self.active];
        let kind = markup_kind(tab).unwrap_or(Markup::Markdown);
        let sel = tab.ed.selection();
        let r = if lines {
            match line_span(&tab.doc, sel) {
                Some(r) => r,
                None => {
                    self.set_message("Espera a que termine de indexarse el documento");
                    return;
                }
            }
        } else {
            sel
        };
        self.markup_replace(r, replacing, |t, nl| f(t, nl, kind));
    }

    /// Replaces `r` of the active tab with `f(text, nl)`.
    fn markup_replace(
        &mut self,
        r: Range<u64>,
        replacing: bool,
        f: impl FnOnce(&str, &str) -> (String, Option<usize>),
    ) {
        if r.end - r.start > MAX_MARKUP_EDIT {
            self.set_message("La selección es demasiado grande para esta orden (máximo 16 MB)");
            return;
        }
        let tab = &mut self.tabs[self.active];
        if let Err(e) = tab.check_edit_range(replacing, &r) {
            self.set_message(e);
            return;
        }
        let text = tab.doc.text(r.clone()).into_owned();
        let nl = tab.doc.newline();
        let (new, caret) = f(&text, nl);
        if new == text {
            return;
        }
        match tab.doc.apply_edits(&[(r.clone(), new.as_str())]) {
            Ok(()) => {
                match caret {
                    Some(c) => tab.ed.set_caret(&mut tab.doc, r.start + c as u64, false),
                    None => tab
                        .ed
                        .select(&mut tab.doc, r.start..r.start + new.len() as u64),
                }
                tab.clear_matches();
                self.editor_output(EditorOutput {
                    edited: true,
                    ..Default::default()
                });
            }
            Err(e) => self.set_message(edit_error_text(e)),
        }
    }

    pub(super) fn markup_inline(&mut self, style: Inline) {
        self.markup_edit(false, |t, _, k| match k {
            Markup::Markdown => markup::toggle_inline(t, style),
            Markup::Html => markup::html_toggle_inline(t, style),
        });
    }

    pub(super) fn markup_heading(&mut self, level: u8) {
        self.markup_edit(true, |t, _, k| match k {
            Markup::Markdown => (markup::set_heading(t, level), None),
            Markup::Html => (markup::html_set_heading(t, level), None),
        });
    }

    pub(super) fn markup_link(&mut self, image: bool) {
        self.markup_edit(false, |t, _, k| {
            let (s, c) = match k {
                Markup::Markdown => markup::link(t, "", image),
                Markup::Html => markup::html_link(t, "", image),
            };
            (s, Some(c))
        });
    }

    /// Inserts a table at the caret (on a line of its own).
    pub(super) fn markup_table(&mut self) {
        let tab = &self.tabs[self.active];
        let c = tab.ed.caret();
        let line = tab.doc.line_of_offset(c);
        let at_line_start = line.and_then(|l| tab.doc.offset_of_line(l)) == Some(c);
        // A blank line before it (a table right after a paragraph or a
        // list item would belong to it).
        let prev_blank = match line {
            Some(l) if l > 0 => tab
                .doc
                .line_range(l - 1)
                .is_none_or(|r| tab.doc.text(r).trim().is_empty()),
            _ => true,
        };
        self.markup_edit(false, |_, nl, k| {
            let t = match k {
                Markup::Markdown => markup::table(2, 3, nl),
                Markup::Html => markup::html_table(2, 3, nl),
            };
            let s = match (at_line_start, prev_blank) {
                (true, true) => t,
                (true, false) => format!("{nl}{t}"),
                (false, _) => format!("{nl}{nl}{t}"),
            };
            let end = s.len();
            (s, Some(end))
        });
    }

    /// Aligns the Markdown table of the selection or around the caret.
    pub(super) fn markup_format_table(&mut self) {
        let tab = &self.tabs[self.active];
        let sel = tab.ed.selection();
        let r = if sel.is_empty() {
            table_around(&tab.doc, sel.start)
        } else {
            line_span(&tab.doc, sel)
        };
        let Some(r) = r else {
            self.set_message("El cursor no está en una tabla de Markdown");
            return;
        };
        let mut ok = true;
        self.markup_replace(r, false, |t, _| match markup::format_table(t) {
            Some(s) => (s, None),
            None => {
                ok = false;
                (t.to_string(), None)
            }
        });
        if !ok {
            self.set_message("No es una tabla de Markdown (falta la fila separadora | --- |)");
        }
    }

    /// Inserts a table of contents of the document's headings.
    pub(super) fn markup_toc(&mut self) {
        let tab = &self.tabs[self.active];
        let len = tab.doc.byte_len();
        if len > MAX_CONVERT || !matches!(tab.doc.load_state(), LoadState::Ready) {
            self.set_message("El documento es demasiado grande o aún se está cargando");
            return;
        }
        let md = tab.doc.text(0..len).into_owned();
        if markup::headings(&md).is_empty() {
            self.set_message("El documento no tiene títulos (# Título)");
            return;
        }
        self.markup_edit(false, |_, nl, _| {
            let t = markup::toc(&md, nl);
            let n = t.len();
            (t, Some(n))
        });
    }

    /// Convertir › Markdown y HTML: the selection, or the whole document.
    pub(super) fn markup_convert(&mut self, f: fn(&str) -> String, lang: Option<&str>) {
        let tab = &self.tabs[self.active];
        let sel = tab.ed.selection();
        let whole = sel.is_empty();
        if whole && !matches!(tab.doc.load_state(), LoadState::Ready) {
            self.set_message("Espera a que termine de cargarse el documento");
            return;
        }
        let r = if whole { 0..tab.doc.byte_len() } else { sel };
        if r.end - r.start > MAX_CONVERT {
            self.set_message("Demasiado texto para convertir (máximo 32 MB)");
            return;
        }
        let replacing = self.replace_job.as_ref().is_some_and(|j| j.tab == tab.id);
        let before = self.tabs[self.active].doc.version();
        self.markup_replace(r, replacing, |t, nl| {
            let mut s = f(t);
            if nl != "\n" {
                s = s.replace("\r\n", "\n").replace('\n', nl);
            }
            (s, None)
        });
        if whole && self.tabs[self.active].doc.version() != before {
            if let Some(l) = lang.and_then(crate::highlight::language_index) {
                self.set_tab_language(self.active, Some(l));
            }
        }
    }

    /// Markdown of the active document as a whole HTML page in a new tab.
    pub(super) fn markup_html_page(&mut self) {
        let tab = &self.tabs[self.active];
        let sel = tab.ed.selection();
        let r = if sel.is_empty() {
            0..tab.doc.byte_len()
        } else {
            sel
        };
        if r.end - r.start > MAX_CONVERT {
            self.set_message("Demasiado texto para convertir (máximo 32 MB)");
            return;
        }
        let md = tab.doc.text(r).into_owned();
        let title = tab.doc.path().and_then(Path::file_stem).map_or_else(
            || "Documento".to_string(),
            |s| s.to_string_lossy().into_owned(),
        );
        let page = markup::md_to_html_page(&md, &title);
        self.new_tab_with(&page);
        if let Some(l) = crate::highlight::language_index("html") {
            self.set_tab_language(self.active, Some(l));
        }
    }

    // ------------------------------------------------------------------
    // New and paste variants
    // ------------------------------------------------------------------

    /// A new tab with `text` and highlighting language `lang`.
    pub(super) fn new_tab_lang(&mut self, text: &str, lang: &str) {
        self.new_tab_with(text);
        if let Some(l) = crate::highlight::language_index(lang) {
            self.set_tab_language(self.active, Some(l));
        }
    }

    /// "Nuevo y pegar como HTML": HTML as is, anything else as Markdown.
    pub(super) fn new_paste_html(&mut self, text: &str) {
        let html = if markup::looks_like_html(text) || text.trim_start().starts_with('<') {
            text.to_string()
        } else {
            markup::md_to_html(text)
        };
        self.new_tab_lang(&html, "html");
    }

    /// "Nuevo y pegar como Markdown": HTML converted, the rest as is.
    pub(super) fn new_paste_markdown(&mut self, text: &str) {
        let md = if markup::looks_like_html(text) || text.trim_start().starts_with('<') {
            markup::html_to_md(text)
        } else {
            text.to_string()
        };
        self.new_tab_lang(&md, "markdown");
    }

    /// "Nuevo y pegar como cita": every line quoted (`> `).
    pub(super) fn new_paste_quoted(&mut self, text: &str) {
        self.new_tab();
        let nl = self.tabs[self.active].doc.newline();
        let t: Vec<String> = text.lines().map(|l| format!("> {l}")).collect();
        self.insert_text(&t.join(nl));
    }

    /// "Nuevo con codificación": an empty tab saved in `enc`.
    pub(super) fn new_with_encoding(&mut self, enc: Encoding) {
        self.new_tab();
        let t = &mut self.tabs[self.active];
        t.doc.set_encoding(enc, enc.default_bom());
        self.set_message(format!("Documento nuevo en {}", enc.name()));
    }

    pub(super) fn open_new_menu(&mut self, ctx: &Context) {
        let pos = ctx
            .pointer_hover_pos()
            .unwrap_or_else(|| ctx.content_rect().left_top() + egui::vec2(40.0, 60.0));
        self.panels.new_menu = Some(pos);
    }

    /// The "Nuevo" pop-up menu.
    pub(super) fn panels_popups(&mut self, ctx: &Context) {
        let Some(pos) = self.panels.new_menu else {
            return;
        };
        let mut run: Option<&'static str> = None;
        let mut enc_pick = None;
        let r = egui::Area::new(Id::unique("panels-new-menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(240.0);
                    ui.label(RichText::new("Nuevo").strong());
                    for (id, name) in [
                        ("file.new", "Documento vacío"),
                        ("file.new_paste", "Nuevo y pegar"),
                        ("file.new_paste_quoted", "Nuevo y pegar como cita"),
                        ("file.new_paste_markdown", "Nuevo y pegar como Markdown"),
                        ("file.new_paste_html", "Nuevo y pegar como HTML"),
                    ] {
                        if ui.button(name).clicked() {
                            run = Some(id);
                        }
                    }
                    ui.separator();
                    ui.menu_button("Nuevo con codificación", |ui| {
                        for e in self.encoding_list() {
                            if ui.button(e.name()).clicked() {
                                enc_pick = Some(e);
                            }
                        }
                    });
                    ui.menu_button("Nuevo desde plantilla", |ui| {
                        super::ws_commands::draw_templates(self, ui);
                    });
                });
            });
        let esc = ctx.input(|i| i.key_pressed(Key::Escape));
        let n_before = self.tabs.len();
        if let Some(e) = enc_pick {
            self.new_with_encoding(e);
        }
        if let Some(id) = run {
            let _ = self.run_command(ctx, id);
        }
        if run.is_some()
            || enc_pick.is_some()
            || self.tabs.len() != n_before
            || esc
            || (r.response.clicked_elsewhere() && !ctx.any_popup_open())
        {
            self.panels.new_menu = None;
        }
    }

    // ------------------------------------------------------------------
    // Web panel
    // ------------------------------------------------------------------

    /// Shows the web panel and loads `url` (pushed onto the history).
    pub(super) fn web_navigate(&mut self, ctx: &Context, url: String, push: bool) {
        // Pages already visited (back, reload) were confirmed then.
        let file = url::Url::parse(&url)
            .ok()
            .and_then(|u| u.to_file_path().ok());
        if push && file.is_some_and(|p| !self.confirm_foreign(&p)) {
            return;
        }
        self.panels.side = Side::Web;
        self.settings.panels.preview_open = true;
        if push {
            self.panels.web.history.visit(url.clone());
        }
        self.panels.web.address = url.clone();
        self.panels.web.error = None;
        self.panels.web.loading = Some(Loading::start(url, Some(ctx.clone())));
    }

    pub(super) fn open_web_panel(&mut self) {
        self.panels.side = Side::Web;
        self.settings.panels.preview_open = true;
        self.panels.web.focus = true;
    }

    /// The URL of the selection (or around the caret).
    pub(super) fn url_at_caret(&self) -> Option<String> {
        let t = &self.tabs[self.active];
        let sel = t.ed.selection();
        let r = if sel.is_empty() {
            let l = t.doc.line_of_offset(sel.start)?;
            t.doc.line_range(l)?
        } else {
            sel.clone()
        };
        if r.end - r.start > 1 << 20 {
            return None;
        }
        let text = t.doc.text(r.clone());
        if !sel.is_empty() {
            return web::normalize(text.trim());
        }
        let re = regex::Regex::new(r#"(?i)\b(https?|file)://[^\s<>"'`)\]]+"#).expect("valid regex");
        let caret = (sel.start - r.start) as usize;
        let m = re
            .find_iter(&text)
            .find(|m| m.start() <= caret && caret <= m.end())
            .or_else(|| re.find(&text))?;
        web::normalize(m.as_str())
    }

    fn panels_poll_web(&mut self) {
        let w = &mut self.panels.web;
        let Some(r) = w.loading.as_ref().and_then(Loading::take) else {
            return;
        };
        w.loading = None;
        match r {
            Ok(p) => {
                w.address = p.url.clone();
                if let Some(c) = &mut w.history.current {
                    c.clone_from(&p.url);
                }
                w.page = Some(p);
                w.to_top = true;
                w.cache = CommonMarkCache::default();
            }
            Err(e) => w.error = Some(e),
        }
    }

    // ------------------------------------------------------------------
    // Drawing
    // ------------------------------------------------------------------

    /// The notification bar (under the tabs).
    pub(super) fn panels_draw_top(&mut self, ui: &mut Ui) {
        let show_notes =
            self.settings.panels.notifications_open || self.panels.notes.iter().any(|n| !n.seen);
        if show_notes {
            egui::Panel::top("notifications").show(ui, |ui| self.notification_bar(ui));
        }
    }

    /// Open documents and side panel (before the central area).
    pub(super) fn panels_draw(&mut self, ui: &mut Ui, now: f64) {
        if self.settings.panels.open_docs_open {
            egui::Panel::left("open-docs")
                .resizable(true)
                .default_size(220.0)
                .min_size(140.0)
                .show(ui, |ui| self.open_docs_panel(ui));
        }
        if self.settings.panels.preview_open {
            egui::Panel::right("side-panel")
                .resizable(true)
                .default_size(440.0)
                .min_size(220.0)
                .show(ui, |ui| self.side_panel(ui, now));
        }
    }

    fn notification_bar(&mut self, ui: &mut Ui) {
        let history = self.settings.panels.notifications_open;
        let mut dismiss = Vec::new();
        let mut save = None;
        let mut close = None;
        let mut all = false;
        let mut hide = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Notificaciones").strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .small_button("×")
                    .on_hover_text("Cerrar la barra")
                    .clicked()
                {
                    all = true;
                    hide = true;
                }
                if ui.small_button("Descartar todas").clicked() {
                    all = true;
                }
            });
        });
        let rows: Vec<usize> = (0..self.panels.notes.len())
            .rev()
            .filter(|&i| history || !self.panels.notes[i].seen)
            .collect();
        if rows.is_empty() {
            ui.label(RichText::new("No hay notificaciones").weak());
        }
        ScrollArea::vertical().max_height(110.0).show(ui, |ui| {
            for i in rows {
                let n = &self.panels.notes[i];
                ui.horizontal(|ui| {
                    let color = if n.warn {
                        egui::Color32::from_rgb(220, 150, 0)
                    } else {
                        ui.visuals().text_color()
                    };
                    let t = RichText::new(&n.text).color(color);
                    ui.label(if n.seen { t.weak() } else { t });
                    if let Some(id) = n.deleted_tab {
                        if self.tab_index(id).is_some() && !n.seen {
                            if ui.small_button("Guardar").clicked() {
                                save = Some(id);
                            }
                            if ui.small_button("Cerrar pestaña").clicked() {
                                close = Some(id);
                            }
                        }
                    }
                    if !n.seen && ui.small_button("Descartar").clicked() {
                        dismiss.push(i);
                    }
                });
            }
        });
        for i in dismiss {
            self.panels.notes[i].seen = true;
        }
        if all {
            for n in &mut self.panels.notes {
                n.seen = true;
            }
        }
        if hide {
            self.settings.panels.notifications_open = false;
            self.settings_dirty = Some(0.0);
        }
        if let Some(i) = save.and_then(|id| self.tab_index(id)) {
            self.save_tab(i, false);
        }
        if let Some(i) = close.and_then(|id| self.tab_index(id)) {
            self.request_close(i);
        }
        if save.is_some() || close.is_some() {
            for n in &mut self.panels.notes {
                if n.deleted_tab == save.or(close) {
                    n.seen = true;
                }
            }
        }
    }

    fn open_docs_panel(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Documentos abiertos").strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .small_button("×")
                    .on_hover_text("Cerrar el panel")
                    .clicked()
                {
                    self.settings.panels.open_docs_open = false;
                    self.settings_dirty = Some(0.0);
                }
            });
        });
        ui.add(
            TextEdit::singleline(&mut self.panels.docs_filter)
                .hint_text("Filtrar…")
                .desired_width(f32::INFINITY),
        );
        let filter = self.panels.docs_filter.to_lowercase();
        let mut activate = None;
        let mut close = None;
        let mut pin = None;
        let mut reveal = None;
        let mut copy = None;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (i, t) in self.tabs.iter().enumerate() {
                    let title = t.title();
                    let path = t.doc.path().map(|p| p.display().to_string());
                    let hay = format!("{} {}", title, path.as_deref().unwrap_or("")).to_lowercase();
                    if !filter.is_empty() && !hay.contains(&filter) {
                        continue;
                    }
                    let mut label = String::new();
                    if t.doc.is_dirty() {
                        label.push_str("● ");
                    }
                    label.push_str(&title);
                    if t.ws.pinned {
                        label.push_str("  (fijada)");
                    }
                    if self.panels.tails.contains_key(&t.id) {
                        label.push_str("  (siguiendo)");
                    }
                    if self.panels.gone.contains(&t.id) {
                        label.push_str("  (borrado)");
                    }
                    ui.horizontal(|ui| {
                        let r = ui.selectable_label(i == self.active, label);
                        let r = match &path {
                            Some(p) => r.on_hover_text(p),
                            None => r,
                        };
                        if r.clicked() {
                            activate = Some(i);
                        }
                        if r.middle_clicked() {
                            close = Some(i);
                        }
                        r.context_menu(|ui| {
                            if ui.button("Cerrar").clicked() {
                                close = Some(i);
                            }
                            if ui
                                .button(if t.ws.pinned { "Desfijar" } else { "Fijar" })
                                .clicked()
                            {
                                pin = Some(i);
                            }
                            if let Some(p) = t.doc.path() {
                                if ui.button("Copiar la ruta").clicked() {
                                    copy = Some(p.display().to_string());
                                }
                                if ui.button("Mostrar en la carpeta").clicked() {
                                    reveal = Some(p.to_path_buf());
                                }
                            }
                        });
                    });
                }
            });
        if let Some(i) = activate {
            self.active = i;
            self.focus_editor = true;
        }
        if let Some(i) = pin {
            self.toggle_pin(i);
        }
        if let Some(t) = copy {
            ui.ctx().copy_text(t);
        }
        if let Some(p) = reveal {
            if let Err(e) = super::ws_app::reveal_in_file_manager(&p) {
                self.set_message(format!("No se pudo abrir la carpeta: {e}"));
            }
        }
        if let Some(i) = close {
            self.request_close(i);
        }
    }

    fn side_panel(&mut self, ui: &mut Ui, now: f64) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.panels.side, Side::Preview, "Vista previa");
            ui.selectable_value(&mut self.panels.side, Side::Web, "Navegador");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .small_button("×")
                    .on_hover_text("Cerrar el panel")
                    .clicked()
                {
                    self.settings.panels.preview_open = false;
                    self.settings_dirty = Some(0.0);
                }
                if self.panels.side == Side::Preview {
                    ui.checkbox(&mut self.settings.panels.preview_sync, "Sincronizar")
                        .on_hover_text("La vista previa sigue el desplazamiento del editor");
                }
            });
        });
        ui.separator();
        match self.panels.side {
            Side::Preview => self.preview_body(ui, now),
            Side::Web => self.web_body(ui),
        }
    }

    /// Rebuilds the preview text when the active document changed.
    pub(super) fn refresh_preview(&mut self, now: f64, force: bool) -> bool {
        let max = self.settings.panels.preview_max_bytes();
        let tab = &self.tabs[self.active];
        let key = (tab.id, tab.doc.version());
        let p = &mut self.panels.preview;
        if p.key == Some(key) {
            return false;
        }
        let same_tab = p.key.is_some_and(|k| k.0 == key.0);
        if !force && same_tab && now - p.built < PREVIEW_DEBOUNCE {
            return true; // again in a moment
        }
        p.built = now;
        p.key = Some(key);
        p.kind = markup_kind(tab);
        p.text.clear();
        p.empty = None;
        if !same_tab {
            p.last_top = None;
        }
        let len = tab.doc.byte_len();
        if p.kind.is_none() {
            p.empty = Some(
                "La vista previa muestra documentos Markdown o HTML (Ver › Resaltado de sintaxis elige el lenguaje)".into(),
            );
        } else if len > max {
            p.empty = Some(format!(
                "El documento ocupa {}: la vista previa llega hasta {} (Preferencias › Paneles y memoria)",
                crate::format::size(len),
                crate::format::size(max)
            ));
        } else if !matches!(tab.doc.load_state(), LoadState::Ready) {
            p.key = None; // not final yet
            p.empty = Some("Cargando…".into());
        } else {
            let text = tab.doc.text(0..len).into_owned();
            p.text = match p.kind {
                Some(Markup::Html) => markup::html_to_md(&text),
                _ => text,
            };
            if md_depth_over(&p.text, MAX_MD_DEPTH) {
                p.text.clear();
                p.empty = Some(
                    "El documento tiene demasiados niveles anidados para la vista previa".into(),
                );
            }
        }
        false
    }

    fn preview_body(&mut self, ui: &mut Ui, now: f64) {
        if self.refresh_preview(now, false) {
            ui.ctx()
                .request_repaint_after(Duration::from_secs_f64(PREVIEW_DEBOUNCE));
        }
        if let Some(e) = &self.panels.preview.empty {
            ui.label(RichText::new(e).weak());
            return;
        }
        let tab = &self.tabs[self.active];
        let base = tab.doc.path().and_then(file_url);
        let top = tab.ed.view_top().0;
        let lines = tab.doc.line_count().known.max(1);
        let sync = self.settings.panels.preview_sync;
        let before = ui.ctx().output(|o| o.commands.len());
        let p = &mut self.panels.preview;
        if p.text.len() <= SYNC_PREVIEW {
            let mut sa = ScrollArea::vertical()
                .id_salt("preview-scroll")
                .auto_shrink([false, false]);
            let key = (p.key.map_or(0, |k| k.0), top);
            if sync && p.last_top != Some(key) {
                let frac = top as f32 / (lines.saturating_sub(1).max(1)) as f32;
                sa = sa.vertical_scroll_offset(frac.min(1.0) * (p.content_h - p.view_h).max(0.0));
            }
            p.last_top = Some(key);
            let out = sa.show(ui, |ui| {
                CommonMarkViewer::new().show(ui, &mut p.cache, &p.text);
            });
            p.content_h = out.content_size.y;
            p.view_h = out.inner_rect.height();
        } else {
            let mut opts = egui_commonmark::CommonMarkScrollOptions::default();
            opts.use_viewport_cache = true;
            CommonMarkViewer::new().show_scrollable(
                Id::unique("preview-big"),
                ui,
                &mut p.cache,
                &opts,
                &p.text,
            );
        }
        let urls = take_opened_urls(ui.ctx(), before);
        self.follow_links(ui.ctx(), base.as_deref(), urls);
    }

    pub(super) fn follow_links(&mut self, ctx: &Context, base: Option<&str>, urls: Vec<String>) {
        for u in urls {
            match link_target(base, &u) {
                LinkTarget::Web(u) => self.web_navigate(ctx, u, true),
                LinkTarget::File(p) if !self.confirm_foreign(&p) => {}
                LinkTarget::File(p) => {
                    let html = p.extension().is_some_and(|e| {
                        e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm")
                    });
                    if self.panels.side == Side::Web && html {
                        if let Some(u) = file_url(&p) {
                            self.web_navigate(ctx, u, true);
                        }
                    } else if p.is_file() {
                        self.open_path(p);
                    } else {
                        self.set_message(format!("No existe «{}»", p.display()));
                    }
                }
                LinkTarget::Ignore => {}
            }
        }
    }

    fn web_body(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let mut go: Option<(String, bool)> = None;
        let mut source = false;
        let w = &mut self.panels.web;
        ui.horizontal(|ui| {
            if ui
                .add_enabled(w.history.can_back(), Button::new("◀"))
                .on_hover_text("Atrás")
                .clicked()
            {
                if let Some(u) = w.history.back() {
                    go = Some((u, false));
                }
            }
            if ui
                .add_enabled(w.history.can_forward(), Button::new("▶"))
                .on_hover_text("Adelante")
                .clicked()
            {
                if let Some(u) = w.history.forward() {
                    go = Some((u, false));
                }
            }
            if ui
                .add_enabled(w.history.current.is_some(), Button::new("⟳"))
                .on_hover_text("Volver a cargar")
                .clicked()
            {
                go = w.history.current.clone().map(|u| (u, false));
            }
            let r = ui.add(
                TextEdit::singleline(&mut w.address)
                    .hint_text("Dirección (https://…, archivo .html)")
                    .desired_width(f32::INFINITY),
            );
            if std::mem::take(&mut w.focus) {
                r.request_focus();
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                match web::normalize(&w.address) {
                    Some(u) => go = Some((u, true)),
                    None => w.error = Some("Dirección no válida".into()),
                }
            }
        });
        ui.horizontal(|ui| {
            if w.loading.is_some() {
                ui.spinner();
                ui.label(format!(
                    "Cargando {}…",
                    w.loading.as_ref().map_or("", |l| l.url.as_str())
                ));
            } else if let Some(p) = &w.page {
                ui.label(
                    RichText::new(if p.title.is_empty() { &p.url } else { &p.title }).strong(),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(p) = &w.page {
                    if ui
                        .small_button("Abrir fuera")
                        .on_hover_text("Abrir en el navegador del sistema")
                        .clicked()
                    {
                        ctx.open_url(egui::OpenUrl::new_tab(&p.url));
                    }
                    if ui
                        .small_button("Código fuente")
                        .on_hover_text("Abrir el texto recibido en una pestaña nueva")
                        .clicked()
                    {
                        source = true;
                    }
                }
            });
        });
        if let Some(e) = &w.error {
            ui.label(RichText::new(e).color(egui::Color32::from_rgb(220, 80, 60)));
        }
        if w.page.as_ref().is_some_and(|p| p.truncated) {
            ui.label(RichText::new("Página cortada a 8 MB").weak());
        }
        ui.separator();
        let before = ctx.output(|o| o.commands.len());
        let base = w.page.as_ref().map(|p| p.url.clone());
        if let Some(p) = &w.page {
            if p.markdown.len() <= SYNC_PREVIEW {
                let mut sa = ScrollArea::vertical()
                    .id_salt("web-scroll")
                    .auto_shrink([false, false]);
                if std::mem::take(&mut w.to_top) {
                    sa = sa.vertical_scroll_offset(0.0);
                }
                sa.show(ui, |ui| {
                    CommonMarkViewer::new().show(ui, &mut w.cache, &p.markdown);
                });
            } else {
                let mut opts = egui_commonmark::CommonMarkScrollOptions::default();
                opts.use_viewport_cache = true;
                CommonMarkViewer::new().show_scrollable(
                    Id::unique(("web-big", &p.url)),
                    ui,
                    &mut w.cache,
                    &opts,
                    &p.markdown,
                );
            }
        } else if w.loading.is_none() {
            ui.label(RichText::new("Escribe una dirección y pulsa Intro. Las páginas se muestran como texto: sin scripts, estilos ni formularios.").weak());
        }
        let urls = take_opened_urls(&ctx, before);
        if source {
            if let Some(p) = self.panels.web.page.clone() {
                let lang = if p.source.trim_start().starts_with('<') {
                    "html"
                } else {
                    "plain"
                };
                self.new_tab_lang(&p.source, lang);
            }
        }
        if let Some((u, push)) = go {
            self.web_navigate(&ctx, u, push);
        }
        self.follow_links(&ctx, base.as_deref(), urls);
    }
}

/// The URLs opened by the widgets drawn since the output had `before`
/// commands (link clicks of a rendered page), taken out of the output so
/// the system browser does not open them.
fn take_opened_urls(ctx: &Context, before: usize) -> Vec<String> {
    ctx.output_mut(|o| {
        let mut urls = Vec::new();
        let mut i = 0;
        o.commands.retain(|c| {
            let keep = match c {
                OutputCommand::OpenUrl(u) if i >= before => {
                    urls.push(u.url.clone());
                    false
                }
                _ => true,
            };
            i += 1;
            keep
        });
        urls
    })
}

// ----------------------------------------------------------------------
// Preferencias › Paneles y memoria
// ----------------------------------------------------------------------

/// The rows of the section matching `hit`; true when something changed.
/// `forget`: "Olvidar los marcadores guardados" was clicked.
pub(super) fn prefs_rows(
    ui: &mut Ui,
    s: &mut PanelSettings,
    hit: &dyn Fn(&str) -> bool,
    forget: &mut bool,
) -> bool {
    let mut ch = false;
    if hit("paneles memoria vista previa documentos abiertos notificaciones desplazamiento suave seguimiento marcadores hilos limites deshacer") {
        ui.label(RichText::new("Paneles y memoria").strong().size(15.0));
    }
    if hit("desplazamiento suave rueda repag avpag animacion") {
        ch |= ui
            .checkbox(
                &mut s.smooth_scroll,
                "Desplazamiento suave (rueda y RePág / AvPág)",
            )
            .changed();
    }
    if hit("vista previa markdown html sincronizar tamaño") {
        ui.horizontal(|ui| {
            ch |= ui
                .checkbox(&mut s.preview_sync, "La vista previa sigue al editor")
                .changed();
            ui.label("· hasta");
            ch |= ui
                .add(
                    egui::DragValue::new(&mut s.preview_max_mb)
                        .range(1..=panel_settings::MAX_PREVIEW_MB)
                        .suffix(" MB"),
                )
                .changed();
        });
    }
    if hit("seguimiento tail archivo crece log intervalo") {
        ui.horizontal(|ui| {
            ui.label("Seguimiento de archivos: comprobar cada");
            ch |= ui
                .add(
                    egui::DragValue::new(&mut s.tail_interval_ms)
                        .range(100..=60_000)
                        .suffix(" ms"),
                )
                .changed();
        });
    }
    if hit("marcadores guardar archivos cerrados dias caducidad olvidar") {
        ui.horizontal(|ui| {
            ui.label("Conservar los marcadores de los archivos cerrados durante");
            ch |= ui
                .add(
                    egui::DragValue::new(&mut s.bookmark_days)
                        .range(0..=3650)
                        .suffix(" días"),
                )
                .changed();
            ui.label(RichText::new("(0 = no)").weak());
        });
        if ui.button("Olvidar los marcadores guardados").clicked() {
            *forget = true;
        }
    }
    if hit("limites memoria deshacer buscar todas portapapeles resaltado hilos nucleos") {
        egui::Grid::new("panels-limits")
            .num_columns(2)
            .show(ui, |ui| {
                let mut row = |ui: &mut Ui,
                               label: &str,
                               v: &mut u32,
                               range: std::ops::RangeInclusive<u32>,
                               suffix: &str| {
                    ui.label(label);
                    ch |= ui
                        .add(egui::DragValue::new(v).range(range).suffix(suffix))
                        .changed();
                    ui.end_row();
                };
                row(
                    ui,
                    "Deshacer en memoria por documento",
                    &mut s.undo_memory_mb,
                    1..=65_536,
                    " MB",
                );
                row(
                    ui,
                    "Deshacer en disco por documento",
                    &mut s.undo_disk_mb,
                    0..=1_048_576,
                    " MB",
                );
                row(
                    ui,
                    "Coincidencias de «Buscar todas»",
                    &mut s.find_all_millions,
                    1..=1000,
                    " millones",
                );
                row(
                    ui,
                    "Historial del portapapeles",
                    &mut s.clip_history_mb,
                    1..=1024,
                    " MB",
                );
                row(
                    ui,
                    "Puntos de control del resaltado",
                    &mut s.highlight_kcheckpoints,
                    1..=10_000,
                    " miles",
                );
                row(
                    ui,
                    "Hilos de las búsquedas (0 = uno por núcleo)",
                    &mut s.threads,
                    0..=256,
                    "",
                );
            });
    }
    if ch {
        s.clamp();
    }
    ch
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_markdown_is_refused() {
        assert!(!md_depth_over("- a\n  - b\n    - *c*\n\n> d", MAX_MD_DEPTH));
        assert!(md_depth_over(&"> ".repeat(500), MAX_MD_DEPTH));
    }

    #[test]
    fn line_spans_and_tables() {
        let d = Document::from_text("uno\n| a | b |\n|---|---|\n| 1 | 2 |\nfin\n");
        assert_eq!(line_span(&d, 1..1), Some(0..3));
        // A selection ending at a line start leaves that line out.
        assert_eq!(line_span(&d, 0..4), Some(0..3));
        assert_eq!(line_span(&d, 0..5), Some(0..13));
        let t = table_around(&d, 20).unwrap();
        assert_eq!(&d.text(t.clone()), "| a | b |\n|---|---|\n| 1 | 2 |");
        assert_eq!(table_around(&d, 0), None);
    }

    #[test]
    fn link_targets() {
        let base = Some("file:///C:/docs/readme.md");
        assert!(
            matches!(link_target(base, "https://x.org"), LinkTarget::Web(u) if u == "https://x.org/")
        );
        assert!(matches!(link_target(base, "#titulo"), LinkTarget::Ignore));
        assert!(matches!(
            link_target(Some("https://x.org/"), "file:///C:/docs/a.md"),
            LinkTarget::Ignore
        ));
        assert!(matches!(
            link_target(base, "javascript:x()"),
            LinkTarget::Ignore
        ));
        if cfg!(windows) {
            assert!(
                matches!(link_target(base, "otro.md"), LinkTarget::File(p) if p == Path::new(r"C:\docs\otro.md"))
            );
        }
    }
}
