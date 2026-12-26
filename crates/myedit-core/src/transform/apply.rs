//! Applying a [`TransformCommand`] to a [`Document`] as a single undo step.
//!
//! The target is resolved from the selection: a non-empty selection is used
//! as is (expanded to whole lines for `linewise` commands); with no
//! selection the command's [`NoSelection`] policy picks the caret line or
//! the whole document. Whole-document targets above [`INLINE_LIMIT`] take
//! the streaming path (see [`plan_document`]).
//!
//! # Bytes that are not UTF-8
//!
//! Text is never decoded lossily and written back. One policy holds for the
//! inline path, the streaming path and sorting: lines that are not valid
//! UTF-8 are left unchanged (and counted, see [`invalid_note`]); commands
//! whose result depends on every line (sorting, de-duplication, line moves)
//! or that have no per-line form refuse instead ([`refuses_invalid`]).

use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64};

use super::commands::{Kind, NoSelection, Stream, TransformCommand};
use super::extsort::{ExtSortConfig, ExternalSorter};
use super::sort::SortSpec;
use super::{split_keep, Ctx, TransformError};
use crate::{Document, LineEdit, ReplacePlan, Snapshot};

/// Whole-document targets bigger than this (bytes) are rewritten by
/// streaming instead of through one `String`.
pub const INLINE_LIMIT: u64 = 32 << 20;

/// Result of [`apply`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// Where the transformed text now lives (the selection to set when the
    /// user had one; for streamed rewrites an empty range at the caret).
    pub range: Range<u64>,
    /// Where to put the caret when there was no selection.
    pub caret: u64,
    /// False when the result equalled the input (nothing was edited).
    pub changed: bool,
    /// Lines left unchanged because they are not valid UTF-8.
    pub invalid_lines: u64,
}

fn not_ready() -> TransformError {
    TransformError::new("El documento aún se está indexando; inténtelo de nuevo en un momento")
}

/// Status note for `n` lines left unchanged because they are not UTF-8.
pub fn invalid_note(n: u64) -> String {
    if n == 1 {
        "1 línea con bytes no UTF-8 sin modificar".into()
    } else {
        format!("{n} líneas con bytes no UTF-8 sin modificar")
    }
}

/// The error of a command that refuses text with bytes that are not UTF-8.
pub fn invalid_refusal() -> TransformError {
    TransformError::new(
        "Hay líneas con bytes no UTF-8: esta operación no se aplica para no perderlos",
    )
}

/// Whether `cmd` refuses text that is not valid UTF-8 instead of leaving
/// those lines unchanged: sorting and de-duplication (the result depends on
/// every line), line moves and commands without a per-line form.
pub fn refuses_invalid(cmd: &TransformCommand) -> bool {
    cmd.kind != Kind::Text
        || cmd.category == "Ordenar"
        || !matches!(cmd.stream, Stream::Line(_) | Stream::Stateful(_))
}

/// Replacements of document ranges (sorted, non-overlapping).
pub type TextEdits = Vec<(Range<u64>, String)>;

/// The edits `cmd` makes to `bytes` (the document text at `base`, not valid
/// UTF-8) by its per-line form: valid lines are rewritten, the others left
/// unchanged and counted (the same policy as
/// [`Snapshot::plan_map_lines_in`]). Ranges are sorted document offsets.
pub fn invalid_line_edits(
    bytes: &[u8],
    base: u64,
    cmd: &TransformCommand,
    ctx: &Ctx,
) -> Result<(TextEdits, u64), TransformError> {
    if refuses_invalid(cmd) {
        return Err(invalid_refusal());
    }
    let mut f: Box<dyn FnMut(&str) -> LineEdit + '_> = match cmd.stream {
        Stream::Line(f) => Box::new(move |l| f(l, ctx)),
        Stream::Stateful(mk) => mk(ctx),
        Stream::None | Stream::Sort(_) | Stream::TwoPass(_) => return Err(invalid_refusal()),
    };
    let mut edits = Vec::new();
    let mut invalid = 0;
    let mut at = 0;
    while at < bytes.len() {
        let end = memchr::memchr(b'\n', &bytes[at..]).map_or(bytes.len(), |i| at + i + 1);
        let line = &bytes[at..end];
        let body = line
            .strip_suffix(b"\r\n")
            .or_else(|| line.strip_suffix(b"\n"))
            .unwrap_or(line);
        let s = base + at as u64;
        match std::str::from_utf8(body) {
            Ok(t) => match f(t) {
                LineEdit::Keep => {}
                LineEdit::Delete => edits.push((s..base + end as u64, String::new())),
                LineEdit::Replace(n) => edits.push((s..s + body.len() as u64, n)),
            },
            Err(_) => {
                invalid += 1;
                // Keeps a stateful rewriter in step; the line stays as is.
                let _ = f(&String::from_utf8_lossy(body));
            }
        }
        at = end;
    }
    Ok((edits, invalid))
}

