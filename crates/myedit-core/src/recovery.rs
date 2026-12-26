//! Edit deltas for hot exit / crash recovery, whole-document line ending
//! conversion and a read-only view of the undo history.
//!
//! Child module of `document` (it needs the piece table internals).
//!
//! # Edit deltas
//!
//! A document's content is a sequence of pieces, each a range of the file
//! it was opened from (the "original") or of an add buffer holding typed /
//! pasted text. [`Snapshot::edit_delta`] lists those ranges in order and
//! copies only the added bytes that are still referenced, so the recovery
//! data of a 20 GB file with a few edits is a few bytes plus one entry per
//! piece. [`Document::apply_edit_delta`] rebuilds the content on top of the
//! same file reopened later (the caller checks the file did not change) as
//! one undo step, so undo goes back to the file as it is on disk.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use super::{
    add_pieces, Buf, Bufs, Document, EditError, LineEnding, Op, Piece, PlanOut, ReplacePlan,
    Snapshot, Splicer, Tree, MAX_PIECE,
};
use crate::change_log::EditSpan;
use crate::search;
use crate::view::Scratch;

/// One run of a document's content in an [`EditDelta`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeltaSeg {
    /// Bytes `start..start + len` of the original file content (UTF-8, after
    /// transcoding and without BOM).
    Original { start: u64, len: u64 },
    /// The next `len` bytes of [`EditDelta::added`].
    Added { len: u64 },
}

/// The content of a document expressed against the file it was opened
/// from: see the module documentation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditDelta {
    pub segments: Vec<DeltaSeg>,
    /// Text that is not in the original file, in segment order.
    pub added: Vec<u8>,
    /// Length of the original content the [`DeltaSeg::Original`] segments
    /// refer to (`None` when there is no original, e.g. an untitled
    /// document).
    pub original_len: Option<u64>,
}

impl EditDelta {
    /// Length of the content the delta describes.
    pub fn content_len(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| match s {
                DeltaSeg::Original { len, .. } | DeltaSeg::Added { len } => *len,
            })
            .sum()
    }

    /// Number of bytes taken from the original.
    pub fn original_bytes(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| match s {
                DeltaSeg::Original { len, .. } => *len,
                DeltaSeg::Added { .. } => 0,
            })
            .sum()
    }

    /// A delta holding `text` in full (no original).
    pub fn from_text(text: &[u8]) -> EditDelta {
        EditDelta {
            segments: if text.is_empty() {
                Vec::new()
            } else {
                vec![DeltaSeg::Added {
                    len: text.len() as u64,
                }]
            },
            added: text.to_vec(),
            original_len: None,
        }
    }

    fn push(&mut self, seg: DeltaSeg) {
        match (self.segments.last_mut(), seg) {
            (
                Some(DeltaSeg::Original { start, len }),
                DeltaSeg::Original { start: s2, len: l2 },
            ) if *start + *len == s2 => *len += l2,
            (Some(DeltaSeg::Added { len }), DeltaSeg::Added { len: l2 }) => *len += l2,
            _ => self.segments.push(seg),
        }
    }
}

/// What kind of edit an undo step holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UndoKind {
    /// Typing coalesced into one step.
    Typing,
    Insert,
    Delete,
    /// Deletions and insertions (replace, paste over a selection, several
    /// cursors...).
    Replace,
    /// A bulk step ("Reemplazar todo", transformations, recovery...).
    Bulk,
}

/// Summary of one undo or redo step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UndoStepInfo {
    pub kind: UndoKind,
    /// Bytes inserted and deleted by the step (0 for bulk steps).
    pub inserted: u64,
    pub deleted: u64,
    /// Offset of the first edit of the step (`None` for bulk steps).
    pub at: Option<u64>,
}

