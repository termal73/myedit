//! File comparison (diff): two documents side by side in the two tab
//! groups, aligned row by row.
//!
//! Child module of `app`. Model:
//!
//! * A [`Session`] pairs two tabs (left in group 0, right in group 1).
//!   The whole comparison runs in a worker thread over snapshots of both
//!   documents (`myedit_diff::diff_sources`: parallel hashing, bounded
//!   memory, cancellable, with progress in the status bar).
//! * While both tabs are the visible ones of their groups their editors
//!   get a [`CompareView`]: filler rows facing insertions and deletions
//!   (a [`RowMap`]; the documents are never modified), changed lines and
//!   characters, the changes along the scrollbar, and one shared scroll
//!   position (vertical and horizontal).
//! * Both sides stay editable. Every edit is read from the documents'
//!   change logs (`line_changes_since`) and applied to the result at once
//!   ([`Diff::edit`] marks the touched region dirty); after a short pause
//!   only the dirty regions are compared again. Unknown changes (replace
//!   all, reload) or huge regions re-run the whole comparison.
//! * "Copiar al otro lado" replaces the facing block of the other document
//!   in one undo step; the change log brings the result up to date.
//!
//! Entry points for other features: [`MyEditApp::start_compare`] (the
//! plug-in host answers `EE_COMPARE` with it; the Git integration can
//! show file revisions with it) takes a tab and a tab, a file or a text.
//! A macro `editor.Compare` maps onto the same call.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{Context, Event, ViewportCommand};
use myedit_core::{Document, LoadState};
use myedit_diff::{
    diff_bytes, diff_sources, inline_diff, report, strip_eol, Control, Diff, DiffOptions,
    DiffStats, Hunk, RowMap, Side,
};

use super::app_commands::AppRegistry;
use super::{views, MyEditApp, Tab};
use crate::commands::{Command, Menu};
use crate::compare_view::CompareView;
use crate::settings::CompareWhitespace;

/// Pause after the last edit before the touched regions are re-compared.
const DEBOUNCE: f64 = 0.25;
/// Regions larger than this are re-compared by a whole new comparison.
const MAX_REGION_LINES: u64 = 200_000;
const MAX_REGION_BYTES: u64 = 16 << 20;
/// Rows around the view whose changed characters are computed.
const CHAR_ROWS: u64 = 240;
/// Largest report kept in a document / written to a file.
const MAX_REPORT: usize = 256 << 20;
const MENU: &str = "Comparar";
/// Largest document compared in hexadecimal (its dump is built in memory,
/// about 4.3 times its size).
const MAX_HEX_COMPARE: u64 = 16 << 20;

/// Hexadecimal dump, 16 bytes a line: offset, bytes, printable ASCII.
fn hex_dump(b: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(b.len() / 16 * 78 + 80);
    for (k, row) in b.chunks(16).enumerate() {
        let _ = write!(out, "{:08X} ", k * 16);
        for i in 0..16 {
            match row.get(i) {
                Some(x) => {
                    let _ = write!(out, " {x:02X}");
                }
                None => out.push_str("   "),
            }
        }
        out.push_str("  ");
        out.extend(row.iter().map(|&x| {
            if x.is_ascii_graphic() || x == b' ' {
                x as char
            } else {
                '.'
            }
        }));
        out.push('\n');
    }
    out
}

/// The other side of a comparison.
pub enum CompareTarget {
    /// An open tab (by id).
    Tab(u64),
    /// A file (opened in a tab, or its tab if it is already open).
    File(PathBuf),
    /// A text shown in a new tab titled `title` (clipboard, a revision...).
    Text { title: String, text: String },
}

/// A whole comparison running in the background.
struct Job {
    rx: Receiver<Option<(Diff, DiffStats)>>,
    ctl: Arc<Control>,
    versions: [u64; 2],
    total: u64,
    started: Instant,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.ctl.cancel.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Session {
    /// Tab ids: left, right.
    pub ids: [u64; 2],
    opts: DiffOptions,
    /// `None` until the first comparison finished.
    diff: Option<Diff>,
    map: Arc<RowMap>,
    shown: Arc<Diff>,
    /// Document versions `diff` reflects.
    seen: [u64; 2],
    job: Option<Job>,
    /// A whole comparison is wanted (as soon as the documents are ready).
    want_full: bool,
    edited_at: Option<f64>,
    /// Shared scroll: aligned top row and horizontal offset.
    row: u64,
    x: f32,
    current: Option<usize>,
    chars: [Vec<Range<u64>>; 2],
    chars_key: Option<(u64, u64)>,
    /// With word wrap: aligned rows each side showed taller than one
    /// screen row last frame (the other side pads to the same height).
    heights: [Vec<(u64, u32)>; 2],
    /// Bumped whenever the result changes.
    gen: u64,
    /// Report file asked for before the result was ready (plug-ins).
    pending_report: Option<PathBuf>,
    pub last_stats: Option<(f64, DiffStats)>,
    /// Side and caret line last synchronised (`compare_sync_carets`).
    caret_seen: Option<(usize, u64)>,
}

impl Session {
    fn new(ids: [u64; 2], opts: DiffOptions) -> Session {
        Session {
            ids,
            opts,
            diff: None,
            map: Arc::new(RowMap::default()),
            shown: Arc::new(Diff::default()),
            seen: [0, 0],
            job: None,
            want_full: true,
            edited_at: None,
            row: 0,
            x: 0.0,
            current: None,
            chars: [Vec::new(), Vec::new()],
            chars_key: None,
            heights: Default::default(),
            gen: 0,
            pending_report: None,
            last_stats: None,
            caret_seen: None,
        }
    }

    fn side_of(&self, tab: u64) -> Option<Side> {
        if self.ids[0] == tab {
            Some(Side::Left)
        } else if self.ids[1] == tab {
            Some(Side::Right)
        } else {
            None
        }
    }

    fn publish(&mut self) {
        if let Some(d) = &self.diff {
            self.map = Arc::new(RowMap::new(d));
            self.shown = Arc::new(d.clone());
        }
        self.gen += 1;
        self.chars_key = None;
        if self.current.is_some_and(|c| c >= self.shown.hunks().len()) {
            self.current = None;
        }
    }

    /// The comparison result is final (no job, nothing dirty).
    pub fn settled(&self) -> bool {
        self.job.is_none()
            && !self.want_full
            && self.edited_at.is_none()
            && self.diff.as_ref().is_some_and(|d| !d.has_dirty())
    }

    /// The result accounts for these document versions (left, right).
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn reflects(&self, versions: [u64; 2]) -> bool {
        self.seen == versions
    }

    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn diff(&self) -> Option<&Diff> {
        self.diff.as_ref()
    }

    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn map(&self) -> &RowMap {
        &self.map
    }

    /// The block the last navigation landed on.
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn current_block(&self) -> Option<usize> {
        self.current
    }
}

/// App-wide compare state.
#[derive(Default)]
pub(super) struct CompareState {
    pub session: Option<Session>,
    /// "Comparar con el portapapeles" waits for the clipboard text.
    clip_request: Option<(u64, f64)>,
    /// The last two active tabs (most recent first).
    recent: [Option<u64>; 2],
}

/// Line access of a document for reports.
struct DocLines<'a>(&'a Document);

