//! Multiple selections, column (box) selection and the commands that create
//! them (add caret above/below, add next occurrence, select all occurrences).
//!
//! The editor keeps a [`Selections`] set: sorted, non-overlapping ranges
//! (anchor + head) with one *primary* selection. Navigation, scrolling,
//! find/replace and the status bar follow the primary; edits apply to every
//! selection as one undo step ([`Document::apply_edits`]).
//!
//! Column selection works in visual columns (tabs expanded, wide characters
//! count 2). Lines shorter than the box are clamped to their end; typing on
//! such a line first pads it with spaces up to the box's left column
//! ("clamp, pad on type"), so the inserted text lines up. Columns are
//! measured in the first display segment of a line (32 KiB); with word wrap
//! on, column selection is not available.

use std::ops::Range;

use eframe::egui::{self, Key, KeyboardShortcut, Modifiers};
use myedit_core::{Document, FindAll, SearchQuery};

use super::{edit_error_text, Editor, EditorOutput};
use crate::find::FindJob;
use crate::text::{self, SegLayout};

/// Most selections "Seleccionar todas las coincidencias" / a column
/// selection creates.
pub const MAX_CURSORS: usize = 100_000;

/// Documents up to this size search the next occurrence on the UI thread.
const SYNC_SEARCH: u64 = 8 << 20;

/// Bytes after the primary searched on the UI thread before falling back
/// to a background search (big documents).
const NEAR_SEARCH: u64 = 1 << 20;

/// Longest selection used as an occurrence query.
const MAX_QUERY: u64 = 64 << 10;

/// One selection: `anchor..head` in either direction (empty = caret).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sel {
    pub anchor: u64,
    pub head: u64,
    /// Preferred column (cells) kept across vertical moves.
    pub px: Option<f32>,
    /// Spaces inserted before typed text (a column selection past the end of
    /// a short line).
    pub pad: u32,
}

impl Sel {
    pub fn caret(off: u64) -> Sel {
        Sel {
            anchor: off,
            head: off,
            px: None,
            pad: 0,
        }
    }

    pub fn new(anchor: u64, head: u64) -> Sel {
        Sel {
            anchor,
            head,
            px: None,
            pad: 0,
        }
    }

    pub fn start(&self) -> u64 {
        self.anchor.min(self.head)
    }

    pub fn end(&self) -> u64 {
        self.anchor.max(self.head)
    }