impl Snapshot {
    /// The content as an [`EditDelta`] against the document's current
    /// original file. Runs in O(pieces + added bytes); usable from a worker
    /// thread.
    pub fn edit_delta(&self) -> EditDelta {
        let bufs = Bufs {
            table: &self.table,
            current: &[],
        };
        let original_len = self.main.and_then(|id| match self.table.get(id as usize) {
            Some(Buf::Original(o)) => Some(o.len()),
            _ => None,
        });
        let mut d = EditDelta {
            original_len,
            ..Default::default()
        };
        let main = self.main.filter(|_| original_len.is_some());
        for p in self.tree.pieces_from(0).0 {
            if Some(p.buf()) == main {
                d.push(DeltaSeg::Original {
                    start: p.start(),
                    len: p.len(),
                });
            } else {
                d.added.extend_from_slice(bufs.piece_bytes(p));
                d.push(DeltaSeg::Added { len: p.len() });
            }
        }
        if !d
            .segments
            .iter()
            .any(|s| matches!(s, DeltaSeg::Original { .. }))
        {
            d.original_len = None;
        }
        d
    }

    /// Computes the conversion of every line terminator (`\r\n`, `\n`,
    /// lone `\r`) to `target` without touching the document, reading it in
    /// bulk windows (so it works for files larger than RAM). Unchanged text
    /// stays a reference into the old content; short lines between changed
    /// terminators are copied together with the new terminator so the
    /// piece count stays low. Apply with [`Document::apply_replace_plan`]
    /// (one undo step); `count` is the number of terminators changed.
    /// Returns `None` if cancelled.
    pub fn plan_convert_line_endings(
        &self,
        target: LineEnding,
        cancel: Option<&AtomicBool>,
        progress: Option<&AtomicU64>,
    ) -> Option<ReplacePlan> {
        /// Unchanged runs shorter than this are copied instead of referenced.
        const SHORT_RUN: u64 = 96;
        let view = self.view();
        let len = self.tree.len();
        let table_len = self.table.len();
        let old_bufs = Bufs {
            table: &self.table,
            current: &[],
        };
        let flush = view.has_direct();
        let tgt = target.as_str().as_bytes();
        let mut sp = Splicer::new(&self.tree);
        // New text in memory blocks, spilled to a temp file past the plan
        // limit (charged to the undo disk budget like "replace all").
        let mut out = PlanOut::new(table_len);
        let mut count = 0u64;
        let mut scratch = Scratch::new();
        let mut pos = 0u64;
        let mut pending: Vec<u8> = Vec::new();
        while pos < len {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return None;
            }
            let we = (pos + search::WINDOW).min(len);
            // One byte of look-ahead for a "\r\n" split by the window end.
            let hay = view.read_bulk(pos..(we + 1).min(len), &mut scratch);
            let limit = (we - pos) as usize;
            let mut next = we;
            let mut skip_to = 0usize;
            for i in memchr::memchr2_iter(b'\r', b'\n', &hay[..limit]) {
                if i < skip_to {
                    continue;
                }
                let (tlen, kind) = if hay[i] == b'\n' {
                    (1, LineEnding::Lf)
                } else if hay.get(i + 1) == Some(&b'\n') {
                    (2, LineEnding::CrLf)
                } else {
                    (1, LineEnding::Cr)
                };
                skip_to = i + tlen;
                let ts = pos + i as u64;
                let te = ts + tlen as u64;
                next = next.max(te);
                if kind == target {
                    continue;
                }
                count += 1;
                let run_start = sp.pos();
                pending.clear();
                if run_start >= pos && ts - run_start < SHORT_RUN {
                    // Copy the short unchanged run with the new terminator.
                    pending.extend_from_slice(&hay[(run_start - pos) as usize..i]);
                } else {
                    sp.copy_to_with(ts, &old_bufs, hay, pos);
                }
                pending.extend_from_slice(tgt);
                out.push(&pending, &mut |p| sp.out.push(p)).ok()?;
                sp.skip_to(te);
            }
            if flush && count > 0 && sp.pos() < next {
                let upto = next.min(pos + hay.len() as u64);
                sp.copy_to_with(upto, &old_bufs, hay, pos);
            }
            pos = next;
            if let Some(p) = progress {
                p.store(pos, Ordering::Relaxed);
            }
        }
        let tree = if count == 0 {
            Tree::default()
        } else {
            sp.finish(len, &old_bufs)
        };
        let (blocks, mem) = out.finish().ok()?;
        Some(ReplacePlan {
            version: self.version,
            table_len,
            count,
            blocks,
            mem,
            invalid_lines: 0,
            tree,
            // A whole-document conversion (refused while narrowed).
            span: None,
            _hold: self.hold.clone(),
        })
    }
}

