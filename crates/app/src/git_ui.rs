//! Git in the editor (crate `myedit-git`): change markers in the gutter,
//! blame of the visible lines, "Ver cambios del archivo" and the Git panel
//! (status with stage / unstage / discard, commit, history, branches,
//! fetch / pull / push).
//!
//! Every git call runs on a background thread; the UI polls the results
//! each frame. Nothing is committed, pushed or discarded without the user
//! clicking the button (discard also asks for confirmation).

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};

use eframe::egui::{
    self, pos2, vec2, Align2, Button, Color32, Context, FontId, Rect, RichText, ScrollArea, Sense,
    TextEdit, Ui,
};
use myedit_core::{Document, LoadState};
use myedit_git::{
    self as git, diff, BlameLine, Branch, Commit, CommitFile, Mark, MarkKind, RemoteOp, Repo,
    RepoFile, StatusEntry,
};

use crate::editor::PaintedLines;
use crate::trust::Trust;

/// Documents bigger than this get no gutter markers (and their diff view
/// uses the file on disk).
pub const GUTTER_MAX_BYTES: u64 = 8 << 20;
/// Unsaved documents bigger than this cannot be blamed.
pub const BLAME_MAX_BYTES: u64 = 8 << 20;
/// Commits loaded per page of the history.
const LOG_PAGE: usize = 200;
/// Wait this long after the last edit before recomputing the markers.
const GUTTER_DEBOUNCE: f64 = 0.4;
/// Extra lines blamed around the visible ones.
const BLAME_MARGIN: u64 = 120;
const UNTRUSTED: &str = "Git está desactivado aquí: no has confiado en esta carpeta";
/// Width of the blame column, in characters.
pub const BLAME_COLS: f32 = 32.0;

fn spawn<T: Send + 'static>(ctx: &Context, f: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(f());
        ctx.request_repaint();
    });
    rx
}

/// Polls a job: `Some` when finished (a dead thread yields `None` forever,
/// so the caller drops it).
fn poll<T>(rx: &Receiver<T>) -> Result<Option<T>, ()> {
    match rx.try_recv() {
        Ok(v) => Ok(Some(v)),
        Err(TryRecvError::Empty) => Ok(None),
        Err(TryRecvError::Disconnected) => Err(()),
    }
}

// ----------------------------------------------------------------------
// Gutter markers
// ----------------------------------------------------------------------

/// Located file and its markers.
type GutterResult = (Option<RepoFile>, Vec<Mark>);

struct Gutter {
    path: PathBuf,
    /// Document version the markers belong to (`u64::MAX`: recompute).
    version: u64,
    marks: Vec<Mark>,
    /// Located once per file.
    file: Option<Option<RepoFile>>,
    pending: Option<(u64, Receiver<GutterResult>)>,
    seen_version: u64,
    changed_at: f64,
}

/// [`git::locate`], but only inside a repository the user trusts.
pub fn locate(trust: &Trust, path: &Path) -> Option<RepoFile> {
    let dir = trust.git_dir(path.parent()?)?;
    git::locate(&dir.join(path.file_name()?)).filter(|f| trust.is_trusted_repo(f.repo.root()))
}

/// [`Repo::discover`], but only inside a repository the user trusts.
fn discover(trust: &Trust, dir: &Path) -> Option<Repo> {
    Repo::discover(&trust.git_dir(dir)?).filter(|r| trust.is_trusted_repo(r.root()))
}

/// Why git found no repository around `path`.
pub fn no_repo(trust: &Trust, path: &Path) -> &'static str {
    if path
        .parent()
        .is_some_and(|d| trust.git_blocked(d).is_some())
    {
        crate::i18n::tr(UNTRUSTED)
    } else {
        "El archivo no está en un repositorio Git"
    }
}

