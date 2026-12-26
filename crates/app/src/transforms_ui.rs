//! UI glue for the text transformations of `myedit_core::transform`:
//! applying a command to every selection of the editor as one undo step,
//! and running big ones in a background job.
//!
//! The commands are registered in the command registry by
//! `feature_commands.rs` (menu "Convertir", palette, keybindings).
//!
//! # Selections
//!
//! * Each non-empty selection is transformed on its own. Carets (empty
//!   selections) follow the command's [`NoSelection`] policy (caret line or
//!   whole document) only when no selection has text.
//! * Line-wise commands act on the lines touched by any selection or caret;
//!   lines are de-duplicated and contiguous lines form one block (so "sort"
//!   or "move line up" over carets on adjacent lines treat them together).
//! * Everything is applied with [`Document::apply_edits`]: one undo step.
//!
//! # Background
//!
//! Work over more than [`BACKGROUND_THRESHOLD`] bytes runs in a worker on a
//! [`Snapshot`]: a single target (whole document, selection or line range)
//! with a streaming form uses [`transform::plan_range`] (bounded memory,
//! like "replace all"), the rest compute the replacement texts there.
//! Work that cannot stream is refused above [`transform::INLINE_LIMIT`]
//! bytes, whatever the target, so no huge text is ever copied as strings.
//! Progress shows in the status bar, the job can be cancelled, and its
//! result is dropped as stale if the document changed in the meantime.
//!
//! # Bytes that are not UTF-8
//!
//! Text is read as bytes, never decoded lossily: lines that are not valid
//! UTF-8 are left unchanged and reported in the status message; sorting,
//! de-duplication and line moves refuse (see [`transform::refuses_invalid`]).

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;

use eframe::egui;
use myedit_core::transform::{
    self, lines_range, snap_boundary, Ctx, DupOptions, Kind, NoSelection, SortSpec, Stream,
    TransformCommand, TransformError,
};
use myedit_core::{Document, ReplacePlan};

use crate::editor::Editor;

/// Work over more bytes than this runs in a background job.
pub const BACKGROUND_THRESHOLD: u64 = 8 << 20;

/// The transformation commands (built once).
pub fn commands() -> &'static [TransformCommand] {
    static CMDS: OnceLock<Vec<TransformCommand>> = OnceLock::new();
    CMDS.get_or_init(transform::transform_commands)
}

// ----------------------------------------------------------------------
// Selection adapters: the only places that touch the editor's selections.
// ----------------------------------------------------------------------

/// Every selection (`anchor..head`) and the index of the primary one.
fn selections_of(ed: &Editor) -> (Vec<Range<u64>>, usize) {
    ed.selection_ranges()
}

/// Writes the selections back after a transformation.
fn restore_selections(ed: &mut Editor, doc: &mut Document, list: &[Range<u64>], primary: usize) {
    ed.set_selection_ranges(doc, list, primary);
}

// ----------------------------------------------------------------------
// Planning
// ----------------------------------------------------------------------

fn ordered(r: &Range<u64>) -> Range<u64> {
    r.start.min(r.end)..r.start.max(r.end)
}

/// A transformation resolved against the document: the ranges to rewrite
/// and how the selections map onto them.
#[derive(Clone, Debug)]
pub struct Work {
    pub cmd: usize,
    ctx: Ctx,
    /// Sorted, non-overlapping ranges to rewrite (for line moves: the
    /// block plus the line it swaps with).
    targets: Vec<Range<u64>>,
    /// Line moves: the moved block inside each target.
    blocks: Vec<Range<u64>>,
    /// Selections (`anchor..head`) and the primary index.
    sels: Vec<Range<u64>>,
    primary: usize,
    /// One target covering the whole document.
    whole: bool,
    /// Document version the work was resolved at.
    version: u64,
}

impl Work {
    /// Bytes to transform.
    pub fn bytes(&self) -> u64 {
        self.targets.iter().map(|t| t.end - t.start).sum()
    }

    pub fn command(&self) -> &'static TransformCommand {
        &commands()[self.cmd]
    }

    /// Runs in the background (big work).
    pub fn is_big(&self) -> bool {
        self.bytes() > BACKGROUND_THRESHOLD
    }

    /// Uses a streaming plan (one target: the whole document, a selection
    /// or a line range) instead of strings.
    fn streams(&self) -> bool {
        self.targets.len() == 1
            && self.command().kind == Kind::Text
            && !matches!(self.command().stream, Stream::None)
            && self.is_big()
    }
}

/// Sorts ranges and merges those that overlap (and, with `touching`, those
/// that only touch).
fn merge(mut v: Vec<Range<u64>>, touching: bool) -> Vec<Range<u64>> {
    v.sort_by_key(|r| (r.start, r.end));
    let mut out: Vec<Range<u64>> = Vec::with_capacity(v.len());
    for r in v {
        match out.last_mut() {
            Some(l) if r.start < l.end || (touching && r.start == l.end) => {
                l.end = l.end.max(r.end)
            }
            _ => out.push(r),
        }
    }
    out
}