    pub fn range(&self) -> Range<u64> {
        self.start()..self.end()
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// Sorted, non-overlapping selections with a primary one. Never empty.
#[derive(Clone, Debug)]
pub struct Selections {
    list: Vec<Sel>,
    primary: usize,
}

impl Default for Selections {
    fn default() -> Self {
        Selections::single(Sel::caret(0))
    }
}

impl Selections {
    pub fn single(s: Sel) -> Selections {
        Selections {
            list: vec![s],
            primary: 0,
        }
    }

    /// Builds a set from any selections (sorted and merged here).
    pub fn from_vec(list: Vec<Sel>, primary: usize) -> Selections {
        let mut s = if list.is_empty() {
            Selections::default()
        } else {
            let primary = primary.min(list.len() - 1);
            Selections { list, primary }
        };
        s.normalize();
        s
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn as_slice(&self) -> &[Sel] {
        &self.list
    }

    pub fn primary_index(&self) -> usize {
        self.primary
    }

    pub fn primary(&self) -> &Sel {
        &self.list[self.primary]
    }

    pub fn primary_mut(&mut self) -> &mut Sel {
        &mut self.list[self.primary]
    }

    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, Sel> {
        self.list.iter_mut()
    }

    /// Keeps only the primary selection.
    pub fn collapse(&mut self) {
        let p = *self.primary();
        self.list = vec![p];
        self.primary = 0;
    }

    /// Adds `s` as the new primary selection.
    pub fn push(&mut self, s: Sel) {
        self.list.push(s);
        self.primary = self.list.len() - 1;
        self.normalize();
    }

    /// Clamps every offset to `len`.
    pub fn clamp(&mut self, len: u64) {
        for s in &mut self.list {
            s.anchor = s.anchor.min(len);
            s.head = s.head.min(len);
        }
        self.normalize();
    }

    /// Sorts by start and merges selections that overlap (or carets that
    /// touch or sit inside another selection). A merged selection keeps the
    /// direction of its first member, or of the primary when it is part of
    /// the merge, and becomes primary if it absorbed the primary.
    pub fn normalize(&mut self) {
        if self.list.len() <= 1 {
            self.primary = 0;
            return;
        }
        let sorted = self.list.windows(2).all(|w| w[0].end() < w[1].start());
        if sorted {
            return;
        }
        let mut idx: Vec<usize> = (0..self.list.len()).collect();
        idx.sort_by_key(|&i| (self.list[i].start(), self.list[i].end()));
        let mut out: Vec<Sel> = Vec::with_capacity(self.list.len());
        let mut primary = 0;
        let mut out_is_primary = false;
        for i in idx {
            let s = self.list[i];
            let is_p = i == self.primary;
            if let Some(last) = out.last_mut() {
                let touch = s.start() == last.end() && (s.is_empty() || last.is_empty());
                if s.start() < last.end() || touch {
                    let (a, b) = (last.start(), last.end().max(s.end()));
                    let fwd = if is_p {
                        s.head >= s.anchor
                    } else {
                        last.head >= last.anchor
                    };
                    let keep = if is_p { s } else { *last };
                    *last = if fwd { Sel::new(a, b) } else { Sel::new(b, a) };
                    last.px = keep.px;
                    last.pad = if last.is_empty() { keep.pad } else { 0 };
                    if is_p {
                        primary = out.len() - 1;
                        out_is_primary = true;
                    }
                    continue;
                }
            }
            out.push(s);
            if is_p {
                primary = out.len() - 1;
                out_is_primary = true;
            }
        }
        debug_assert!(out_is_primary);
        self.list = out;
        self.primary = primary;
    }
}

/// Merges per-selection edits (in selection order) that overlap, e.g. two
/// Ctrl+Backspace deleting into the same word. Returns sorted edits for
/// [`Document::apply_edits`] and, for each input, the index of its edit.
pub fn merge_edits(edits: Vec<(Range<u64>, String)>) -> (Vec<(Range<u64>, String)>, Vec<usize>) {
    let mut order: Vec<usize> = (0..edits.len()).collect();
    order.sort_by_key(|&i| edits[i].0.start);
    let mut map = vec![0; edits.len()];
    let mut out: Vec<(Range<u64>, String)> = Vec::with_capacity(edits.len());
    let mut edits: Vec<Option<(Range<u64>, String)>> = edits.into_iter().map(Some).collect();
    for i in order {
        let Some((r, t)) = edits[i].take() else {
            continue;
        };
        if let Some(last) = out.last_mut() {
            if r.start < last.0.end {
                // Overlapping edits become one: the first edit's text only
                // (concatenating would insert the text twice, e.g. typing
                // in overwrite mode at adjacent carets).
                last.0.end = last.0.end.max(r.end);
                map[i] = out.len() - 1;
                continue;
            }
        }
        out.push((r, t));
        map[i] = out.len() - 1;
    }
    (out, map)
}

/// Offset right after the inserted text of every edit once the whole batch
/// is applied.
pub fn ends_after(edits: &[(Range<u64>, String)]) -> Vec<u64> {
    let mut delta: i128 = 0;
    edits
        .iter()
        .map(|(r, t)| {
            let start = (r.start as i128 + delta) as u64;
            delta += t.len() as i128 - (r.end - r.start) as i128;
            start + t.len() as u64
        })
        .collect()
}

/// Splits pasted text into one piece per selection when it has exactly
/// `n` lines (a trailing line break is ignored).
pub fn distribute(text: &str, n: usize) -> Option<Vec<&str>> {
    if n < 2 {
        return None;
    }
    let t = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    let parts: Vec<&str> = t
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    (parts.len() == n).then_some(parts)
}

// ----------------------------------------------------------------------
// Visual columns and column (box) selection
// ----------------------------------------------------------------------

/// Line and visual column (cells, tabs expanded) of `off`, measured in the
/// line's first display segment.
pub fn line_col_of(doc: &Document, off: u64) -> Option<(u64, u32)> {
    let line = doc.line_of_offset(off)?;
    let lay = SegLayout::build(doc, line, 0, None)?;
    Some((line, lay.x_in_row(0, off.min(lay.end))))
}

/// Offset in `line` closest to visual column `col`, and the column it is at
/// (less than `col` when the line is shorter).
pub fn offset_at_col(doc: &Document, line: u64, col: u32) -> Option<(u64, u32)> {
    let lay = SegLayout::build(doc, line, 0, None)?;
    let off = lay.offset_at_x(0, col as f32);
    Some((off, lay.x_in_row(0, off)))
}

/// Column selection between two (line, visual column) corners.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoxSel {
    pub anchor_line: u64,
    pub anchor_col: u32,
    pub head_line: u64,
    pub head_col: u32,
}

impl BoxSel {
    /// One selection per line of the box (at most `max`, the ones closest
    /// to the head), the head's line primary. Returns also whether lines
    /// were left out.
    pub fn selections(&self, doc: &Document, max: usize) -> (Selections, bool) {
        let (lo, hi) = (
            self.anchor_line.min(self.head_line),
            self.anchor_line.max(self.head_line),
        );
        let max = max.max(1) as u64;
        let (lo, hi, cut) = if hi - lo >= max {
            if self.head_line >= self.anchor_line {
                (hi + 1 - max, hi, true)
            } else {
                (lo, lo + max - 1, true)
            }
        } else {
            (lo, hi, false)
        };
        let left = self.anchor_col.min(self.head_col);
        let mut list = Vec::with_capacity((hi - lo + 1) as usize);
        let mut primary = 0;
        for line in lo..=hi {
            let (Some((a, _)), Some((h, reach))) = (
                offset_at_col(doc, line, self.anchor_col),
                offset_at_col(doc, line, self.head_col),
            ) else {
                break;
            };
            let mut s = Sel::new(a, h);
            s.px = Some(self.head_col as f32);
            if a == h && reach < left {
                s.pad = left - reach;
            }
            if line == self.head_line {
                primary = list.len();
            }
            list.push(s);
        }
        (Selections::from_vec(list, primary), cut)
    }
}

// ----------------------------------------------------------------------
// Occurrence search
// ----------------------------------------------------------------------

/// A background occurrence search.
pub enum OccJob {
    /// "Añadir siguiente coincidencia" on a big document.
    Next { job: FindJob, len: u64 },
    /// "Seleccionar todas las coincidencias".
    All { fa: FindAll, primary_at: u64 },
}

/// First match of `pat` in `hay` at or after `from` (whole words only when
/// `whole`), as a byte index.
fn find_bytes(hay: &[u8], pat: &[u8], from: usize, whole: bool) -> Option<usize> {
    if pat.is_empty() || hay.len() < pat.len() {
        return None;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    let mut i = from;
    while i + pat.len() <= hay.len() {
        let rel = hay[i..].windows(pat.len()).position(|w| w == pat)?;
        let at = i + rel;
        let before_ok = at == 0 || !is_word(hay[at - 1]);
        let after_ok = at + pat.len() == hay.len() || !is_word(hay[at + pat.len()]);
        if !whole || (before_ok && after_ok) {
            return Some(at);
        }
        i = at + 1;
    }
    None
}

// ----------------------------------------------------------------------
// Commands
// ----------------------------------------------------------------------

/// Signature of a multi-selection command.
pub type CommandFn = fn(&mut Editor, &egui::Context, &mut Document, &mut EditorOutput);

/// A multi-selection command, ready to be registered in a command registry.
pub struct MultiselCommand {
    /// Stable command id (command registry, keybindings.json).
    pub id: &'static str,
    /// Spanish name (menus, command palette).
    pub name: &'static str,
    pub shortcut: KeyboardShortcut,
    pub run: CommandFn,
}

const CTRL_ALT: Modifiers = Modifiers::COMMAND.plus(Modifiers::ALT);
const ALT_SHIFT: Modifiers = Modifiers::ALT.plus(Modifiers::SHIFT);

/// Multi-selection commands with their default shortcuts. Ctrl+D and
/// Alt+F3 are free in My Edit (Ctrl+Shift+L is left alone: other editors
/// use it to delete lines).
pub fn multisel_commands() -> &'static [MultiselCommand] {
    const LIST: &[MultiselCommand] = &[
        MultiselCommand {
            id: "edit.add_caret_above",
            name: "Añadir cursor en la línea anterior",
            shortcut: KeyboardShortcut::new(CTRL_ALT, Key::ArrowUp),
            run: |e, _, d, o| e.add_caret_vertical(d, -1, o),
        },
        MultiselCommand {
            id: "edit.add_caret_below",
            name: "Añadir cursor en la línea siguiente",
            shortcut: KeyboardShortcut::new(CTRL_ALT, Key::ArrowDown),
            run: |e, _, d, o| e.add_caret_vertical(d, 1, o),
        },
        MultiselCommand {
            id: "edit.add_next_occurrence",
            name: "Añadir la siguiente coincidencia a la selección",
            shortcut: KeyboardShortcut::new(Modifiers::COMMAND, Key::D),
            run: Editor::add_next_occurrence,
        },
        MultiselCommand {
            id: "edit.select_all_occurrences",
            name: "Seleccionar todas las coincidencias",
            shortcut: KeyboardShortcut::new(Modifiers::ALT, Key::F3),
            run: Editor::select_all_occurrences,
        },
        MultiselCommand {
            id: "edit.column_select_up",
            name: "Selección en columna hacia arriba",
            shortcut: KeyboardShortcut::new(ALT_SHIFT, Key::ArrowUp),
            run: |e, _, d, o| e.box_extend(d, -1, 0, o),
        },
        MultiselCommand {
            id: "edit.column_select_down",
            name: "Selección en columna hacia abajo",
            shortcut: KeyboardShortcut::new(ALT_SHIFT, Key::ArrowDown),
            run: |e, _, d, o| e.box_extend(d, 1, 0, o),
        },
        MultiselCommand {
            id: "edit.column_select_left",
            name: "Selección en columna hacia la izquierda",
            shortcut: KeyboardShortcut::new(ALT_SHIFT, Key::ArrowLeft),
            run: |e, _, d, o| e.box_extend(d, 0, -1, o),
        },
        MultiselCommand {
            id: "edit.column_select_right",
            name: "Selección en columna hacia la derecha",
            shortcut: KeyboardShortcut::new(ALT_SHIFT, Key::ArrowRight),
            run: |e, _, d, o| e.box_extend(d, 0, 1, o),
        },
        MultiselCommand {
            id: "edit.single_selection",
            name: "Dejar solo la selección principal",
            shortcut: KeyboardShortcut::new(Modifiers::NONE, Key::Escape),
            run: |e, _, _, _| e.collapse_selections(),
        },
    ];
    LIST
}

/// The command whose default shortcut is exactly `key` + `m` (tests; the
/// app dispatches through the command registry).
#[cfg(test)]
pub fn command_for(key: Key, m: Modifiers) -> Option<&'static MultiselCommand> {
    multisel_commands()
        .iter()
        .find(|c| c.shortcut.logical_key == key && m.matches_exact(c.shortcut.modifiers))
}

impl Editor {
    /// Number of selections (carets).
    pub fn selection_count(&self) -> usize {
        self.sels.len()
    }