fn next_line_start(doc: &Document, line: u64) -> Result<u64, TransformError> {
    match doc.offset_of_line(line + 1) {
        Some(o) => Ok(o),
        None if doc.line_count().complete => Ok(doc.byte_len()),
        None => Err(not_ready()),
    }
}

/// Whole lines (with terminators) covered by `sel`; an empty `sel` gives the
/// line containing it. A selection ending exactly at the start of a line
/// does not include that line.
pub fn lines_range(doc: &Document, sel: &Range<u64>) -> Result<Range<u64>, TransformError> {
    let l0 = doc.line_of_offset(sel.start).ok_or_else(not_ready)?;
    let start = doc.offset_of_line(l0).ok_or_else(not_ready)?;
    let end = if sel.end > sel.start {
        let l1 = doc.line_of_offset(sel.end).ok_or_else(not_ready)?;
        let s1 = doc.offset_of_line(l1).ok_or_else(not_ready)?;
        if s1 == sel.end {
            sel.end
        } else {
            next_line_start(doc, l1)?
        }
    } else {
        next_line_start(doc, l0)?
    };
    Ok(start..end)
}

/// `c` clamped to the document and moved back to a char boundary.
pub fn snap_boundary(doc: &Document, mut c: u64) -> u64 {
    c = c.min(doc.byte_len());
    while c > 0 && !doc.is_char_boundary(c) {
        c -= 1;
    }
    c
}

/// Applies `cmd` to `sel` (the selection, empty for a bare caret) as one
/// undo step.
pub fn apply(
    doc: &mut Document,
    sel: Range<u64>,
    cmd: &TransformCommand,
    ctx: &Ctx,
) -> Result<Outcome, TransformError> {
    apply_with_limit(doc, sel, cmd, ctx, INLINE_LIMIT)
}

/// [`apply`] with an explicit threshold for the streaming path.
pub fn apply_with_limit(
    doc: &mut Document,
    sel: Range<u64>,
    cmd: &TransformCommand,
    ctx: &Ctx,
    inline_limit: u64,
) -> Result<Outcome, TransformError> {
    let len = doc.byte_len();
    let sel = sel.start.min(len)..sel.end.min(len);
    let mut ctx = ctx.clone();
    ctx.eol = doc.newline();
    if cmd.kind != Kind::Text {
        return move_lines(doc, sel, cmd, &ctx);
    }
    let (range, whole) = if !sel.is_empty() {
        let r = if cmd.linewise {
            lines_range(doc, &sel)?
        } else {
            sel.clone()
        };
        (r, false)
    } else {
        match cmd.no_selection {
            NoSelection::Document => (0..len, true),
            NoSelection::Line => (lines_range(doc, &sel)?, false),
        }
    };
    if whole && range.end - range.start > inline_limit {
        return apply_stream(doc, &sel, cmd, &ctx);
    }
    // Bytes, not a lossy decode: invalid UTF-8 must never be rewritten.
    let text = match String::from_utf8(doc.bytes(range.clone()).into_owned()) {
        Ok(t) => t,
        Err(e) => return apply_invalid(doc, &sel, range, e.as_bytes(), cmd, &ctx),
    };
    let out = (cmd.run)(&text, &ctx)?;
    if out == text {
        return Ok(Outcome {
            range: sel.clone(),
            caret: sel.start,
            changed: false,
            invalid_lines: 0,
        });
    }
    doc.break_undo_coalescing();
    doc.replace(range.clone(), &out)?;
    doc.break_undo_coalescing();
    let new = range.start..range.start + out.len() as u64;
    let caret = if sel.is_empty() {
        let c = sel.start;
        let c = if c <= range.start {
            c
        } else {
            range.start + (c - range.start).min(out.len() as u64)
        };
        snap_boundary(doc, c)
    } else {
        new.end
    };
    Ok(Outcome {
        range: if sel.is_empty() { caret..caret } else { new },
        caret,
        changed: true,
        invalid_lines: 0,
    })
}