/// Resolves command `cmd` (index in [`commands`]) against the selections.
/// `Ok(None)`: nothing to do (e.g. moving the first line up).
///
/// `allowed`: the narrowed bytes (`Editor::narrowed_bytes`), if narrowed.
/// Selections are clamped to it, targets (whole document, lines) are
/// clamped to it, and line moves that would cross its edges are refused.
pub fn prepare(
    doc: &Document,
    sels: Vec<Range<u64>>,
    primary: usize,
    cmd: usize,
    allowed: Option<Range<u64>>,
) -> Result<Option<Work>, TransformError> {
    let c = &commands()[cmd];
    let len = doc.byte_len();
    let (lo, hi) = allowed
        .as_ref()
        .map_or((0, len), |a| (a.start, a.end.min(len)));
    let clamp = |o: u64| o.clamp(lo, hi.max(lo));
    let sels: Vec<Range<u64>> = sels
        .into_iter()
        .map(|r| clamp(r.start)..clamp(r.end))
        .collect();
    let ext = doc
        .path()
        .and_then(|p| p.extension())
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut ctx = Ctx::for_extension(&ext);
    ctx.eol = doc.newline();
    let mut work = Work {
        cmd,
        ctx,
        targets: Vec::new(),
        blocks: Vec::new(),
        sels,
        primary,
        whole: false,
        version: doc.version(),
    };
    if c.kind != Kind::Text {
        let blocks = merge(
            work.sels
                .iter()
                .map(|s| lines_range(doc, &ordered(s)))
                .collect::<Result<_, _>>()?,
            true,
        );
        let up = c.kind == Kind::MoveUp;
        // Narrowed: a move may rewrite up to the terminator of the last
        // narrowed line, never a hidden line.
        let edge = match &allowed {
            Some(a) => Some(a.start..lines_range(doc, &(a.end..a.end))?.end),
            None => None,
        };
        for b in &blocks {
            let region = if up {
                if b.start == 0 {
                    return Ok(None);
                }
                let l = doc.line_of_offset(b.start).ok_or_else(not_ready)?;
                doc.offset_of_line(l - 1).ok_or_else(not_ready)?..b.end
            } else {
                if b.end >= len {
                    return Ok(None);
                }
                b.start..lines_range(doc, &(b.end..b.end))?.end
            };
            if edge
                .as_ref()
                .is_some_and(|e| region.start < e.start || region.end > e.end)
            {
                return Err(TransformError::new(crate::editor::NARROW_LOCKED));
            }
            work.targets.push(region);
        }
        work.blocks = blocks;
        return Ok(Some(work));
    }
    let any_text = work.sels.iter().any(|s| s.start != s.end);
    let several = work.sels.len() > 1;
    let mut sel_targets = Vec::new();
    let mut line_targets = Vec::new();
    for s in &work.sels {
        let s = ordered(s);
        if !s.is_empty() {
            if c.linewise {
                line_targets.push(lines_range(doc, &s)?);
            } else {
                sel_targets.push(s);
            }
        } else if any_text {
            // A caret next to selections with text: only line-wise
            // commands use its line.
            if c.linewise {
                line_targets.push(lines_range(doc, &s)?);
            }
        } else if c.no_selection == NoSelection::Line || (c.linewise && several) {
            // Several carets act on their lines even for commands that
            // take the whole document from a single caret (sort...).
            line_targets.push(lines_range(doc, &s)?);
        } else {
            work.whole = true;
            line_targets.push(0..len);
        }
    }
    // Lines of different selections are de-duplicated and contiguous
    // lines form one block; selections are rewritten one by one.
    let mut targets = merge(line_targets, true);
    targets.extend(sel_targets);
    work.targets = merge(targets, false);
    if allowed.is_some() {
        // Line targets (and "whole document") end at the narrowed edge.
        for t in &mut work.targets {
            *t = clamp(t.start)..clamp(t.end);
        }
        work.whole = false;
    } else {
        work.whole |= work.targets.len() == 1 && work.targets[0] == (0..len) && len > 0;
    }
    Ok(Some(work))
}

fn not_ready() -> TransformError {
    TransformError::new("El documento aún se está indexando; inténtelo de nuevo en un momento")
}

fn cancelled() -> TransformError {
    TransformError::new("Operación cancelada")
}

/// The new content of a target.
enum TargetOut {
    /// The whole target replaced.
    Text(String),
    /// A target that is not valid UTF-8: per-line edits (document
    /// offsets, sorted) that leave the invalid lines alone.
    Lines(Vec<(Range<u64>, String)>),
}

impl TargetOut {
    /// New length of `t` after this.
    fn new_len(&self, t: &Range<u64>) -> u64 {
        match self {
            TargetOut::Text(s) => s.len() as u64,
            TargetOut::Lines(e) => {
                let d: i64 = e
                    .iter()
                    .map(|(r, s)| s.len() as i64 - (r.end - r.start) as i64)
                    .sum();
                ((t.end - t.start) as i64 + d) as u64
            }
        }
    }
}