    /// Every selection as `anchor..head` (may be reversed), sorted by
    /// position, and the index of the primary one.
    pub fn selection_ranges(&self) -> (Vec<Range<u64>>, usize) {
        let list = self
            .sels
            .as_slice()
            .iter()
            .map(|s| s.anchor..s.head)
            .collect();
        (list, self.sels.primary_index())
    }

    /// Replaces every selection (`anchor..head` each; merged if they
    /// overlap) and scrolls to the primary one. Ends a column selection.
    pub fn set_selection_ranges(
        &mut self,
        doc: &mut Document,
        list: &[Range<u64>],
        primary: usize,
    ) {
        let len = doc.byte_len();
        let sels = list
            .iter()
            .map(|r| Sel::new(r.start.min(len), r.end.min(len)))
            .collect();
        self.sels = Selections::from_vec(sels, primary);
        self.boxsel = None;
        self.occ = None;
        self.reveal = true;
        doc.break_undo_coalescing();
    }

    /// True with several selections or a column selection (Esc collapses).
    pub fn has_multi(&self) -> bool {
        self.sels.len() > 1 || self.boxsel.is_some()
    }

    /// Esc: keeps only the primary selection and stops occurrence searches.
    pub fn collapse_selections(&mut self) {
        self.sels.collapse();
        self.boxsel = None;
        self.occ = None;
        self.reveal = true;
    }