/// The inline path for a target that is not valid UTF-8: per-line edits
/// that leave the invalid lines alone (see [`invalid_line_edits`]).
fn apply_invalid(
    doc: &mut Document,
    sel: &Range<u64>,
    range: Range<u64>,
    bytes: &[u8],
    cmd: &TransformCommand,
    ctx: &Ctx,
) -> Result<Outcome, TransformError> {
    let (edits, invalid_lines) = invalid_line_edits(bytes, range.start, cmd, ctx)?;
    if edits.is_empty() {
        return Ok(Outcome {
            range: sel.clone(),
            caret: sel.start,
            changed: false,
            invalid_lines,
        });
    }
    let delta: i64 = edits
        .iter()
        .map(|(r, t)| t.len() as i64 - (r.end - r.start) as i64)
        .sum();
    doc.break_undo_coalescing();
    doc.apply_edits(&edits)?;
    doc.break_undo_coalescing();
    let end = (range.end as i64 + delta).max(range.start as i64) as u64;
    let caret = snap_boundary(doc, if sel.is_empty() { sel.start } else { end });
    Ok(Outcome {
        range: if sel.is_empty() {
            caret..caret
        } else {
            range.start..end
        },
        caret,
        changed: true,
        invalid_lines,
    })
}

fn apply_stream(
    doc: &mut Document,
    sel: &Range<u64>,
    cmd: &TransformCommand,
    ctx: &Ctx,
) -> Result<Outcome, TransformError> {
    let snap = doc.snapshot();
    let plan = plan_document(&snap, cmd, ctx, None, None)?;
    let invalid_lines = plan.invalid_lines();
    doc.break_undo_coalescing();
    let n = doc.apply_replace_plan(plan)?;
    let caret = snap_boundary(doc, sel.start);
    Ok(Outcome {
        range: caret..caret,
        caret,
        changed: n > 0,
        invalid_lines,
    })
}

/// `line` without its terminator.
fn body_of(line: &[u8]) -> &[u8] {
    match line {
        [b @ .., b'\r', b'\n'] => b,
        [b @ .., b'\n'] => b,
        _ => line,
    }
}

fn is_cancelled() -> TransformError {
    TransformError::new("Operación cancelada")
}