impl report::Lines for DocLines<'_> {
    fn count(&self) -> u64 {
        self.0.line_count().known.max(1)
    }
    fn line(&self, n: u64) -> Vec<u8> {
        match line_bytes_range(self.0, n..n + 1) {
            Some(r) => self.0.bytes(r).into_owned(),
            None => Vec::new(),
        }
    }
}

/// Byte range of lines `r` (to the end of the document past the last).
fn line_bytes_range(doc: &Document, r: Range<u64>) -> Option<Range<u64>> {
    let lines = doc.line_count().known.max(1);
    let off = |l: u64| {
        if l >= lines {
            Some(doc.byte_len())
        } else {
            doc.offset_of_line(l)
        }
    };
    Some(off(r.start)?..off(r.end)?)
}

fn content_ready(doc: &Document) -> bool {
    matches!(
        doc.load_state(),
        LoadState::Ready | LoadState::Indexing { .. }
    )
}

impl MyEditApp {
    // ------------------------------------------------------------------
    // Starting and ending
    // ------------------------------------------------------------------

    /// Compares tab `left` with `right` side by side (left group / right
    /// group). Public entry point for plug-ins (`EE_COMPARE`), the Git
    /// integration and macros.
    pub fn start_compare(&mut self, left: u64, right: CompareTarget) -> Result<(), String> {
        self.tab_index(left)
            .ok_or_else(|| "La pestaña que se iba a comparar ya no existe".to_string())?;
        let right = match right {
            CompareTarget::Tab(id) => id,
            CompareTarget::File(p) => {
                let before = self.active;
                if !self.open_path_full(p.clone(), None, Some(false)) {
                    self.active = before.min(self.tabs.len() - 1);
                    return Err(format!("No se pudo abrir «{}»", p.display()));
                }
                self.tabs[self.active].id
            }
            CompareTarget::Text { title, text } => self.text_tab(&title, &text, false),
        };
        let li = self
            .tab_index(left)
            .ok_or("La pestaña izquierda se cerró")?;
        let ri = self.tab_index(right).ok_or("La pestaña derecha se cerró")?;
        if li == ri {
            return Err("No se puede comparar un documento consigo mismo".into());
        }
        for i in [li, ri] {
            if self.tabs[i].view.hex.is_some() {
                return Err("Cierra la vista hexadecimal para comparar".into());
            }
        }
        self.end_compare();
        self.tabs[li].view.group = 0;
        self.tabs[ri].view.group = 1;
        self.normalize_groups();
        for i in [li, ri] {
            self.tabs[i].view.split = None;
        }
        self.views.last_in_group = [Some(left), Some(right), None, None];
        self.active = li;
        self.on_tab_switch();
        // Folds hide lines the aligned rows show: compare unfolded.
        for i in [li, ri] {
            let t = &mut self.tabs[i];
            if t.ed.lines.folded_count() > 0 {
                let _ = t.ed.unfold_all(&t.doc);
            }
        }
        let opts = self.compare_options(left);
        let mut s = Session::new([left, right], opts);
        s.row = self.tabs[li].ed.compare_top().unwrap_or(0);
        self.compare.session = Some(s);
        self.set_message("Comparando…");
        Ok(())
    }

    /// A new tab holding `text` (titled `title`).
    fn text_tab(&mut self, title: &str, text: &str, read_only: bool) -> u64 {
        let mut doc = Document::from_text(text);
        doc.mark_clean();
        let mut tab = Tab::new(self.next_id, doc, self.next_untitled);
        tab.view = views::TabView::in_group(1);
        tab.title_override = Some(title.to_owned());
        tab.ws.read_only = read_only;
        self.next_id += 1;
        self.next_untitled += 1;
        let id = tab.id;
        self.tabs.push(tab);
        id
    }

    /// Back to normal mode (the documents stay open).
    pub(super) fn end_compare(&mut self) {
        if self.compare.session.take().is_some() {
            self.focus_editor = true;
        }
    }

    fn compare_active(&self) -> bool {
        self.compare.session.is_some()
    }

    /// Tab the active one is compared with by "Comparar con la otra
    /// pestaña": the one shown in the other group, else the previously
    /// active tab.
    fn compare_partner(&self) -> Option<u64> {
        let me = self.tabs[self.active].id;
        if self.groups_shown() {
            let other = self.other_group();
            if let Some(i) = self.group_visible(other) {
                if self.tabs[i].id != me {
                    return Some(self.tabs[i].id);
                }
            }
        }
        self.compare
            .recent
            .iter()
            .flatten()
            .copied()
            .find(|&id| id != me && self.tab_index(id).is_some())
            .or_else(|| self.tabs.iter().map(|t| t.id).find(|&id| id != me))
    }

    fn compare_with_tab(&mut self) {
        let me = self.tabs[self.active].id;
        match self.compare_partner() {
            Some(other) => {
                let r = self.start_compare(me, CompareTarget::Tab(other));
                self.report_compare_error(r);
            }
            None => self.set_message("Abre otro documento para comparar"),
        }
    }

    fn report_compare_error(&mut self, r: Result<(), String>) {
        if let Err(e) = r {
            self.errors.push_back(e);
        }
    }

    fn compare_with_file(&mut self) {
        let mut d = rfd::FileDialog::new().set_title("Comparar con…");
        if let Some(dir) = self.tabs[self.active].doc.path().and_then(Path::parent) {
            d = d.set_directory(dir);
        }
        if let Some(p) = d.pick_file() {
            let me = self.tabs[self.active].id;
            let r = self.start_compare(me, CompareTarget::File(p));
            self.report_compare_error(r);
        }
    }