    /// Ctrl+Alt+Up/Down: a new caret on the line above the topmost caret
    /// (`dir` < 0) or below the bottommost one, at the same visual column.
    pub fn add_caret_vertical(&mut self, doc: &mut Document, dir: i64, out: &mut EditorOutput) {
        let list = self.sels.as_slice();
        let edge = if dir < 0 {
            list[0]
        } else {
            list[list.len() - 1]
        };
        let Some((line, col)) = line_col_of(doc, edge.head) else {
            out.message = Some(NOT_INDEXED.into());
            return;
        };
        let col = edge.px.map_or(col, |x| x.round() as u32);
        let lines = doc.line_count().known;
        let target = if dir < 0 {
            line.checked_sub(1)
        } else {
            Some(line + 1).filter(|&l| l < lines)
        };
        let Some(target) = target else { return };
        if self.sels.len() >= MAX_CURSORS {
            out.message = Some(limit_text());
            return;
        }
        let Some((off, _)) = offset_at_col(doc, target, col) else {
            return;
        };
        let mut s = Sel::caret(off);
        s.px = Some(col as f32);
        self.boxsel = None;
        self.sels.push(s);
        self.reveal = true;
        doc.break_undo_coalescing();
    }

    /// Alt+Shift+arrows: grows the column selection (starting from the
    /// primary selection) by `dl` lines / `dc` columns.
    pub fn box_extend(&mut self, doc: &mut Document, dl: i64, dc: i64, out: &mut EditorOutput) {
        if self.wrap_on {
            out.message = Some(NO_BOX_WITH_WRAP.into());
            return;
        }
        let b = match self.boxsel {
            Some(b) => b,
            None => {
                let p = *self.sels.primary();
                let (Some((al, ac)), Some((hl, hc))) =
                    (line_col_of(doc, p.anchor), line_col_of(doc, p.head))
                else {
                    out.message = Some(NOT_INDEXED.into());
                    return;
                };
                BoxSel {
                    anchor_line: al,
                    anchor_col: ac,
                    head_line: hl,
                    head_col: p.px.map_or(hc, |x| x.round() as u32),
                }
            }
        };
        let lines = doc.line_count().known.max(1);
        let b = BoxSel {
            head_line: b.head_line.saturating_add_signed(dl).min(lines - 1),
            head_col: (b.head_col as i64 + dc).clamp(0, u32::MAX as i64) as u32,
            ..b
        };
        self.set_box(doc, b, out);
    }