fn compute_marks(
    trust: &Trust,
    path: &Path,
    known: Option<Option<RepoFile>>,
    text: &str,
) -> (Option<RepoFile>, Vec<Mark>) {
    let file = match known {
        Some(f) => f,
        None => locate(trust, path),
    };
    let marks = match &file {
        Some(f) if f.tracked => match f.repo.head_blob(&f.rel, GUTTER_MAX_BYTES) {
            Ok(Some(b)) => diff::marks(&diff::diff_lines(&String::from_utf8_lossy(&b), text)),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    (file, marks)
}

// ----------------------------------------------------------------------
// Blame
// ----------------------------------------------------------------------

type BlameResult = Result<Vec<BlameLine>, String>;

struct Blame {
    tab: u64,
    path: PathBuf,
    version: u64,
    /// Lines covered by `lines`.
    range: Range<u64>,
    lines: HashMap<u64, BlameLine>,
    pending: Option<(u64, Range<u64>, Receiver<BlameResult>)>,
    error: Option<String>,
}

/// `YYYY-MM-DD` of a Unix time (UTC).
pub fn date_of(secs: i64) -> String {
    // Howard Hinnant's days -> civil algorithm.
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn blame_label(b: &BlameLine) -> String {
    if b.uncommitted {
        return "sin confirmar".to_string();
    }
    let short: String = b.hash.chars().take(7).collect();
    let mut author: String = b.author.chars().take(12).collect();
    while author.chars().count() < 12 {
        author.push(' ');
    }
    format!("{short} {author} {}", date_of(b.time))
}

// ----------------------------------------------------------------------
// Panel
// ----------------------------------------------------------------------

/// What the panel asks the application to do.
#[derive(Debug, PartialEq, Eq)]
pub enum GitAction {
    Open(PathBuf),
    /// Open `text` in a new read-only tab.
    DiffTab {
        title: String,
        text: String,
    },
    Message(String),
    /// Files on disk may have changed (pull, switch, discard).
    FilesChanged,
    /// Show the question about the folder's trust again.
    AskTrust,
}

/// Background operations of the panel (one at a time).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Refresh,
    Stage(String),
    Unstage(String),
    StageAll,
    Commit(String),
    /// Only after the user confirmed (see [`GitUi::ask_discard`]).
    Discard(StatusEntry),
    Switch(String),
    CreateBranch(String),
    Remote(RemoteOp),
    MoreLog,
}

struct Snapshot {
    status: Vec<StatusEntry>,
    branch: Option<String>,
    branches: Vec<Branch>,
    log: Vec<Commit>,
}

enum OpResult {
    Refreshed(Result<Snapshot, String>),
    Done {
        text: String,
        ok: bool,
        files_changed: bool,
    },
    Log(Result<Vec<Commit>, String>),
}

type DetailResult = Result<(Option<Vec<CommitFile>>, String), String>;
type FileDiffResult = Result<Option<(String, String)>, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum View {
    #[default]
    Cambios,
    Historial,
    Ramas,
}

#[derive(Default)]
pub struct GitUi {
    pub panel_open: bool,
    pub gutter_enabled: bool,
    pub blame_on: bool,
    pub view: View,
    gutters: HashMap<u64, Gutter>,
    blame: Option<Blame>,
    /// Folder the panel follows (active file's folder or explorer root).
    key: Option<PathBuf>,
    pub repo: Option<Repo>,
    discover: Option<(PathBuf, Receiver<Option<Repo>>)>,
    pub status: Vec<StatusEntry>,
    pub branch: Option<String>,
    pub branches: Vec<Branch>,
    pub log: Vec<Commit>,
    log_done: bool,
    sel_commit: Option<usize>,
    sel_file: Option<usize>,
    commit_files: Vec<CommitFile>,
    detail: String,
    detail_job: Option<Receiver<DetailResult>>,
    file_diff: Option<Receiver<FileDiffResult>>,
    pub commit_msg: String,
    new_branch: String,
    /// Last command output and whether it worked.
    pub output: Option<(String, bool)>,
    busy: Option<(String, Receiver<OpResult>)>,
    queued: Option<Op>,
    /// Entry waiting for the discard confirmation.
    pub confirm_discard: Option<StatusEntry>,
    focus_msg: bool,
    /// Refresh when the panel becomes visible / the repo changes.
    stale: bool,
    actions: Vec<GitAction>,
    /// Folders where git may run.
    pub trust: Trust,
    /// Last answer of `untrusted`, asked every frame: folder and trust
    /// generation it is about.
    untrusted: std::cell::RefCell<Option<(PathBuf, u64, bool)>>,
}

impl GitUi {
    pub fn new(gutter_enabled: bool, trust: Trust) -> GitUi {
        GitUi {
            gutter_enabled,
            trust,
            untrusted: Default::default(),
            stale: true,
            ..Default::default()
        }
    }

    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn is_busy(&self) -> bool {
        self.busy.is_some() || self.discover.is_some()
    }

    /// A modal of the panel is open (the editor ignores input).
    pub fn modal_open(&self) -> bool {
        self.confirm_discard.is_some()
    }

    // --- gutter ---

    /// Recomputes the markers of `tab` when its text changed (debounced).
    pub fn update_gutter(&mut self, ctx: &Context, tab: u64, doc: &Document, now: f64) {
        let path = match doc.path() {
            Some(p)
                if self.gutter_enabled
                    && matches!(doc.load_state(), LoadState::Ready)
                    && doc.byte_len() <= GUTTER_MAX_BYTES =>
            {
                p.to_path_buf()
            }
            _ => {
                self.gutters.remove(&tab);
                return;
            }
        };
        let g = self.gutters.entry(tab).or_insert_with(|| Gutter {
            path: path.clone(),
            version: u64::MAX,
            marks: Vec::new(),
            file: None,
            pending: None,
            seen_version: doc.version(),
            changed_at: f64::NEG_INFINITY,
        });
        if g.path != path {
            g.path = path.clone();
            g.file = None;
            g.version = u64::MAX;
            g.marks.clear();
        }
        if g.seen_version != doc.version() {
            g.seen_version = doc.version();
            g.changed_at = now;
        }
        if let Some((v, rx)) = &g.pending {
            match poll(rx) {
                Ok(Some((file, marks))) => {
                    g.file = Some(file);
                    if g.version == u64::MAX || *v == doc.version() {
                        g.marks = marks;
                    }
                    g.version = *v;
                    g.pending = None;
                }
                Ok(None) => return,
                Err(()) => g.pending = None,
            }
        }
        if g.version == doc.version() {
            return;
        }
        let wait = g.changed_at + GUTTER_DEBOUNCE - now;
        if wait > 0.0 {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
            return;
        }
        let text = doc.text(0..doc.byte_len()).into_owned();
        let known = g.file.clone();
        let p = path.clone();
        let trust = self.trust.clone();
        g.pending = Some((
            doc.version(),
            spawn(ctx, move || compute_marks(&trust, &p, known, &text)),
        ));
    }

    /// Markers of `tab` (empty when unknown).
    pub fn marks(&self, tab: u64) -> &[Mark] {
        self.gutters.get(&tab).map_or(&[], |g| &g.marks)
    }

    /// Recompute every marker and the blame (after git operations, when the
    /// window regains focus...).
    pub fn invalidate(&mut self) {
        for g in self.gutters.values_mut() {
            g.version = u64::MAX;
            g.file = None;
        }
        if let Some(b) = &mut self.blame {
            b.version = u64::MAX;
        }
        self.stale = true;
    }

    /// The panel's folder is in a repository without the user's trust.
    fn untrusted(&self) -> bool {
        let Some(dir) = &self.key else {
            return false;
        };
        let generation = self.trust.generation();
        let mut last = self.untrusted.borrow_mut();
        match &*last {
            Some((d, g, answer)) if d == dir && *g == generation => *answer,
            _ => {
                let answer = self.trust.git_blocked(dir).is_some();
                *last = Some((dir.clone(), generation, answer));
                answer
            }
        }
    }

    /// The trusted folders changed: everything known is asked to git again
    /// (or dropped, where it may no longer run).
    pub fn trust_changed(&mut self) {
        self.gutters.clear();
        self.blame = None;
        self.key = None;
        self.repo = None;
        self.discover = None;
        self.queued = None;
        self.confirm_discard = None;
        self.status.clear();
        self.log.clear();
        self.stale = true;
    }

    pub fn forget_tab(&mut self, live: &[u64]) {
        self.gutters.retain(|id, _| live.contains(id));
        if self.blame.as_ref().is_some_and(|b| !live.contains(&b.tab)) {
            self.blame = None;
        }
    }

    // --- blame ---

    /// Fetches blame for the lines around the visible ones when needed.
    pub fn update_blame(
        &mut self,
        ctx: &Context,
        tab: u64,
        doc: &Document,
        painted: &PaintedLines,
    ) {
        if !self.blame_on {
            self.blame = None;
            return;
        }
        let Some(path) = doc.path().map(Path::to_path_buf) else {
            self.blame = None;
            return;
        };
        let (Some(first), Some(last)) = (painted.lines.first(), painted.lines.last()) else {
            return;
        };
        let visible = first.0..last.0 + 1;
        let reset = self
            .blame
            .as_ref()
            .is_none_or(|b| b.tab != tab || b.path != path || b.version != doc.version());
        if reset {
            let pending = self.blame.take().and_then(|b| b.pending);
            self.blame = Some(Blame {
                tab,
                path: path.clone(),
                version: doc.version(),
                range: 0..0,
                lines: HashMap::new(),
                pending: pending.filter(|p| p.0 == doc.version()),
                error: None,
            });
        }
        let b = self.blame.as_mut().expect("set above");
        if let Some((v, r, rx)) = &b.pending {
            match poll(rx) {
                Ok(Some(res)) => {
                    if *v == b.version {
                        match res {
                            Ok(lines) => {
                                b.range = r.clone();
                                b.lines = lines.into_iter().map(|l| (l.line, l)).collect();
                                b.error = None;
                            }
                            Err(e) => {
                                b.error = Some(e);
                                b.range = r.clone();
                            }
                        }
                    }
                    b.pending = None;
                }
                Ok(None) => return,
                Err(()) => b.pending = None,
            }
        }
        if b.range.start <= visible.start && visible.end <= b.range.end {
            return;
        }
        let total = doc.line_count().known.max(1);
        let range =
            visible.start.saturating_sub(BLAME_MARGIN)..(visible.end + BLAME_MARGIN).min(total);
        let contents = if doc.is_dirty() {
            if doc.byte_len() > BLAME_MAX_BYTES {
                b.error = Some(
                    "Autoría: el archivo tiene cambios sin guardar y es demasiado grande; guárdalo primero"
                        .into(),
                );
                b.range = range;
                return;
            }
            Some(doc.text(0..doc.byte_len()).into_owned().into_bytes())
        } else {
            None
        };
        let r2 = range.clone();
        let trust = self.trust.clone();
        let job = spawn(ctx, move || {
            let f = locate(&trust, &path)
                .ok_or_else(|| format!("Autoría: {}", no_repo(&trust, &path)))?;
            if !f.tracked && contents.is_none() {
                return Err("Autoría: el archivo no tiene seguimiento en Git".to_string());
            }
            f.repo
                .blame(&f.rel, r2, contents.as_deref())
                .map_err(|e| format!("Autoría: {e}"))
        });
        b.pending = Some((doc.version(), range, job));
    }

    /// Error of the blame of the active document, if any.
    pub fn blame_error(&self) -> Option<&str> {
        self.blame.as_ref().and_then(|b| b.error.as_deref())
    }

    /// Blame of one line (e2e / tooltips).
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn blame_line(&self, line: u64) -> Option<&BlameLine> {
        self.blame.as_ref().and_then(|b| b.lines.get(&line))
    }

    /// Width of the blame column for `font_size` (0 when off).
    pub fn blame_width(&self, char_w: f32) -> f32 {
        if self.blame_on {
            BLAME_COLS * char_w + 8.0
        } else {
            0.0
        }
    }

    /// Paints the blame column at `strip` and the change markers in the
    /// gutter of `painted` (after the editor painted itself).
    pub fn paint_overlays(
        &self,
        ui: &mut Ui,
        tab: u64,
        painted: &PaintedLines,
        strip: Rect,
        font_size: f32,
    ) {
        let dark = ui.visuals().dark_mode;
        // Change markers: a thin bar at the gutter's left edge.
        let marks = self.marks(tab);
        if !marks.is_empty() && !painted.lines.is_empty() {
            let painter = ui.painter_at(painted.gutter);
            let x0 = painted.gutter.left();
            let (add, modi, del) = if dark {
                (
                    Color32::from_rgb(80, 180, 90),
                    Color32::from_rgb(80, 140, 230),
                    Color32::from_rgb(220, 80, 80),
                )
            } else {
                (
                    Color32::from_rgb(40, 150, 60),
                    Color32::from_rgb(40, 100, 210),
                    Color32::from_rgb(200, 40, 40),
                )
            };
            let first = painted.lines[0].0;
            let last = painted.lines[painted.lines.len() - 1].0;
            let start = marks.partition_point(|m| m.lines.end.max(m.lines.start + 1) <= first);
            for m in &marks[start..] {
                if m.lines.start > last + 1 {
                    break;
                }
                match m.kind {
                    MarkKind::Added | MarkKind::Modified => {
                        let col = if m.kind == MarkKind::Added { add } else { modi };
                        for &(line, y0, y1) in &painted.lines {
                            if m.lines.contains(&line) {
                                painter.rect_filled(
                                    Rect::from_min_max(pos2(x0, y0), pos2(x0 + 3.0, y1)),
                                    0.0,
                                    col,
                                );
                            }
                        }
                    }
                    MarkKind::Deleted => {
                        // A small wedge on the boundary above line `start`.
                        let y = painted
                            .lines
                            .iter()
                            .find(|l| l.0 == m.lines.start)
                            .map(|l| l.1)
                            .or_else(|| {
                                painted
                                    .lines
                                    .iter()
                                    .find(|l| l.0 + 1 == m.lines.start)
                                    .map(|l| l.2)
                            });
                        if let Some(y) = y {
                            let pts = vec![pos2(x0, y - 4.0), pos2(x0 + 6.0, y), pos2(x0, y + 4.0)];
                            painter.add(egui::Shape::convex_polygon(pts, del, egui::Stroke::NONE));
                        }
                    }
                }
            }
        }
        // Blame column.
        if strip.width() <= 0.0 {
            return;
        }
        let painter = ui.painter_at(strip);
        let vis = ui.visuals();
        painter.rect_filled(strip, 0.0, vis.faint_bg_color);
        let font = FontId::monospace(font_size * 0.9);
        let Some(b) = self.blame.as_ref().filter(|b| b.tab == tab) else {
            return;
        };
        let weak = vis.weak_text_color();
        let mut prev_hash: Option<&str> = None;
        for &(line, y0, y1) in &painted.lines {
            let Some(l) = b.lines.get(&line) else {
                prev_hash = None;
                continue;
            };
            // Consecutive lines of the same commit: only the first labelled.
            let same = prev_hash == Some(l.hash.as_str());
            prev_hash = Some(l.hash.as_str());
            let row = Rect::from_min_max(pos2(strip.left(), y0), pos2(strip.right(), y1));
            if !same {
                painter.text(
                    pos2(strip.left() + 4.0, y0),
                    Align2::LEFT_TOP,
                    blame_label(l),
                    font.clone(),
                    if l.uncommitted {
                        vis.warn_fg_color
                    } else {
                        weak
                    },
                );
            }
            let id = ui.scope_id().with(("blame-row", line));
            let resp = ui.interact(row, id, Sense::hover());
            if !l.uncommitted {
                resp.on_hover_text(format!(
                    "{}\n{} · {}\n{}",
                    l.hash,
                    l.author,
                    date_of(l.time),
                    l.summary
                ));
            }
        }
        if b.pending.is_some() && b.lines.is_empty() {
            painter.text(
                strip.left_top() + vec2(4.0, 2.0),
                Align2::LEFT_TOP,
                "cargando autoría…",
                font,
                weak,
            );
        }
    }

    // --- "Ver cambios del archivo" ---

    /// Starts the unified diff of `path` against HEAD. `text` is the
    /// document's text (None when too big: the file on disk is used).
    pub fn request_file_diff(&mut self, ctx: &Context, path: PathBuf, text: Option<String>) {
        let trust = self.trust.clone();
        self.file_diff = Some(spawn(ctx, move || {
            file_diff(&trust, &path, text.as_deref())
        }));
    }

    // --- panel ---

    /// The folder whose repository the panel shows.
    /// A document without a file (`None`) keeps the last repository.
    pub fn set_context(&mut self, ctx: &Context, dir: Option<PathBuf>) {
        let Some(d) = dir else {
            return;
        };
        if Some(&d) == self.key.as_ref() {
            return;
        }
        self.key = Some(d.clone());
        // One `git rev-parse` per folder change (none while it stays).
        let trust = self.trust.clone();
        self.discover = Some((d.clone(), spawn(ctx, move || discover(&trust, &d))));
    }

    /// Runs `op` in the background (queued when another one is running).
    pub fn request(&mut self, ctx: &Context, op: Op) {
        let Some(repo) = self.repo.clone() else {
            let m = if self.untrusted() {
                crate::i18n::tr(UNTRUSTED)
            } else {
                "No hay ningún repositorio Git para el archivo o la carpeta actuales"
            };
            self.actions.push(GitAction::Message(m.into()));
            return;
        };
        if self.busy.is_some() {
            if op == Op::Refresh {
                self.stale = true;
            } else {
                self.queued = Some(op);
            }
            return;
        }
        let label = match &op {
            Op::Refresh => "Actualizando…".to_string(),
            Op::Stage(p) => format!("git add {p}"),
            Op::Unstage(p) => format!("git restore --staged {p}"),
            Op::StageAll => "git add -A".into(),
            Op::Commit(_) => "git commit".into(),
            Op::Discard(e) => format!("Descartando {}", e.path),
            Op::Switch(b) => format!("git switch {b}"),
            Op::CreateBranch(b) => format!("git switch -c {b}"),
            Op::Remote(r) => format!("git {}", r.label()),
            Op::MoreLog => "Cargando historial…".into(),
        };
        let skip = self.log.len();
        let rx = spawn(ctx, move || run_op(&repo, op, skip));
        self.busy = Some((label, rx));
    }

    /// Asks for confirmation before discarding the changes of `e`.
    pub fn ask_discard(&mut self, e: StatusEntry) {
        self.confirm_discard = Some(e);
    }

    /// Polls the background work; returns what the app must do.
    pub fn poll(&mut self, ctx: &Context) -> Vec<GitAction> {
        if let Some((dir, rx)) = &self.discover {
            match poll(rx) {
                Ok(Some(repo)) => {
                    let same = dir == self.key.as_ref().unwrap_or(dir);
                    self.discover = None;
                    if same {
                        if repo != self.repo {
                            self.repo = repo;
                            self.log.clear();
                            self.sel_commit = None;
                            self.commit_files.clear();
                            self.detail.clear();
                        }
                        // Nothing to refresh outside a repository (and no new
                        // discovery every frame).
                        self.stale = self.repo.is_some();
                    }
                }
                Ok(None) => {}
                Err(()) => self.discover = None,
            }
        } else if self.panel_open && self.repo.is_none() && self.stale {
            if let Some(d) = self.key.clone() {
                self.stale = false;
                let trust = self.trust.clone();
                self.discover = Some((d.clone(), spawn(ctx, move || discover(&trust, &d))));
            }
        }
        if let Some((_, rx)) = &self.busy {
            match poll(rx) {
                Ok(Some(r)) => {
                    self.busy = None;
                    self.apply(r);
                }
                Ok(None) => {}
                Err(()) => self.busy = None,
            }
        }
        if self.busy.is_none() && self.repo.is_some() {
            if let Some(op) = self.queued.take() {
                self.request(ctx, op);
            } else if self.stale && self.panel_open {
                self.stale = false;
                self.request(ctx, Op::Refresh);
            }
        }
        if let Some(rx) = &self.detail_job {
            match poll(rx) {
                Ok(Some(r)) => {
                    self.detail_job = None;
                    match r {
                        Ok((files, text)) => {
                            if let Some(f) = files {
                                self.commit_files = f;
                            }
                            self.detail = text;
                        }
                        Err(e) => self.detail = e,
                    }
                }
                Ok(None) => {}
                Err(()) => self.detail_job = None,
            }
        }
        if let Some(rx) = &self.file_diff {
            match poll(rx) {
                Ok(Some(r)) => {
                    self.file_diff = None;
                    match r {
                        Ok(Some((title, text))) => {
                            self.actions.push(GitAction::DiffTab { title, text })
                        }
                        Ok(None) => self
                            .actions
                            .push(GitAction::Message("Sin cambios respecto a HEAD".into())),
                        Err(e) => self.actions.push(GitAction::Message(e)),
                    }
                }
                Ok(None) => {}
                Err(()) => self.file_diff = None,
            }
        }
        std::mem::take(&mut self.actions)
    }

    fn apply(&mut self, r: OpResult) {
        match r {
            OpResult::Refreshed(Ok(s)) => {
                self.status = s.status;
                self.branch = s.branch;
                self.branches = s.branches;
                let changed = self.log.first().map(|c| &c.hash) != s.log.first().map(|c| &c.hash);
                self.log_done = s.log.len() < LOG_PAGE;
                if changed {
                    self.sel_commit = None;
                    self.commit_files.clear();
                    self.detail.clear();
                }
                self.log = s.log;
            }
            OpResult::Refreshed(Err(e)) => self.output = Some((e, false)),
            OpResult::Done {
                text,
                ok,
                files_changed,
            } => {
                if ok && text.is_empty() {
                    self.output = None;
                } else {
                    self.output = Some((text, ok));
                }
                if files_changed {
                    self.actions.push(GitAction::FilesChanged);
                }
                self.stale = true;
            }
            OpResult::Log(Ok(more)) => {
                self.log_done = more.len() < LOG_PAGE;
                self.log.extend(more);
            }
            OpResult::Log(Err(e)) => self.output = Some((e, false)),
        }
    }

    fn load_commit(&mut self, ctx: &Context, i: usize, file: Option<usize>) {
        let (Some(repo), Some(c)) = (self.repo.clone(), self.log.get(i).cloned()) else {
            return;
        };
        if self.sel_commit != Some(i) {
            self.commit_files.clear();
        }
        self.sel_commit = Some(i);
        self.sel_file = file;
        let path = file
            .and_then(|f| self.commit_files.get(f))
            .map(|f| f.path.clone());
        let want_files = path.is_none();
        self.detail = "Cargando…".into();
        self.detail_job = Some(spawn(ctx, move || {
            let files = if want_files {
                Some(repo.commit_files(&c).map_err(|e| e.to_string())?)
            } else {
                None
            };
            let text = repo
                .commit_diff(&c, path.as_deref())
                .map_err(|e| e.to_string())?;
            Ok((files, text))
        }));
    }

    /// Draws the panel (when open) and its confirmation dialog.
    pub fn show(&mut self, ui: &mut Ui, ctx: &Context) {
        self.confirm_dialog(ctx);
        if !self.panel_open {
            return;
        }
        egui::Panel::right("git-panel")
            .resizable(true)
            .default_size(380.0)
            .size_range(260.0..=900.0)
            .show(ui, |ui| self.panel(ui, ctx));
    }

    fn confirm_dialog(&mut self, ctx: &Context) {
        let Some(e) = self.confirm_discard.clone() else {
            return;
        };
        let mut choice = None;
        let r = egui::Modal::new(egui::Id::unique("git-discard")).show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.heading(crate::i18n::tr("Descartar cambios"));
            ui.add_space(6.0);
            let what = if e.is_untracked() {
                format!("Se borrará el archivo sin seguimiento «{}».", e.path)
            } else if e.index == 'A' {
                format!("Se quitará y se borrará el archivo añadido «{}».", e.path)
            } else {
                format!(
                    "«{}» volverá a su versión de HEAD; se perderán sus cambios (también los preparados).",
                    e.path
                )
            };
            ui.label(what);
            ui.label(RichText::new("Esta operación no se puede deshacer.").strong());
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Descartar").clicked() {
                    choice = Some(true);
                }
                if ui.button("Cancelar").clicked() {
                    choice = Some(false);
                }
            });
        });
        if r.should_close() {
            choice = Some(false);
        }
        if let Some(c) = choice {
            self.confirm_discard = None;
            if c {
                self.request(ctx, Op::Discard(e));
            }
        }
    }

    fn panel(&mut self, ui: &mut Ui, ctx: &Context) {
        ui.horizontal(|ui| {
            ui.heading(crate::i18n::tr("Git"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("✕")
                    .on_hover_text("Cerrar el panel")
                    .clicked()
                {
                    self.panel_open = false;
                }
                if ui
                    .add_enabled(self.repo.is_some(), Button::new("⟳").small())
                    .on_hover_text("Actualizar")
                    .clicked()
                {
                    self.request(ctx, Op::Refresh);
                }
            });
        });
        let Some(repo) = self.repo.clone() else {
            if self.discover.is_some() {
                ui.label("Buscando el repositorio…");
            } else if !git::git_available() {
                ui.label(
                    "No se encuentra el programa «git». Instálalo y comprueba que está en el PATH.",
                );
            } else if self.key.is_none() {
                ui.label("Abre un archivo guardado o una carpeta en el explorador para ver su repositorio.");
            } else if self.untrusted() {
                ui.label(crate::i18n::tr(UNTRUSTED));
                if ui
                    .button(crate::i18n::tr("Confianza de la carpeta…"))
                    .clicked()
                {
                    self.actions.push(GitAction::AskTrust);
                }
            } else {
                ui.label("El archivo o la carpeta actuales no están en un repositorio Git.");
            }
            return;
        };
        let name = repo
            .root()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| repo.root().display().to_string());
        ui.label(RichText::new(format!(
            "{name} · {}",
            self.branch.as_deref().unwrap_or("(HEAD separado)")
        )))
        .on_hover_text(repo.root().display().to_string());
        ui.horizontal(|ui| {
            let idle = self.busy.is_none();
            for (op, label, tip) in [
                (
                    RemoteOp::Fetch,
                    "Fetch",
                    "git fetch: trae las novedades del remoto sin tocar tus archivos",
                ),
                (
                    RemoteOp::Pull,
                    "Pull",
                    "git pull --ff-only: actualiza la rama si es un avance rápido",
                ),
                (
                    RemoteOp::Push,
                    "Push",
                    "git push: envía tus commits al remoto (nunca forzado)",
                ),
            ] {
                if ui
                    .add_enabled(idle, Button::new(label))
                    .on_hover_text(tip)
                    .clicked()
                {
                    self.request(ctx, Op::Remote(op));
                }
            }
            if let Some((label, _)) = &self.busy {
                ui.spinner();
                ui.label(RichText::new(label).small());
            }
        });
        ui.horizontal(|ui| {
            ui.selectable_value(
                &mut self.view,
                View::Cambios,
                format!("Cambios ({})", self.status.len()),
            );
            ui.selectable_value(&mut self.view, View::Historial, "Historial");
            ui.selectable_value(&mut self.view, View::Ramas, "Ramas");
        });
        ui.separator();
        if let Some((text, ok)) = self.output.clone() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(if ok {
                        RichText::new("Salida de git").strong()
                    } else {
                        RichText::new("Error de git")
                            .strong()
                            .color(ui.visuals().error_fg_color)
                    });
                    if ui.small_button("✕").clicked() {
                        self.output = None;
                    }
                });
                ScrollArea::vertical()
                    .id_salt("git-output")
                    .max_height(120.0)
                    .show(ui, |ui| {
                        ui.label(RichText::new(text).monospace().small());
                    });
            });
        }
        match self.view {
            View::Cambios => self.changes_view(ui, ctx, &repo),
            View::Historial => self.history_view(ui, ctx),
            View::Ramas => self.branches_view(ui, ctx),
        }
    }

    fn changes_view(&mut self, ui: &mut Ui, ctx: &Context, repo: &Repo) {
        let staged: Vec<StatusEntry> = self
            .status
            .iter()
            .filter(|e| e.is_staged())
            .cloned()
            .collect();
        let unstaged: Vec<StatusEntry> = self
            .status
            .iter()
            .filter(|e| e.is_unstaged())
            .cloned()
            .collect();
        let can_commit =
            !staged.is_empty() && !self.commit_msg.trim().is_empty() && self.busy.is_none();
        ui.label("Mensaje del commit:");
        let te = ui.add(
            TextEdit::multiline(&mut self.commit_msg)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("Describe los cambios preparados"),
        );
        if std::mem::take(&mut self.focus_msg) {
            te.request_focus();
        }
        ui.horizontal(|ui| {
            let b = ui.add_enabled(can_commit, Button::new("Confirmar (commit)"));
            let b = if staged.is_empty() {
                b.on_disabled_hover_text("Prepara (stage) algún cambio primero")
            } else {
                b.on_disabled_hover_text("Escribe el mensaje del commit")
            };
            if b.clicked() {
                let msg = self.commit_msg.clone();
                self.request(ctx, Op::Commit(msg));
                self.commit_msg.clear();
            }
            if ui
                .add_enabled(
                    !unstaged.is_empty() && self.busy.is_none(),
                    Button::new("Preparar todo"),
                )
                .clicked()
            {
                self.request(ctx, Op::StageAll);
            }
        });
        ui.separator();
        ScrollArea::vertical()
            .id_salt("git-changes")
            .show(ui, |ui| {
                ui.label(RichText::new(format!("Preparados ({})", staged.len())).strong());
                for e in &staged {
                    self.entry_row(ui, ctx, repo, e, true);
                }
                ui.add_space(6.0);
                ui.label(RichText::new(format!("Cambios ({})", unstaged.len())).strong());
                for e in &unstaged {
                    self.entry_row(ui, ctx, repo, e, false);
                }
                if self.status.is_empty() {
                    ui.label(RichText::new("No hay cambios.").weak());
                }
            });
    }

    fn entry_row(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        repo: &Repo,
        e: &StatusEntry,
        staged: bool,
    ) {
        ui.horizontal(|ui| {
            let idle = self.busy.is_none();
            if staged {
                if ui
                    .add_enabled(idle, Button::new("−").small())
                    .on_hover_text("Quitar de preparados (unstage)")
                    .clicked()
                {
                    self.request(ctx, Op::Unstage(e.path.clone()));
                }
            } else {
                if ui
                    .add_enabled(idle, Button::new("+").small())
                    .on_hover_text("Preparar (stage)")
                    .clicked()
                {
                    self.request(ctx, Op::Stage(e.path.clone()));
                }
                if ui
                    .add_enabled(idle && !e.is_conflicted(), Button::new("↶").small())
                    .on_hover_text("Descartar los cambios (pide confirmación)")
                    .clicked()
                {
                    self.ask_discard(e.clone());
                }
            }
            let label = format!("{}  ({})", e.path, e.describe());
            let r =
                ui.add(egui::Label::new(RichText::new(label).monospace()).sense(Sense::click()));
            if r.double_clicked() && !(e.worktree == 'D' || e.index == 'D') {
                self.actions.push(GitAction::Open(repo.abs(&e.path)));
            }
            r.on_hover_text("Doble clic: abrir el archivo");
        });
    }

    fn history_view(&mut self, ui: &mut Ui, ctx: &Context) {
        if self.log.is_empty() {
            ui.label(RichText::new("Todavía no hay commits.").weak());
            return;
        }
        let h = ui.available_height();
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let mut clicked = None;
        let mut more = false;
        ScrollArea::vertical()
            .id_salt("git-log")
            .max_height((h * 0.4).max(120.0))
            .auto_shrink([false, true])
            .show_rows(ui, row_h, self.log.len() + 1, |ui, range| {
                for i in range {
                    if i == self.log.len() {
                        if !self.log_done && ui.small_button("Cargar más…").clicked() {
                            more = true;
                        }
                        continue;
                    }
                    let c = &self.log[i];
                    let text = format!("{} {} — {} ({})", c.short, c.subject, c.author, c.date);
                    let r = ui
                        .selectable_label(self.sel_commit == Some(i), RichText::new(text).small());
                    if r.clicked() {
                        clicked = Some(i);
                    }
                }
            });
        if more {
            self.request(ctx, Op::MoreLog);
        }
        if let Some(i) = clicked {
            self.load_commit(ctx, i, None);
        }
        let Some(ci) = self.sel_commit else {
            ui.label(RichText::new("Selecciona un commit para ver sus archivos y cambios.").weak());
            return;
        };
        ui.separator();
        let mut file_clicked = None;
        ScrollArea::vertical()
            .id_salt("git-commit-files")
            .max_height(110.0)
            .show(ui, |ui| {
                for (fi, f) in self.commit_files.iter().enumerate() {
                    let name = match &f.orig {
                        Some(o) => format!("{} {} ← {}", f.status, f.path, o),
                        None => format!("{} {}", f.status, f.path),
                    };
                    if ui
                        .selectable_label(
                            self.sel_file == Some(fi),
                            RichText::new(name).monospace().small(),
                        )
                        .clicked()
                    {
                        file_clicked = Some(fi);
                    }
                }
            });
        if let Some(fi) = file_clicked {
            if self.sel_file == Some(fi) {
                self.load_commit(ctx, ci, None);
            } else {
                self.load_commit(ctx, ci, Some(fi));
            }
        }
        ui.horizontal(|ui| {
            if ui.button("Abrir en una pestaña").clicked() && !self.detail.is_empty() {
                let c = &self.log[ci];
                self.actions.push(GitAction::DiffTab {
                    title: format!("Commit {}", c.short),
                    text: self.detail.clone(),
                });
            }
            if self.detail_job.is_some() {
                ui.spinner();
            }
        });
        ScrollArea::both().id_salt("git-detail").show(ui, |ui| {
            let mut t = self.detail.as_str();
            ui.add(
                TextEdit::multiline(&mut t)
                    .code_editor()
                    .desired_width(f32::INFINITY),
            );
        });
    }

    fn branches_view(&mut self, ui: &mut Ui, ctx: &Context) {
        let idle = self.busy.is_none();
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.new_branch)
                    .hint_text("nombre de la rama nueva")
                    .desired_width(180.0),
            );
            if ui
                .add_enabled(
                    idle && !self.new_branch.trim().is_empty(),
                    Button::new("Crear y cambiar"),
                )
                .clicked()
            {
                let name = self.new_branch.trim().to_string();
                self.new_branch.clear();
                self.request(ctx, Op::CreateBranch(name));
            }
        });
        ui.separator();
        let mut switch = None;
        ScrollArea::vertical()
            .id_salt("git-branches")
            .show(ui, |ui| {
                for b in &self.branches {
                    ui.horizontal(|ui| {
                        if b.current {
                            ui.label(RichText::new(format!("● {}", b.name)).strong());
                        } else {
                            ui.label(format!("  {}", b.name));
                            if ui
                                .add_enabled(idle, Button::new("Cambiar").small())
                                .on_hover_text(
                                    "git switch (git se niega si perderías cambios locales)",
                                )
                                .clicked()
                            {
                                switch = Some(b.name.clone());
                            }
                        }
                    });
                }
            });
        if let Some(b) = switch {
            self.request(ctx, Op::Switch(b));
        }
    }

    /// Shows the panel on the commit message.
    pub fn focus_commit(&mut self) {
        self.panel_open = true;
        self.view = View::Cambios;
        self.focus_msg = true;
        self.stale = true;
    }
}