/// Replacements of every target (`None`: unchanged) and the lines left
/// unchanged because they are not UTF-8.
type Computed = (Vec<Option<TargetOut>>, u64);

/// Computes the replacement of every target, reading its bytes with
/// `bytes_of` (never a lossy decode). Checks `cancel` between targets.
fn compute(
    work: &Work,
    bytes_of: impl Fn(Range<u64>) -> Vec<u8>,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<Computed, TransformError> {
    let c = work.command();
    let mut outs = Vec::with_capacity(work.targets.len());
    let mut invalid = 0;
    let mut done = 0;
    for t in &work.targets {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(cancelled());
        }
        match String::from_utf8(bytes_of(t.clone())) {
            Ok(text) => {
                let out = (c.run)(&text, &work.ctx)?;
                outs.push((out != text).then_some(TargetOut::Text(out)));
            }
            Err(e) => {
                let (edits, n) =
                    transform::invalid_line_edits(e.as_bytes(), t.start, c, &work.ctx)?;
                invalid += n;
                outs.push((!edits.is_empty()).then_some(TargetOut::Lines(edits)));
            }
        }
        done += t.end - t.start;
        if let Some(p) = progress {
            p.store(done, Ordering::Relaxed);
        }
    }
    Ok((outs, invalid))
}

/// `msg` with the note about lines that are not UTF-8, if any.
fn with_invalid_note(msg: String, invalid: u64) -> String {
    if invalid == 0 {
        msg
    } else {
        format!("{msg}; {}", transform::invalid_note(invalid))
    }
}

/// Applies computed replacements as one undo step and maps the selections.
/// Returns the status message and whether the document changed.
/// `range` replaced by `new` without the bytes that stay the same at both
/// ends: a line move rewrites the region's last terminator as it was, and
/// the document's narrowing guard refuses changes to it (it is outside).
fn trim_unchanged<'a>(doc: &Document, range: Range<u64>, new: &'a str) -> (Range<u64>, &'a str) {
    let old = doc.bytes(range.clone());
    let nb = new.as_bytes();
    let mut p = old.iter().zip(nb).take_while(|(a, b)| a == b).count();
    // Same bytes before `p` in both: the same character boundaries.
    while !new.is_char_boundary(p) {
        p -= 1;
    }
    let max_s = (old.len() - p).min(nb.len() - p);
    let mut s = old
        .iter()
        .rev()
        .zip(nb.iter().rev())
        .take(max_s)
        .take_while(|(a, b)| a == b)
        .count();
    while !new.is_char_boundary(nb.len() - s) {
        s -= 1;
    }
    let r = range.start + p as u64..range.end - s as u64;
    (r, &new[p..nb.len() - s])
}

fn install(
    work: &Work,
    (outs, invalid): Computed,
    ed: &mut Editor,
    doc: &mut Document,
) -> Result<(String, bool), TransformError> {
    let c = work.command();
    if outs.iter().all(Option::is_none) {
        let msg = format!("{}: sin cambios", c.name);
        return Ok((with_invalid_note(msg, invalid), false));
    }
    if doc.version() != work.version {
        return Err(TransformError::new(
            "El documento ha cambiado durante la operación; no se ha aplicado",
        ));
    }
    // New start and length of every target, after all the edits.
    let mut shift: i64 = 0;
    let mut new_pos = Vec::with_capacity(work.targets.len());
    for (t, o) in work.targets.iter().zip(&outs) {
        let old = t.end - t.start;
        let new = o.as_ref().map_or(old, |o| o.new_len(t));
        new_pos.push(((t.start as i64 + shift) as u64, new));
        shift += new as i64 - old as i64;
    }
    let mut edits: Vec<(Range<u64>, &str)> = Vec::new();
    for (t, o) in work.targets.iter().zip(&outs) {
        match o {
            None => {}
            Some(TargetOut::Text(s)) => edits.push(trim_unchanged(doc, t.clone(), s)),
            Some(TargetOut::Lines(e)) => edits.extend(e.iter().map(|(r, s)| (r.clone(), &s[..]))),
        }
    }
    doc.break_undo_coalescing();
    doc.apply_edits(&edits)?;
    doc.break_undo_coalescing();

    let total_shift = |off: u64| -> u64 {
        // Shift of an offset outside every target: edits before it.
        let i = work.targets.partition_point(|t| t.end <= off);
        if i == 0 {
            off
        } else {
            let (s, n) = new_pos[i - 1];
            let t = &work.targets[i - 1];
            (off as i64 + (s + n) as i64 - t.end as i64) as u64
        }
    };
    let owner = |off: u64| {
        let i = work.targets.partition_point(|t| t.end < off);
        (i < work.targets.len() && work.targets[i].start <= off).then_some(i)
    };
    let moving = c.kind != Kind::Text;
    let mut out_sels = Vec::with_capacity(work.sels.len());
    for s in &work.sels {
        let r = ordered(s);
        let mapped = match owner(r.start) {
            Some(i) if moving => {
                let b = &work.blocks[i];
                let (start, _) = new_pos[i];
                // Where the moved block starts in the new region text.
                let skip = match (&outs[i], c.kind) {
                    (Some(TargetOut::Text(o)), Kind::MoveDown) => transform::split_keep(o)
                        .next()
                        .map_or(0, |(b, e)| (b.len() + e.len()) as u64),
                    _ => 0,
                };
                let delta = (start + skip) as i64 - b.start as i64;
                let f = |o: u64| snap_boundary(doc, (o as i64 + delta).max(0) as u64);
                f(s.start)..f(s.end)
            }
            Some(i) => {
                let t = &work.targets[i];
                let (start, n) = new_pos[i];
                if outs[i].is_none() {
                    let f = |o: u64| o - t.start + start;
                    f(s.start)..f(s.end)
                } else if r.is_empty() {
                    let c = snap_boundary(doc, start + (r.start - t.start).min(n));
                    c..c
                } else {
                    start..start + n
                }
            }
            None => total_shift(s.start)..total_shift(s.end),
        };
        out_sels.push(mapped);
    }
    restore_selections(ed, doc, &out_sels, work.primary);
    let n = outs.iter().filter(|o| o.is_some()).count();
    let where_ = if n > 1 {
        format!(" en {n} bloques")
    } else {
        String::new()
    };
    let msg = format!("{} aplicado{where_} (Ctrl+Z lo deshace)", c.name);
    Ok((with_invalid_note(msg, invalid), true))
}