    /// Replaces the selections with the column selection `b`.
    pub(super) fn set_box(&mut self, doc: &mut Document, b: BoxSel, out: &mut EditorOutput) {
        let (sels, cut) = b.selections(doc, MAX_CURSORS);
        self.sels = sels;
        self.boxsel = Some(b);
        self.reveal = true;
        if cut {
            out.message = Some(limit_text());
        }
        doc.break_undo_coalescing();
    }

    /// The occurrence query: the primary selection's text, or (when it is
    /// empty) the word at the caret, which gets selected. `None` after
    /// selecting a word (that is the whole command) or without a query.
    fn occurrence_query(&mut self, doc: &mut Document, out: &mut EditorOutput) -> Option<String> {
        let p = *self.sels.primary();
        if p.is_empty() {
            let w = text::word_at(doc, p.head);
            let t = doc.text(w.clone());
            if w.is_empty() || !t.chars().any(|c| c.is_alphanumeric() || c == '_') {
                return None;
            }
            *self.sels.primary_mut() = Sel::new(w.start, w.end);
            self.sels.normalize();
            self.occ_whole_word = true;
            self.reveal = true;
            return None;
        }
        if p.end() - p.start() > MAX_QUERY {
            out.message = Some("La selección es demasiado larga para buscar coincidencias".into());
            return None;
        }
        Some(doc.text(p.range()).into_owned())
    }