impl Document {
    /// Id of the buffer holding the current original file, if any.
    pub(super) fn main_buf(&self) -> Option<u32> {
        let main = self.main.as_ref()?;
        self.table
            .iter()
            .position(|b| match b {
                Buf::Original(o) => Arc::ptr_eq(o, main),
                Buf::Add(_) => false,
            })
            .map(|i| i as u32)
    }

    /// Whether the original content an [`EditDelta`] refers to is exactly
    /// the document's file on disk right now: false while a save is running
    /// or after a save whose result was not mapped (a local copy, a save in
    /// another encoding, edits made before the saved file was indexed),
    /// when the file changed on disk, and for documents without a file.
    /// When false, recovery needs the full text.
    pub fn delta_base_is_file(&self) -> bool {
        self.path.is_some()
            && self.main.is_some()
            && self.base_is_file
            && self.save.is_none()
            && self.remap.is_none()
            && self.load.is_none()
            && !self.check_external_change()
    }

    /// Replaces the content with `delta` applied over the current original
    /// (see the module documentation), as one undo step. The original must
    /// have the length recorded in the delta; checking that it is the same
    /// file content is up to the caller. Nothing changes on error.
    pub fn apply_edit_delta(&mut self, delta: &EditDelta) -> Result<(), EditError> {
        self.check_editable()?;
        // The whole content is replaced.
        let old_len = self.byte_len();
        self.check_editable_range(&(0..old_len))?;
        let added_total: u64 = delta
            .segments
            .iter()
            .map(|s| match s {
                DeltaSeg::Added { len } => *len,
                DeltaSeg::Original { .. } => 0,
            })
            .sum();
        if added_total != delta.added.len() as u64 {
            return Err(EditError::OutOfBounds);
        }
        let main = self.main_buf();
        let main_len = self.main.as_ref().map(|o| o.len());
        let uses_original = delta
            .segments
            .iter()
            .any(|s| matches!(s, DeltaSeg::Original { .. }));
        if uses_original {
            let (Some(_), Some(ml)) = (main, main_len) else {
                return Err(EditError::Stale);
            };
            if delta.original_len != Some(ml) {
                return Err(EditError::Stale);
            }
            for s in &delta.segments {
                if let DeltaSeg::Original { start, len } = s {
                    if *len == 0 || start.checked_add(*len).is_none_or(|e| e > ml) {
                        return Err(EditError::OutOfBounds);
                    }
                }
            }
        }
        if delta.content_len() == self.byte_len()
            && delta.added.is_empty()
            && delta.segments.len() <= 1
            && !self.is_dirty()
        {
            // Same as the file: nothing to do.
            if let Some(DeltaSeg::Original { start: 0, .. }) | None = delta.segments.first() {
                return Ok(());
            }
        }
        let add_id = if delta.added.is_empty() {
            None
        } else {
            Some(self.push_buf(Buf::Add(Arc::new(delta.added.clone()))))
        };
        self.freeze();
        let bufs = Bufs {
            table: &self.table,
            current: &self.current,
        };
        let mut pieces: Vec<Piece> = Vec::with_capacity(delta.segments.len());
        let mut add_off = 0u64;
        for s in &delta.segments {
            match *s {
                DeltaSeg::Original { start, len } => {
                    let id = main.expect("checked above");
                    let mut at = start;
                    while at < start + len {
                        let l = MAX_PIECE.min(start + len - at);
                        pieces.push(bufs.make_piece_bulk(id, at, l));
                        at += l;
                    }
                }
                DeltaSeg::Added { len } => {
                    if len > 0 {
                        let id = add_id.expect("added bytes");
                        pieces.extend(add_pieces(&bufs, id, add_off, len));
                        add_off += len;
                    }
                }
            }
        }
        let tree = Tree::from_pieces(&pieces);
        // The whole content replaced: an unknown change for the change log.
        let span = EditSpan::new(0, old_len, tree.len());
        self.swap_tree(tree, delta.added.len() as u64, 0, None, span);
        Ok(())
    }