/// Every target passes the central narrowing check
/// (`Editor::check_narrowed`) before anything is computed or applied.
fn check_targets(work: &Work, ed: &Editor, doc: &Document) -> Result<(), TransformError> {
    for t in &work.targets {
        let r = if work.command().kind == Kind::Text {
            ed.check_narrowed(doc, t)
        } else {
            // A line move also rewrites the terminator of the last narrowed
            // line (checked against the line edges by `prepare`).
            ed.check_narrowed(doc, &(t.start..t.start))
        };
        r.map_err(TransformError::new)?;
    }
    Ok(())
}

/// What [`start`] did.
pub enum Started {
    /// Done on this thread: status message, document edited.
    Done(String, bool),
    /// Running in the background.
    Job(Box<TransformJob>),
}

/// Settings of the sort commands kept by the app: the last "Ordenación
/// avanzada" and the options of "Duplicados avanzado".
#[derive(Clone, Debug, Default)]
pub struct SortSettings {
    pub spec: Option<Arc<SortSpec>>,
    pub dups: DupOptions,
}

/// Longest reference line of "sort by similarity" (characters).
const MAX_REFERENCE: usize = 4096;

/// The caret's line (the reference of "sort by similarity") and the
/// 1-based number of the word at or before the caret in it ("sort by
/// word").
fn caret_line_and_word(ed: &Editor, doc: &Document) -> (String, usize) {
    let caret = ed.caret();
    let Some(l) = doc.line_of_offset(caret) else {
        return (String::new(), 1);
    };
    let start = doc.offset_of_line(l).unwrap_or(caret);
    let line = doc.line(l).map(|t| t.into_owned()).unwrap_or_default();
    let col = (caret.saturating_sub(start) as usize).min(line.len());
    let mut word = 0;
    let mut in_word = false;
    for (i, c) in line.char_indices() {
        if i > col {
            break;
        }
        let w = !c.is_whitespace();
        if w && !in_word {
            word += 1;
        }
        in_word = w;
    }
    let reference: String = line.chars().take(MAX_REFERENCE).collect();
    (reference, word.max(1))
}

/// Runs command `cmd` (index in [`commands`]) on the editor's selections:
/// small work right away, big work as a background job of tab `tab`.
#[cfg(test)]
pub fn start(
    ctx: &egui::Context,
    ed: &mut Editor,
    doc: &mut Document,
    tab: u64,
    cmd: usize,
) -> Result<Started, TransformError> {
    start_with(ctx, ed, doc, tab, cmd, &SortSettings::default())
}