    /// The file as saved on disk (left, read-only) against the document.
    fn compare_with_saved(&mut self) {
        let t = &self.tabs[self.active];
        let me = t.id;
        let Some(path) = t.doc.path().map(Path::to_path_buf) else {
            self.set_message("El documento no se ha guardado nunca");
            return;
        };
        let opts = myedit_core::OpenOptions {
            read_mode: self.settings.large_file_reads.read_mode(),
            encoding: self.tabs[self.active].ws.read_encoding,
            ..Default::default()
        };
        match Document::open_with(&path, &opts) {
            Ok(doc) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let mut tab = Tab::new(self.next_id, doc, 0);
                tab.title_override = Some(format!("{name} (guardado)"));
                tab.ws.read_only = true;
                tab.view = views::TabView::in_group(0);
                self.next_id += 1;
                let saved = tab.id;
                self.tabs.push(tab);
                let r = self.start_compare(saved, CompareTarget::Tab(me));
                self.report_compare_error(r);
            }
            Err(e) => self
                .errors
                .push_back(format!("No se pudo leer «{}»:\n{e}", path.display())),
        }
    }

    fn compare_with_clipboard(&mut self, ctx: &Context) {
        let me = self.tabs[self.active].id;
        self.compare.clip_request = Some((me, ctx.input(|i| i.time)));
        ctx.send_viewport_cmd(ViewportCommand::RequestPaste);
    }

    // ------------------------------------------------------------------
    // Every frame
    // ------------------------------------------------------------------

    /// Before the central area: clipboard answers, background results,
    /// edits of either side, re-comparison of dirty regions.
    pub(super) fn compare_frame(&mut self, ctx: &Context, now: f64) {
        let id = self.tabs[self.active].id;
        if self.compare.recent[0] != Some(id) {
            self.compare.recent = [Some(id), self.compare.recent[0]];
        }
        if let Some((tab, t)) = self.compare.clip_request {
            let text = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    Event::Paste(t) => Some(t.clone()),
                    _ => None,
                })
            });
            if let Some(text) = text {
                ctx.input_mut(|i| i.events.retain(|e| !matches!(e, Event::Paste(_))));
                self.compare.clip_request = None;
                let r = self.start_compare(
                    tab,
                    CompareTarget::Text {
                        title: "Portapapeles".into(),
                        text,
                    },
                );
                self.report_compare_error(r);
            } else if now - t > 2.0 {
                self.compare.clip_request = None;
                self.set_message("El portapapeles no tiene texto");
            }
        }
        let Some(mut s) = self.compare.session.take() else {
            return;
        };
        let (Some(li), Some(ri)) = (self.tab_index(s.ids[0]), self.tab_index(s.ids[1])) else {
            self.set_message("Comparación terminada: se cerró uno de los documentos");
            return;
        };
        let idx = [li, ri];
        let mut changed = false;
        // A finished whole comparison.
        if let Some(job) = &s.job {
            match job.rx.try_recv() {
                Ok(Some((d, stats))) => {
                    let secs = job.started.elapsed().as_secs_f64();
                    let versions = job.versions;
                    s.job = None;
                    s.diff = Some(d);
                    s.seen = versions;
                    s.last_stats = Some((secs, stats));
                    changed = true;
                    let summary = self.compare_summary(&s, secs);
                    self.set_message(summary);
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    s.job = None;
                }
                Err(TryRecvError::Empty) => {
                    let done = job.ctl.done.load(Ordering::Relaxed);
                    let pct = (done as f64 / job.total.max(1) as f64 * 100.0).min(100.0);
                    self.message = Some((format!("Comparando… {pct:.0} %"), f64::NAN));
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
            }
        }
        // Edits of either document since the result.
        if let Some(d) = &mut s.diff {
            for (k, side) in [(0, Side::Left), (1, Side::Right)] {
                let doc = &self.tabs[idx[k]].doc;
                let v = doc.version();
                if v == s.seen[k] {
                    continue;
                }
                match doc.line_changes_since(s.seen[k]) {
                    Some(ds) => {
                        for dl in &ds {
                            d.apply_line_delta(side, dl);
                        }
                        changed = true;
                        s.edited_at = Some(now);
                    }
                    None => s.want_full = true,
                }
                s.seen[k] = v;
            }
        }
        // A whole comparison when asked for and both documents are ready.
        if s.want_full && s.job.is_none() {
            if idx.iter().all(|&i| content_ready(&self.tabs[i].doc)) {
                s.want_full = false;
                s.edited_at = None;
                self.start_job(&mut s, idx);
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        // Re-compare what the edits touched, after a pause.
        if let Some(t) = s.edited_at {
            if now - t >= DEBOUNCE {
                s.edited_at = None;
                if s.job.is_none() && !self.resolve_dirty(&mut s, idx) {
                    self.start_job(&mut s, idx);
                }
                changed = true;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(DEBOUNCE));
            }
        }
        if changed {
            s.publish();
        }
        if s.settled() {
            if let Some(p) = s.pending_report.take() {
                let r = self.write_report_file(&s, &p);
                if let Err(e) = r {
                    self.errors.push_back(e);
                }
            }
        }
        self.update_chars(&mut s, idx);
        self.compare.session = Some(s);
    }

    fn start_job(&mut self, s: &mut Session, idx: [usize; 2]) {
        let sa = self.tabs[idx[0]].doc.snapshot();
        let sb = self.tabs[idx[1]].doc.snapshot();
        let versions = [
            self.tabs[idx[0]].doc.version(),
            self.tabs[idx[1]].doc.version(),
        ];
        let total = sa.len() + sb.len();
        let ctl = Arc::new(Control::default());
        let (tx, rx) = channel();
        let opts = s.opts;
        let c = ctl.clone();
        std::thread::Builder::new()
            .name("myedit-compare".into())
            .spawn(move || {
                let r = diff_sources(&sa, &sb, &opts, &c);
                let _ = tx.send(r);
            })
            .expect("no se pudo crear el hilo de comparación");
        s.job = Some(Job {
            rx,
            ctl,
            versions,
            total,
            started: Instant::now(),
        });
    }

    /// Re-compares the dirty regions in place; false when one is too big
    /// (or not indexed yet) and a whole comparison is needed.
    fn resolve_dirty(&self, s: &mut Session, idx: [usize; 2]) -> bool {
        let Some(d) = &mut s.diff else {
            return true;
        };
        let (a, b) = (&self.tabs[idx[0]].doc, &self.tabs[idx[1]].doc);
        while let Some(h) = d.dirty() {
            let lines = (h.left.end - h.left.start) + (h.right.end - h.right.start);
            let (Some(ra), Some(rb)) = (
                line_bytes_range(a, h.left.clone()),
                line_bytes_range(b, h.right.clone()),
            ) else {
                return false;
            };
            if lines > MAX_REGION_LINES
                || (ra.end - ra.start) + (rb.end - rb.start) > MAX_REGION_BYTES
            {
                return false;
            }
            let ta = a.bytes(ra);
            let tb = b.bytes(rb);
            let ea = h.left.end >= a.line_count().known.max(1);
            let eb = h.right.end >= b.line_count().known.max(1);
            let found = diff_bytes(&ta, ea, &tb, eb, &s.opts)
                .into_iter()
                .map(|x| Hunk {
                    left: x.left.start + h.left.start..x.left.end + h.left.start,
                    right: x.right.start + h.right.start..x.right.end + h.right.start,
                })
                .collect();
            d.resolve(&h, found);
        }
        true
    }

    /// Changed characters of the paired lines around the view.
    fn update_chars(&self, s: &mut Session, idx: [usize; 2]) {
        let key = (s.row, s.gen);
        if s.chars_key == Some(key) {
            return;
        }
        s.chars_key = Some(key);
        s.chars = [Vec::new(), Vec::new()];
        let (from, to) = (s.row.saturating_sub(20), s.row + CHAR_ROWS);
        let rows = s.map.hunk_rows();
        let k0 = rows.partition_point(|&r| r < from).saturating_sub(1);
        let (a, b) = (&self.tabs[idx[0]].doc, &self.tabs[idx[1]].doc);
        // Worst case of the character comparison, all lines together: past
        // it the remaining long lines are only marked as changed.
        let mut work = 0u64;
        for (h, &r0) in s.shown.hunks().iter().zip(rows).skip(k0) {
            if r0 > to {
                break;
            }
            let pairs = (h.left.end - h.left.start).min(h.right.end - h.right.start);
            for j in 0..pairs {
                let row = r0 + j;
                if row < from || row > to {
                    continue;
                }
                let (la, lb) = (h.left.start + j, h.right.start + j);
                let (Some(ra), Some(rb)) = (
                    line_bytes_range(a, la..la + 1),
                    line_bytes_range(b, lb..lb + 1),
                ) else {
                    continue;
                };
                let ta = a.bytes(ra.clone());
                let tb = b.bytes(rb.clone());
                let (ca, cb) = (strip_eol(&ta), strip_eol(&tb));
                let cost = ca.len() as u64 * cb.len() as u64;
                if work + cost > 1 << 30 {
                    continue;
                }
                work += cost;
                let (xa, xb) = (String::from_utf8_lossy(ca), String::from_utf8_lossy(cb));
                if xa.len() != ca.len() || xb.len() != cb.len() {
                    continue; // invalid UTF-8: offsets would not match
                }
                let (da, db) = inline_diff(&xa, &xb, &s.opts);
                s.chars[0].extend(
                    da.into_iter()
                        .map(|r| ra.start + r.start as u64..ra.start + r.end as u64),
                );
                s.chars[1].extend(
                    db.into_iter()
                        .map(|r| rb.start + r.start as u64..rb.start + r.end as u64),
                );
            }
        }
    }

    /// With "Ignorar la codificación" off: the two documents' encodings
    /// when they differ (encoding or byte-order mark), as "A / B".
    pub(super) fn compare_encoding_difference(&self, s: &Session) -> Option<String> {
        if self.settings.views.compare.ignore_encoding {
            return None;
        }
        let (l, r) = (self.tab_index(s.ids[0])?, self.tab_index(s.ids[1])?);
        let name = |i: usize| {
            let d = &self.tabs[i].doc;
            let bom = if d.has_bom() { " BOM" } else { "" };
            format!("{}{bom}", d.encoding().name())
        };
        let (a, b) = (name(l), name(r));
        (a != b).then(|| format!("{a} / {b}"))
    }

    /// "Comparar en hexadecimal": the two documents (those being compared,
    /// or the active one and its partner) as hexadecimal dumps, 16 bytes
    /// a line, compared side by side in two new read-only tabs. Up to
    /// [`MAX_HEX_COMPARE`] bytes a side: the dumps are built in memory.
    pub(super) fn compare_hex(&mut self) {
        let pair = match &self.compare.session {
            Some(s) => Some((s.ids[0], s.ids[1])),
            None => self
                .compare_partner()
                .map(|p| (self.tabs[self.active].id, p)),
        };
        let Some((l, r)) = pair else {
            self.set_message("Abre otro documento para comparar");
            return;
        };
        let mut dumps = Vec::new();
        for id in [l, r] {
            let Some(i) = self.tab_index(id) else {
                return;
            };
            let t = &mut self.tabs[i];
            let len = t.doc.byte_len();
            if len > MAX_HEX_COMPARE {
                let m = format!(
                    "«{}» es demasiado grande para comparar en hexadecimal (máximo {} MB)",
                    t.title(),
                    MAX_HEX_COMPARE >> 20
                );
                self.set_message(m);
                return;
            }
            let snap = t.doc.snapshot();
            let title = format!("{} (hex)", t.title());
            dumps.push((title, hex_dump(&snap.bytes(0..len))));
        }
        let (rt, rd) = dumps.pop().unwrap();
        let (lt, ld) = dumps.pop().unwrap();
        let left = self.text_tab(&lt, &ld, true);
        let r = self.start_compare(
            left,
            CompareTarget::Text {
                title: rt,
                text: rd,
            },
        );
        if let Some(i) = self.tab_index(left) {
            self.tabs[i].view.group = 0;
        }
        if let Some(s) = &self.compare.session {
            let right = s.ids[1];
            if let Some(i) = self.tab_index(right) {
                self.tabs[i].ws.read_only = true;
            }
        }
        self.report_compare_error(r);
    }

    fn compare_summary(&self, s: &Session, secs: f64) -> String {
        let Some(d) = &s.diff else {
            return String::new();
        };
        if d.is_identical() {
            // "Ignorar la codificación" off: same text, different bytes.
            if let Some(enc) = self.compare_encoding_difference(s) {
                return format!(
                    "El texto es igual pero la codificación es distinta: {enc} ({secs:.2} s)"
                );
            }
            return format!("Los documentos son iguales ({secs:.2} s)");
        }
        format!(
            "{} diferencias: {} líneas a la izquierda, {} a la derecha ({secs:.2} s)",
            d.hunks().len(),
            d.changed_lines(Side::Left),
            d.changed_lines(Side::Right)
        )
    }

    /// The compare view of tab `idx` this frame, if it is one side of the
    /// comparison and both sides are on screen.
    pub(super) fn compare_view(&self, idx: usize) -> Option<CompareView> {
        let s = self.compare.session.as_ref()?;
        let side = s.side_of(self.tabs[idx].id)?;
        s.diff.as_ref()?;
        if !self.compare_on_screen(s) {
            return None;
        }
        Some(CompareView {
            side,
            map: s.map.clone(),
            diff: s.shown.clone(),
            top_row: Some(s.row),
            scroll_x: Some(s.x),
            chars: s.chars[side.index()].clone(),
            current: s.current,
            other_heights: s.heights[side.other().index()].clone(),
        })
    }

    fn compare_on_screen(&self, s: &Session) -> bool {
        let (Some(l), Some(r)) = (self.tab_index(s.ids[0]), self.tab_index(s.ids[1])) else {
            return false;
        };
        self.groups_shown()
            && self.group_visible(0) == Some(l)
            && self.group_visible(1) == Some(r)
            && self.tabs[l].view.hex.is_none()
            && self.tabs[r].view.hex.is_none()
    }

    /// After the central area: the pane that scrolled drives the other.
    pub(super) fn compare_after_frame(&mut self, ctx: &Context) {
        let Some(s) = &self.compare.session else {
            return;
        };
        let (Some(l), Some(r)) = (self.tab_index(s.ids[0]), self.tab_index(s.ids[1])) else {
            return;
        };
        let tops = [self.tabs[l].ed.compare_top(), self.tabs[r].ed.compare_top()];
        let xs = [self.tabs[l].ed.scroll_x(), self.tabs[r].ed.scroll_x()];
        let s = self.compare.session.as_mut().unwrap();
        let (row, x) = (s.row, s.x);
        // The active pane wins when both moved.
        let first = if self.tabs[self.active].id == s.ids[1] {
            1
        } else {
            0
        };
        for k in [first, 1 - first] {
            if let Some(t) = tops[k] {
                if t != row {
                    s.row = t;
                    s.chars_key = None;
                    ctx.request_repaint();
                    break;
                }
            }
        }
        for k in [first, 1 - first] {
            if tops[k].is_some() && xs[k] != x {
                s.x = xs[k];
                ctx.request_repaint();
                break;
            }
        }
        // Word wrap: each side's tall rows go to the other side next frame.
        for (k, i) in [l, r].into_iter().enumerate() {
            let h = self.tabs[i].ed.compare_heights();
            let s = self.compare.session.as_mut().unwrap();
            if s.heights[k] != h {
                s.heights[k] = h.to_vec();
                ctx.request_repaint();
            }
        }
        self.compare_sync_carets(ctx, [l, r]);
    }

    /// The caret of the active side moved to another line: the other
    /// side's caret goes to the facing line. Folds made while comparing
    /// are undone (aligned rows show every line).
    fn compare_sync_carets(&mut self, ctx: &Context, idx: [usize; 2]) {
        for i in idx {
            let t = &mut self.tabs[i];
            if t.ed.lines.folded_count() > 0 {
                let _ = t.ed.unfold_all(&t.doc);
                ctx.request_repaint();
            }
        }
        let Some((side, line, _)) = self.compare_here() else {
            return;
        };
        let s = self.compare.session.as_mut().unwrap();
        let key = (side.index(), line);
        if s.caret_seen == Some(key) || !self.settings.views.compare.sync_carets {
            s.caret_seen = Some(key);
            return;
        }
        s.caret_seen = Some(key);
        let other = s.shown.other_line(side, line);
        let t = &mut self.tabs[idx[side.other().index()]];
        let lines = t.doc.line_count().known.max(1);
        let cur = t.doc.line_of_offset(t.ed.caret()).unwrap_or(0);
        if cur != other.min(lines - 1) {
            let off = t.doc.offset_of_line(other.min(lines - 1)).unwrap_or(0);
            // The facing row is on screen (both panes show the same
            // aligned rows), so revealing it does not scroll.
            t.ed.set_caret(&mut t.doc, off, false);
            ctx.request_repaint();
        }
    }

    // ------------------------------------------------------------------
    // Navigation and merging
    // ------------------------------------------------------------------

    /// The side of the active tab, its line and aligned row.
    fn compare_here(&self) -> Option<(Side, u64, u64)> {
        let s = self.compare.session.as_ref()?;
        let t = &self.tabs[self.active];
        let side = s.side_of(t.id)?;
        let line = t.doc.line_of_offset(t.ed.caret()).unwrap_or(0);
        Some((side, line, s.map.row_of_line(side, line)))
    }

    /// Activates side `side` and puts its caret on `line`, the view with
    /// block `k` near the top.
    fn compare_go(&mut self, side: Side, line: u64, k: Option<usize>) {
        let Some(s) = &mut self.compare.session else {
            return;
        };
        let id = s.ids[side.index()];
        if let Some(k) = k {
            s.current = Some(k);
            let r = s.map.hunk_rows()[k];
            s.row = r.saturating_sub(3);
            s.chars_key = None;
        }
        if let Some(i) = self.tab_index(id) {
            self.active = i;
            let t = &mut self.tabs[i];
            let lines = t.doc.line_count().known.max(1);
            let off = t.doc.offset_of_line(line.min(lines - 1)).unwrap_or(0);
            t.ed.set_caret(&mut t.doc, off, false);
            self.focus_editor = true;
        }
    }

    /// Alt+F5 / Alt+Shift+F5: the next / previous changed block.
    fn compare_step(&mut self, forward: bool) {
        let Some((side, _, row)) = self.compare_here() else {
            return;
        };
        let s = self.compare.session.as_ref().unwrap();
        let k = if forward {
            s.map.next_hunk(row)
        } else {
            s.map.prev_hunk(row)
        };
        match k {
            Some(k) => {
                let line = s.shown.hunks()[k].side(side).start;
                self.compare_go(side, line, Some(k));
            }
            None => self.set_message(if forward {
                "No hay más diferencias hacia abajo"
            } else {
                "No hay más diferencias hacia arriba"
            }),
        }
    }

    /// The next / previous changed line of the active side.
    fn compare_step_line(&mut self, forward: bool) {
        let Some((side, line, _)) = self.compare_here() else {
            return;
        };
        let s = self.compare.session.as_ref().unwrap();
        let hs = s.shown.hunks();
        let target = if forward {
            hs.iter()
                .enumerate()
                .filter(|(_, h)| !h.side(side).is_empty())
                .find_map(|(k, h)| {
                    let r = h.side(side);
                    (r.end > line + 1).then(|| (r.start.max(line + 1), k))
                })
        } else {
            hs.iter()
                .enumerate()
                .rev()
                .filter(|(_, h)| !h.side(side).is_empty())
                .find_map(|(k, h)| {
                    let r = h.side(side);
                    (r.start < line).then(|| ((r.end - 1).min(line - 1), k))
                })
        };
        match target {
            Some((l, k)) => self.compare_go(side, l, Some(k)),
            None => self.set_message("No hay más líneas cambiadas en esa dirección"),
        }
    }

    /// Ctrl+F7 / Ctrl+Shift+F7: the next / previous changed character of
    /// the active side.
    fn compare_step_char(&mut self, forward: bool) {
        let Some((side, line, _)) = self.compare_here() else {
            return;
        };
        let s = self.compare.session.as_ref().unwrap();
        let (Some(li), Some(ri)) = (self.tab_index(s.ids[0]), self.tab_index(s.ids[1])) else {
            return;
        };
        let docs = [&self.tabs[li].doc, &self.tabs[ri].doc];
        let caret = self.tabs[self.active].ed.caret();
        let opts = s.opts;
        // Changed byte ranges of one line of `side` (whole line when it
        // has no counterpart).
        let ranges = |h: &Hunk, l: u64| -> Vec<Range<u64>> {
            let me = h.side(side);
            let other = h.side(side.other());
            let j = l - me.start;
            let doc = docs[side.index()];
            let Some(r) = line_bytes_range(doc, l..l + 1) else {
                return Vec::new();
            };
            if j >= other.end - other.start {
                let t = doc.bytes(r.clone());
                let n = strip_eol(&t).len() as u64;
                return std::iter::once(r.start..r.start + n.max(1)).collect();
            }
            let od = docs[side.other().index()];
            let Some(or) = line_bytes_range(od, other.start + j..other.start + j + 1) else {
                return Vec::new();
            };
            let (ta, tb) = (doc.bytes(r.clone()), od.bytes(or));
            let (xa, xb) = (
                String::from_utf8_lossy(strip_eol(&ta)).into_owned(),
                String::from_utf8_lossy(strip_eol(&tb)).into_owned(),
            );
            let (ca, _) = inline_diff(&xa, &xb, &opts);
            ca.into_iter()
                .map(|x| r.start + x.start as u64..r.start + x.end as u64)
                .collect()
        };
        let hs = s.shown.hunks();
        let mut found = None;
        let mut budget = 20_000u32;
        if forward {
            let k0 = hs.partition_point(|h| h.side(side).end <= line);
            'f: for (k, h) in hs.iter().enumerate().skip(k0) {
                for l in h.side(side).start.max(line)..h.side(side).end {
                    for r in ranges(h, l) {
                        if r.start > caret {
                            found = Some((r.start, k));
                            break 'f;
                        }
                    }
                    budget -= 1;
                    if budget == 0 {
                        break 'f;
                    }
                }
            }
        } else {
            let k0 = hs.partition_point(|h| h.side(side).start <= line);
            'b: for k in (0..k0).rev() {
                let h = &hs[k];
                for l in (h.side(side).start..h.side(side).end.min(line + 1)).rev() {
                    for r in ranges(h, l).into_iter().rev() {
                        if r.start < caret {
                            found = Some((r.start, k));
                            break 'b;
                        }
                    }
                    budget -= 1;
                    if budget == 0 {
                        break 'b;
                    }
                }
            }
        }
        match found {
            Some((off, k)) => {
                if let Some(s) = &mut self.compare.session {
                    s.current = Some(k);
                }
                let t = &mut self.tabs[self.active];
                t.ed.set_caret(&mut t.doc, off, false);
                self.focus_editor = true;
            }
            None => self.set_message("No hay más caracteres cambiados en esa dirección"),
        }
    }

    /// The block under the caret of the active side (an insertion on the
    /// other side counts when the caret is on the line after it).
    fn compare_block_here(&self) -> Option<(Side, usize)> {
        let (side, line, row) = self.compare_here()?;
        let s = self.compare.session.as_ref()?;
        if let Some(k) = s.shown.hunk_at(side, line) {
            return Some((side, k));
        }
        let rows = s.map.hunk_rows();
        let hs = s.shown.hunks();
        (0..hs.len())
            .find(|&k| {
                let h = &hs[k];
                h.side(side).is_empty()
                    && (h.side(side).start == line || (rows[k] <= row && row < rows[k] + h.rows()))
            })
            .map(|k| (side, k))
    }

    /// Copies block `k` of `from` over the facing block of the other side
    /// (one undo step there). False if the target cannot be edited.
    fn compare_copy(&mut self, from: Side, ks: &[usize]) -> Result<(), String> {
        let s = self.compare.session.as_ref().ok_or("No hay comparación")?;
        let to = from.other();
        let (si, ti) = (
            self.tab_index(s.ids[from.index()])
                .ok_or("Documento cerrado")?,
            self.tab_index(s.ids[to.index()])
                .ok_or("Documento cerrado")?,
        );
        if let Some(why) = self.tabs[ti].lock_reason(false) {
            return Err(why.to_string());
        }
        let hunks: Vec<Hunk> = ks
            .iter()
            .filter_map(|&k| s.shown.hunks().get(k).cloned())
            .collect();
        let nl = self.tabs[ti].doc.newline().as_bytes().to_vec();
        // Read every source block first (from the other tab).
        let mut edits = Vec::new();
        for h in &hunks {
            let src = &self.tabs[si].doc;
            let r = line_bytes_range(src, h.side(from).clone()).ok_or("Líneas aún sin indexar")?;
            let mut bytes = src.bytes(r).into_owned();
            let src_eof = h.side(from).end >= src.line_count().known.max(1);
            let dst = &self.tabs[ti].doc;
            let t_lines = dst.line_count().known.max(1);
            let tr = line_bytes_range(dst, h.side(to).clone()).ok_or("Líneas aún sin indexar")?;
            let dst_eof = h.side(to).end >= t_lines;
            if !dst_eof && src_eof && !bytes.is_empty() && strip_eol(&bytes).len() == bytes.len() {
                // The copied last line had no terminator: it now has text after it.
                bytes.extend_from_slice(&nl);
            }
            if dst_eof && !src_eof {
                // The target block ends the document: drop the terminator
                // the source block had before its following lines.
                let n = strip_eol(&bytes).len();
                bytes.truncate(n);
                if tr.start > 0 && tr.is_empty() {
                    // Appending after the last line: it needs a break first.
                    let mut b = nl.clone();
                    b.extend_from_slice(&bytes);
                    bytes = b;
                }
            }
            edits.push((tr, bytes));
        }
        let t = &mut self.tabs[ti];
        t.doc.break_undo_coalescing();
        t.doc.begin_undo_group();
        let mut res = Ok(());
        for (r, b) in edits.into_iter().rev() {
            if let Err(e) = t.doc.replace_bytes(r, &b) {
                res = Err(crate::editor::edit_error_text(e));
                break;
            }
        }
        t.doc.end_undo_group();
        t.doc.break_undo_coalescing();
        t.clear_matches();
        res
    }

    fn compare_copy_here(&mut self) {
        match self.compare_block_here() {
            Some((side, k)) => {
                if let Err(e) = self.compare_copy(side, &[k]) {
                    self.set_message(e);
                } else {
                    self.set_message("Bloque copiado al otro documento (Ctrl+Z en él lo deshace)");
                }
            }
            None => self.set_message("El cursor no está en una diferencia"),
        }
    }

    fn compare_copy_all(&mut self) {
        let Some((side, _, _)) = self.compare_here() else {
            return;
        };
        let n = self
            .compare
            .session
            .as_ref()
            .map_or(0, |s| s.shown.hunks().len());
        let ks: Vec<usize> = (0..n).collect();
        match self.compare_copy(side, &ks) {
            Ok(()) => self.set_message(format!("{n} bloques copiados al otro documento")),
            Err(e) => self.set_message(e),
        }
    }

    /// The other document, caret on the facing line.
    fn compare_jump_other(&mut self) {
        let Some((side, line, _)) = self.compare_here() else {
            return;
        };
        let s = self.compare.session.as_ref().unwrap();
        let other = s.shown.other_line(side, line);
        self.compare_go(side.other(), other, None);
    }

    fn compare_bookmark(&mut self) {
        let Some((side, _, _)) = self.compare_here() else {
            return;
        };
        let s = self.compare.session.as_ref().unwrap();
        let mut lines = Vec::new();
        for h in s.shown.hunks() {
            lines.extend(h.side(side).clone());
            if lines.len() > 1_000_000 {
                break;
            }
        }
        let n = self.tabs[self.active].bookmarks.add_many(lines);
        self.set_message(format!("{n} líneas cambiadas marcadas"));
    }

    // ------------------------------------------------------------------
    // Reports and options
    // ------------------------------------------------------------------

    fn compare_names(&self, s: &Session) -> Option<[String; 2]> {
        let name = |id: u64| {
            self.tab_index(id).map(|i| {
                let t = &self.tabs[i];
                t.doc
                    .path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| t.title())
            })
        };
        Some([name(s.ids[0])?, name(s.ids[1])?])
    }

    /// The unified diff of the comparison, as text.
    pub(super) fn compare_unified(&self) -> Result<(String, bool), String> {
        let s = self.compare.session.as_ref().ok_or("No hay comparación")?;
        let d = s
            .diff
            .as_ref()
            .ok_or("La comparación aún no ha terminado")?;
        let [na, nb] = self.compare_names(s).ok_or("Documento cerrado")?;
        let (a, b) = (
            &self.tabs[self.tab_index(s.ids[0]).unwrap()].doc,
            &self.tabs[self.tab_index(s.ids[1]).unwrap()].doc,
        );
        Ok(report::unified(
            &na,
            &nb,
            d,
            &DocLines(a),
            &DocLines(b),
            3,
            MAX_REPORT,
        ))
    }

    fn compare_report_tab(&mut self) {
        match self.compare_unified() {
            Ok((text, cut)) => {
                let id = self.text_tab("Comparación.diff", &text, false);
                if let Some(i) = self.tab_index(id) {
                    self.tabs[i].view.group = self.active_group();
                    self.active = i;
                    self.on_tab_switch();
                }
                if cut {
                    self.set_message("Informe truncado: demasiadas diferencias");
                }
            }
            Err(e) => self.set_message(e),
        }
    }

    fn write_report_file(&self, s: &Session, path: &Path) -> Result<(), String> {
        let d = s
            .diff
            .as_ref()
            .ok_or("La comparación aún no ha terminado")?;
        let [na, nb] = self.compare_names(s).ok_or("Documento cerrado")?;
        let (a, b) = (
            &self.tabs[self.tab_index(s.ids[0]).unwrap()].doc,
            &self.tabs[self.tab_index(s.ids[1]).unwrap()].doc,
        );
        let html = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
        let (text, _) = if html {
            report::html(
                &na,
                &nb,
                d,
                &s.opts,
                &DocLines(a),
                &DocLines(b),
                3,
                MAX_REPORT,
            )
        } else {
            report::unified(&na, &nb, d, &DocLines(a), &DocLines(b), 3, MAX_REPORT)
        };
        std::fs::write(path, text)
            .map_err(|e| format!("No se pudo escribir «{}»:\n{e}", path.display()))
    }

    /// Writes the HTML (or, for other extensions, unified diff) report now,
    /// or once the comparison is up to date.
    pub(super) fn compare_report_to(&mut self, path: PathBuf) -> Result<(), String> {
        let s = self.compare.session.as_mut().ok_or("No hay comparación")?;
        if !s.settled() {
            s.pending_report = Some(path);
            return Ok(());
        }
        let s = self.compare.session.as_ref().unwrap();
        self.write_report_file(s, &path)
    }

    fn compare_report_html(&mut self) {
        let Some(p) = rfd::FileDialog::new()
            .set_title("Guardar el informe de la comparación")
            .set_file_name("comparacion.html")
            .add_filter("HTML", &["html", "htm"])
            .save_file()
        else {
            return;
        };
        match self.compare_report_to(p.clone()) {
            Ok(()) => self.set_message(format!("Informe guardado en «{}»", p.display())),
            Err(e) => self.errors.push_back(e),
        }
    }

    /// The diff options of a comparison whose left side is tab `left`
    /// (comment marker from its file extension).
    fn compare_options(&self, left: u64) -> DiffOptions {
        let ext = self
            .tab_index(left)
            .and_then(|i| self.tabs[i].doc.path())
            .and_then(|p| p.extension())
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default();
        let marker = myedit_core::transform::comment::prefix_for_extension(&ext);
        self.settings.views.compare.options(marker)
    }

    pub(super) fn compare_rescan(&mut self) {
        let Some(left) = self.compare.session.as_ref().map(|s| s.ids[0]) else {
            return;
        };
        let opts = self.compare_options(left);
        if let Some(s) = &mut self.compare.session {
            s.opts = opts;
            s.job = None;
            s.want_full = true;
        }
    }

    fn set_compare_option(
        &mut self,
        ctx: &Context,
        f: impl FnOnce(&mut crate::settings::CompareSettings),
    ) {
        f(&mut self.settings.views.compare);
        self.mark_settings(ctx.input(|i| i.time));
        self.compare_rescan();
    }
}