    /// Converts every line terminator of the document to `le` as one undo
    /// step and makes `le` the terminator for new lines. Returns the number
    /// of terminators changed. For big documents, plan in a worker with
    /// [`Snapshot::plan_convert_line_endings`] instead.
    pub fn convert_line_endings(&mut self, le: LineEnding) -> Result<u64, EditError> {
        self.check_editable()?;
        // Every line of the document: refused while narrowed.
        self.check_editable_range(&(0..self.byte_len()))?;
        let snap = self.snapshot();
        let plan = snap
            .plan_convert_line_endings(le, None, None)
            .expect("not cancellable");
        drop(snap);
        let n = self.apply_replace_plan(plan)?;
        self.set_line_ending(le);
        Ok(n)
    }

    /// Steps that [`undo`](Document::undo) (first: the next one to undo)
    /// and [`redo`](Document::redo) (first: the next one to redo) would
    /// apply.
    pub fn undo_history(&self) -> (Vec<UndoStepInfo>, Vec<UndoStepInfo>) {
        fn info(g: &super::Group) -> UndoStepInfo {
            let (mut ins, mut del, mut bulk, mut at) = (0, 0, false, None);
            for op in &g.ops {
                match op {
                    Op::Insert { at: a, len, .. } => {
                        ins += len;
                        at.get_or_insert(*a);
                    }
                    Op::Delete { at: a, len, .. } => {
                        del += len;
                        at.get_or_insert(*a);
                    }
                    Op::Swap(_) => bulk = true,
                }
            }
            let kind = if bulk {
                UndoKind::Bulk
            } else if g.typing {
                UndoKind::Typing
            } else if ins > 0 && del > 0 {
                UndoKind::Replace
            } else if del > 0 {
                UndoKind::Delete
            } else {
                UndoKind::Insert
            };
            UndoStepInfo {
                kind,
                inserted: if bulk { 0 } else { ins },
                deleted: if bulk { 0 } else { del },
                at: if bulk { None } else { at },
            }
        }
        (
            self.hist.undo.iter().rev().map(info).collect(),
            self.hist.redo.iter().rev().map(info).collect(),
        )
    }

    /// Like [`reload`](Document::reload), reading the file in `encoding`
    /// instead of detecting it ("Volver a abrir con codificación").
    pub fn reload_with_encoding(&mut self, encoding: crate::Encoding) -> std::io::Result<()> {
        if self.is_saving() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ResourceBusy,
                "No se puede recargar mientras se está guardando",
            ));
        }
        let path = self.path.clone().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "document has no path")
        })?;
        self.load_path(&path, Some(encoding))
    }

    /// Records that the document's file was renamed or moved to `path`
    /// (by the caller, e.g. "Renombrar"): later saves go there.
    pub fn set_renamed_path(&mut self, path: impl Into<std::path::PathBuf>) {
        self.path = Some(path.into());
    }
}