/// [`start`] with the app's sort settings.
pub fn start_with(
    ctx: &egui::Context,
    ed: &mut Editor,
    doc: &mut Document,
    tab: u64,
    cmd: usize,
    sort: &SortSettings,
) -> Result<Started, TransformError> {
    let (sels, primary) = selections_of(ed);
    let allowed = ed.narrowed_bytes(doc);
    let Some(mut work) = prepare(doc, sels, primary, cmd, allowed)? else {
        let name = commands()[cmd].name;
        return Ok(Started::Done(format!("{name}: sin cambios"), false));
    };
    let (reference, word) = caret_line_and_word(ed, doc);
    // A multi-key sort by similarity compares with the caret line too.
    work.ctx.sort_spec = sort.spec.as_ref().map(|s| {
        if s.key == transform::SortKey::Similarity && s.reference.is_empty() {
            Arc::new((**s).clone().with_reference(&reference))
        } else {
            Arc::clone(s)
        }
    });
    work.ctx.sort_reference = reference;
    work.ctx.sort_word = word;
    work.ctx.dups = sort.dups.clone();
    // Any target (document, selection or line) that cannot stream is
    // refused above the limit: strings of it would be copied several times.
    if !work.streams() && work.bytes() > transform::INLINE_LIMIT {
        return Err(TransformError::new(
            "Esta operación no está disponible en documentos tan grandes",
        ));
    }
    check_targets(&work, ed, doc)?;
    if !work.is_big() {
        let outs = compute(&work, |r| doc.bytes(r).into_owned(), None, None)?;
        let (m, edited) = install(&work, outs, ed, doc)?;
        return Ok(Started::Done(m, edited));
    }
    Ok(Started::Job(Box::new(TransformJob::spawn(
        ctx, doc, tab, work,
    ))))
}

// ----------------------------------------------------------------------
// Background job
// ----------------------------------------------------------------------

enum JobOutput {
    Plan(Result<ReplacePlan, TransformError>),
    Texts(Result<Computed, TransformError>),
}

/// A transformation running in a worker thread.
pub struct TransformJob {
    pub tab: u64,
    work: Work,
    total: u64,
    progress: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<JobOutput>,
}

impl TransformJob {
    fn spawn(ctx: &egui::Context, doc: &mut Document, tab: u64, work: Work) -> TransformJob {
        // A replace snapshot also holds the post-save buffer switch, so a
        // save finishing meanwhile does not make the result stale.
        let snap = doc.snapshot_for_replace();
        let total = work.bytes();
        let progress = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (p, c, ctx, w) = (
            Arc::clone(&progress),
            Arc::clone(&cancel),
            ctx.clone(),
            work.clone(),
        );
        thread::spawn(move || {
            let out = if w.streams() {
                JobOutput::Plan(transform::plan_range(
                    &snap,
                    w.targets[0].clone(),
                    w.command(),
                    &w.ctx,
                    Some(&c),
                    Some(&p),
                ))
            } else {
                JobOutput::Texts(compute(
                    &w,
                    |r| snap.bytes(r).into_owned(),
                    Some(&c),
                    Some(&p),
                ))
            };
            let _ = tx.send(out);
            ctx.request_repaint();
        });
        TransformJob {
            tab,
            work,
            total,
            progress,
            cancel,
            rx,
        }
    }