fn need_compare(a: &MyEditApp) -> Result<(), &'static str> {
    if a.compare_active() {
        Ok(())
    } else {
        Err("No hay ninguna comparación")
    }
}

fn need_compare_side(a: &MyEditApp) -> Result<(), &'static str> {
    need_compare(a)?;
    if a.compare_here().is_some() {
        Ok(())
    } else {
        Err("El documento activo no es uno de los comparados")
    }
}

fn need_result(a: &MyEditApp) -> Result<(), &'static str> {
    need_compare(a)?;
    if a.compare.session.as_ref().is_some_and(|s| s.diff.is_some()) {
        Ok(())
    } else {
        Err("La comparación aún no ha terminado")
    }
}

fn need_two_docs(a: &MyEditApp) -> Result<(), &'static str> {
    if a.tabs.len() >= 2 {
        Ok(())
    } else {
        Err("Hace falta otro documento abierto")
    }
}

fn need_path(a: &MyEditApp) -> Result<(), &'static str> {
    if a.tabs[a.active].doc.path().is_some() {
        Ok(())
    } else {
        Err("El documento no se ha guardado nunca")
    }
}

pub(super) fn register_compare(r: &mut AppRegistry) {
    let m = Menu::Herramientas;
    let add = |r: &mut AppRegistry, c: Command<MyEditApp>, group: u16| {
        r.add(c.menu(group).submenu(MENU));
    };
    add(
        r,
        Command::new(
            "compare.with_tab",
            "Comparar con la otra pestaña",
            m,
            |a: &mut MyEditApp, _| a.compare_with_tab(),
        )
        .enabled(need_two_docs)
        .tooltip("Compara el documento activo con el del otro grupo (o con la pestaña usada antes), lado a lado"),
        60,
    );
    add(
        r,
        Command::new(
            "compare.hex",
            "Comparar en hexadecimal",
            m,
            |a: &mut MyEditApp, _| a.compare_hex(),
        )
        .enabled(need_two_docs)
        .tooltip(
            "Compara los bytes de los dos documentos como volcados hexadecimales (hasta 16 MB)",
        ),
        60,
    );
    add(
        r,
        Command::new(
            "compare.with_file",
            "Comparar con…",
            m,
            |a: &mut MyEditApp, _| a.compare_with_file(),
        )
        .tooltip("Elige un archivo y lo compara con el documento activo"),
        60,
    );
    add(
        r,
        Command::new(
            "compare.with_saved",
            "Comparar con la versión guardada",
            m,
            |a: &mut MyEditApp, _| a.compare_with_saved(),
        )
        .enabled(need_path)
        .tooltip("Compara el documento con el archivo tal como está guardado en el disco"),
        60,
    );
    add(
        r,
        Command::new(
            "compare.with_clipboard",
            "Comparar con el portapapeles",
            m,
            |a: &mut MyEditApp, ctx| a.compare_with_clipboard(ctx),
        ),
        60,
    );
    add(
        r,
        Command::new(
            "compare.rescan",
            "Volver a comparar",
            m,
            |a: &mut MyEditApp, _| a.compare_rescan(),
        )
        .enabled(need_compare),
        61,
    );
    add(
        r,
        Command::new(
            "compare.reset",
            "Terminar la comparación",
            m,
            |a: &mut MyEditApp, _| a.end_compare(),
        )
        .enabled(need_compare),
        61,
    );
    add(
        r,
        Command::new(
            "compare.next",
            "Diferencia siguiente",
            m,
            |a: &mut MyEditApp, _| a.compare_step(true),
        )
        .keys(&["Alt+F5"])
        .enabled(need_compare_side),
        62,
    );
    add(
        r,
        Command::new(
            "compare.prev",
            "Diferencia anterior",
            m,
            |a: &mut MyEditApp, _| a.compare_step(false),
        )
        .keys(&["Alt+Shift+F5"])
        .enabled(need_compare_side),
        62,
    );
    add(
        r,
        Command::new(
            "compare.next_line",
            "Línea cambiada siguiente",
            m,
            |a: &mut MyEditApp, _| a.compare_step_line(true),
        )
        .enabled(need_compare_side),
        62,
    );
    add(
        r,
        Command::new(
            "compare.prev_line",
            "Línea cambiada anterior",
            m,
            |a: &mut MyEditApp, _| a.compare_step_line(false),
        )
        .enabled(need_compare_side),
        62,
    );
    add(
        r,
        Command::new(
            "compare.next_char",
            "Carácter cambiado siguiente",
            m,
            |a: &mut MyEditApp, _| a.compare_step_char(true),
        )
        .keys(&["Ctrl+F7"])
        .enabled(need_compare_side),
        62,
    );
    add(
        r,
        Command::new(
            "compare.prev_char",
            "Carácter cambiado anterior",
            m,
            |a: &mut MyEditApp, _| a.compare_step_char(false),
        )
        .keys(&["Ctrl+Shift+F7"])
        .enabled(need_compare_side),
        62,
    );
    add(
        r,
        Command::new(
            "compare.jump_to_other",
            "Ir al otro documento",
            m,
            |a: &mut MyEditApp, _| a.compare_jump_other(),
        )
        .enabled(need_compare_side),
        62,
    );
    add(
        r,
        Command::new(
            "compare.copy_to_other",
            "Copiar al otro lado",
            m,
            |a: &mut MyEditApp, _| a.compare_copy_here(),
        )
        .enabled(need_compare_side)
        .tooltip(
            "Sustituye el bloque de enfrente por este (se deshace con Ctrl+Z en el otro documento)",
        ),
        63,
    );
    add(
        r,
        Command::new(
            "compare.copy_all_to_other",
            "Copiar todo al otro lado",
            m,
            |a: &mut MyEditApp, _| a.compare_copy_all(),
        )
        .enabled(need_compare_side),
        63,
    );
    add(
        r,
        Command::new(
            "compare.bookmark_changes",
            "Marcar las líneas cambiadas",
            m,
            |a: &mut MyEditApp, _| a.compare_bookmark(),
        )
        .enabled(need_compare_side),
        63,
    );
    add(
        r,
        Command::new(
            "compare.report",
            "Generar informe (diff unificado)",
            m,
            |a: &mut MyEditApp, _| a.compare_report_tab(),
        )
        .enabled(need_result),
        64,
    );
    add(
        r,
        Command::new(
            "compare.report_html",
            "Generar informe HTML…",
            m,
            |a: &mut MyEditApp, _| a.compare_report_html(),
        )
        .enabled(need_result),
        64,
    );
    add(
        r,
        Command::new(
            "compare.ignore_case",
            "Ignorar mayúsculas y minúsculas",
            m,
            |a: &mut MyEditApp, ctx| a.set_compare_option(ctx, |c| c.ignore_case = !c.ignore_case),
        )
        .checked(|a| a.settings.views.compare.ignore_case),
        65,
    );
    for (id, name, ws) in [
        (
            "compare.ws_exact",
            "Espacios: comparar todos",
            CompareWhitespace::None,
        ),
        (
            "compare.ws_edges",
            "Espacios: ignorar al principio y al final",
            CompareWhitespace::Edges,
        ),
        (
            "compare.ws_amount",
            "Espacios: ignorar la cantidad",
            CompareWhitespace::Amount,
        ),
        (
            "compare.ws_all",
            "Espacios: ignorar todos",
            CompareWhitespace::All,
        ),
    ] {
        fn run(a: &mut MyEditApp, ctx: &Context, ws: usize) {
            let w = [
                CompareWhitespace::None,
                CompareWhitespace::Edges,
                CompareWhitespace::Amount,
                CompareWhitespace::All,
            ][ws];
            a.set_compare_option(ctx, |c| c.whitespace = w);
        }
        let i = match ws {
            CompareWhitespace::None => 0,
            CompareWhitespace::Edges => 1,
            CompareWhitespace::Amount => 2,
            CompareWhitespace::All => 3,
        };
        let radio: fn(&MyEditApp) -> bool = match i {
            0 => |a| a.settings.views.compare.whitespace == CompareWhitespace::None,
            1 => |a| a.settings.views.compare.whitespace == CompareWhitespace::Edges,
            2 => |a| a.settings.views.compare.whitespace == CompareWhitespace::Amount,
            _ => |a| a.settings.views.compare.whitespace == CompareWhitespace::All,
        };
        add(r, Command::with_arg(id, name, m, run, i).radio(radio), 66);
    }
    add(
        r,
        Command::new(
            "compare.ignore_eol",
            "Ignorar los fines de línea",
            m,
            |a: &mut MyEditApp, ctx| a.set_compare_option(ctx, |c| c.ignore_eol = !c.ignore_eol),
        )
        .checked(|a| a.settings.views.compare.ignore_eol),
        67,
    );
    add(
        r,
        Command::new(
            "compare.ignore_blank_lines",
            "Ignorar las líneas en blanco",
            m,
            |a: &mut MyEditApp, ctx| {
                a.set_compare_option(ctx, |c| c.ignore_blank_lines = !c.ignore_blank_lines)
            },
        )
        .checked(|a| a.settings.views.compare.ignore_blank_lines),
        67,
    );
    add(
        r,
        Command::new(
            "compare.ignore_comments",
            "Ignorar los comentarios",
            m,
            |a: &mut MyEditApp, ctx| {
                a.set_compare_option(ctx, |c| c.ignore_comments = !c.ignore_comments)
            },
        )
        .checked(|a| a.settings.views.compare.ignore_comments)
        .tooltip("Comentarios de línea (//, #, --…) según la extensión del documento izquierdo"),
        67,
    );
    add(
        r,
        Command::new(
            "compare.ignore_encoding",
            "Ignorar la codificación",
            m,
            |a: &mut MyEditApp, ctx| {
                a.set_compare_option(ctx, |c| c.ignore_encoding = !c.ignore_encoding)
            },
        )
        .checked(|a| a.settings.views.compare.ignore_encoding)
        .tooltip("Las líneas se comparan siempre por su texto; sin esta opción, si el texto es igual pero la codificación o el BOM no, el resultado lo dice (los bytes: Comparar en hexadecimal)"),
        67,
    );
    add(
        r,
        Command::new(
            "compare.wrap",
            "Ajuste de línea al comparar",
            m,
            |a: &mut MyEditApp, ctx| {
                a.settings.views.compare.wrap = !a.settings.views.compare.wrap;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.views.compare.wrap)
        .tooltip("Las líneas largas se ajustan en los dos lados; las filas siguen alineadas"),
        67,
    );
    add(
        r,
        Command::new(
            "compare.sync_carets",
            "Sincronizar los cursores",
            m,
            |a: &mut MyEditApp, ctx| a.set_compare_option(ctx, |c| c.sync_carets = !c.sync_carets),
        )
        .checked(|a| a.settings.views.compare.sync_carets)
        .tooltip("Al mover el cursor en un lado, el del otro va a la línea enfrentada"),
        67,
    );
}

#[cfg(test)]
mod hex_tests {
    #[test]
    fn hex_dump_lines() {
        let d = super::hex_dump(b"Hola\x00\xffmundo, 16 bytes+");
        let lines: Vec<&str> = d.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("00000000  48 6F 6C 61 00 FF"), "{d}");
        assert!(lines[0].ends_with("Hola..mundo, 16 "), "{d}");
        assert!(lines[1].starts_with("00000010  62 79"), "{d}");
        assert_eq!(super::hex_dump(b""), "");
    }
}