fn snapshot(repo: &Repo) -> Result<Snapshot, String> {
    let status = repo.status().map_err(|e| e.to_string())?;
    let branches = repo.branches().map_err(|e| e.to_string())?;
    let log = repo.log(LOG_PAGE, 0).map_err(|e| e.to_string())?;
    Ok(Snapshot {
        status,
        branch: repo.current_branch(),
        branches,
        log,
    })
}

fn run_op(repo: &Repo, op: Op, skip: usize) -> OpResult {
    let done = |r: Result<String, git::GitError>, files_changed: bool| match r {
        Ok(text) => OpResult::Done {
            text,
            ok: true,
            files_changed,
        },
        Err(e) => OpResult::Done {
            text: e.to_string(),
            ok: false,
            files_changed: false,
        },
    };
    match op {
        Op::Refresh => OpResult::Refreshed(snapshot(repo)),
        Op::MoreLog => OpResult::Log(repo.log(LOG_PAGE, skip).map_err(|e| e.to_string())),
        Op::Stage(p) => done(repo.stage(&p).map(|_| String::new()), false),
        Op::Unstage(p) => done(repo.unstage(&p).map(|_| String::new()), false),
        Op::StageAll => done(repo.stage(".").map(|_| String::new()), false),
        Op::Commit(m) => done(repo.commit(&m).map(|o| o.text), false),
        Op::Discard(e) => done(repo.discard(&e).map(|_| String::new()), true),
        Op::Switch(b) => done(repo.switch(&b).map(|o| o.text), true),
        Op::CreateBranch(b) => done(repo.create_branch(&b).map(|o| o.text), false),
        Op::Remote(r) => match repo.remote(r) {
            Ok(o) => OpResult::Done {
                text: if o.text.is_empty() {
                    format!("git {}: hecho", r.label())
                } else {
                    o.text
                },
                ok: o.ok,
                files_changed: o.ok && r == RemoteOp::Pull,
            },
            Err(e) => done(Err(e), false),
        },
    }
}