    /// Ctrl+D: selects the word at the caret, or adds the next occurrence of
    /// the primary selection's text (wrapping around) as a new selection.
    /// Big documents search a window after the caret first and continue in
    /// the background.
    pub fn add_next_occurrence(
        &mut self,
        ctx: &egui::Context,
        doc: &mut Document,
        out: &mut EditorOutput,
    ) {
        if self.sels.len() == 1 && self.sels.primary().is_empty() {
            self.occ_whole_word = false;
        }
        self.boxsel = None;
        let Some(q) = self.occurrence_query(doc, out) else {
            return;
        };
        if self.sels.len() >= MAX_CURSORS {
            out.message = Some(limit_text());
            return;
        }
        let whole = self.occ_whole_word;
        let from = self.sels.primary().end();
        let len = doc.byte_len();
        // Near the caret, on the UI thread.
        let near_end = if len <= SYNC_SEARCH {
            len
        } else {
            (from + NEAR_SEARCH).min(len)
        };
        let hay = doc.bytes(from..near_end);
        let plen = q.len() as u64;
        let mut i = 0;
        while let Some(j) = find_bytes(&hay, q.as_bytes(), i, whole) {
            let at = from + j as u64;
            let end = at + plen;
            // Whole words: the window edges need the bytes around them.
            let ok = !whole
                || ((j > 0 || from == 0 || !word_byte(doc, from - 1))
                    && (end < near_end || near_end == len || !word_byte(doc, near_end)));
            if ok && !self.is_selected(&(at..end)) {
                self.add_occurrence(doc, at..end, out);
                return;
            }
            i = j + 1;
        }
        if len <= SYNC_SEARCH {
            // Wrap around.
            let hay = doc.bytes(0..len);
            let mut i = 0;
            while let Some(at) = find_bytes(&hay, q.as_bytes(), i, whole) {
                let r = at as u64..(at + q.len()) as u64;
                if !self.is_selected(&r) {
                    self.add_occurrence(doc, r, out);
                    return;
                }
                i = at + 1;
                if at as u64 >= from {
                    break;
                }
            }
            out.message = Some(NO_MORE.into());
            return;
        }
        let mut query = SearchQuery::plain(q);
        query.whole_word = whole;
        match query.compile() {
            Ok(m) => {
                let start = near_end.saturating_sub(query.pattern.len() as u64);
                let job = FindJob::spawn(ctx, doc, 0, m, start.max(from), false);
                self.occ = Some(OccJob::Next { job, len });
                out.message = Some("Buscando la siguiente coincidencia…".into());
            }
            Err(_) => out.message = Some("No se puede buscar ese texto".into()),
        }
    }

    fn is_selected(&self, r: &Range<u64>) -> bool {
        let l = self.sels.as_slice();
        let i = l.partition_point(|s| s.end() < r.end);
        l.get(i).is_some_and(|s| s.range() == *r)
    }

    fn add_occurrence(&mut self, doc: &mut Document, r: Range<u64>, out: &mut EditorOutput) {
        if self.is_selected(&r) {
            out.message = Some(NO_MORE.into());
            return;
        }
        self.sels.push(Sel::new(r.start, r.end));
        self.reveal = true;
        doc.break_undo_coalescing();
    }

    /// Alt+F3: selects every occurrence of the primary selection's text (or
    /// of the word at the caret), at most [`MAX_CURSORS`]; the search runs
    /// in the background.
    pub fn select_all_occurrences(
        &mut self,
        _ctx: &egui::Context,
        doc: &mut Document,
        out: &mut EditorOutput,
    ) {
        self.boxsel = None;
        let p = *self.sels.primary();
        let whole = if p.is_empty() {
            self.occurrence_query(doc, out);
            if self.sels.primary().is_empty() {
                return;
            }
            true
        } else {
            self.occ_whole_word
        };
        let p = *self.sels.primary();
        if p.end() - p.start() > MAX_QUERY {
            out.message = Some("La selección es demasiado larga para buscar coincidencias".into());
            return;
        }
        let mut query = SearchQuery::plain(doc.text(p.range()).into_owned());
        query.whole_word = whole;
        match query.compile() {
            Ok(m) => {
                let fa = doc.find_all(&m, Some(MAX_CURSORS as u64));
                self.occ = Some(OccJob::All {
                    fa,
                    primary_at: p.start(),
                });
                out.message = Some("Buscando coincidencias…".into());
            }
            Err(_) => out.message = Some("No se puede buscar ese texto".into()),
        }
    }