/// Computes the rewrite of the whole document by `cmd` without touching the
/// document; see [`plan_range`].
pub fn plan_document(
    snap: &Snapshot,
    cmd: &TransformCommand,
    ctx: &Ctx,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<ReplacePlan, TransformError> {
    plan_range(snap, 0..snap.len(), cmd, ctx, cancel, progress)
}

/// Computes the rewrite of `range` (on line boundaries for line-wise
/// commands) by `cmd` without touching the document (run it in a worker
/// thread on a [`Document::snapshot`], then install it with
/// [`Document::apply_replace_plan`]). Memory stays bounded: per-line
/// commands keep unchanged lines as references; sorting uses an external
/// merge sort with temp files; changed text beyond a threshold is spilled
/// to a temp file. Lines that are not valid UTF-8 are kept (counted in
/// [`ReplacePlan::invalid_lines`]), or the command is refused when
/// [`refuses_invalid`]. Fails for commands without a streaming form.
pub fn plan_range(
    snap: &Snapshot,
    range: Range<u64>,
    cmd: &TransformCommand,
    ctx: &Ctx,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<ReplacePlan, TransformError> {
    let plan = match cmd.stream {
        Stream::None => {
            return Err(TransformError::new(
                "Esta operación no está disponible en documentos tan grandes",
            ))
        }
        Stream::Line(f) => snap.plan_map_lines_in(range, cancel, progress, |l| f(l, ctx))?,
        Stream::Stateful(mk) => {
            let mut f = mk(ctx);
            snap.plan_map_lines_in(range, cancel, progress, |l| f(l))?
        }
        Stream::TwoPass(mk) => {
            let mut tp = mk(ctx);
            let mut invalid = false;
            let done = snap.for_each_line(range.clone(), cancel, progress, |_, line| {
                match std::str::from_utf8(body_of(line)) {
                    Ok(t) => {
                        tp.observe(t);
                        true
                    }
                    Err(_) => {
                        invalid = true;
                        false
                    }
                }
            });
            if invalid {
                return Err(invalid_refusal());
            }
            if !done {
                return Err(is_cancelled());
            }
            snap.plan_map_lines_in(range, cancel, progress, |l| tp.rewrite(l))?
        }
        Stream::Sort(mk) => {
            return sort_plan_in(
                snap,
                range,
                mk(ctx),
                ctx,
                ExtSortConfig::default(),
                cancel,
                progress,
            )
        }
    };
    let plan = plan.ok_or_else(is_cancelled)?;
    if plan.invalid_lines() > 0 && refuses_invalid(cmd) {
        return Err(invalid_refusal());
    }
    Ok(plan)
}

/// External-sort plan of the whole document (public for tests and tuning).
pub fn sort_plan(
    snap: &Snapshot,
    spec: SortSpec,
    ctx: &Ctx,
    cfg: ExtSortConfig,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<ReplacePlan, TransformError> {
    sort_plan_in(snap, 0..snap.len(), spec, ctx, cfg, cancel, progress)
}

/// External-sort plan of the lines of `range`. Refused if any line is not
/// valid UTF-8.
pub fn sort_plan_in(
    snap: &Snapshot,
    range: Range<u64>,
    spec: SortSpec,
    ctx: &Ctx,
    cfg: ExtSortConfig,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<ReplacePlan, TransformError> {
    let mut sorter = ExternalSorter::new(spec, cfg);
    if sorter.needs_prepass() {
        // Sort by frequency: count every line first.
        let mut invalid = false;
        let done =
            snap.for_each_line(
                range.clone(),
                cancel,
                progress,
                |_, line| match std::str::from_utf8(body_of(line)) {
                    Ok(t) => {
                        sorter.observe(t);
                        true
                    }
                    Err(_) => {
                        invalid = true;
                        false
                    }
                },
            );
        if invalid {
            return Err(invalid_refusal());
        }
        if !done {
            return Err(is_cancelled());
        }
    }
    let mut eol: Option<&'static str> = None;
    let mut last_had_eol = false;
    let mut err: Option<io::Error> = None;
    let mut invalid = false;
    let finished = snap.for_each_line(range.clone(), cancel, progress, |_, line| {
        let (body, e): (&[u8], &str) = match line {
            [b @ .., b'\r', b'\n'] => (b, "\r\n"),
            [b @ .., b'\n'] => (b, "\n"),
            _ => (line, ""),
        };
        if eol.is_none() && !e.is_empty() {
            eol = Some(if e == "\r\n" { "\r\n" } else { "\n" });
        }
        last_had_eol = !e.is_empty();
        let Ok(s) = std::str::from_utf8(body) else {
            invalid = true;
            return false;
        };
        match sorter.push(s) {
            Ok(()) => true,
            Err(x) => {
                err = Some(x);
                false
            }
        }
    });
    if invalid {
        return Err(invalid_refusal());
    }
    if let Some(e) = err {
        return Err(e.into());
    }
    if !finished {
        return Err(is_cancelled());
    }
    let eol = eol.unwrap_or(ctx.eol);
    Ok(snap.plan_replace_stream(range, |emit| {
        let mut first = true;
        sorter.finish(&mut |l| {
            if !first {
                emit(eol.as_bytes());
            }
            first = false;
            emit(l.as_bytes());
            Ok(())
        })?;
        if last_had_eol && !first {
            emit(eol.as_bytes());
        }
        Ok(())
    })?)
}

fn move_lines(
    doc: &mut Document,
    sel: Range<u64>,
    cmd: &TransformCommand,
    ctx: &Ctx,
) -> Result<Outcome, TransformError> {
    let len = doc.byte_len();
    let unchanged = |sel: &Range<u64>| Outcome {
        range: sel.clone(),
        caret: sel.start,
        changed: false,
        invalid_lines: 0,
    };
    let block = lines_range(doc, &sel)?;
    let up = cmd.kind == Kind::MoveUp;
    let region = if up {
        if block.start == 0 {
            return Ok(unchanged(&sel));
        }
        let l = doc.line_of_offset(block.start).ok_or_else(not_ready)?;
        let prev = doc.offset_of_line(l - 1).ok_or_else(not_ready)?;
        prev..block.end
    } else {
        if block.end >= len {
            return Ok(unchanged(&sel));
        }
        let end = lines_range(doc, &(block.end..block.end))?.end;
        block.start..end
    };
    let text =
        String::from_utf8(doc.bytes(region.clone()).into_owned()).map_err(|_| invalid_refusal())?;
    let out = (cmd.run)(&text, ctx)?;
    if out == text {
        return Ok(unchanged(&sel));
    }
    // Offset of the moved block inside the new region text.
    let skip = if up {
        0
    } else {
        split_keep(&out)
            .next()
            .map_or(0, |(b, e)| b.len() + e.len())
    };
    doc.break_undo_coalescing();
    doc.replace(region.clone(), &out)?;
    doc.break_undo_coalescing();
    let new_start = region.start + skip as u64;
    let delta = new_start as i64 - block.start as i64;
    let shift = |o: u64| (o as i64 + delta).max(0) as u64;
    let range = snap_boundary(doc, shift(sel.start))..snap_boundary(doc, shift(sel.end));
    Ok(Outcome {
        caret: range.start,
        range,
        changed: true,
        invalid_lines: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::super::commands::transform_commands;
    use super::*;

    fn cmd(id: &str) -> TransformCommand {
        transform_commands()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap()
    }

    fn run(text: &str, sel: Range<u64>, id: &str) -> (String, Outcome) {
        let mut d = Document::from_text(text);
        let o = apply(&mut d, sel, &cmd(id), &Ctx::default()).unwrap();
        (d.text(0..d.byte_len()).into_owned(), o)
    }

    #[test]
    fn selection_exact_and_single_undo() {
        let mut d = Document::from_text("hello world\nsecond\n");
        let o = apply(&mut d, 6..11, &cmd("convert.upper"), &Ctx::default()).unwrap();
        assert_eq!(d.text(0..d.byte_len()), "hello WORLD\nsecond\n");
        assert_eq!(o.range, 6..11);
        assert!(d.undo().is_some());
        assert_eq!(d.text(0..d.byte_len()), "hello world\nsecond\n");
        assert!(!d.can_undo());
    }

    #[test]
    fn no_selection_policies() {
        // Line policy: only the caret line.
        let (t, _) = run("a b\nc d\n", 5..5, "convert.upper");
        assert_eq!(t, "a b\nC D\n");
        // Document policy: everything.
        let (t, _) = run("b\na\n", 0..0, "sort.asc");
        assert_eq!(t, "a\nb\n");
    }

    #[test]
    fn linewise_expands_partial_selection() {
        let (t, o) = run("  a\n  b\n  c\n", 5..9, "edit.trim_leading");
        assert_eq!(t, "  a\nb\nc\n");
        assert!(o.changed);
        // Selection ending at a line start excludes that line.
        let (t, _) = run("b\na\nz\ny\n", 0..4, "sort.asc");
        assert_eq!(t, "a\nb\nz\ny\n");
    }

    #[test]
    fn crlf_document() {
        let (t, _) = run("b\r\na\r\n", 0..0, "sort.asc");
        assert_eq!(t, "a\r\nb\r\n");
        let (t, _) = run("a\r\nb\r\n", 0..0, "edit.duplicate_line");
        assert_eq!(t, "a\r\na\r\nb\r\n");
    }

    #[test]
    fn unchanged_makes_no_edit() {
        let mut d = Document::from_text("ABC\n");
        let o = apply(&mut d, 0..0, &cmd("convert.upper"), &Ctx::default()).unwrap();
        assert!(!o.changed);
        assert!(!d.can_undo());
    }

    #[test]
    fn errors_are_reported() {
        let mut d = Document::from_text("!!!\n");
        let e = apply(&mut d, 0..3, &cmd("convert.base64_decode"), &Ctx::default());
        assert!(e.is_err());
        assert!(!d.can_undo());
    }

    #[test]
    fn line_operations() {
        let (t, _) = run("a\nb\nc\n", 2..2, "edit.delete_line");
        assert_eq!(t, "a\nc\n");
        let (t, _) = run("a\nb", 2..2, "edit.delete_line");
        assert_eq!(t, "a\n");
        let (t, o) = run("a\nb\n", 0..0, "edit.insert_line_above");
        assert_eq!(t, "\na\nb\n");
        assert_eq!(o.caret, 0);
        let (t, _) = run("a\nb", 2..2, "edit.insert_line_below");
        assert_eq!(t, "a\nb\n");
        let (t, _) = run("", 0..0, "edit.insert_line_below");
        assert!(t == "\n" || t == "\r\n");
    }

    #[test]
    fn move_up_and_down() {
        let (t, o) = run("a\nb\nc\n", 2..3, "edit.move_line_up");
        assert_eq!(t, "b\na\nc\n");
        assert_eq!(o.range, 0..1);
        let (t, o) = run("a\nb\nc\n", 2..2, "edit.move_line_down");
        assert_eq!(t, "a\nc\nb\n");
        assert_eq!(o.caret, 4);
        // Edges do nothing.
        let (t, o) = run("a\nb\n", 0..0, "edit.move_line_up");
        assert_eq!((t.as_str(), o.changed), ("a\nb\n", false));
        let (t, o) = run("a\nb\n", 2..2, "edit.move_line_down");
        assert_eq!((t.as_str(), o.changed), ("a\nb\n", false));
        // Multi-line block, last line unterminated.
        let (t, _) = run("a\nb\nc", 2..5, "edit.move_line_up");
        assert_eq!(t, "b\nc\na");
        let (t, _) = run("p\nq\nr\ns\n", 0..3, "edit.move_line_down");
        assert_eq!(t, "r\np\nq\ns\n");
        let (t, _) = run("x\r\ny\r\n", 3..3, "edit.move_line_up");
        assert_eq!(t, "y\r\nx\r\n");
    }

    #[test]
    fn move_then_undo_is_one_step() {
        let mut d = Document::from_text("a\nb\nc\n");
        apply(&mut d, 2..2, &cmd("edit.move_line_up"), &Ctx::default()).unwrap();
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), "a\nb\nc\n");
    }

    #[test]
    fn multibyte_selection() {
        let (t, o) = run("ñandú café\n", 0..7, "convert.upper");
        assert_eq!(t, "ÑANDÚ café\n");
        assert_eq!(o.range, 0..7);
    }

    /// The streaming path must give the same document as the inline one.
    #[test]
    fn streaming_matches_inline_for_every_streamable_command() {
        let text: String = (0..300)
            .map(|i| {
                format!(
                    "  Item{} fooBar\t{}  \n{}",
                    (i * 7) % 13,
                    i % 5,
                    if i % 9 == 0 { "\n\n" } else { "" }
                )
            })
            .collect::<String>()
            + "last line no eol  ";
        for crlf in [false, true] {
            let text = if crlf {
                text.replace('\n', "\r\n")
            } else {
                text.clone()
            };
            for c in transform_commands() {
                if matches!(c.stream, Stream::None) || c.no_selection != NoSelection::Document {
                    continue;
                }
                let ctx = Ctx {
                    shuffle_seed: 5,
                    ..Ctx::default()
                };
                let mut inline = Document::from_text(&text);
                let mut streamed = Document::from_text(&text);
                apply_with_limit(&mut inline, 0..0, &c, &ctx, u64::MAX).unwrap();
                apply_with_limit(&mut streamed, 0..0, &c, &ctx, 0).unwrap();
                let a = inline.text(0..inline.byte_len()).into_owned();
                let b = streamed.text(0..streamed.byte_len()).into_owned();
                if c.id == "sort.shuffle" {
                    let mut x: Vec<&str> =
                        a.split('\n').map(|l| l.trim_end_matches('\r')).collect();
                    let mut y: Vec<&str> =
                        b.split('\n').map(|l| l.trim_end_matches('\r')).collect();
                    x.sort();
                    y.sort();
                    assert_eq!(x, y);
                } else {
                    assert_eq!(a, b, "{} crlf={crlf}", c.id);
                }
                if a != text {
                    streamed.undo();
                    assert_eq!(streamed.text(0..streamed.byte_len()), text, "undo {}", c.id);
                    assert!(!streamed.can_undo(), "one undo step for {}", c.id);
                }
            }
        }
    }

    #[test]
    fn huge_only_commands_without_stream_fail_cleanly() {
        let mut d = Document::from_text("a\nb\n");
        let e = apply_with_limit(&mut d, 0..0, &cmd("sort.unique_count"), &Ctx::default(), 0);
        assert!(e.is_err());
        assert!(!d.can_undo());
    }
}