/// Range helper for tests and callers: the content bytes of `d` applied
/// over `original`.
pub fn rebuild_from_delta(d: &EditDelta, original: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(d.content_len() as usize);
    let mut off = 0usize;
    for s in &d.segments {
        match *s {
            DeltaSeg::Original { start, len } => {
                let r: Range<usize> = start as usize..(start + len) as usize;
                out.extend_from_slice(original.get(r)?);
            }
            DeltaSeg::Added { len } => {
                let e = off + len as usize;
                out.extend_from_slice(d.added.get(off..e)?);
                off = e;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(d: &Document) -> Vec<u8> {
        d.bytes(0..d.byte_len()).into_owned()
    }

    #[test]
    fn delta_of_untouched_and_edited_text() {
        let mut d = Document::from_text("hola mundo\nadios\n");
        let s = d.snapshot();
        let delta = s.edit_delta();
        assert_eq!(delta.added, b"");
        assert_eq!(delta.segments, [DeltaSeg::Original { start: 0, len: 17 }]);
        d.insert(4, ", gran").unwrap();
        d.delete(0..1).unwrap();
        let delta = d.snapshot().edit_delta();
        assert_eq!(delta.added, b", gran");
        assert_eq!(
            rebuild_from_delta(&delta, b"hola mundo\nadios\n").unwrap(),
            content(&d)
        );
        let mut fresh = Document::from_text("hola mundo\nadios\n");
        fresh.apply_edit_delta(&delta).unwrap();
        assert_eq!(content(&fresh), content(&d));
        assert!(fresh.is_dirty());
        fresh.undo();
        assert_eq!(content(&fresh), b"hola mundo\nadios\n");
    }

    #[test]
    fn delta_rejects_other_original() {
        let mut d = Document::from_text("abcdef");
        d.insert(3, "X").unwrap();
        let delta = d.snapshot().edit_delta();
        let mut other = Document::from_text("abcdefgh");
        assert_eq!(other.apply_edit_delta(&delta), Err(EditError::Stale));
        assert_eq!(content(&other), b"abcdefgh");
        let mut bad = delta.clone();
        bad.added.push(b'!');
        let mut same = Document::from_text("abcdef");
        assert_eq!(same.apply_edit_delta(&bad), Err(EditError::OutOfBounds));
    }

    fn convert(text: &str, le: LineEnding) -> (String, u64) {
        let mut d = Document::from_text(text);
        let n = d.convert_line_endings(le).unwrap();
        assert_eq!(d.line_ending(), le);
        (String::from_utf8(content(&d)).unwrap(), n)
    }

    #[test]
    fn line_endings_convert_crlf_lf_cr_and_mixed() {
        assert_eq!(
            convert("a\r\nb\r\nc", LineEnding::Lf),
            ("a\nb\nc".into(), 2)
        );
        assert_eq!(
            convert("a\nb\n", LineEnding::CrLf),
            ("a\r\nb\r\n".into(), 2)
        );
        assert_eq!(
            convert("a\nb\r\nc\rd", LineEnding::Cr),
            ("a\rb\rc\rd".into(), 2)
        );
        assert_eq!(
            convert("x\r\ny\nz\r\r\n\n", LineEnding::CrLf),
            ("x\r\ny\r\nz\r\n\r\n\r\n".into(), 3)
        );
        assert_eq!(
            convert("sin saltos", LineEnding::Lf),
            ("sin saltos".into(), 0)
        );
        assert_eq!(convert("", LineEnding::Lf), (String::new(), 0));
    }

    #[test]
    fn line_ending_conversion_is_one_undo_step_and_keeps_line_index() {
        let mut d = Document::from_text("uno\r\ndos\r\ntres\r\n");
        d.convert_line_endings(LineEnding::Lf).unwrap();
        assert_eq!(content(&d), b"uno\ndos\ntres\n");
        assert_eq!(d.line_count().known, 4);
        assert_eq!(d.line(1).as_deref(), Some("dos"));
        let (undo, _) = d.undo_history();
        assert_eq!(undo.len(), 1);
        assert_eq!(undo[0].kind, UndoKind::Bulk);
        d.undo();
        assert_eq!(content(&d), b"uno\r\ndos\r\ntres\r\n");
    }

    #[test]
    fn long_lines_and_window_boundaries_convert() {
        // CRLF pairs straddling the scan window and long unchanged runs.
        let w = search::WINDOW as usize;
        let mut s = String::new();
        s.push_str(&"a".repeat(w - 1));
        s.push_str("\r\n");
        for i in 0..2000 {
            s.push_str(&format!("l{i}\r\n"));
        }
        s.push_str(&"b".repeat(300));
        s.push('\r');
        let expect = s.replace("\r\n", "\n").replace('\r', "\n");
        let (got, n) = convert(&s, LineEnding::Lf);
        assert_eq!(n, 2002);
        assert!(got == expect, "conversion differs");
    }

    #[test]
    fn undo_history_lists_steps() {
        let mut d = Document::from_text("abc");
        d.insert(3, "d").unwrap();
        d.break_undo_coalescing();
        d.delete(0..1).unwrap();
        let (undo, redo) = d.undo_history();
        assert_eq!(undo.len(), 2);
        assert_eq!(undo[0].kind, UndoKind::Delete);
        assert_eq!(undo[0].deleted, 1);
        assert!(redo.is_empty());
        d.undo();
        let (undo, redo) = d.undo_history();
        assert_eq!(undo.len(), 1);
        assert_eq!(redo.len(), 1);
        assert_eq!(redo[0].kind, UndoKind::Delete);
    }
}