    /// Applies a finished background occurrence search (called every frame).
    pub(super) fn poll_occurrences(
        &mut self,
        ctx: &egui::Context,
        doc: &mut Document,
        out: &mut EditorOutput,
    ) {
        let Some(job) = &self.occ else { return };
        match job {
            OccJob::Next { job, len } => {
                let Some((res, _)) = job.poll() else { return };
                let stale = job.version != doc.version() || *len != doc.byte_len();
                self.occ = None;
                if stale {
                    out.message = Some(CHANGED.into());
                    return;
                }
                match res {
                    Some(r) => self.add_occurrence(doc, r, out),
                    None => out.message = Some(NO_MORE.into()),
                }
            }
            OccJob::All { fa, primary_at } => {
                let full = fa.len() >= MAX_CURSORS as u64;
                if !fa.is_finished() && !full {
                    ctx.request_repaint_after(std::time::Duration::from_millis(50));
                    return;
                }
                fa.cancel();
                if fa.doc_version() != doc.version() {
                    self.occ = None;
                    out.message = Some(CHANGED.into());
                    return;
                }
                let n = fa.len();
                let ranges: Vec<Range<u64>> = fa.hits(0..n).iter().map(|h| h.range()).collect();
                let at = *primary_at;
                let truncated = full && (fa.is_truncated() || !fa.is_finished());
                self.occ = None;
                if ranges.is_empty() {
                    out.message = Some("No se ha encontrado".into());
                    return;
                }
                let primary = ranges
                    .partition_point(|r| r.end <= at)
                    .min(ranges.len() - 1);
                let list = ranges
                    .into_iter()
                    .map(|r| Sel::new(r.start, r.end))
                    .collect();
                self.sels = Selections::from_vec(list, primary);
                self.reveal = true;
                doc.break_undo_coalescing();
                out.message = Some(if truncated {
                    limit_text()
                } else {
                    format!("{} selecciones", crate::format::num(n))
                });
            }
        }
    }

    /// Text of every selection joined with line breaks (multi-selection and
    /// column copy). `None` when all selections are empty.
    pub(super) fn joined_text(&self, doc: &Document) -> Option<String> {
        let l = self.sels.as_slice();
        if l.iter().all(Sel::is_empty) {
            return None;
        }
        let nl = doc.newline();
        let mut s = String::new();
        for (i, sel) in l.iter().enumerate() {
            if i > 0 {
                s.push_str(nl);
            }
            s.push_str(&doc.text(sel.range()));
        }
        Some(s)
    }

    /// Error text for a rejected batch edit.
    pub(super) fn batch_error(e: myedit_core::EditError) -> String {
        edit_error_text(e)
    }
}

fn word_byte(doc: &Document, off: u64) -> bool {
    doc.bytes(off..off + 1)
        .first()
        .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80)
}

fn limit_text() -> String {
    format!(
        "Límite de {} selecciones alcanzado; el resto no se ha seleccionado",
        crate::format::num(MAX_CURSORS as u64)
    )
}