    pub fn name(&self) -> &'static str {
        self.work.command().name
    }

    /// Fraction done.
    pub fn progress(&self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            (self.progress.load(Ordering::Relaxed) as f64 / self.total as f64).min(1.0) as f32
        }
    }

    /// Status bar text.
    pub fn label(&self) -> String {
        format!("{}… {:.0} %", self.name(), self.progress() * 100.0)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Whether the worker has finished (then [`finish`](Self::finish)).
    fn try_take(&self) -> Option<Option<JobOutput>> {
        match self.rx.try_recv() {
            Ok(o) => Some(Some(o)),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(None),
        }
    }

    /// Installs the result if the worker is done: `None` while running,
    /// else the status message and whether the document changed. A result
    /// for a document that changed meanwhile is dropped.
    pub fn poll(&self, ed: &mut Editor, doc: &mut Document) -> Option<(String, bool)> {
        let out = self.try_take()?;
        let name = self.name();
        // Narrowed meanwhile: the result must still fit the visible lines.
        let out = match check_targets(&self.work, ed, doc) {
            Ok(()) => out,
            Err(e) => Some(JobOutput::Texts(Err(e))),
        };
        let res = match out {
            None => Err(cancelled()),
            Some(JobOutput::Texts(r)) => r.and_then(|outs| install(&self.work, outs, ed, doc)),
            Some(JobOutput::Plan(r)) => r.and_then(|plan| {
                let invalid = plan.invalid_lines();
                doc.break_undo_coalescing();
                let n = doc.apply_replace_plan(plan)?;
                doc.break_undo_coalescing();
                if n == 0 {
                    let msg = format!("{name}: sin cambios");
                    return Ok((with_invalid_note(msg, invalid), false));
                }
                // Only the primary caret survives a streamed rewrite.
                let c = snap_boundary(doc, self.work.sels[self.work.primary].end);
                restore_selections(ed, doc, std::slice::from_ref(&(c..c)), 0);
                let msg = format!("{name} aplicado (Ctrl+Z lo deshace)");
                Ok((with_invalid_note(msg, invalid), true))
            }),
        };
        Some(match res {
            Ok(r) => r,
            Err(e) if e == cancelled() => (format!("{name}: cancelado"), false),
            Err(e) => (format!("{name}: {e}"), false),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(id: &str) -> usize {
        commands().iter().position(|c| c.id == id).unwrap()
    }

    fn all(doc: &Document) -> String {
        doc.text(0..doc.byte_len()).into_owned()
    }

    /// Runs `id` on a document with the given selections (`anchor..head`).
    fn run(text: &str, sels: &[Range<u64>], id: &str) -> (Document, Editor, String) {
        let mut doc = Document::from_text(text);
        let mut ed = Editor::default();
        ed.set_selection_ranges(&mut doc, sels, sels.len() - 1);
        let ctx = egui::Context::default();
        let msg = match start(&ctx, &mut ed, &mut doc, 1, idx(id)) {
            Ok(Started::Done(m, _)) => m,
            Ok(Started::Job(_)) => panic!("small work must not go to the background"),
            Err(e) => e.to_string(),
        };
        (doc, ed, msg)
    }

    fn ranges(ed: &Editor) -> Vec<Range<u64>> {
        ed.selection_ranges().0
    }

    #[test]
    fn every_selection_is_transformed_in_one_undo_step() {
        let (mut doc, ed, msg) = run("uno dos tres", &[0..3, 8..12], "convert.upper");
        assert_eq!(all(&doc), "UNO dos TRES");
        assert!(msg.contains("2 bloques"), "{msg}");
        assert_eq!(ranges(&ed), vec![0..3, 8..12]);
        doc.undo();
        assert_eq!(all(&doc), "uno dos tres");
        assert!(!doc.can_undo());
    }

    #[test]
    fn growing_selections_shift_later_ones() {
        let (doc, ed, _) = run("ab cd ef", &[0..2, 6..8], "convert.base64_encode");
        assert_eq!(all(&doc), "YWI= cd ZWY=");
        assert_eq!(ranges(&ed), vec![0..4, 8..12]);
    }

    #[test]
    fn linewise_commands_dedupe_lines_of_several_carets() {
        // Two carets on line 0 and one on line 2: lines 0 and 2 commented
        // once each.
        let (mut doc, ed, _) = run("a\nb\nc\n", &[0..0, 1..1, 4..4], "edit.toggle_comment");
        assert_eq!(all(&doc), "// a\nb\n// c\n");
        assert_eq!(ed.selection_count(), 3);
        doc.undo();
        assert_eq!(all(&doc), "a\nb\nc\n");
    }

    #[test]
    fn contiguous_lines_form_one_block() {
        let (doc, _, _) = run("c\nb\na\n0\n", &[0..0, 2..2, 4..4], "sort.asc");
        assert_eq!(all(&doc), "a\nb\nc\n0\n");
        // A single caret sorts the whole document.
        let (doc, _, _) = run("c\nb\na\n0\n", std::slice::from_ref(&(2..2)), "sort.asc");
        assert_eq!(all(&doc), "0\na\nb\nc\n");
    }

    #[test]
    fn duplicate_line_with_carets_on_separate_lines() {
        let (doc, ed, _) = run("a\nb\nc\n", &[0..0, 4..4], "edit.duplicate_line");
        assert_eq!(all(&doc), "a\na\nb\nc\nc\n");
        assert_eq!(ed.selection_count(), 2);
    }

    #[test]
    fn move_lines_up_with_two_carets() {
        let (mut doc, ed, _) = run("0\n1\n2\n3\n", &[2..2, 6..6], "edit.move_line_up");
        assert_eq!(all(&doc), "1\n0\n3\n2\n");
        assert_eq!(ranges(&ed), vec![0..0, 4..4]);
        doc.undo();
        assert_eq!(all(&doc), "0\n1\n2\n3\n");
        // The first line cannot go up: nothing changes.
        let (doc, _, msg) = run("0\n1\n", &[0..0, 2..2], "edit.move_line_up");
        assert_eq!(all(&doc), "0\n1\n");
        assert!(msg.contains("sin cambios"), "{msg}");
    }

    #[test]
    fn move_lines_down_keeps_carets_on_their_lines() {
        let (doc, ed, _) = run("0\n1\n2\n3\n", &[1..1, 4..4], "edit.move_line_down");
        assert_eq!(all(&doc), "1\n0\n3\n2\n");
        assert_eq!(ranges(&ed), vec![3..3, 6..6]);
    }

    #[test]
    fn carets_are_ignored_when_some_selection_has_text() {
        let (doc, _, _) = run("abc\ndef", &[0..1, 5..5], "convert.upper");
        assert_eq!(all(&doc), "Abc\ndef");
    }

    #[test]
    fn single_selection_matches_the_core_apply() {
        for (text, sel, id) in [
            ("hola mundo\n", 0..4, "convert.upper"),
            ("b\na\nc", 0..0, "sort.asc"),
            ("x\ny\n", 2..2, "edit.delete_line"),
            ("  a  \n", 0..0, "edit.trim_both"),
        ] {
            let (doc, _, _) = run(text, std::slice::from_ref(&sel), id);
            let mut core = Document::from_text(text);
            let cmd = &commands()[idx(id)];
            transform::apply(&mut core, sel, cmd, &Ctx::default()).unwrap();
            assert_eq!(all(&doc), all(&core), "{id}");
        }
    }

    fn big_doc() -> Document {
        let mut s = String::new();
        let mut i: u64 = 0;
        while (s.len() as u64) <= BACKGROUND_THRESHOLD + 1024 {
            i = i
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push_str(&format!("línea {:016x}\n", i));
        }
        Document::from_text(&s)
    }

    fn wait(job: &TransformJob, ed: &mut Editor, doc: &mut Document) -> (String, bool) {
        loop {
            if let Some(r) = job.poll(ed, doc) {
                return r;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn big_whole_document_sort_runs_in_the_background() {
        let mut doc = big_doc();
        let mut ed = Editor::default();
        let ctx = egui::Context::default();
        let Started::Job(job) = start(&ctx, &mut ed, &mut doc, 7, idx("sort.asc")).unwrap() else {
            panic!("expected a background job");
        };
        assert_eq!(job.tab, 7);
        let (msg, edited) = wait(&job, &mut ed, &mut doc);
        assert!(edited, "{msg}");
        let t = all(&doc);
        let lines: Vec<&str> = t.lines().collect();
        assert!(lines.windows(2).all(|w| w[0] <= w[1]));
        doc.undo();
        assert!(!doc.can_undo(), "one undo step");
    }

    #[test]
    fn big_selection_job_result_is_dropped_when_the_document_changes() {
        let mut doc = big_doc();
        let mut ed = Editor::default();
        let len = doc.byte_len();
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(0..len - 1)), 0);
        let ctx = egui::Context::default();
        let Started::Job(job) = start(&ctx, &mut ed, &mut doc, 1, idx("convert.upper")).unwrap()
        else {
            panic!("expected a background job");
        };
        doc.insert(len, "x").unwrap();
        let (msg, edited) = wait(&job, &mut ed, &mut doc);
        assert!(!edited);
        assert!(msg.contains("ha cambiado"), "{msg}");
        assert!(all(&doc).starts_with("línea"));
    }

    #[test]
    fn background_jobs_can_be_cancelled() {
        let mut doc = big_doc();
        let mut ed = Editor::default();
        let len = doc.byte_len();
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(0..len)), 0);
        let ctx = egui::Context::default();
        let Started::Job(job) = start(&ctx, &mut ed, &mut doc, 1, idx("convert.upper")).unwrap()
        else {
            panic!("expected a background job");
        };
        job.cancel();
        let (msg, _) = wait(&job, &mut ed, &mut doc);
        // Either cancelled before the worker started or applied: never
        // half done.
        let t = all(&doc);
        assert!(msg.contains("cancelado") || t.starts_with("LÍNEA"), "{msg}");
    }

    #[test]
    fn huge_targets_that_cannot_stream_are_refused() {
        let line = "abcdefghij klmnopqrst uvwxyz 0123456789\n";
        let n = (transform::INLINE_LIMIT as usize / line.len()) + 2;
        let mut doc = Document::from_text(&line.repeat(n));
        let len = doc.byte_len();
        let mut ed = Editor::default();
        let ctx = egui::Context::default();
        // A huge selection with a command that has no streaming form.
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(1..len - 1)), 0);
        let e = start(&ctx, &mut ed, &mut doc, 1, idx("convert.base64_encode"))
            .err()
            .expect("refused");
        assert!(e.0.contains("tan grandes"), "{e}");
        // Several selections together above the limit: no single plan.
        let half = len / 2;
        ed.set_selection_ranges(&mut doc, &[1..half - 1, half + 1..len - 1], 1);
        let e = start(&ctx, &mut ed, &mut doc, 1, idx("convert.upper"))
            .err()
            .expect("refused");
        assert!(e.0.contains("tan grandes"), "{e}");
        assert!(!doc.can_undo());
    }

    #[test]
    fn big_line_range_streams_and_leaves_the_rest_alone() {
        let mut doc = big_doc();
        let first = doc.line(0).unwrap().into_owned();
        let l1 = doc.offset_of_line(1).unwrap();
        let len = doc.byte_len();
        let last = doc.line_of_offset(len - 1).unwrap();
        let end = doc.offset_of_line(last).unwrap();
        let tail = doc.text(end..len).into_owned();
        let mut ed = Editor::default();
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(l1 + 1..end - 1)), 0);
        let ctx = egui::Context::default();
        let Started::Job(job) = start(&ctx, &mut ed, &mut doc, 1, idx("sort.desc")).unwrap() else {
            panic!("expected a background job");
        };
        assert!(job.work.streams(), "a line range streams");
        let (msg, edited) = wait(&job, &mut ed, &mut doc);
        assert!(edited, "{msg}");
        let t = all(&doc);
        assert!(t.starts_with(&first));
        assert!(t.ends_with(&tail));
        let mid: Vec<&str> = t[l1 as usize..end as usize].lines().collect();
        assert!(mid.windows(2).all(|w| w[0] >= w[1]));
        doc.undo();
        assert!(!doc.can_undo(), "one undo step");
    }

    fn open_utf8(name: &str, bytes: &[u8]) -> Document {
        let dir = std::env::temp_dir().join(format!("myedit-tui-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        let o = myedit_core::OpenOptions {
            encoding: Some(myedit_core::Encoding::Utf8),
            ..Default::default()
        };
        let mut d = Document::open_with(&p, &o).unwrap();
        while !d.line_count().complete {
            d.poll();
        }
        d
    }

    fn bytes(doc: &Document) -> Vec<u8> {
        doc.chunks(0..doc.byte_len())
            .flat_map(|c| c.to_vec())
            .collect()
    }

    #[test]
    fn invalid_utf8_lines_are_kept_and_reported() {
        let src = b"uno\ndos \xe9\ntres\n".to_vec();
        let mut doc = open_utf8("inv.txt", &src);
        let mut ed = Editor::default();
        let len = doc.byte_len();
        ed.set_selection_ranges(&mut doc, &[0..2, 4..len], 1);
        let ctx = egui::Context::default();
        let Ok(Started::Done(msg, true)) = start(&ctx, &mut ed, &mut doc, 1, idx("convert.upper"))
        else {
            panic!("inline transform");
        };
        assert_eq!(bytes(&doc), b"UNo\ndos \xe9\nTRES\n");
        assert!(
            msg.contains("1 línea con bytes no UTF-8 sin modificar"),
            "{msg}"
        );
        assert_eq!(ranges(&ed), vec![0..2, 4..len]);
        doc.undo();
        assert_eq!(bytes(&doc), src);
        // Sorting refuses instead.
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(0..0)), 0);
        let e = start(&ctx, &mut ed, &mut doc, 1, idx("sort.asc"))
            .err()
            .expect("refused");
        assert!(e.0.contains("no UTF-8"), "{e}");
        assert_eq!(bytes(&doc), src);
    }

    /// "z y x w" narrowed to its 2nd and 3rd lines ("y", "x").
    fn narrowed(text: &str) -> (Document, Editor) {
        let mut doc = Document::from_text(text);
        let mut ed = Editor::default();
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(2..5)), 0);
        let m = ed.narrow_to_selection(&mut doc);
        assert!(ed.lines.narrow.is_some(), "{m}");
        assert_eq!(ed.narrowed_bytes(&doc), Some(2..5));
        (doc, ed)
    }

    /// A transformation from a caret takes the whole document; narrowed,
    /// only the narrowed lines (finding H2: sort rewrote hidden lines).
    #[test]
    fn sort_with_caret_stays_inside_narrowing() {
        let (mut doc, mut ed) = narrowed("z\ny\nx\nw\n");
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(2..2)), 0);
        let ctx = egui::Context::default();
        let r = start(&ctx, &mut ed, &mut doc, 1, idx("sort.asc"));
        assert!(matches!(r, Ok(Started::Done(_, true))));
        assert_eq!(
            bytes(&doc),
            b"z\nx\ny\nw\n",
            "only the narrowed lines sorted"
        );
        // A selection reaching into hidden text is clamped too.
        doc.undo();
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(0..8)), 0);
        let r = start(&ctx, &mut ed, &mut doc, 1, idx("convert.upper"));
        assert!(matches!(r, Ok(Started::Done(_, true))));
        assert_eq!(bytes(&doc), b"z\nY\nX\nw\n");
    }

    /// Moving the first narrowed line up or the last one down would swap
    /// it with a hidden line: refused. Inside, moves still work.
    #[test]
    fn line_moves_are_refused_at_the_narrowed_edges() {
        let ctx = egui::Context::default();
        let (mut doc, mut ed) = narrowed("z\ny\nx\nw\n");
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(2..2)), 0);
        let up = commands()
            .iter()
            .position(|c| c.kind == Kind::MoveUp)
            .unwrap();
        let down = commands()
            .iter()
            .position(|c| c.kind == Kind::MoveDown)
            .unwrap();
        let e = start(&ctx, &mut ed, &mut doc, 1, up)
            .err()
            .expect("refused");
        assert!(e.0.contains("zona estrechada"), "{e}");
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(4..4)), 0);
        let e = start(&ctx, &mut ed, &mut doc, 1, down)
            .err()
            .expect("refused");
        assert!(e.0.contains("zona estrechada"), "{e}");
        assert_eq!(bytes(&doc), b"z\ny\nx\nw\n");
        // Inside the narrowed lines.
        let r = start(&ctx, &mut ed, &mut doc, 1, up);
        assert!(matches!(r, Ok(Started::Done(_, true))));
        assert_eq!(bytes(&doc), b"z\nx\ny\nw\n");
    }
}