/// Unified diff of `path` against HEAD: `Ok(None)` when unchanged.
fn file_diff(trust: &Trust, path: &Path, text: Option<&str>) -> FileDiffResult {
    if !git::git_available() {
        return Err(git::GitError::NotFound.to_string());
    }
    let f = locate(trust, path).ok_or_else(|| no_repo(trust, path))?;
    let title = format!(
        "Cambios: {}",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    );
    let Some(text) = text else {
        // Too big to diff in memory: git's diff of the saved file.
        let d = f.repo.diff_head_file(&f.rel).map_err(|e| e.to_string())?;
        if d.trim().is_empty() {
            return Ok(None);
        }
        return Ok(Some((
            title,
            format!(
                "# Archivo grande: diferencias del archivo guardado en disco respecto a HEAD\n{d}"
            ),
        )));
    };
    let head = match f.repo.head_size(&f.rel) {
        Some(n) if n > GUTTER_MAX_BYTES => {
            // In HEAD but too big for an in-memory diff.
            let d = f.repo.diff_head_file(&f.rel).map_err(|e| e.to_string())?;
            return Ok((!d.trim().is_empty()).then_some((title, d)));
        }
        Some(_) => f
            .repo
            .head_blob(&f.rel, GUTTER_MAX_BYTES)
            .map_err(|e| e.to_string())?
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default(),
        None => String::new(),
    };
    let old = if head.is_empty() && !f.tracked {
        "/dev/null (sin seguimiento)".to_string()
    } else {
        format!("a/{} (HEAD)", f.rel)
    };
    let u = diff::unified(&old, &format!("b/{} (documento)", f.rel), &head, text, 3);
    Ok((!u.is_empty()).then_some((title, u)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(date_of(0), "1970-01-01");
        assert_eq!(date_of(1_700_000_000), "2023-11-14");
        assert_eq!(date_of(951_782_400), "2000-02-29");
    }

    #[test]
    fn blame_labels() {
        let mut b = BlameLine {
            line: 0,
            hash: "0123456789abcdef0123456789abcdef01234567".into(),
            author: "Una autora con nombre largo".into(),
            time: 0,
            summary: String::new(),
            uncommitted: false,
        };
        assert_eq!(blame_label(&b), "0123456 Una autora c 1970-01-01");
        b.uncommitted = true;
        assert_eq!(blame_label(&b), "sin confirmar");
    }
}