const NOT_INDEXED: &str = "El documento todavía se está indexando";
const NO_MORE: &str = "No hay más coincidencias";
const CHANGED: &str = "El documento cambió durante la búsqueda; vuelve a intentarlo";
pub(super) const NO_BOX_WITH_WRAP: &str =
    "La selección en columna no está disponible con el ajuste de línea activado";

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: &[(u64, u64)], p: usize) -> Selections {
        Selections::from_vec(v.iter().map(|&(a, h)| Sel::new(a, h)).collect(), p)
    }

    fn ranges(s: &Selections) -> Vec<(u64, u64)> {
        s.as_slice().iter().map(|s| (s.anchor, s.head)).collect()
    }

    #[test]
    fn selections_sort_and_merge() {
        // Unsorted input, disjoint.
        let s = set(&[(10, 12), (0, 2), (5, 5)], 0);
        assert_eq!(ranges(&s), vec![(0, 2), (5, 5), (10, 12)]);
        assert_eq!(s.primary_index(), 2);
        // Overlapping ranges merge; a caret inside a range disappears.
        let s = set(&[(0, 4), (3, 8), (6, 6), (20, 20)], 1);
        assert_eq!(ranges(&s), vec![(0, 8), (20, 20)]);
        assert_eq!(s.primary_index(), 0);
        // Duplicated carets merge; touching non-empty ranges do not.
        let s = set(&[(3, 3), (3, 3), (4, 6), (6, 9)], 3);
        assert_eq!(ranges(&s), vec![(3, 3), (4, 6), (6, 9)]);
        assert_eq!(s.primary_index(), 2);
        // A caret touching a range is absorbed; direction of the primary.
        let s = set(&[(9, 5), (9, 9)], 0);
        assert_eq!(ranges(&s), vec![(9, 5)]);
        let s = set(&[(5, 9), (12, 2)], 1);
        assert_eq!(ranges(&s), vec![(12, 2)]);
        // Collapse and clamp.
        let mut s = set(&[(0, 1), (5, 6), (30, 40)], 2);
        s.clamp(20);
        assert_eq!(ranges(&s), vec![(0, 1), (5, 6), (20, 20)]);
        s.collapse();
        assert_eq!(ranges(&s), vec![(20, 20)]);
    }

    #[test]
    fn edits_merge_and_carets_follow() {
        let (e, map) = merge_edits(vec![
            (3..5, String::new()),
            (3..7, String::new()),
            (10..10, "ab".into()),
        ]);
        assert_eq!(e, vec![(3..7, String::new()), (10..10, "ab".into())]);
        assert_eq!(map, vec![0, 0, 1]);
        assert_eq!(ends_after(&e), vec![3, 8]);
        let e = vec![
            (0..0, "xx".to_string()),
            (4..6, "y".into()),
            (9..9, "".into()),
        ];
        assert_eq!(ends_after(&e), vec![2, 7, 10]);
        // Overlapping replacements keep only the first text.
        let (e, map) = merge_edits(vec![(2..4, "__".into()), (1..3, "--".into())]);
        assert_eq!(e, vec![(1..4, "--".to_string())]);
        assert_eq!(map, vec![0, 0]);
    }

    #[test]
    fn paste_distribution() {
        assert_eq!(distribute("a\nb\nc", 3), Some(vec!["a", "b", "c"]));
        assert_eq!(distribute("a\r\nb\r\n", 2), Some(vec!["a", "b"]));
        assert_eq!(distribute("a\nb", 3), None);
        assert_eq!(distribute("a", 1), None);
        assert_eq!(distribute("\n\n", 2), Some(vec!["", ""]));
    }

    #[test]
    fn box_selection_with_tabs_and_short_lines() {
        // Line 1 has a tab (cols 0-3), line 2 is short.
        let doc = Document::from_text("abcdefgh\n\tXYZ\nab\nabcdefgh");
        let b = BoxSel {
            anchor_line: 0,
            anchor_col: 4,
            head_line: 3,
            head_col: 6,
        };
        let (s, cut) = b.selections(&doc, MAX_CURSORS);
        assert!(!cut);
        let texts: Vec<String> = s
            .as_slice()
            .iter()
            .map(|x| doc.text(x.range()).into_owned())
            .collect();
        assert_eq!(texts, vec!["ef", "XY", "", "ef"]);
        assert_eq!(s.as_slice()[2].pad, 2, "short line padded to col 4");
        assert_eq!(s.as_slice()[0].pad, 0);
        assert_eq!(s.primary_index(), 3);
        // Columns inside a tab snap to the nearest side.
        assert_eq!(offset_at_col(&doc, 1, 1), Some((9, 0)));
        assert_eq!(offset_at_col(&doc, 1, 3), Some((10, 4)));
        assert_eq!(line_col_of(&doc, 11), Some((1, 5)));
        // The cap keeps the lines closest to the head.
        let (s, cut) = b.selections(&doc, 2);
        assert!(cut);
        assert_eq!(s.len(), 2);
        assert_eq!(doc.text(s.as_slice()[1].range()), "ef");
    }

    #[test]
    fn byte_search_whole_words() {
        let h = b"foo foobar barfoo foo_ foo";
        assert_eq!(find_bytes(h, b"foo", 0, false), Some(0));
        assert_eq!(find_bytes(h, b"foo", 1, false), Some(4));
        assert_eq!(find_bytes(h, b"foo", 1, true), Some(23));
        assert_eq!(find_bytes(h, b"zzz", 0, false), None);
    }

    #[test]
    fn commands_have_unique_ids_and_shortcuts() {
        let c = multisel_commands();
        for (i, a) in c.iter().enumerate() {
            for b in &c[i + 1..] {
                assert_ne!(a.id, b.id);
                assert_ne!(a.shortcut, b.shortcut);
            }
        }
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        assert!(command_for(Key::D, ctrl).is_some());
        assert!(command_for(Key::D, ctrl | Modifiers::SHIFT).is_none());
        assert!(command_for(Key::ArrowUp, ctrl | Modifiers::ALT).is_some());
    }
}
