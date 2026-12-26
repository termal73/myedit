//! The virtualised text view: paints only the visible rows of a [`Document`]
//! (never the whole text), with gutter, carets, selections, match highlights,
//! its own scrollbars (u64 line ↔ f64 fraction) and keyboard/mouse editing.
//!
//! Several selections (multi-cursor, column selection) live in
//! [`multisel::Selections`]; see that module for the model and commands.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CursorIcon, Event, EventFilter, FontId, Id, ImeEvent, Key,
    Modifiers, Rect, Sense, Stroke, Ui,
};
use myedit_core::{Document, EditError, FindAll};

use crate::bookmarks::Bookmarks;
use crate::compare_view::{CompareColors, CompareView};
use crate::lineview::LineView;
use crate::projection::Projection;
use crate::scroll::{
    self, clamp_row, from_fraction, next_row, prev_row, row_of_offset, seg_count, seg_from_within,
    step_rows, to_fraction, RowPos,
};
use crate::text::{
    self, count_chars, first_non_blank, indentation, next_pos, normalize_newlines, prev_pos,
    CellKind, SegLayout,
};
use myedit_diff::{RowMap, Side};

/// Hooks for code intelligence: decorations, popup anchors, code edits.
#[path = "code_edit.rs"]
pub mod code_edit;
/// Line editing commands (copy / cut the line, delete to the line edges,
/// wrap points, dead-key accents).
#[path = "lineedit.rs"]
pub mod lineedit;
#[path = "multisel.rs"]
pub mod multisel;
#[cfg(feature = "e2e")]
#[path = "multisel_e2e.rs"]
mod multisel_e2e;
#[path = "overview.rs"]
mod overview;
/// Selection and cursor commands (select word / line, selection modes,
/// invert, logical moves, window top / bottom).
#[path = "selnav.rs"]
pub mod selnav;

use multisel::{BoxSel, OccJob, Sel, Selections};

use crate::display::{self, EditorDisplay, ViewOptions, VisSeg};

/// Copying more than this asks for confirmation first.
pub const COPY_WARN_BYTES: u64 = 256 << 20;

/// Typing after a pause this long (seconds) starts a new undo step.
const TYPING_PAUSE: f64 = 1.0;

const SCROLLBAR: f32 = 14.0;
const PAD: f32 = 4.0;

/// Per-frame view options.
pub struct ViewConfig<'a> {
    pub font_size: f32,
    pub wrap: bool,
    /// Sorted, non-overlapping ranges to highlight (find results).
    pub matches: &'a [Range<u64>],
    /// Sorted, non-overlapping ranges to underline with a wavy red line
    /// (spelling errors, see filetools.rs).
    pub squiggles: &'a [Range<u64>],
    /// Give keyboard focus to the editor this frame.
    pub request_focus: bool,
    /// False while a modal dialog is open: the editor ignores input.
    pub interactive: bool,
    /// Why the document cannot be edited right now (a save before closing,
    /// a background replace...): navigation and copy still work.
    pub read_only: Option<&'a str>,
    /// Coloured highlights (word markers, incremental search), sorted by
    /// start, for the visible text.
    pub marks: &'a [(Range<u64>, Color32)],
    /// Bookmarked lines (gutter and scrollbar marks).
    pub bookmarks: Option<&'a Bookmarks>,
    /// "Buscar todas" results (scrollbar marks).
    pub hits: Option<&'a FindAll>,
    /// Marks on the vertical scrollbar (changed lines come from the
    /// editor's own change marks, `display.changes`).
    pub scroll_marks: bool,
    /// Minimap next to the scrollbar.
    pub minimap: bool,
    /// Highlighting, guides, marks, line numbers... (`display.rs`).
    pub display: &'a ViewOptions<'a>,
    /// Which on-screen pane this is (widget id; 0 is the main pane).
    pub pane: u8,
    /// A view that is shown but not the active one (the other half of a
    /// split window, the other tab group): it scrolls and takes clicks,
    /// never keyboard input, and reports a click as `activated`.
    pub passive: bool,
    /// One side of a comparison: aligned rows with fillers, changed lines
    /// and characters, scroll shared with the other side (no wrapping).
    pub compare: Option<&'a CompareView>,
}

/// Aligned-row scrolling of a pane showing one side of a comparison.
#[derive(Clone)]
struct CmpState {
    map: Arc<RowMap>,
    side: Side,
    /// Aligned row at the top of the view.
    top: u64,
    /// Rows from the top of the view down to `top.line` (fillers above it);
    /// negative past the last line.
    lead: i64,
    /// `top.line` as derived from `top` (an outside change of `top` wins).
    line: u64,
    /// With word wrap: aligned rows of the other side taller than one row
    /// (sorted), so both sides give every aligned row the same height.
    other: Vec<(u64, u32)>,
}

impl CmpState {
    /// Screen rows aligned row `r` takes on the other side (at least 1).
    fn other_rows(&self, r: u64) -> u32 {
        match self.other.binary_search_by_key(&r, |e| e.0) {
            Ok(i) => self.other[i].1.max(1),
            Err(_) => 1,
        }
    }

    /// Height in screen rows of the filler rows `rows` (each as tall as
    /// the other side's line), stopping once `limit` rows are reached.
    fn filler_rows(&self, rows: std::ops::Range<u64>, limit: u64) -> u64 {
        if self.other.is_empty() {
            return rows.end - rows.start;
        }
        let mut n = 0u64;
        for r in rows {
            n += u64::from(self.other_rows(r));
            if n >= limit {
                break;
            }
        }
        n
    }
}

/// What the editor asks the application to do.
#[derive(Default)]
pub struct EditorOutput {
    /// Ctrl+wheel zoom factor.
    pub zoom: Option<f32>,
    /// A copy (or cut, when `true`) of this many bytes needs confirmation.
    pub big_copy: Option<(u64, bool)>,
    /// Message for the status bar.
    pub message: Option<String>,
    /// Content was modified by the user this frame.
    pub edited: bool,
    /// A click in the bookmark column of the gutter on this line.
    pub toggle_bookmark: Option<u64>,
    /// A passive view was clicked: it should become the active one.
    pub activated: bool,
    /// Byte offset under a right click this frame.
    pub right_click: Option<u64>,
    /// Bytes shown in the viewport this frame (whole rows).
    pub visible: Option<Range<u64>>,
    /// A registry command the editor asks the app to run (Tab / Shift+Tab
    /// on whole lines run `edit.indent` / `edit.outdent`).
    pub command: Option<&'static str>,
    /// Ctrl+click on a link or a file reference.
    pub open_link: Option<crate::links::Link>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ColCache {
    version: u64,
    line_start: u64,
    off: u64,
    col: u64,
}

/// What a mouse drag started with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum MouseMode {
    #[default]
    Normal,
    /// A click on a fold or bookmark mark of the gutter (no selection).
    Gutter,
    /// Ctrl+click: the drag extends the added selection.
    Add,
    /// Ctrl+click on a link: opened, nothing selected.
    Link,
    /// Alt+drag: column selection.
    Box,
}

/// Editing and scrolling state of one document tab.
pub struct Editor {
    /// Selections (at least one); the primary one drives scrolling, the
    /// status bar and find/replace.
    sels: Selections,
    /// Active column selection (rebuilt on Alt+Shift+arrows / Alt+drag).
    boxsel: Option<BoxSel>,
    /// Hidden lines (folds, filter, narrowing) and the visible-line
    /// projection every row computation goes through.
    pub lines: LineView,
    /// Scrollbar marks and fold headers of the last frame (overview.rs).
    over: overview::Caches,
    /// Running occurrence search (Ctrl+D on big documents, Alt+F3).
    occ: Option<OccJob>,
    /// Ctrl+D started from a caret: occurrences must be whole words.
    occ_whole_word: bool,
    /// Word wrap was on last frame (no column selection then).
    wrap_on: bool,
    mouse_mode: MouseMode,
    pub overwrite: bool,
    top: RowPos,
    /// Pixels of the top row scrolled out of view (smooth wheel scrolling).
    top_px: f32,
    scroll_x: f32,
    max_cols: u32,
    /// Pending "scroll the caret into view".
    reveal: bool,
    last_typed: f64,
    preedit: String,
    page_rows: usize,
    vbar_grab: Option<f32>,
    hbar_grab: Option<f32>,
    col_cache: Option<ColCache>,
    /// Set every frame from [`ViewConfig::read_only`]; blocks edits.
    locked: Option<String>,
    /// Syntax highlighting and decorations of the visible rows.
    pub display: EditorDisplay,
    /// Geometry of the last frame (plug-in pixel conversions).
    geometry: Option<ViewGeometry>,
    /// Smooth page scrolling still to do: rows (from the keys) and pixels.
    glide_rows: i64,
    glide_px: f32,
    /// Code intelligence hooks (code_edit.rs).
    code: code_edit::CodeView,
    /// Where the visible lines were painted last frame (overlays drawn by
    /// other modules: Git change markers, blame).
    pub painted: PaintedLines,
    /// Compare mode (aligned rows), see [`ViewConfig::compare`].
    cmp: Option<CmpState>,
    /// Compare mode with word wrap: aligned rows of this side taller than
    /// one screen row last frame (sorted), for the other side.
    cmp_heights: Vec<(u64, u32)>,
    /// Columns of word wrap last frame (`None`: not wrapping), for the
    /// commands run between frames (logical moves, wrap points).
    pub(crate) wrap_cols: Option<u32>,
    /// Selection mode on (the cursor keys extend the selection), selnav.rs.
    sel_mode: Option<selnav::SelMode>,
    /// Dead-key accent waiting for the next typed letter (lineedit.rs).
    accent: Option<char>,
}

/// Where the text was drawn last frame, in egui points (plug-ins convert
/// between text positions and pixels with it).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewGeometry {
    pub view: Rect,
    pub text: Rect,
    pub row_h: f32,
    pub char_w: f32,
    pub top_line: u64,
    pub top_px: f32,
    pub scroll_x: f32,
    pub pad: f32,
    pub wrap: bool,
}

/// Geometry of the lines painted in the last frame.
#[derive(Clone, Debug)]
pub struct PaintedLines {
    pub gutter: Rect,
    pub text: Rect,
    pub row_h: f32,
    pub char_w: f32,
    /// (0-based line, top y, bottom y) of every visible line, in order (a
    /// wrapped line spans several rows).
    pub lines: Vec<(u64, f32, f32)>,
}

impl Default for PaintedLines {
    fn default() -> Self {
        PaintedLines {
            gutter: Rect::NOTHING,
            text: Rect::NOTHING,
            row_h: 0.0,
            char_w: 0.0,
            lines: Vec::new(),
        }
    }
}

impl Default for Editor {
    fn default() -> Self {
        Editor {
            sels: Selections::default(),
            boxsel: None,
            lines: LineView::default(),
            over: overview::Caches::default(),
            occ: None,
            occ_whole_word: false,
            wrap_on: false,
            mouse_mode: MouseMode::Normal,
            overwrite: false,
            top: RowPos::default(),
            top_px: 0.0,
            scroll_x: 0.0,
            max_cols: 0,
            reveal: false,
            last_typed: 0.0,
            preedit: String::new(),
            page_rows: 30,
            vbar_grab: None,
            hbar_grab: None,
            col_cache: None,
            locked: None,
            display: EditorDisplay::default(),
            geometry: None,
            glide_rows: 0,
            glide_px: 0.0,
            code: Default::default(),
            painted: PaintedLines::default(),
            cmp: None,
            cmp_heights: Vec::new(),
            wrap_cols: None,
            sel_mode: None,
            accent: None,
        }
    }
}

/// "Desplazamiento suave" (Preferencias, Ver): the wheel scrolls through
/// egui's smoothed delta and RePág / AvPág glide; off, the wheel moves
/// whole rows (3 per notch) and pages jump at once.
pub static SMOOTH_SCROLL: AtomicBool = AtomicBool::new(true);

/// Share of the pending glide scrolled each frame.
const GLIDE_STEP: f32 = 0.35;

/// Number of decimal digits of `n`.
pub fn digits(n: u64) -> u32 {
    n.checked_ilog10().unwrap_or(0) + 1
}

/// Spanish message for an edit that the document rejected.
pub fn edit_error_text(e: EditError) -> String {
    match e {
        EditError::NotReady => "El documento todavía se está cargando".into(),
        EditError::NotCharBoundary => "No se puede editar dentro de un carácter no válido".into(),
        EditError::OutOfBounds | EditError::InvalidRanges => "Posición fuera del documento".into(),
        EditError::Stale => {
            "El documento cambió mientras se preparaba la operación; vuelve a intentarlo".into()
        }
        EditError::OutsideEditable => NARROW_LOCKED.into(),
    }
}

/// Characters drawn as one galley per run (covered by the monospace font, so
/// their advance is exactly one cell).
fn is_simple(c: char) -> bool {
    matches!(c, ' '..='~' | '\u{A0}'..='\u{52F}')
}

/// `text` for selection `s`, after the spaces that pad a short line up to a
/// column selection.
fn padded(s: &Sel, text: &str) -> String {
    if s.is_empty() && s.pad > 0 {
        format!("{}{text}", " ".repeat(s.pad as usize))
    } else {
        text.to_owned()
    }
}

struct VisRow {
    pos: RowPos,
    lay: usize,
    y: f32,
}

/// Where vertical moves of one caret land.
fn vertical_target(
    doc: &Document,
    proj: &Projection,
    s: &Sel,
    n: i64,
    lines: u64,
    wrap: Option<u32>,
) -> Option<(u64, f32)> {
    let cur = row_of_offset(doc, proj, s.head, wrap)?;
    let lay = SegLayout::build(doc, cur.line, cur.seg, wrap)?;
    let x = s.px.unwrap_or(lay.x_in_row(cur.sub, s.head) as f32);
    let target = step_rows(doc, proj, cur, n, lines, wrap);
    let new = if target == cur {
        if n < 0 {
            lay.row_start(cur.sub).min(s.head)
        } else {
            lay.row_end(cur.sub).max(s.head)
        }
    } else {
        SegLayout::build(doc, target.line, target.seg, wrap)?.offset_at_x(target.sub, x)
    };
    Some((new, x))
}

/// Smart Home of one caret: first non-blank, then column 0.
fn home_target(doc: &Document, proj: &Projection, head: u64, wrap: Option<u32>) -> Option<u64> {
    let cur = row_of_offset(doc, proj, head, wrap)?;
    let lay = SegLayout::build(doc, cur.line, cur.seg, wrap)?;
    Some(if cur.seg == 0 && cur.sub == 0 {
        let r = doc.line_range(cur.line)?;
        let fnb = first_non_blank(doc, &r);
        if head == fnb {
            r.start
        } else {
            fnb
        }
    } else {
        lay.row_start(cur.sub)
    })
}

fn end_target(doc: &Document, proj: &Projection, head: u64, wrap: Option<u32>) -> Option<u64> {
    let cur = row_of_offset(doc, proj, head, wrap)?;
    let lay = SegLayout::build(doc, cur.line, cur.seg, wrap)?;
    Some(lay.row_end(cur.sub))
}

impl Editor {
    pub fn id() -> Id {
        Id::unique("myedit-editor")
    }

    /// Widget id of on-screen pane `pane` (0 is [`Editor::id`]).
    pub fn pane_id(pane: u8) -> Id {
        match pane {
            0 => Self::id(),
            n => Self::id().with(n),
        }
    }

    /// Number of pane ids in use (up to four tab groups of two split
    /// panes).
    pub const PANES: u8 = 8;

    /// True if any editor pane has the keyboard focus.
    pub fn any_focused(ctx: &egui::Context) -> bool {
        ctx.memory(|m| (0..Self::PANES).any(|p| m.has_focus(Self::pane_id(p))))
    }

    /// Keeps this (inactive) view's selections and scroll position on the
    /// same text after edits made through another view of `doc` since
    /// version `since`. Without a usable change log, positions are clamped.
    pub fn follow_edits(&mut self, doc: &Document, since: u64) {
        if since == doc.version() {
            return;
        }
        let top_off = doc.offset_of_line(self.top.line);
        let list = self.sels.as_slice();
        // A selection's start sticks to the text after it, so text typed
        // just before the selection does not join it.
        let mut offs: Vec<(u64, bool)> = list
            .iter()
            .flat_map(|s| {
                let sel = !s.is_empty();
                [
                    (s.anchor, sel && s.anchor < s.head),
                    (s.head, sel && s.head < s.anchor),
                ]
            })
            .collect();
        offs.extend(top_off.map(|o| (o, false)));
        let mapped = doc.map_offsets_since(since, &mut offs);
        let len = doc.byte_len();
        let snap = |o: u64| doc.floor_char_boundary(o.min(len));
        let sels: Vec<Sel> = (0..list.len())
            .map(|i| Sel::new(snap(offs[2 * i].0), snap(offs[2 * i + 1].0)))
            .collect();
        self.sels = Selections::from_vec(sels, self.sels.primary_index());
        self.boxsel = None;
        self.occ = None;
        self.col_cache = None;
        let new_top = top_off
            .filter(|_| mapped)
            .and_then(|_| offs.last().map(|o| o.0))
            .and_then(|o| doc.line_of_offset(o));
        if let Some(line) = new_top.filter(|l| *l != self.top.line) {
            self.top = RowPos {
                line,
                seg: 0,
                sub: 0,
            };
        }
    }

    /// Top line and horizontal scroll (synchronised scrolling).
    pub fn scroll_pos(&self) -> (u64, f32) {
        (self.top.line, self.scroll_x)
    }

    /// Moves the view to `line` (first row) and horizontal scroll `x`.
    pub fn set_scroll_pos(&mut self, line: u64, x: f32) {
        if self.top.line != line {
            self.top = RowPos {
                line,
                seg: 0,
                sub: 0,
            };
            self.top_px = 0.0;
        }
        self.scroll_x = x.max(0.0);
    }

    /// Caret (head) of the primary selection.
    pub fn caret(&self) -> u64 {
        self.sels.primary().head
    }

    /// Anchor of the primary selection.
    pub fn anchor(&self) -> u64 {
        self.sels.primary().anchor
    }

    #[cfg_attr(not(all(windows, feature = "emeditor-plugins")), allow(dead_code))] // plug-in host only
    /// Geometry of the last frame drawn.
    pub fn geometry(&self) -> Option<ViewGeometry> {
        self.geometry
    }

    #[cfg_attr(not(all(windows, feature = "emeditor-plugins")), allow(dead_code))] // plug-in host only
    /// Scrolls so `line` is the first visible line (caret unchanged).
    pub fn scroll_to_line(&mut self, line: u64) {
        self.top = RowPos {
            line,
            seg: 0,
            sub: 0,
        };
        self.top_px = 0.0;
    }

    /// The primary selection.
    pub fn selection(&self) -> Range<u64> {
        self.sels.primary().range()
    }

    /// Back to one selection with `s` (find, go to line, JSON jumps...).
    fn set_single(&mut self, s: Sel) {
        self.sels = Selections::single(s);
        self.boxsel = None;
        self.occ = None;
        self.occ_whole_word = false;
    }

    /// Moves the caret (and the anchor unless `extend`) and scrolls to it.
    /// Other selections are dropped.
    pub fn set_caret(&mut self, doc: &mut Document, off: u64, extend: bool) {
        let off = off.min(doc.byte_len());
        let anchor = if extend { self.anchor() } else { off };
        self.set_single(Sel::new(anchor, off));
        self.reveal = true;
        doc.break_undo_coalescing();
    }

    /// Selects `r` with the caret at its end and scrolls to it (one
    /// selection).
    pub fn select(&mut self, doc: &mut Document, r: Range<u64>) {
        let len = doc.byte_len();
        self.set_single(Sel::new(r.start.min(len), r.end.min(len)));
        self.reveal = true;
        doc.break_undo_coalescing();
    }

    /// Re-validates positions after the document was replaced (reload).
    pub fn reset(&mut self, doc: &Document) {
        let c = self.caret().min(doc.byte_len());
        self.set_single(Sel::caret(c));
        self.col_cache = None;
        self.reveal = true;
    }

    /// Caret line (0-based) and column (chars, 0-based), when indexed.
    pub fn line_col(&mut self, doc: &Document) -> Option<(u64, u64)> {
        let caret0 = self.caret();
        let line = doc.line_of_offset(caret0)?;
        let start = doc.offset_of_line(line)?;
        let caret = caret0.max(start);
        let col = match self.col_cache {
            Some(c) if c.version == doc.version() && c.line_start == start => {
                if caret >= c.off {
                    c.col + count_chars(doc, c.off..caret)
                } else if c.off - caret < caret - start {
                    c.col - count_chars(doc, caret..c.off)
                } else {
                    count_chars(doc, start..caret)
                }
            }
            _ => count_chars(doc, start..caret),
        };
        self.col_cache = Some(ColCache {
            version: doc.version(),
            line_start: start,
            off: caret,
            col,
        });
        Some((line, col))
    }

    /// Top visible row (line, display segment) and rows per page, for
    /// highlighting only the visible part of the document.
    #[allow(dead_code)] // API (other views)
    pub fn view_top(&self) -> (u64, u64, usize) {
        (self.top.line, self.top.seg, self.page_rows)
    }

    /// Restores a saved view (session restore): one selection
    /// `anchor..caret` (clamped to the document and to character
    /// boundaries) and `top_line` as the first visible line.
    pub fn restore_view(&mut self, doc: &mut Document, anchor: u64, caret: u64, top_line: u64) {
        let snap = |o: u64| doc.floor_char_boundary(o);
        let (a, c) = (snap(anchor), snap(caret));
        self.set_single(Sel::new(a, c));
        let lines = doc.line_count();
        self.top = RowPos {
            line: top_line.min(lines.known.saturating_sub(1)),
            seg: 0,
            sub: 0,
        };
        self.top_px = 0.0;
        self.reveal = false;
        self.col_cache = None;
        doc.break_undo_coalescing();
    }

    /// Makes the document read-only (`Some(reason)`) or editable again.
    pub fn set_read_only(&mut self, reason: Option<&str>) {
        if self.locked.as_deref() != reason {
            self.locked = reason.map(str::to_owned);
        }
    }

    /// True (and reports why) when edits are blocked.
    fn blocked(&self, out: &mut EditorOutput) -> bool {
        match &self.locked {
            Some(r) => {
                out.message = Some(r.clone());
                true
            }
            None => false,
        }
    }

    /// Total bytes selected (all selections).
    fn selected_bytes(&self) -> u64 {
        self.sels
            .as_slice()
            .iter()
            .map(|s| s.end() - s.start())
            .sum()
    }

    /// Copies (or cuts) the selection(s) to the clipboard without size
    /// checks. Several selections are joined with line breaks.
    pub fn copy_selection(
        &mut self,
        ctx: &egui::Context,
        doc: &mut Document,
        cut: bool,
    ) -> Option<String> {
        if self.selected_bytes() == 0 {
            return None;
        }
        if cut && self.locked.is_some() {
            return self.locked.clone();
        }
        if cut {
            let outside = self.sels.as_slice().iter().find_map(|s| {
                let r = s.start()..s.end();
                self.check_narrowed(doc, &r).err()
            });
            if let Some(m) = outside {
                return Some(m.into());
            }
        }
        if self.sels.len() == 1 {
            let s = self.selection();
            ctx.copy_text(doc.text(s).into_owned());
        } else {
            ctx.copy_text(self.joined_text(doc).unwrap_or_default());
        }
        if cut {
            // Through the checked path (narrowing, locks), like typing.
            let mut out = EditorOutput::default();
            self.edit_each(doc, &mut out, |_, s, _| (s.range(), String::new()));
            return out.message;
        }
        None
    }

    fn wrap_cols(text_w: f32, char_w: f32, wrap: bool, column: Option<u32>) -> Option<u32> {
        wrap.then(|| {
            column.unwrap_or_else(|| (((text_w - 2.0 * PAD) / char_w).floor() as u32).max(8))
        })
    }

    fn scroll_by_px(&mut self, doc: &Document, dy: f32, row_h: f32, lines: u64, wrap: Option<u32>) {
        if let Some(c) = &self.cmp {
            let total = c.map.total_rows().max(1);
            let mut top = c.top;
            self.top_px += dy;
            while self.top_px >= row_h {
                if top + 1 < total {
                    top += 1;
                    self.top_px -= row_h;
                } else {
                    self.top_px = 0.0;
                }
            }
            while self.top_px < 0.0 {
                if top > 0 {
                    top -= 1;
                    self.top_px += row_h;
                } else {
                    self.top_px = 0.0;
                }
            }
            self.cmp_set_top(doc, top);
            return;
        }
        let proj = &self.lines.proj;
        self.top_px += dy;
        while self.top_px >= row_h {
            match next_row(doc, proj, self.top, lines, wrap) {
                Some(p) => {
                    self.top = p;
                    self.top_px -= row_h;
                }
                None => {
                    self.top_px = 0.0;
                    break;
                }
            }
        }
        while self.top_px < 0.0 {
            match prev_row(doc, proj, self.top, wrap) {
                Some(p) => {
                    self.top = p;
                    self.top_px += row_h;
                }
                None => {
                    self.top_px = 0.0;
                    break;
                }
            }
        }
    }

    fn set_top_fraction(&mut self, doc: &Document, f: f64, total: u64, lines: u64) {
        if let Some(c) = &self.cmp {
            let rows = c.map.total_rows().max(1);
            let top = ((f.clamp(0.0, 1.0) * rows as f64) as u64).min(rows - 1);
            self.top_px = 0.0;
            self.cmp_set_top(doc, top);
            return;
        }
        // Fractions are of visible rows (hidden lines take no room).
        let proj = &self.lines.proj;
        let (row, within) = from_fraction(f, proj.visible_lines(total));
        let line = proj
            .line_of_row(row)
            .unwrap_or(lines)
            .min(lines.saturating_sub(1));
        let line = proj.nearest_visible(line);
        let seg = seg_from_within(within, seg_count(doc, line));
        self.top = RowPos { line, seg, sub: 0 };
        self.top_px = 0.0;
    }

    /// Scrolls so the primary caret row is visible; centres it after long
    /// jumps. Returns false while the caret's line is not indexed yet.
    fn reveal_caret(
        &mut self,
        doc: &Document,
        lines: u64,
        wrap: Option<u32>,
        char_w: f32,
        text_w: f32,
    ) -> bool {
        let caret = self.caret();
        let proj = &self.lines.proj;
        let Some(cr) = row_of_offset(doc, proj, caret, wrap) else {
            return false;
        };
        let page = self.page_rows.max(1) as i64;
        if let Some(c) = &self.cmp {
            let r = c.map.row_of_line(c.side, cr.line);
            let (top, page) = (c.top, page as u64);
            let new = if r < top || (r == top && self.top_px > 0.0) {
                if top - r > page {
                    r.saturating_sub(page / 2)
                } else {
                    r
                }
            } else if r >= top + page {
                if r - top > 2 * page {
                    r.saturating_sub(page / 2)
                } else {
                    r + 1 - page
                }
            } else {
                top
            };
            if new != top {
                self.top_px = 0.0;
            }
            self.cmp_set_top(doc, new);
        } else if cr < self.top || (cr == self.top && self.top_px > 0.0) {
            let near = step_rows(doc, proj, self.top, -page, lines, wrap) <= cr;
            self.top = if near {
                cr
            } else {
                step_rows(doc, proj, cr, -(page / 2), lines, wrap)
            };
            self.top_px = 0.0;
        } else {
            let mut p = self.top;
            let mut k = 0;
            while p != cr && k < 2 * page {
                match next_row(doc, proj, p, lines, wrap) {
                    Some(q) => p = q,
                    None => break,
                }
                k += 1;
            }
            if p != cr {
                self.top = step_rows(doc, proj, cr, -(page / 2), lines, wrap);
                self.top_px = 0.0;
            } else if k >= page {
                self.top = step_rows(doc, proj, cr, -(page - 1), lines, wrap);
                self.top_px = 0.0;
            }
        }
        if wrap.is_none() {
            if let Some(lay) = SegLayout::build(doc, cr.line, cr.seg, None) {
                let pad = self.sels.primary().pad;
                let x = (lay.x_in_row(cr.sub, caret) + pad) as f32 * char_w;
                let view = text_w - 2.0 * PAD;
                if x < self.scroll_x {
                    self.scroll_x = (x - 8.0 * char_w).max(0.0);
                } else if x > self.scroll_x + view - 2.0 * char_w {
                    self.scroll_x = x - view + 8.0 * char_w;
                }
            }
        }
        true
    }

    /// Compare mode: puts aligned row `top` at the top of the view.
    fn cmp_set_top(&mut self, doc: &Document, top: u64) {
        let Some(c) = &mut self.cmp else {
            return;
        };
        let lines = doc.line_count().known.max(1);
        let top = top.min(c.map.total_rows().saturating_sub(1));
        let (mut line, lead) = c.map.pos_of_row(c.side, top);
        let mut lead = lead as i64;
        if line >= lines {
            line = lines - 1;
            lead = c.map.row_of_line(c.side, line) as i64 - top as i64;
        }
        c.top = top;
        c.lead = lead;
        c.line = line;
        self.top = RowPos {
            line,
            seg: 0,
            sub: 0,
        };
    }

    /// Compare mode with word wrap: the aligned rows of this side that
    /// took more than one screen row last frame (the other side pads its
    /// lines and fillers to the same height).
    pub fn compare_heights(&self) -> &[(u64, u32)] {
        &self.cmp_heights
    }

    fn record_cmp_heights(&mut self, rows: &[VisRow], wrap: bool) {
        self.cmp_heights.clear();
        let Some(c) = self.cmp.as_ref().filter(|_| wrap) else {
            return;
        };
        let mut i = 0;
        while i < rows.len() {
            let line = rows[i].pos.line;
            let n = rows[i..].iter().take_while(|v| v.pos.line == line).count();
            if n > 1 {
                self.cmp_heights
                    .push((c.map.row_of_line(c.side, line), n as u32));
            }
            i += n;
        }
    }

    /// Compare mode: the aligned row at the top of the view.
    pub fn compare_top(&self) -> Option<u64> {
        self.cmp.as_ref().map(|c| c.top)
    }

    /// Horizontal scroll (compare panes share it).
    pub fn scroll_x(&self) -> f32 {
        self.scroll_x
    }

    /// Applies one edit per selection (`f` returns the range to replace and
    /// its text; an empty range and text is no edit) and leaves a caret
    /// after each inserted text. One selection edits the document directly
    /// (typing coalesces into one undo step); several are applied as one
    /// batch, a single undo step. Returns false if nothing was applied.
    fn edit_each(
        &mut self,
        doc: &mut Document,
        out: &mut EditorOutput,
        f: impl FnMut(&Document, &Sel, usize) -> (Range<u64>, String),
    ) -> bool {
        self.edit_each_as(doc, out, false, f)
    }

    /// [`edit_each`](Self::edit_each); with `typing`, batches at several
    /// carets coalesce into one undo step like typing at one caret.
    fn edit_each_as(
        &mut self,
        doc: &mut Document,
        out: &mut EditorOutput,
        typing: bool,
        mut f: impl FnMut(&Document, &Sel, usize) -> (Range<u64>, String),
    ) -> bool {
        if self.blocked(out) {
            return false;
        }
        let outside = |r: &Range<u64>| self.check_narrowed(doc, r).is_err();
        if self.sels.len() == 1 {
            let (r, t) = f(doc, self.sels.primary(), 0);
            if r.is_empty() && t.is_empty() {
                return false;
            }
            if outside(&r) {
                out.message = Some(NARROW_LOCKED.into());
                return false;
            }
            let res = if r.is_empty() {
                doc.insert(r.start, &t)
            } else if t.is_empty() {
                doc.delete(r.clone())
            } else {
                doc.replace(r.clone(), &t)
            };
            return match res {
                Ok(()) => {
                    self.set_single(Sel::caret(r.start + t.len() as u64));
                    self.reveal = true;
                    out.edited = true;
                    true
                }
                Err(e) => {
                    out.message = Some(edit_error_text(e));
                    false
                }
            };
        }
        let edits: Vec<(Range<u64>, String)> = self
            .sels
            .as_slice()
            .iter()
            .enumerate()
            .map(|(i, s)| f(doc, s, i))
            .collect();
        if edits.iter().all(|(r, t)| r.is_empty() && t.is_empty()) {
            return false;
        }
        if edits.iter().any(|(r, _)| outside(r)) {
            out.message = Some(NARROW_LOCKED.into());
            return false;
        }
        let (merged, map) = multisel::merge_edits(edits);
        let res = if typing {
            doc.apply_typing_edits(&merged)
        } else {
            doc.break_undo_coalescing();
            let r = doc.apply_edits(&merged);
            doc.break_undo_coalescing();
            r
        };
        if let Err(e) = res {
            out.message = Some(Self::batch_error(e));
            return false;
        }
        let ends = multisel::ends_after(&merged);
        let list = map.iter().map(|&j| Sel::caret(ends[j])).collect();
        let primary = self.sels.primary_index();
        self.sels = Selections::from_vec(list, primary);
        self.boxsel = None;
        self.reveal = true;
        out.edited = true;
        true
    }

    /// Replaces every selection (or inserts at every caret) with `text`.
    fn replace_selection(&mut self, doc: &mut Document, text: &str, out: &mut EditorOutput) {
        self.edit_each(doc, out, |_, s, _| (s.range(), padded(s, text)));
    }

    /// Typing `text` as the keyboard does (`Event::Text`), for the e2e
    /// drivers: egui gives no widget keyboard focus while the window is in
    /// the background, so a synthetic `Event::Text` can be dropped there.
    #[cfg(feature = "e2e")]
    pub fn e2e_type(&mut self, doc: &mut Document, text: &str, now: f64) -> EditorOutput {
        let mut out = EditorOutput::default();
        self.type_text(doc, text, now, &mut out);
        out
    }

    fn type_text(&mut self, doc: &mut Document, text: &str, now: f64, out: &mut EditorOutput) {
        if text.is_empty() || self.blocked(out) {
            return;
        }
        self.sel_mode = None;
        let composed = self.accent.take().map(|a| lineedit::compose(a, text));
        let text = composed.as_deref().unwrap_or(text);
        if now - self.last_typed > TYPING_PAUSE {
            doc.break_undo_coalescing();
        }
        let overwrite = self.overwrite;
        let n = text.chars().count();
        self.edit_each_as(doc, out, true, |doc, s, _| {
            let mut r = s.range();
            if overwrite && s.is_empty() && s.pad == 0 {
                if let Some(lr) = doc.line_of_offset(s.head).and_then(|l| doc.line_range(l)) {
                    for _ in 0..n {
                        if r.end < lr.end {
                            r.end = next_pos(doc, r.end);
                        }
                    }
                }
            }
            (r, padded(s, text))
        });
        self.last_typed = now;
    }

    /// Deletes, at every selection, the selection itself or (when empty) the
    /// range `f` gives for its caret.
    fn delete_each(
        &mut self,
        doc: &mut Document,
        out: &mut EditorOutput,
        f: impl Fn(&Document, u64) -> Range<u64>,
    ) {
        self.edit_each(doc, out, |doc, s, _| {
            let r = if s.is_empty() {
                f(doc, s.head)
            } else {
                s.range()
            };
            (r, String::new())
        });
    }

    /// Moves every caret to where `f` says (and its anchor unless `extend`).
    fn move_each(
        &mut self,
        doc: &mut Document,
        extend: bool,
        mut f: impl FnMut(&Document, &Sel) -> Option<(u64, Option<f32>)>,
    ) {
        let len = doc.byte_len();
        let proj = &self.lines.proj;
        for s in self.sels.iter_mut() {
            if let Some((h, px)) = f(doc, s) {
                let mut h = h.min(len);
                if !proj.is_identity() {
                    h = skip_hidden(doc, proj, h, h >= s.head);
                }
                s.head = h;
                if !extend {
                    s.anchor = s.head;
                }
                s.px = px;
                s.pad = 0;
            }
        }
        self.sels.normalize();
        self.boxsel = None;
        self.reveal = true;
        doc.break_undo_coalescing();
    }

    pub(crate) fn move_vertical(
        &mut self,
        doc: &mut Document,
        n: i64,
        extend: bool,
        lines: u64,
        wrap: Option<u32>,
    ) {
        let proj = std::mem::take(&mut self.lines.proj);
        self.move_each(doc, extend, |doc, s| {
            vertical_target(doc, &proj, s, n, lines, wrap).map(|(o, x)| (o, Some(x)))
        });
        self.lines.proj = proj;
    }

    pub(crate) fn home(&mut self, doc: &mut Document, extend: bool, wrap: Option<u32>) {
        let proj = std::mem::take(&mut self.lines.proj);
        self.move_each(doc, extend, |doc, s| {
            home_target(doc, &proj, s.head, wrap).map(|o| (o, None))
        });
        self.lines.proj = proj;
    }

    fn end(&mut self, doc: &mut Document, extend: bool, wrap: Option<u32>) {
        let proj = std::mem::take(&mut self.lines.proj);
        self.move_each(doc, extend, |doc, s| {
            end_target(doc, &proj, s.head, wrap).map(|o| (o, None))
        });
        self.lines.proj = proj;
    }

    fn handle_key(
        &mut self,
        ctx: &egui::Context,
        doc: &mut Document,
        key: Key,
        m: Modifiers,
        wrap: Option<u32>,
        out: &mut EditorOutput,
    ) {
        // Multi-selection shortcuts (Ctrl+D, Alt+F3, Ctrl+Alt+Up/Down,
        // Alt+Shift+arrows, Esc) are registry commands (feature_commands.rs)
        // dispatched before the editor sees the key, so they can be rebound.
        let lines = doc.line_count().known.max(1);
        // A selection mode on: the cursor keys extend the selection.
        let ext = m.shift || self.sel_mode.is_some();
        if self.sel_mode.is_some() && self.sel_mode_key(doc, key, out) {
            return;
        }
        if matches!(key, Key::Backspace | Key::Delete | Key::Enter | Key::Tab) {
            self.sel_mode = None;
            self.accent = None;
        }
        match key {
            Key::ArrowLeft => self.move_each(doc, ext, |doc, s| {
                Some(if !ext && !s.is_empty() {
                    (s.start(), None)
                } else if m.command {
                    (text::prev_word(doc, s.head), None)
                } else {
                    (prev_pos(doc, s.head), None)
                })
            }),
            Key::ArrowRight => self.move_each(doc, ext, |doc, s| {
                Some(if !ext && !s.is_empty() {
                    (s.end(), None)
                } else if m.command {
                    (text::next_word(doc, s.head), None)
                } else {
                    (next_pos(doc, s.head), None)
                })
            }),
            Key::ArrowUp if m.command => {
                self.top = step_rows(doc, &self.lines.proj, self.top, -1, lines, wrap)
            }
            Key::ArrowDown if m.command => {
                self.top = step_rows(doc, &self.lines.proj, self.top, 1, lines, wrap)
            }
            Key::ArrowUp => self.move_vertical(doc, -1, ext, lines, wrap),
            Key::ArrowDown => self.move_vertical(doc, 1, ext, lines, wrap),
            Key::PageUp | Key::PageDown => {
                let n = (self.page_rows.max(2) - 1) as i64;
                let n = if key == Key::PageUp { -n } else { n };
                if SMOOTH_SCROLL.load(Ordering::Relaxed) {
                    // The caret moves now; the view glides after it
                    // (show()), then makes sure the caret is visible.
                    self.move_vertical(doc, n, ext, lines, wrap);
                    self.reveal = false;
                    self.glide_rows += n;
                } else {
                    self.top = step_rows(doc, &self.lines.proj, self.top, n, lines, wrap);
                    self.move_vertical(doc, n, ext, lines, wrap);
                }
            }
            Key::Home if m.command => {
                let a = if ext { self.anchor() } else { 0 };
                self.set_single(Sel::new(a, 0));
                self.reveal = true;
                doc.break_undo_coalescing();
            }
            Key::End if m.command => {
                let len = doc.byte_len();
                let a = if ext { self.anchor() } else { len };
                self.set_single(Sel::new(a, len));
                self.reveal = true;
                doc.break_undo_coalescing();
            }
            Key::Home => self.home(doc, ext, wrap),
            Key::End => self.end(doc, ext, wrap),
            // Select all, undo, redo and the overwrite toggle are commands
            // (commands.rs / app_commands.rs), so they can be rebound.
            Key::Backspace => {
                let word = m.command;
                self.delete_each(doc, out, |doc, c| {
                    if word {
                        text::prev_word(doc, c)..c
                    } else {
                        prev_pos(doc, c)..c
                    }
                });
            }
            Key::Delete if m.shift && self.selected_bytes() > 0 => {
                // Shift+Delete = cut.
                self.copy_or_warn(ctx, doc, true, out);
            }
            Key::Delete => {
                let word = m.command;
                self.delete_each(doc, out, |doc, c| {
                    if word {
                        c..text::next_word(doc, c)
                    } else {
                        c..next_pos(doc, c)
                    }
                });
            }
            Key::Enter => {
                let nl = doc.newline();
                doc.break_undo_coalescing();
                self.edit_each(doc, out, |doc, s, _| {
                    let start = s.start();
                    let indent = doc
                        .line_of_offset(start)
                        .and_then(|l| doc.line_range(l))
                        .map(|r| {
                            let mut i = indentation(doc, &r);
                            i.truncate((start - r.start) as usize);
                            i
                        })
                        .unwrap_or_default();
                    (s.range(), format!("{nl}{indent}"))
                });
            }
            // Shift+Tab, and Tab on a selection of several lines, indent
            // or outdent the lines (the transformation commands).
            Key::Tab if !m.command && (m.shift || self.selects_lines(doc)) => {
                if !self.blocked(out) {
                    out.command = Some(if m.shift {
                        "edit.outdent"
                    } else {
                        "edit.indent"
                    });
                }
            }
            Key::Tab if !m.command => {
                let now = ctx.input(|i| i.time);
                if self.display.insert_spaces {
                    self.insert_soft_tab(doc, out);
                } else {
                    self.type_text(doc, "\t", now, out);
                }
            }
            Key::Insert if m.command => self.copy_or_warn(ctx, doc, false, out),
            _ => {}
        }
    }

    pub fn undo(&mut self, doc: &mut Document, out: &mut EditorOutput) {
        if self.blocked(out) {
            return;
        }
        let bulk = doc.undo_is_bulk();
        match doc.try_undo() {
            Ok(Some(r)) => {
                self.place_after_undo_redo(doc, r, bulk);
                out.edited = true;
            }
            Ok(None) => {}
            // The step changed text outside the narrowed region: refused by
            // the document, the history stays as it is.
            Err(EditError::OutsideEditable) => out.message = Some(UNDO_OUTSIDE.into()),
            Err(e) => out.message = Some(edit_error_text(e)),
        }
    }

    pub fn redo(&mut self, doc: &mut Document, out: &mut EditorOutput) {
        if self.blocked(out) {
            return;
        }
        let bulk = doc.redo_is_bulk();
        match doc.try_redo() {
            Ok(Some(r)) => {
                self.place_after_undo_redo(doc, r, bulk);
                out.edited = true;
            }
            Ok(None) => {}
            Err(EditError::OutsideEditable) => out.message = Some(REDO_OUTSIDE.into()),
            Err(e) => out.message = Some(edit_error_text(e)),
        }
    }

    /// Caret after undo/redo (one selection again): at the end of the
    /// affected range, or, for bulk steps ("Reemplazar todo", edits at many
    /// cursors), where the primary caret was (clamped to the document and
    /// to a character boundary) without scrolling.
    fn place_after_undo_redo(&mut self, doc: &Document, r: Range<u64>, bulk: bool) {
        if !bulk {
            self.set_single(Sel::caret(r.end));
            self.reveal = true;
            return;
        }
        let len = doc.byte_len();
        let c = doc.floor_char_boundary(self.caret().min(len));
        self.set_single(Sel::caret(c));
    }

    /// Copies or cuts the selection(s); very large selections are deferred
    /// to a confirmation through [`EditorOutput::big_copy`].
    pub fn copy_or_warn(
        &mut self,
        ctx: &egui::Context,
        doc: &mut Document,
        cut: bool,
        out: &mut EditorOutput,
    ) {
        let n = self.selected_bytes();
        if n == 0 {
            // Nothing selected: the caret's whole line (lineedit.rs).
            self.copy_lines(ctx, doc, cut, out);
            return;
        }
        if cut && self.blocked(out) {
            return;
        }
        if n > COPY_WARN_BYTES {
            out.big_copy = Some((n, cut));
            return;
        }
        if let Some(m) = self.copy_selection(ctx, doc, cut) {
            out.message = Some(m);
        } else if cut {
            out.edited = true;
        }
    }

    /// Tab with "insert spaces": spaces up to the next tab stop at every
    /// caret (replacing the selections).
    fn insert_soft_tab(&mut self, doc: &mut Document, out: &mut EditorOutput) {
        let tw = self.display.tab_width.max(1);
        self.edit_each(doc, out, |doc, s, _| {
            let off = s.start();
            // Columns count on the line itself, hidden or not.
            let col = row_of_offset(doc, &Projection::default(), off, None)
                .and_then(|p| {
                    SegLayout::build(doc, p.line, p.seg, None).map(|l| l.x_in_row(0, off))
                })
                .unwrap_or(0)
                + s.pad;
            (s.range(), " ".repeat((tw - col % tw) as usize))
        });
    }

    /// The bracket pair at the caret, skipping brackets inside strings and
    /// comments of the visible lines.
    pub fn bracket_pair(&self, doc: &Document) -> Option<(u64, u64)> {
        let hl = &self.display.hl;
        display::match_bracket(doc, self.caret(), &|o| hl.is_code(o))
    }

    /// "Ir al paréntesis pareja": moves the caret to the other bracket of
    /// the pair at the caret; with `select`, selects the pair and what is
    /// between. Returns an error message when there is no pair.
    pub fn goto_bracket(&mut self, doc: &mut Document, select: bool) -> Result<(), &'static str> {
        let Some((a, b)) = self.bracket_pair(doc) else {
            // XML/HTML: the other tag of the element.
            let lang = &crate::highlight::LANGUAGES[self.display.hl.language()];
            if matches!(lang.lexer, crate::highlight::Lexer::Markup) {
                if let Some(t) = crate::tags::match_tag(doc, self.caret(), lang.id == "html") {
                    if select {
                        self.select(doc, t.outer);
                    } else {
                        let c = self.caret();
                        let in_open = c < t.close_name.start.saturating_sub(2);
                        let target = if in_open {
                            t.close_name.start
                        } else {
                            t.open_name.start
                        };
                        self.set_caret(doc, target, false);
                    }
                    return Ok(());
                }
            }
            return Err(
                "No hay un paréntesis, corchete, llave o etiqueta con pareja junto al cursor",
            );
        };
        if select {
            self.select(doc, a..b + 1);
        } else {
            let c = self.caret();
            let target = if c == a || c == a + 1 { b } else { a };
            self.set_caret(doc, target, false);
        }
        Ok(())
    }

    /// Pastes `text` (line endings converted to the document's). With
    /// several selections and exactly as many lines in `text`, each
    /// selection gets one line.
    pub fn paste(&mut self, doc: &mut Document, text: &str, out: &mut EditorOutput) {
        self.sel_mode = None;
        self.accent = None;
        if self.paste_lines(doc, text, out) {
            return;
        }
        let t = normalize_newlines(text, doc.newline());
        doc.break_undo_coalescing();
        match multisel::distribute(&t, self.sels.len()) {
            Some(parts) => {
                self.edit_each(doc, out, |_, s, i| (s.range(), padded(s, parts[i])));
            }
            None => self.replace_selection(doc, &t, out),
        }
        doc.break_undo_coalescing();
    }

    /// Shows the editor in the remaining space of `ui`.
    pub fn show(&mut self, ui: &mut Ui, doc: &mut Document, cfg: &ViewConfig) -> EditorOutput {
        let mut out = EditorOutput::default();
        self.set_read_only(cfg.read_only);
        let ctx = ui.ctx().clone();
        let id = Self::pane_id(cfg.pane);
        let font = FontId::monospace(cfg.font_size);
        text::set_tab_width(cfg.display.tab_width);
        text::set_wrap_indent(cfg.display.wrap_indent);
        let (row_h, char_w) = ctx.fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, 'M')));
        let rect = ui.available_rect_before_wrap();
        ui.allocate_rect(rect, Sense::hover());

        self.lines.sync(doc);
        if let Some(m) = self.poll_fold_pass(doc) {
            out.message = Some(m);
        }
        if let Some(m) = self.lines.notice.take() {
            out.message = Some(m);
        }
        if self.lines.pass.is_some() || self.lines.filter.as_ref().is_some_and(|f| !f.done) {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        let lc = doc.line_count();
        let lines = lc.known.max(1);
        let total = if lc.complete {
            lc.known
        } else {
            lc.estimated.max(lc.known)
        }
        .max(1);
        // Gutter: bookmark column, line numbers (optional), fold column.
        let numbers_w = if cfg.display.line_numbers {
            (digits(total).max(3) as f32 + 2.0) * char_w
        } else {
            char_w.max(2.0 * PAD)
        };
        let gutter_w = numbers_w + overview::MARK_COLS * char_w;
        let show_hbar = !cfg.wrap;
        let hbar_h = if show_hbar { SCROLLBAR } else { 0.0 };
        let mini_w = if cfg.minimap {
            overview::MINIMAP_W
        } else {
            0.0
        };
        let ruler_h = if cfg.display.ruler {
            (row_h * 0.9).round()
        } else {
            0.0
        };
        let text_rect = Rect::from_min_max(
            pos2(rect.left() + gutter_w, rect.top() + ruler_h),
            pos2(rect.right() - SCROLLBAR - mini_w, rect.bottom() - hbar_h),
        );
        let gutter = Rect::from_min_max(
            pos2(rect.left(), text_rect.top()),
            pos2(text_rect.left(), text_rect.bottom()),
        );
        let minimap = Rect::from_min_max(
            pos2(text_rect.right(), rect.top()),
            pos2(text_rect.right() + mini_w, text_rect.bottom()),
        );
        let vbar = Rect::from_min_max(
            pos2(minimap.right(), rect.top()),
            pos2(rect.right(), text_rect.bottom()),
        );
        let hbar = Rect::from_min_max(
            pos2(text_rect.left(), text_rect.bottom()),
            pos2(text_rect.right(), rect.bottom()),
        );
        let wrap = Self::wrap_cols(text_rect.width(), char_w, cfg.wrap, cfg.display.wrap_column);
        if wrap.is_some() {
            self.scroll_x = 0.0;
        }
        match cfg.compare {
            Some(cv) => {
                let prev = self.cmp.take();
                let top = match &prev {
                    // The view was moved from outside (go to line...).
                    Some(p) if p.line != self.top.line => {
                        cv.map.row_of_line(cv.side, self.top.line)
                    }
                    Some(p) => cv.top_row.unwrap_or(p.top),
                    None => {
                        self.top_px = 0.0;
                        cv.top_row
                            .unwrap_or_else(|| cv.map.row_of_line(cv.side, self.top.line))
                    }
                };
                if let Some(x) = cv.scroll_x {
                    self.scroll_x = x;
                }
                self.cmp = Some(CmpState {
                    map: cv.map.clone(),
                    side: cv.side,
                    top,
                    lead: 0,
                    line: self.top.line,
                    other: if wrap.is_some() {
                        cv.other_heights.clone()
                    } else {
                        Vec::new()
                    },
                });
                self.cmp_set_top(doc, top);
            }
            None => {
                self.cmp = None;
                self.cmp_heights.clear();
            }
        }
        self.geometry = Some(ViewGeometry {
            view: rect,
            text: text_rect,
            row_h,
            char_w,
            top_line: self.top.line,
            top_px: self.top_px,
            scroll_x: self.scroll_x,
            pad: PAD,
            wrap: wrap.is_some(),
        });
        self.page_rows = ((text_rect.height() / row_h).floor() as usize).max(1);
        if let Some(top) = self.compare_top() {
            self.cmp_set_top(doc, top);
        } else {
            self.top = clamp_row(doc, &self.lines.proj, self.top, lines, wrap);
        }
        self.sels.clamp(doc.byte_len());
        if wrap.is_some() && self.boxsel.is_some() {
            self.boxsel = None;
        }
        self.wrap_on = wrap.is_some();
        self.wrap_cols = wrap;
        if wrap.is_some() && self.sel_mode == Some(selnav::SelMode::Box) {
            self.sel_mode = None;
        }
        self.poll_occurrences(&ctx, doc, &mut out);
        #[cfg(feature = "e2e")]
        multisel_e2e::step(self, &ctx, doc, &mut out);

        let resp = ui.interact(text_rect.union(gutter), id, Sense::click_and_drag());
        if cfg.passive {
            out.activated = cfg.interactive && (resp.drag_started() || resp.clicked());
        } else if cfg.request_focus || resp.drag_started() || resp.clicked() {
            resp.request_focus();
        }
        let focused = resp.has_focus() && cfg.interactive && !cfg.passive;
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    id,
                    EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        // Esc collapses several selections.
                        escape: self.has_multi(),
                    },
                )
            });
        }
        if resp.hovered()
            && ui
                .input(|i| i.pointer.hover_pos())
                .is_some_and(|p| text_rect.contains(p))
        {
            ctx.set_cursor_icon(CursorIcon::Text);
        }

        // Wheel scrolling and Ctrl+wheel zoom.
        if ui.rect_contains_pointer(rect) {
            let smooth = SMOOTH_SCROLL.load(Ordering::Relaxed);
            let page_h = text_rect.height();
            let (zoom, delta) = ui.input(|i| {
                if smooth {
                    return (i.zoom_delta(), i.smooth_scroll_delta);
                }
                // Raw wheel events: 3 rows per notch, no easing.
                let mut d = egui::Vec2::ZERO;
                for e in &i.events {
                    if let egui::Event::MouseWheel {
                        unit,
                        delta,
                        modifiers,
                        ..
                    } = e
                    {
                        if modifiers.command || modifiers.ctrl {
                            continue;
                        }
                        d += match unit {
                            egui::MouseWheelUnit::Point => *delta,
                            egui::MouseWheelUnit::Line => *delta * row_h * 3.0,
                            egui::MouseWheelUnit::Page => *delta * page_h,
                        };
                    }
                }
                (i.zoom_delta(), d)
            });
            if zoom != 1.0 {
                out.zoom = Some(zoom);
            } else {
                if delta.y != 0.0 {
                    self.scroll_by_px(doc, -delta.y, row_h, lines, wrap);
                }
                if delta.x != 0.0 && wrap.is_none() {
                    self.scroll_x -= delta.x;
                }
            }
        }

        // Vertical scrollbar (in visible rows: hidden lines take no room).
        let vresp = ui.interact(vbar, id.with("vbar"), Sense::click_and_drag());
        let segs = seg_count(doc, self.top.line);
        let vis_total = self.lines.proj.visible_lines(total);
        let top_row = self.lines.proj.row_of_line(self.top.line);
        let mut total_rows = vis_total as f64 + (segs - 1) as f64;
        let mut frac = to_fraction(top_row, self.top.seg, segs, vis_total);
        if let Some(c) = &self.cmp {
            total_rows = c.map.total_rows().max(1) as f64;
            frac = c.top as f64 / total_rows;
        }
        let (toff, tlen) = scroll::thumb(vbar.height(), frac, self.page_rows as f64, total_rows);
        if vresp.is_pointer_button_down_on() {
            if let Some(p) = vresp.interact_pointer_pos() {
                let grab = *self.vbar_grab.get_or_insert_with(|| {
                    let t0 = vbar.top() + toff;
                    if (t0..=t0 + tlen).contains(&p.y) {
                        p.y - t0
                    } else {
                        tlen / 2.0
                    }
                });
                let f = scroll::fraction_for_thumb(vbar.height(), tlen, p.y - grab - vbar.top());
                self.set_top_fraction(doc, f, total, lines);
            }
        } else {
            self.vbar_grab = None;
        }

        // Horizontal scrollbar.
        let content_w = (self.max_cols as f32 + 8.0) * char_w;
        let view_w = text_rect.width() - 2.0 * PAD;
        let max_sx = (content_w - view_w).max(0.0);
        let mut hthumb = None;
        if show_hbar && max_sx > 0.0 {
            let hresp = ui.interact(hbar, id.with("hbar"), Sense::click_and_drag());
            let (hoff, hlen) = scroll::thumb(
                hbar.width(),
                (self.scroll_x / max_sx) as f64,
                view_w as f64,
                content_w as f64,
            );
            if hresp.is_pointer_button_down_on() {
                if let Some(p) = hresp.interact_pointer_pos() {
                    let grab = *self.hbar_grab.get_or_insert_with(|| {
                        let t0 = hbar.left() + hoff;
                        if (t0..=t0 + hlen).contains(&p.x) {
                            p.x - t0
                        } else {
                            hlen / 2.0
                        }
                    });
                    let f =
                        scroll::fraction_for_thumb(hbar.width(), hlen, p.x - grab - hbar.left());
                    self.scroll_x = f as f32 * max_sx;
                }
            } else {
                self.hbar_grab = None;
            }
            hthumb = Some((
                hoff,
                hlen,
                hresp.hovered() || hresp.is_pointer_button_down_on(),
            ));
        }

        // Minimap: click or drag scrolls there.
        if cfg.minimap && cfg.interactive {
            let mresp = ui.interact(minimap, id.with("minimap"), Sense::click_and_drag());
            if let Some(p) = mresp
                .interact_pointer_pos()
                .filter(|_| mresp.is_pointer_button_down_on())
            {
                self.minimap_scroll(doc, p.y, minimap, total, lines);
            }
        }

        // Mouse: place caret, drag selection, double/triple click.
        let (rows, layouts) = self.visible_rows(doc, text_rect, row_h, lines, wrap);
        // Ctrl over a link or a file reference: Ctrl+click opens it.
        if cfg.interactive && resp.hovered() && ui.input(|i| i.modifiers.command) {
            if let Some(p) = ui
                .input(|i| i.pointer.hover_pos())
                .filter(|p| text_rect.contains(*p))
            {
                let off = self.hit(doc, &rows, &layouts, p, text_rect, row_h, char_w);
                if crate::links::link_at(doc, off).is_some() {
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
            }
        }
        if let Some(p) = resp.interact_pointer_pos().filter(|_| cfg.interactive) {
            let pressed = ui.input(|i| i.pointer.primary_pressed());
            let mods = ui.input(|i| i.modifiers);
            let shift = mods.shift;
            let gutter_hit = (pressed && resp.contains_pointer())
                .then(|| overview::gutter_column(gutter, p, char_w))
                .flatten();
            if let Some(col) = gutter_hit {
                self.mouse_mode = MouseMode::Gutter;
                if let Some(line) = rows
                    .iter()
                    .find(|v| p.y >= v.y && p.y < v.y + row_h && v.pos.seg == 0 && v.pos.sub == 0)
                    .map(|v| v.pos.line)
                {
                    match col {
                        overview::GutterCol::Bookmark => out.toggle_bookmark = Some(line),
                        overview::GutterCol::Fold => {
                            out.message = Some(self.toggle_fold_at_line(&ctx, doc, line));
                        }
                    }
                }
            } else if pressed && resp.contains_pointer() {
                self.sel_mode = None;
                let link = (mods.command && !shift && !mods.alt)
                    .then(|| self.hit(doc, &rows, &layouts, p, text_rect, row_h, char_w))
                    .and_then(|off| crate::links::link_at(doc, off));
                self.mouse_mode = if link.is_some() {
                    out.open_link = link;
                    MouseMode::Link
                } else if mods.alt && !mods.command {
                    if wrap.is_some() {
                        out.message = Some(multisel::NO_BOX_WITH_WRAP.into());
                        MouseMode::Normal
                    } else {
                        MouseMode::Box
                    }
                } else if mods.command && !shift {
                    MouseMode::Add
                } else {
                    MouseMode::Normal
                };
            }
            let add = self.mouse_mode == MouseMode::Add;
            if matches!(self.mouse_mode, MouseMode::Gutter | MouseMode::Link) {
                // Clicks on gutter marks never select.
            } else if resp.triple_clicked() {
                let off = self.hit(doc, &rows, &layouts, p, text_rect, row_h, char_w);
                if let Some(line) = doc.line_of_offset(off) {
                    let start = doc.offset_of_line(line).unwrap_or(off);
                    let end = doc
                        .offset_of_line(line + 1)
                        .unwrap_or_else(|| doc.byte_len());
                    self.select_by_mouse(doc, start..end, add);
                }
            } else if resp.double_clicked() {
                let off = self.hit(doc, &rows, &layouts, p, text_rect, row_h, char_w);
                let w = text::word_at(doc, off);
                self.select_by_mouse(doc, w, add);
            } else if (pressed && resp.contains_pointer()) || resp.dragged() {
                let first = pressed && resp.contains_pointer() && !resp.dragged();
                match self.mouse_mode {
                    MouseMode::Gutter | MouseMode::Link => {}
                    MouseMode::Box => {
                        let (line, col) = self.hit_column(&rows, p, text_rect, row_h, char_w);
                        let b = match self.boxsel.filter(|_| !first) {
                            Some(b) => BoxSel {
                                head_line: line,
                                head_col: col,
                                ..b
                            },
                            None => BoxSel {
                                anchor_line: line,
                                anchor_col: col,
                                head_line: line,
                                head_col: col,
                            },
                        };
                        if self.boxsel != Some(b) {
                            self.set_box(doc, b, &mut out);
                        }
                    }
                    MouseMode::Add => {
                        let off = self.hit(doc, &rows, &layouts, p, text_rect, row_h, char_w);
                        if first {
                            self.boxsel = None;
                            self.sels.push(Sel::caret(off));
                            doc.break_undo_coalescing();
                        } else if off != self.caret() {
                            let pr = self.sels.primary_mut();
                            pr.head = off;
                            pr.px = None;
                            self.sels.normalize();
                        }
                    }
                    MouseMode::Normal => {
                        let off = self.hit(doc, &rows, &layouts, p, text_rect, row_h, char_w);
                        let extend = resp.dragged() || shift;
                        if off != self.caret() || !extend || self.has_multi() {
                            let anchor = if extend { self.anchor() } else { off };
                            self.set_single(Sel::new(anchor, off));
                            doc.break_undo_coalescing();
                        }
                    }
                }
                if resp.dragged() {
                    let dy = if p.y < text_rect.top() {
                        p.y - text_rect.top()
                    } else if p.y > text_rect.bottom() {
                        p.y - text_rect.bottom()
                    } else {
                        0.0
                    };
                    if dy != 0.0 {
                        self.scroll_by_px(
                            doc,
                            dy.clamp(-row_h * 4.0, row_h * 4.0),
                            row_h,
                            lines,
                            wrap,
                        );
                        ctx.request_repaint();
                    }
                    if wrap.is_none() && (p.x < text_rect.left() || p.x > text_rect.right()) {
                        let dx = if p.x < text_rect.left() {
                            p.x - text_rect.left()
                        } else {
                            p.x - text_rect.right()
                        };
                        self.scroll_x = (self.scroll_x + dx).clamp(0.0, max_sx);
                        ctx.request_repaint();
                    }
                }
            }
        }

        if resp.secondary_clicked() && cfg.interactive {
            if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
                if text_rect.contains(p) {
                    out.right_click =
                        Some(self.hit(doc, &rows, &layouts, p, text_rect, row_h, char_w));
                }
            }
        }

        // Keyboard.
        if focused {
            let (events, now) = ui.input(|i| (i.events.clone(), i.time));
            for ev in events {
                match ev {
                    Event::Text(t) => {
                        self.preedit.clear();
                        self.type_text(doc, &t, now, &mut out);
                    }
                    Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => {
                        self.handle_key(&ctx, doc, key, modifiers, wrap, &mut out);
                    }
                    Event::Copy => self.copy_or_warn(&ctx, doc, false, &mut out),
                    Event::Cut => self.copy_or_warn(&ctx, doc, true, &mut out),
                    Event::Paste(t) => self.paste(doc, &t, &mut out),
                    Event::Ime(ImeEvent::Preedit { text, .. }) => self.preedit = text,
                    Event::Ime(ImeEvent::Commit(t)) => {
                        self.preedit.clear();
                        self.type_text(doc, &t, now, &mut out);
                    }
                    _ => {}
                }
            }
        }

        // Scroll the caret into view after keyboard moves / edits / jumps.
        let lc = doc.line_count();
        let lines = lc.known.max(1);
        self.lines.sync(doc);
        // Smooth page scrolling: a share of what is left each frame; any
        // other caret jump (reveal) ends it.
        self.glide_px += std::mem::take(&mut self.glide_rows) as f32 * row_h;
        if self.reveal {
            self.glide_px = 0.0;
        } else if self.glide_px != 0.0 {
            let step = if self.glide_px.abs() <= 1.0 {
                self.glide_px
            } else {
                let s = self.glide_px * GLIDE_STEP;
                s.signum() * s.abs().max(1.0)
            };
            self.scroll_by_px(doc, step, row_h, lines, wrap);
            self.glide_px -= step;
            if self.glide_px.abs() < 0.5 {
                self.glide_px = 0.0;
                self.reveal = true;
            } else {
                ctx.request_repaint();
            }
        }
        if self.reveal && self.caret_line_pending(doc) {
            // Its line is not filtered yet: neither moved nor scrolled to
            // until the filter reaches it (a partial projection would
            // leave the view at the caret instead of at the top).
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        } else if self.reveal {
            if let Some(m) = self.show_caret_line(doc) {
                out.message = Some(m);
            }
            if self.reveal_caret(doc, lines, wrap, char_w, text_rect.width()) {
                self.reveal = false;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
        if let Some(top) = self.compare_top() {
            self.cmp_set_top(doc, top);
        } else {
            self.top = clamp_row(doc, &self.lines.proj, self.top, lines, wrap);
        }

        let (rows, layouts) = self.visible_rows(doc, text_rect, row_h, lines, wrap);
        self.record_cmp_heights(&rows, wrap.is_some());
        let folds = self.fold_marks(doc, &rows);
        for v in &rows {
            self.max_cols = self.max_cols.max(layouts[v.lay].row_width(v.pos.sub));
        }
        if let (Some(f), Some(l)) = (rows.first(), rows.last()) {
            let a = layouts[f.lay].row_start(f.pos.sub);
            let lay = &layouts[l.lay];
            let b = if l.pos.sub + 1 == lay.row_count() {
                lay.end
            } else {
                lay.row_end(l.pos.sub)
            };
            out.visible = Some(a..b.max(a));
        }
        self.painted.gutter = gutter;
        self.painted.text = text_rect;
        self.painted.row_h = row_h;
        self.painted.char_w = char_w;
        self.painted.lines.clear();
        for v in &rows {
            match self.painted.lines.last_mut() {
                Some(l) if l.0 == v.pos.line => l.2 = v.y + row_h,
                _ => self.painted.lines.push((v.pos.line, v.y, v.y + row_h)),
            }
        }
        let content_w = (self.max_cols as f32 + 8.0) * char_w;
        let max_sx = (content_w - view_w).max(0.0);
        self.scroll_x = self.scroll_x.clamp(0.0, max_sx);
        let pointer = ui.input(|i| i.pointer.hover_pos());
        self.record_code_view(doc, &rows, &layouts, text_rect, row_h, char_w, pointer);
        // Highlighting and decorations of exactly the rows on screen.
        let segs: Vec<VisSeg> = layouts.iter().map(|l| (l.line, l.start..l.end)).collect();
        let caret = (self.sels.len() == 1 && self.sels.primary().is_empty()).then(|| self.caret());
        self.display.prepare(doc, &segs, caret, cfg.display);
        if ruler_h > 0.0 {
            let ruler = Rect::from_min_max(
                pos2(rect.left(), rect.top()),
                pos2(text_rect.right(), text_rect.top()),
            );
            let caret_x = self
                .caret_rect(&rows, &layouts, text_rect, row_h, char_w)
                .map(|r| r.left());
            display::paint_ruler(
                ui,
                ruler,
                text_rect.left() + PAD - self.scroll_x,
                text_rect.left(),
                char_w,
                cfg.font_size,
                caret_x,
            );
        }
        self.paint(
            ui,
            doc,
            cfg,
            &rows,
            &layouts,
            Geometry {
                text: text_rect,
                gutter,
                row_h,
                char_w,
                font: &font,
            },
            &folds,
        );

        // Scrollbars.
        let painter = ui.painter_at(rect);
        let vis = ui.visuals();
        let track = vis.extreme_bg_color;
        // Corner under the gutter, left of the horizontal scrollbar.
        painter.rect_filled(
            Rect::from_min_max(
                pos2(rect.left(), text_rect.bottom()),
                pos2(text_rect.left(), rect.bottom()),
            ),
            0.0,
            vis.panel_fill,
        );
        painter.rect_filled(vbar, 0.0, track);
        let active = vresp.hovered() || vresp.is_pointer_button_down_on();
        let thumb_col = if active {
            vis.widgets.hovered.bg_fill
        } else {
            vis.widgets.inactive.bg_fill
        };
        let segs = seg_count(doc, self.top.line);
        let vis_total = self.lines.proj.visible_lines(total);
        let frac = to_fraction(
            self.lines.proj.row_of_line(self.top.line),
            self.top.seg,
            segs,
            vis_total,
        );
        let (frac, total_rows) = match &self.cmp {
            Some(c) => {
                let t = c.map.total_rows().max(1) as f64;
                (c.top as f64 / t, t)
            }
            None => (frac, vis_total as f64 + (segs - 1) as f64),
        };
        let (toff, tlen) = scroll::thumb(vbar.height(), frac, self.page_rows as f64, total_rows);
        if let Some(cv) = cfg.compare {
            paint_compare_overview(ui, cv, vbar);
        } else if cfg.scroll_marks {
            self.paint_scroll_marks(ui, doc, cfg, vbar, total);
        }
        if cfg.minimap {
            self.paint_minimap(ui, doc, cfg, minimap, total, lines);
        }
        painter.rect_filled(
            Rect::from_min_size(
                pos2(vbar.left() + 2.0, vbar.top() + toff),
                vec2(vbar.width() - 4.0, tlen),
            ),
            4.0,
            thumb_col,
        );
        if show_hbar {
            painter.rect_filled(hbar, 0.0, track);
            painter.rect_filled(
                Rect::from_min_max(pos2(vbar.left(), hbar.top()), rect.max),
                0.0,
                track,
            );
            if let Some((_, hlen, act)) = hthumb {
                let max_sx = max_sx.max(1.0);
                let hoff = (hbar.width() - hlen) * (self.scroll_x / max_sx).clamp(0.0, 1.0);
                let col = if act {
                    vis.widgets.hovered.bg_fill
                } else {
                    vis.widgets.inactive.bg_fill
                };
                painter.rect_filled(
                    Rect::from_min_size(
                        pos2(hbar.left() + hoff, hbar.top() + 2.0),
                        vec2(hlen, hbar.height() - 4.0),
                    ),
                    4.0,
                    col,
                );
            }
        }

        // IME candidate window position.
        if focused {
            if let Some(cr) = self.caret_rect(&rows, &layouts, text_rect, row_h, char_w) {
                ui.output_mut(|o| {
                    o.ime = Some(egui::output::IMEOutput {
                        purpose: egui::IMEPurpose::Normal,
                        rect: text_rect,
                        cursor_rect: cr,
                        should_interrupt_composition: false,
                    })
                });
            }
        }
        out
    }

    /// Double/triple click: selects `r` (Ctrl held: as the primary of
    /// several selections).
    fn select_by_mouse(&mut self, doc: &mut Document, r: Range<u64>, add: bool) {
        if add {
            *self.sels.primary_mut() = Sel::new(r.start, r.end);
            self.sels.normalize();
            doc.break_undo_coalescing();
        } else {
            self.select(doc, r);
        }
    }

    /// Line and visual column under the pointer (column selection).
    fn hit_column(
        &self,
        rows: &[VisRow],
        p: egui::Pos2,
        text: Rect,
        row_h: f32,
        char_w: f32,
    ) -> (u64, u32) {
        let Some(first) = rows.first() else {
            return (self.top.line, 0);
        };
        let _ = first;
        let idx = row_at(rows, p.y, row_h);
        let v = &rows[idx];
        let x = (p.x - text.left() - PAD + self.scroll_x) / char_w;
        (v.pos.line, x.round().max(0.0) as u32)
    }

    /// Rows that fit in the text area, starting at the scroll position.
    fn visible_rows(
        &self,
        doc: &Document,
        text: Rect,
        row_h: f32,
        lines: u64,
        wrap: Option<u32>,
    ) -> (Vec<VisRow>, Vec<SegLayout>) {
        let mut rows = Vec::new();
        let mut layouts: Vec<SegLayout> = Vec::new();
        let mut p = self.top;
        let mut y = text.top() - self.top_px;
        let cmp = self.cmp.as_ref();
        let limit = (text.height() / row_h).ceil() as u64 + 2;
        if let Some(c) = cmp {
            let lead = if c.lead > 0 {
                c.filler_rows(c.top..c.top + c.lead as u64, limit) as i64
            } else {
                c.lead
            };
            y += lead as f32 * row_h;
        }
        // Screen rows of the current line so far (compare with wrap).
        let mut line_rows = 0u32;
        if cmp.is_none() && !self.lines.proj.is_visible(p.line) {
            // Nothing to show (a filter with no matching line yet).
            return (rows, layouts);
        }
        while y < text.bottom() {
            if layouts
                .last()
                .is_none_or(|l| l.line != p.line || l.seg != p.seg)
            {
                match SegLayout::build(doc, p.line, p.seg, wrap) {
                    Some(l) => layouts.push(l),
                    None => break,
                }
            }
            let li = layouts.len() - 1;
            let lay = &layouts[li];
            if p.sub >= lay.row_count() {
                break;
            }
            rows.push(VisRow { pos: p, lay: li, y });
            y += row_h;
            line_rows += 1;
            p = if p.sub + 1 < lay.row_count() {
                RowPos {
                    sub: p.sub + 1,
                    ..p
                }
            } else if !lay.last_seg {
                RowPos {
                    line: p.line,
                    seg: p.seg + 1,
                    sub: 0,
                }
            } else if let Some(c) = cmp {
                // As tall as the other side's facing line, then the
                // fillers before the next line (as tall as theirs).
                let own = c.map.row_of_line(c.side, p.line);
                y += c.other_rows(own).saturating_sub(line_rows) as f32 * row_h;
                line_rows = 0;
                let line = p.line + 1;
                if line >= lines {
                    break;
                }
                let next = c.map.row_of_line(c.side, line);
                let n = c.map.fillers_before(c.side, line);
                y += c.filler_rows(next.saturating_sub(n)..next, limit) as f32 * row_h;
                RowPos {
                    line,
                    seg: 0,
                    sub: 0,
                }
            } else if let Some(line) = self
                .lines
                .proj
                .next_visible(p.line + 1)
                .filter(|&l| l < lines)
            {
                RowPos {
                    line,
                    seg: 0,
                    sub: 0,
                }
            } else {
                break;
            };
        }
        (rows, layouts)
    }

    #[allow(clippy::too_many_arguments)]
    fn hit(
        &self,
        doc: &Document,
        rows: &[VisRow],
        layouts: &[SegLayout],
        p: egui::Pos2,
        text: Rect,
        row_h: f32,
        char_w: f32,
    ) -> u64 {
        let Some(first) = rows.first() else {
            return doc.byte_len();
        };
        let _ = first;
        let idx = row_at(rows, p.y, row_h);
        let v = &rows[idx];
        let x = (p.x - text.left() - PAD + self.scroll_x) / char_w;
        layouts[v.lay].offset_at_x(v.pos.sub, x.max(0.0))
    }

    fn caret_rect(
        &self,
        rows: &[VisRow],
        layouts: &[SegLayout],
        text: Rect,
        row_h: f32,
        char_w: f32,
    ) -> Option<Rect> {
        let caret = self.caret();
        let cr = row_in(layouts, caret)?;
        let v = rows.iter().find(|v| v.pos == cr)?;
        let x = layouts[v.lay].x_in_row(v.pos.sub, caret) as f32 * char_w + text.left() + PAD
            - self.scroll_x;
        Some(Rect::from_min_size(pos2(x, v.y), vec2(2.0, row_h)))
    }

    #[allow(clippy::too_many_arguments)]
    fn paint(
        &self,
        ui: &Ui,
        doc: &Document,
        cfg: &ViewConfig,
        rows: &[VisRow],
        layouts: &[SegLayout],
        g: Geometry,
        folds: &[overview::FoldMark],
    ) {
        let vis = ui.visuals();
        let dark = vis.dark_mode;
        let o = cfg.display;
        let deco = display::Decor::new(vis, &o.colors);
        let painter = ui.painter_at(g.text.union(g.gutter));
        let text_p = painter.with_clip_rect(g.text);
        painter.rect_filled(g.text, 0.0, deco.background);
        painter.rect_filled(g.gutter, 0.0, vis.panel_fill);
        painter.vline(
            g.gutter.right() - 0.5,
            g.gutter.y_range(),
            Stroke::new(1.0, vis.widgets.noninteractive.bg_stroke.color),
        );

        let cmp_cols = CompareColors::new(dark);
        if let Some(cv) = cfg.compare {
            paint_fillers(
                &text_p,
                cv,
                doc,
                rows,
                g.text,
                g.row_h,
                self.top_px,
                &cmp_cols,
            );
        }
        let fg = deco.text;
        let dim = vis.weak_text_color();
        let sel_col = deco.selection;
        let match_col = if dark {
            Color32::from_rgba_unmultiplied(255, 170, 0, 70)
        } else {
            Color32::from_rgba_unmultiplied(255, 190, 0, 110)
        };
        let line_col = deco.current_line;
        let invalid_col = if dark {
            Color32::from_rgb(230, 110, 110)
        } else {
            Color32::from_rgb(190, 40, 40)
        };
        let primary = *self.sels.primary();
        let sels = self.sels.as_slice();
        let single_caret = sels.len() == 1 && primary.is_empty();
        let caret_line = doc.line_of_offset(primary.head);
        let caret_row = row_in(layouts, primary.head);
        let other_caret = if dark {
            vis.text_cursor.stroke.color.gamma_multiply(0.75)
        } else {
            vis.text_cursor.stroke.color.gamma_multiply(0.8)
        };
        let x_base = g.text.left() + PAD - self.scroll_x;
        let cols_visible = (g.text.width() / g.char_w).ceil() as u32 + 2;
        let first_col = (self.scroll_x / g.char_w).floor().max(0.0) as u32;
        // Column guides (behind the text).
        for &c in o.column_guides {
            let x = (x_base + c as f32 * g.char_w).round() + 0.5;
            if x > g.text.left() && x < g.text.right() {
                text_p.vline(x, g.text.y_range(), Stroke::new(1.0, deco.guide));
            }
        }
        // Indentation of the last non-blank line (guides of blank lines).
        let mut indent_level = 0u32;
        let tab = o.tab_width.max(1);
        let syntax = o.syntax;

        for v in rows {
            let lay = &layouts[v.lay];
            let span = lay.rows[v.pos.sub as usize];
            let last_row = v.pos.sub + 1 == lay.row_count();
            let rs = lay.row_start(v.pos.sub);
            let re = if last_row {
                lay.end
            } else {
                lay.offset_of_cell(span.last)
            };
            let y = v.y;
            let row_rect =
                Rect::from_min_max(pos2(g.text.left(), y), pos2(g.text.right(), y + g.row_h));
            let col_x = |off: u64| x_base + lay.x_in_row(v.pos.sub, off) as f32 * g.char_w;

            if let Some(cv) = cfg.compare {
                if let Some(col) = cv.line_color(v.pos.line, &cmp_cols) {
                    text_p.rect_filled(row_rect, 0.0, col);
                    if cv.current.is_some() && cv.line_kind(v.pos.line).map(|k| k.1) == cv.current {
                        painter.rect_filled(
                            Rect::from_min_max(
                                pos2(g.gutter.right() - 3.0, y),
                                pos2(g.gutter.right(), y + g.row_h),
                            ),
                            0.0,
                            cmp_cols.current,
                        );
                    }
                }
                let mut i = cv.chars.partition_point(|m| m.end <= rs);
                while let Some(m) = cv.chars.get(i) {
                    if m.start >= re {
                        break;
                    }
                    let (a, b) = (col_x(m.start.max(rs)), col_x(m.end.min(re)));
                    text_p.rect_filled(
                        Rect::from_min_max(pos2(a, y), pos2(b.max(a + 2.0), y + g.row_h)),
                        1.0,
                        cmp_cols.chars,
                    );
                    i += 1;
                }
            }
            if o.current_line && single_caret && caret_line == Some(v.pos.line) {
                text_p.rect_filled(row_rect, 0.0, line_col);
            }
            // Indent guides at every tab stop inside the leading whitespace.
            if v.pos.seg == 0 && v.pos.sub == 0 {
                if let Some(l) = display::leading_columns(lay) {
                    indent_level = l;
                }
            }
            if o.indent_guides && v.pos.seg == 0 {
                let mut c = 0;
                while c < indent_level {
                    let x = (x_base + c as f32 * g.char_w).round() + 0.5;
                    if x > g.text.left() {
                        text_p.vline(x, y..=y + g.row_h, Stroke::new(1.0, deco.indent));
                    }
                    c += tab;
                }
            }
            // Occurrences of the word under the caret.
            let words = &self.display.words;
            let mut wi = words.partition_point(|w| w.end <= rs);
            while let Some(w) = words.get(wi) {
                if w.start >= re {
                    break;
                }
                let (a, b) = (col_x(w.start.max(rs)), col_x(w.end.min(re)));
                text_p.rect_filled(
                    Rect::from_min_max(pos2(a, y), pos2(b, y + g.row_h)),
                    2.0,
                    deco.word,
                );
                wi += 1;
            }
            // Matching XML/HTML tag names.
            if let Some(t) = &self.display.tags {
                for r in [&t.open_name, &t.close_name] {
                    if r.start < re && r.end > rs {
                        let (a, b) = (col_x(r.start.max(rs)), col_x(r.end.min(re)));
                        let rect = Rect::from_min_max(pos2(a, y), pos2(b, y + g.row_h));
                        text_p.rect_filled(rect, 2.0, deco.bracket_fill);
                        text_p.hline(a..=b, y + g.row_h - 1.0, Stroke::new(1.0, deco.bracket));
                    }
                }
            }
            // Matching brackets.
            if let Some((a, b)) = self.display.brackets {
                for off in [a, b] {
                    if off >= rs && off < re {
                        let x = col_x(off);
                        let r = Rect::from_min_size(pos2(x, y), vec2(g.char_w, g.row_h));
                        text_p.rect_filled(r, 2.0, deco.bracket_fill);
                        text_p.rect_stroke(
                            r,
                            2.0,
                            Stroke::new(1.0, deco.bracket),
                            egui::StrokeKind::Inside,
                        );
                    }
                }
            }
            // Find matches.
            let mut i = cfg.matches.partition_point(|m| m.end <= rs);
            while let Some(m) = cfg.matches.get(i) {
                if m.start >= re && !(m.start == re && m.is_empty()) {
                    break;
                }
                let (a, b) = (col_x(m.start.max(rs)), col_x(m.end.min(re)));
                text_p.rect_filled(
                    Rect::from_min_max(pos2(a, y), pos2(b.max(a + 2.0), y + g.row_h)),
                    2.0,
                    match_col,
                );
                i += 1;
            }
            // Word markers and incremental search highlights.
            let mut i = cfg.marks.partition_point(|m| m.0.end <= rs);
            while let Some((m, col)) = cfg.marks.get(i) {
                if m.start >= re {
                    break;
                }
                let (a, b) = (col_x(m.start.max(rs)), col_x(m.end.min(re)));
                text_p.rect_filled(
                    Rect::from_min_max(pos2(a, y), pos2(b.max(a + 2.0), y + g.row_h)),
                    2.0,
                    *col,
                );
                i += 1;
            }
            // Wavy underline of spelling errors.
            let mut i = cfg.squiggles.partition_point(|m| m.end <= rs);
            while let Some(m) = cfg.squiggles.get(i) {
                if m.start >= re {
                    break;
                }
                let (a, b) = (col_x(m.start.max(rs)), col_x(m.end.min(re)));
                let y0 = y + g.row_h - 2.0;
                let mut pts = Vec::new();
                let mut x = a;
                let mut up = false;
                while x < b {
                    pts.push(pos2(x, if up { y0 - 1.5 } else { y0 }));
                    x += 2.0;
                    up = !up;
                }
                pts.push(pos2(b, if up { y0 - 1.5 } else { y0 }));
                if pts.len() >= 2 {
                    text_p.add(egui::Shape::line(
                        pts,
                        Stroke::new(1.0, Color32::from_rgb(220, 60, 60)),
                    ));
                }
                i += 1;
            }
            // Selections (sorted: only the ones touching this row).
            let first_sel = sels.partition_point(|s| s.end() < rs);
            for s in &sels[first_sel..] {
                if s.start() > re {
                    break;
                }
                if s.is_empty() || s.end() <= rs {
                    continue;
                }
                let a = col_x(s.start().max(rs));
                let mut b = col_x(s.end().min(re));
                if s.end() > re && last_row && lay.last_seg {
                    b += g.char_w * 0.6;
                }
                if b > a {
                    text_p.rect_filled(
                        Rect::from_min_max(pos2(a, y), pos2(b, y + g.row_h)),
                        0.0,
                        sel_col,
                    );
                }
            }
            // Text, coloured by the highlighter (runs of one colour are laid
            // out together).
            let mut kinds = self.display.spans(lay.line, lay.start);
            kinds.seek(rs);
            let mut run = String::new();
            let mut run_col = 0u32;
            let mut run_color = fg;
            let flush = |run: &mut String, col: u32, color: Color32| {
                if !run.is_empty() {
                    let gal = text_p.layout_no_wrap(std::mem::take(run), g.font.clone(), color);
                    text_p.galley(pos2(x_base + col as f32 * g.char_w, y), gal, color);
                }
            };
            for c in &lay.cells[span.first..span.last] {
                let col = c.x - span.x0;
                if col + c.w < first_col {
                    continue;
                }
                if col > first_col + cols_visible {
                    break;
                }
                let cx = x_base + col as f32 * g.char_w;
                let color = if syntax {
                    kinds
                        .kind_at(lay.start + u64::from(c.off))
                        .map_or(fg, |k| o.colors.syntax(k, dark))
                } else {
                    fg
                };
                if c.kind == CellKind::Text && c.w == 1 && is_simple(c.ch) {
                    if run.is_empty() || color != run_color {
                        flush(&mut run, run_col, run_color);
                        run_col = col;
                        run_color = color;
                    }
                    run.push(c.ch);
                    let mark = match c.ch {
                        ' ' if o.marks.spaces => Some("·"),
                        '\u{A0}' if o.marks.wide => Some("°"),
                        _ => None,
                    };
                    if let Some(m) = mark {
                        text_p.text(
                            pos2(cx + g.char_w / 2.0, y),
                            Align2::CENTER_TOP,
                            m,
                            g.font.clone(),
                            dim,
                        );
                    }
                    continue;
                }
                flush(&mut run, run_col, run_color);
                let center = pos2(cx + c.w as f32 * g.char_w / 2.0, y);
                match c.kind {
                    CellKind::Text => {
                        if c.ch == '\u{3000}' && o.marks.wide {
                            text_p.rect_stroke(
                                Rect::from_min_size(
                                    pos2(cx + 2.0, y + 2.0),
                                    vec2(c.w as f32 * g.char_w - 4.0, g.row_h - 4.0),
                                ),
                                1.0,
                                Stroke::new(1.0, dim),
                                egui::StrokeKind::Inside,
                            );
                        } else {
                            text_p.text(center, Align2::CENTER_TOP, c.ch, g.font.clone(), color);
                        }
                    }
                    CellKind::Tab => {
                        if o.marks.tabs {
                            text_p.text(pos2(cx, y), Align2::LEFT_TOP, "→", g.font.clone(), dim);
                        }
                    }
                    CellKind::Control => {
                        let s = match c.ch as u32 {
                            v @ 0..=0x1F => format!("^{}", char::from(b'@' + v as u8)),
                            0x7F => "^?".to_string(),
                            v => format!("{:02X}", v & 0xFF),
                        };
                        if o.marks.control {
                            text_p.rect_filled(
                                Rect::from_min_size(
                                    pos2(cx, y + 1.0),
                                    vec2(c.w as f32 * g.char_w, g.row_h - 2.0),
                                ),
                                2.0,
                                deco.control,
                            );
                        }
                        text_p.text(pos2(cx, y), Align2::LEFT_TOP, s, g.font.clone(), dim);
                    }
                    CellKind::Invalid => {
                        let r =
                            Rect::from_min_size(pos2(cx, y + 1.0), vec2(g.char_w, g.row_h - 2.0));
                        text_p.rect_filled(r, 1.0, invalid_col.gamma_multiply(0.25));
                        text_p.text(center, Align2::CENTER_TOP, '?', g.font.clone(), invalid_col);
                    }
                }
            }
            flush(&mut run, run_col, run_color);
            self.paint_decorations(&text_p, dark, rs, re, &col_x, g.char_w, y, g.row_h);
            if last_row && lay.last_seg {
                let x = col_x(lay.end);
                match display::eol_mark(doc, lay.end) {
                    Some(m) if o.marks.eol => {
                        text_p.text(pos2(x + 1.0, y), Align2::LEFT_TOP, m, g.font.clone(), dim);
                    }
                    None if o.marks.eof => {
                        text_p.text(
                            pos2(x + 2.0, y),
                            Align2::LEFT_TOP,
                            "[EOF]",
                            g.font.clone(),
                            dim,
                        );
                    }
                    _ => {}
                }
            }
            // Secondary carets (column selections past a short line's end
            // are drawn at their virtual column).
            if sels.len() > 1 {
                for (i, s) in sels[first_sel..].iter().enumerate() {
                    if s.start() > re {
                        break;
                    }
                    if first_sel + i == self.sels.primary_index()
                        || !caret_on_row(lay, last_row, rs, re, s.head)
                    {
                        continue;
                    }
                    let x = col_x(s.head) + s.pad as f32 * g.char_w;
                    text_p.rect_filled(
                        Rect::from_min_size(pos2(x - 1.0, y), vec2(2.0, g.row_h)),
                        0.0,
                        other_caret,
                    );
                }
            }
            // Primary caret.
            if caret_row == Some(v.pos) {
                let caret = primary.head;
                let x = col_x(caret) + primary.pad as f32 * g.char_w;
                if !self.preedit.is_empty() {
                    let gal = text_p.layout_no_wrap(self.preedit.clone(), g.font.clone(), fg);
                    let w = gal.size().x;
                    text_p.rect_filled(
                        Rect::from_min_size(pos2(x, y), vec2(w, g.row_h)),
                        0.0,
                        vis.extreme_bg_color,
                    );
                    text_p.galley(pos2(x, y), gal, fg);
                    text_p.hline(x..=x + w, y + g.row_h - 1.0, Stroke::new(1.0, fg));
                } else if self.overwrite {
                    let w = lay
                        .cells
                        .get(lay.cell_index(caret))
                        .filter(|_| caret < lay.end)
                        .map_or(1, |c| c.w);
                    text_p.rect_filled(
                        Rect::from_min_size(pos2(x, y), vec2(w as f32 * g.char_w, g.row_h)),
                        0.0,
                        vis.text_cursor.stroke.color.gamma_multiply(0.5),
                    );
                } else {
                    text_p.rect_filled(
                        Rect::from_min_size(pos2(x - 1.0, y), vec2(2.0, g.row_h)),
                        0.0,
                        vis.text_cursor.stroke.color,
                    );
                }
            }
            // Gutter: bar on changed lines, then the line number.
            if o.change_marks && v.pos.sub == 0 {
                let ls = doc.offset_of_line(v.pos.line).unwrap_or(lay.start);
                let next = doc.offset_of_line(v.pos.line + 1);
                let last = next.is_none();
                let le = next.unwrap_or(doc.byte_len());
                if let Some(ch) = self.display.changes.line(ls..le, last) {
                    let c = match ch {
                        crate::changes::LineChange::Unsaved => deco.changed_unsaved,
                        crate::changes::LineChange::Saved => deco.changed_saved,
                    };
                    painter.rect_filled(
                        Rect::from_min_max(
                            pos2(g.gutter.right() - 4.0, y),
                            pos2(g.gutter.right() - 1.0, y + g.row_h),
                        ),
                        0.0,
                        c,
                    );
                }
            }
            if !o.line_numbers {
                continue;
            }
            if v.pos.seg == 0 && v.pos.sub == 0 {
                let col = if caret_line == Some(v.pos.line) {
                    fg
                } else {
                    deco.line_numbers
                };
                let n = match caret_line {
                    Some(cl) if o.relative_numbers && cl != v.pos.line => cl.abs_diff(v.pos.line),
                    _ => v.pos.line + 1,
                };
                overview::paint_gutter_marks(
                    &painter,
                    vis,
                    g.gutter,
                    y,
                    g.row_h,
                    g.char_w,
                    cfg.bookmarks.is_some_and(|b| b.contains(v.pos.line)),
                    folds.iter().find(|f| f.line == v.pos.line),
                );
                if let Some(f) = folds.iter().find(|f| f.line == v.pos.line && f.folded) {
                    if last_row && lay.last_seg {
                        overview::paint_fold_ellipsis(
                            &text_p,
                            vis,
                            pos2(col_x(lay.end) + g.char_w, y),
                            g.row_h,
                            g.font,
                            f.hidden,
                        );
                    }
                }
                painter.text(
                    pos2(g.gutter.right() - g.char_w * (1.0 + overview::FOLD_COL), y),
                    Align2::RIGHT_TOP,
                    n.to_string(),
                    g.font.clone(),
                    col,
                );
            } else if v.pos.sub == 0 {
                painter.text(
                    pos2(g.gutter.right() - g.char_w * (1.0 + overview::FOLD_COL), y),
                    Align2::RIGHT_TOP,
                    "»",
                    g.font.clone(),
                    dim,
                );
            }
        }
    }
}

/// Spanish message when an edit falls outside the narrowed lines.
pub const NARROW_LOCKED: &str =
    "Solo se puede editar la zona estrechada (Ver › Ampliar para ver todo)";
/// Undo / redo of a step that changed text outside the narrowed region.
pub const UNDO_OUTSIDE: &str = "No se puede deshacer: el cambio está fuera de la zona acotada";
pub const REDO_OUTSIDE: &str = "No se puede rehacer: el cambio está fuera de la zona acotada";

/// Where a caret that moved onto a hidden line goes: the start of the next
/// visible line (moving forward) or the end of the previous one.
/// Index of the row under `y` (rows may have filler gaps between them).
fn row_at(rows: &[VisRow], y: f32, row_h: f32) -> usize {
    rows.partition_point(|v| v.y + row_h <= y)
        .min(rows.len().saturating_sub(1))
}

/// Compare mode: the filler rows between (and after) the painted rows,
/// hatched to show that the lines exist only on the other side.
#[allow(clippy::too_many_arguments)]
fn paint_fillers(
    p: &egui::Painter,
    cv: &CompareView,
    doc: &Document,
    rows: &[VisRow],
    text: Rect,
    row_h: f32,
    top_px: f32,
    c: &CompareColors,
) {
    let hatch = Stroke::new(1.0, c.hatch);
    let fill = |a: f32, b: f32| {
        let (a, b) = (a.max(text.top()), b.min(text.bottom()));
        if b > a + 0.5 {
            let r = Rect::from_min_max(pos2(text.left(), a), pos2(text.right(), b));
            p.rect_filled(r, 0.0, c.filler);
            let clip = p.with_clip_rect(r);
            let mut x = text.left() - (b - a);
            while x < text.right() {
                clip.line_segment([pos2(x, b), pos2(x + (b - a), a)], hatch);
                x += 10.0;
            }
        }
    };
    let mut expect = text.top() - top_px;
    for v in rows {
        if v.pos.seg == 0 && v.pos.sub == 0 && v.y > expect + 0.5 {
            fill(expect, v.y);
        }
        expect = v.y + row_h;
    }
    let lines = doc.line_count().known.max(1);
    match rows.last() {
        Some(v) if v.pos.line + 1 >= lines => {
            let n = cv.map.fillers_before(cv.side, lines);
            fill(expect, expect + n as f32 * row_h);
        }
        None => fill(text.top(), text.bottom()),
        _ => {}
    }
}

/// Compare mode: the changed blocks along the vertical scrollbar.
fn paint_compare_overview(ui: &Ui, cv: &CompareView, bar: Rect) {
    let c = CompareColors::new(ui.visuals().dark_mode);
    let p = ui.painter_at(bar);
    let total = cv.map.total_rows().max(1) as f32;
    let rows = cv.map.hunk_rows();
    let h = bar.height();
    let mut last_px = -1.0f32;
    for (k, &r) in rows.iter().enumerate() {
        let y0 = bar.top() + r as f32 / total * h;
        if y0.floor() <= last_px {
            continue;
        }
        let n = cv.diff.hunks().get(k).map_or(1, |x| x.rows()) as f32;
        let y1 = (y0 + n / total * h).max(y0 + 2.0);
        last_px = y1.floor();
        p.rect_filled(
            Rect::from_min_max(pos2(bar.left() + 1.0, y0), pos2(bar.right() - 1.0, y1)),
            0.0,
            cv.hunk_color(k, &c),
        );
    }
}

fn skip_hidden(doc: &Document, proj: &Projection, off: u64, forward: bool) -> u64 {
    let Some(line) = doc.line_of_offset(off) else {
        return off;
    };
    if proj.is_visible(line) {
        return off;
    }
    let lines = doc.line_count().known;
    let target = if forward {
        proj.next_visible(line)
            .filter(|&l| l < lines)
            .and_then(|l| doc.offset_of_line(l))
    } else {
        proj.prev_visible(line)
            .and_then(|l| doc.line_range(l))
            .map(|r| r.end)
    };
    target.unwrap_or(off)
}

/// Row of offset `off` if its segment is on screen.
fn row_in(layouts: &[SegLayout], off: u64) -> Option<RowPos> {
    layouts
        .iter()
        .find(|l| off >= l.start && (off < l.end || (off == l.end && l.last_seg)))
        .map(|l| RowPos {
            line: l.line,
            seg: l.seg,
            sub: l.row_of_offset(off),
        })
}

/// Whether caret offset `off` is drawn on the row `rs..=re` of `lay`.
fn caret_on_row(lay: &SegLayout, last_row: bool, rs: u64, re: u64, off: u64) -> bool {
    if off < rs || off > re {
        return false;
    }
    // A row end belongs to the next row unless it is the segment's (line's)
    // end, matching `SegLayout::row_of_offset`.
    off < re || (last_row && (lay.last_seg || off < lay.end))
}

struct Geometry<'a> {
    text: Rect,
    gutter: Rect,
    row_h: f32,
    char_w: f32,
    font: &'a FontId,
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Editor {
        fn at(off: u64) -> Editor {
            Editor {
                sels: Selections::single(Sel::caret(off)),
                ..Editor::default()
            }
        }
    }

    /// While a filter runs, the projection only holds the lines filtered so
    /// far: a caret on a line not reached yet is neither moved to an
    /// earlier visible line nor scrolled to (that left the view scrolled to
    /// the caret instead of at the top when the first results came late).
    #[test]
    fn running_filter_does_not_move_or_reveal_an_unfiltered_caret() {
        use crate::linefilter::{Condition, FilterJob, FilterSpec};
        use crate::projection::LineSet;
        let text: String = (0..40).map(|i| format!("fn f{i}() {{}}\nbody\n")).collect();
        let mut doc = Document::from_text(&text);
        let caret_line = 10;
        let mut ed = Editor::at(doc.offset_of_line(caret_line).unwrap());
        let spec = FilterSpec {
            conds: vec![Condition {
                text: "fn ".into(),
                ..Condition::default()
            }],
            ..FilterSpec::default()
        };
        let mut job = FilterJob::start(&mut doc, spec, None).unwrap();
        job.cancel();
        // Nothing filtered yet, then the first 4 lines (0 and 2 match).
        job.visible = LineSet::default();
        job.done = false;
        ed.lines.set_filter(Some(job));
        let lines = doc.line_count().known;
        ed.lines.rebuild(lines);
        assert!(ed.caret_line_pending(&doc));
        ed.after_hiding(&doc);
        assert_eq!(ed.caret(), doc.offset_of_line(caret_line).unwrap());
        if let Some(f) = &mut ed.lines.filter {
            f.visible = LineSet::new(4, false);
            f.visible.set_range(0..1, true);
            f.visible.set_range(2..3, true);
        }
        ed.lines.rebuild(lines);
        assert!(ed.caret_line_pending(&doc));
        ed.after_hiding(&doc);
        assert_eq!(
            ed.caret(),
            doc.offset_of_line(caret_line).unwrap(),
            "not moved to line 2 on partial results"
        );
        // Filtered (and hidden: a body line): moved as usual.
        let body = doc.offset_of_line(caret_line + 1).unwrap();
        ed.set_single(Sel::caret(body));
        if let Some(f) = &mut ed.lines.filter {
            f.visible = LineSet::new(lines, false);
            f.visible.set_range(caret_line..caret_line + 1, true);
            f.done = true;
        }
        ed.lines.rebuild(lines);
        assert!(!ed.caret_line_pending(&doc));
        ed.after_hiding(&doc);
        assert_eq!(ed.caret(), doc.offset_of_line(caret_line).unwrap());
    }

    /// Symbols drawn by the editor and the app chrome must exist in the
    /// bundled default fonts (system fonts are only an on-demand fallback).
    #[test]
    fn ui_symbols_exist_in_default_fonts() {
        let ctx = egui::Context::default();
        let mut o = ctx.run_ui(Default::default(), |_| {});
        o.textures_delta.clear();
        for c in ['·', '→', '¬', '»', '?', '^', '↵', '↓', '←', '°'] {
            assert!(
                ctx.fonts_mut(|f| f.has_glyph(&FontId::monospace(14.0), c)),
                "mono {c}"
            );
        }
        for c in ['•', '×', '·', '…', '—', '–', '~', '¿', 'ñ', 'í', '«'] {
            assert!(
                ctx.fonts_mut(|f| f.has_glyph(&FontId::proportional(14.0), c)),
                "prop {c}"
            );
        }
    }

    #[test]
    fn digit_counts() {
        assert_eq!(digits(0), 1);
        assert_eq!(digits(9), 1);
        assert_eq!(digits(10), 2);
        assert_eq!(digits(37_900_000), 8);
        assert_eq!(digits(u64::MAX), 20);
    }

    #[test]
    fn column_cache_is_consistent() {
        let doc = Document::from_text("añ日b\nxyz");
        let mut ed = Editor::default();
        let mut got = Vec::new();
        for off in [0u64, 1, 3, 6, 7, 6, 1, 0] {
            ed.sels = Selections::single(Sel::caret(off));
            got.push(ed.line_col(&doc).unwrap());
        }
        assert_eq!(
            got,
            vec![
                (0, 0),
                (0, 1),
                (0, 2),
                (0, 3),
                (0, 4),
                (0, 3),
                (0, 1),
                (0, 0)
            ]
        );
        ed.sels = Selections::single(Sel::caret(9));
        assert_eq!(ed.line_col(&doc), Some((1, 1)));
    }

    #[test]
    fn typing_overwrite_and_undo() {
        let mut doc = Document::from_text("hola\r\nmundo");
        let mut ed = Editor::default();
        let mut out = EditorOutput::default();
        ed.type_text(&mut doc, "¡", 0.0, &mut out);
        ed.type_text(&mut doc, "a", 0.1, &mut out);
        assert_eq!(doc.line(0).as_deref(), Some("¡ahola"));
        ed.undo(&mut doc, &mut out);
        assert_eq!(doc.line(0).as_deref(), Some("hola"));
        ed.overwrite = true;
        ed.sels = Selections::single(Sel::caret(0));
        ed.type_text(&mut doc, "HO", 5.0, &mut out);
        assert_eq!(doc.line(0).as_deref(), Some("HOla"));
        ed.sels = Selections::single(Sel::caret(4));
        ed.type_text(&mut doc, "!", 9.0, &mut out);
        assert_eq!(doc.line(0).as_deref(), Some("HOla!"));
        assert_eq!(doc.line(1).as_deref(), Some("mundo"));
        ed.overwrite = false;
        ed.paste(&mut doc, "x\ny", &mut out);
        assert_eq!(doc.line(1).as_deref(), Some("y"));
        assert_eq!(doc.text(0..doc.byte_len()), "HOla!x\r\ny\r\nmundo");
    }

    #[test]
    fn undo_of_replace_all_keeps_the_caret() {
        let mut doc = Document::from_text(&"uno dos\n".repeat(1000));
        let mut ed = Editor::at(5000);
        let mut out = EditorOutput::default();
        doc.replace_all(
            &myedit_core::SearchQuery::plain("uno").compile().unwrap(),
            "1",
        )
        .unwrap();
        // The caret stays (clamped) after the bulk change...
        ed.sels = Selections::single(Sel::caret(ed.caret().min(doc.byte_len())));
        ed.reveal = false;
        ed.undo(&mut doc, &mut out);
        assert!(out.edited);
        assert_eq!(
            (ed.caret(), ed.anchor()),
            (5000, 5000),
            "not moved to line 1"
        );
        assert!(!ed.reveal, "no scroll jump");
        ed.redo(&mut doc, &mut out);
        assert_eq!(ed.caret(), 5000);
        // Clamped to the shorter document and to a character boundary.
        let mut doc = Document::from_text("ññññ");
        doc.replace_all(
            &myedit_core::SearchQuery::plain("ñ").compile().unwrap(),
            "ñññ",
        )
        .unwrap();
        let mut ed = Editor::at(23);
        ed.undo(&mut doc, &mut out);
        assert_eq!(doc.byte_len(), 8);
        assert_eq!(ed.caret(), 8);
        ed.redo(&mut doc, &mut out);
        ed.sels = Selections::single(Sel::caret(7));
        ed.undo(&mut doc, &mut out);
        assert_eq!(ed.caret(), 6, "inside «ñ» snaps back");
        // Ordinary edits still put the caret at the change.
        let mut doc = Document::from_text("abc");
        let mut ed = Editor::default();
        ed.type_text(&mut doc, "x", 0.0, &mut out);
        ed.sels = Selections::single(Sel::caret(3));
        ed.undo(&mut doc, &mut out);
        assert_eq!(ed.caret(), 0);
    }

    #[test]
    fn vertical_moves_keep_column() {
        let mut doc = Document::from_text("abcdef\nab\nabcdef");
        let mut ed = Editor::at(5);
        let lines = doc.line_count().known;
        ed.move_vertical(&mut doc, 1, false, lines, None);
        assert_eq!(ed.caret(), 9);
        ed.move_vertical(&mut doc, 1, true, lines, None);
        assert_eq!(ed.caret(), 15);
        assert_eq!(ed.selection(), 9..15);
        ed.move_vertical(&mut doc, 1, false, lines, None);
        assert_eq!(ed.caret(), 16);
        ed.home(&mut doc, false, None);
        assert_eq!(ed.caret(), 10);
    }

    fn all(doc: &Document) -> String {
        doc.text(0..doc.byte_len()).into_owned()
    }

    fn carets(ed: &Editor) -> Vec<u64> {
        ed.sels.as_slice().iter().map(|s| s.head).collect()
    }

    fn multi(offs: &[u64]) -> Editor {
        Editor {
            sels: Selections::from_vec(offs.iter().map(|&o| Sel::caret(o)).collect(), 0),
            ..Editor::default()
        }
    }

    /// A key as the app delivers it: the multi-selection default
    /// shortcuts go to their commands (the registry's job in the app).
    fn key(ed: &mut Editor, doc: &mut Document, k: Key, m: Modifiers, out: &mut EditorOutput) {
        let ctx = egui::Context::default();
        match multisel::command_for(k, m) {
            Some(c) => (c.run)(ed, &ctx, doc, out),
            None => ed.handle_key(&ctx, doc, k, m, None, out),
        }
    }

    /// Two panes on one document (split window): edits through the active
    /// one keep the passive pane's carets and selections on the same text,
    /// through multi-cursor batches and undo / redo.
    #[test]
    fn two_panes_follow_each_others_edits_and_undo() {
        let mut doc = Document::from_text("uno\ndos\ntres\ncuatro\n");
        let mut active = multi(&[0, 4]);
        // Passive pane: "tres" selected and a second caret before "cuatro".
        let mut passive = Editor {
            sels: Selections::from_vec(vec![Sel::new(8, 12), Sel::caret(13)], 0),
            ..Editor::default()
        };
        let mut out = EditorOutput::default();
        let mut seen = doc.version();
        active.type_text(&mut doc, "> ", 0.0, &mut out);
        assert_eq!(all(&doc), "> uno\n> dos\ntres\ncuatro\n");
        passive.follow_edits(&doc, seen);
        seen = doc.version();
        assert_eq!(passive.selection_ranges().0, vec![12..16, 17..17]);
        assert_eq!(&doc.text(12..16), "tres");
        // Delete the whole "dos" line through the active pane (one caret).
        active.select(&mut doc, 6..12);
        key(
            &mut active,
            &mut doc,
            Key::Delete,
            Modifiers::NONE,
            &mut out,
        );
        assert_eq!(all(&doc), "> uno\ntres\ncuatro\n");
        passive.follow_edits(&doc, seen);
        seen = doc.version();
        assert_eq!(passive.selection_ranges().0, vec![6..10, 11..11]);
        assert_eq!(&doc.text(6..10), "tres");
        // Undo both edits in the active pane: the passive one follows.
        active.undo(&mut doc, &mut out);
        active.undo(&mut doc, &mut out);
        assert_eq!(all(&doc), "uno\ndos\ntres\ncuatro\n");
        passive.follow_edits(&doc, seen);
        seen = doc.version();
        assert_eq!(&doc.text(passive.selection()), "tres");
        assert_eq!(passive.selection_ranges().0[1], 13..13);
        // Now the passive pane becomes active and edits; the other follows.
        passive.type_text(&mut doc, "X", 5.0, &mut out);
        active.follow_edits(&doc, seen);
        assert_eq!(all(&doc), "uno\ndos\nX\nXcuatro\n");
        assert!(active.caret() <= doc.byte_len());
        passive.undo(&mut doc, &mut out);
        assert_eq!(all(&doc), "uno\ndos\ntres\ncuatro\n");
    }

    #[test]
    fn multi_cursor_typing_backspace_and_undo() {
        let mut doc = Document::from_text("uno\ndos\ntres");
        let mut ed = multi(&[0, 4, 8]);
        let mut out = EditorOutput::default();
        ed.type_text(&mut doc, "> ", 0.0, &mut out);
        assert!(out.edited);
        assert_eq!(all(&doc), "> uno\n> dos\n> tres");
        assert_eq!(carets(&ed), vec![2, 8, 14]);
        ed.type_text(&mut doc, "ñ", 0.1, &mut out);
        assert_eq!(all(&doc), "> ñuno\n> ñdos\n> ñtres");
        // Backspace removes one char (2 bytes) before every caret.
        key(&mut ed, &mut doc, Key::Backspace, Modifiers::NONE, &mut out);
        assert_eq!(all(&doc), "> uno\n> dos\n> tres");
        assert_eq!(carets(&ed), vec![2, 8, 14]);
        // Each multi-cursor edit is one undo step; typing without a pause
        // coalesces into one, as with a single caret.
        ed.undo(&mut doc, &mut out);
        assert_eq!(all(&doc), "> ñuno\n> ñdos\n> ñtres");
        ed.undo(&mut doc, &mut out);
        assert_eq!(all(&doc), "uno\ndos\ntres");
        assert!(!doc.can_undo());
        assert_eq!(ed.selection_count(), 1, "undo leaves one caret");
        ed.redo(&mut doc, &mut out);
        assert_eq!(all(&doc), "> ñuno\n> ñdos\n> ñtres");
    }

    #[test]
    fn multi_cursor_typing_coalesces_like_a_single_caret() {
        let mut doc = Document::from_text("a\nb\nc");
        let mut ed = multi(&[1, 3, 5]);
        let mut out = EditorOutput::default();
        for (i, ch) in ["x", "y", "z"].iter().enumerate() {
            ed.type_text(&mut doc, ch, i as f64 * 0.2, &mut out);
        }
        assert_eq!(all(&doc), "axyz\nbxyz\ncxyz");
        // A pause starts a new step.
        ed.type_text(&mut doc, "!", 5.0, &mut out);
        ed.type_text(&mut doc, "?", 5.1, &mut out);
        assert_eq!(all(&doc), "axyz!?\nbxyz!?\ncxyz!?");
        ed.undo(&mut doc, &mut out);
        assert_eq!(all(&doc), "axyz\nbxyz\ncxyz");
        ed.undo(&mut doc, &mut out);
        assert_eq!(all(&doc), "a\nb\nc");
        assert!(!doc.can_undo());
        // A line break is its own step.
        let mut ed = multi(&[1, 3, 5]);
        ed.type_text(&mut doc, "1", 10.0, &mut out);
        ed.type_text(&mut doc, "\n", 10.1, &mut out);
        ed.type_text(&mut doc, "2", 10.2, &mut out);
        ed.undo(&mut doc, &mut out);
        ed.undo(&mut doc, &mut out);
        assert_eq!(all(&doc), "a1\nb1\nc1");
        // The saved state stays a step boundary.
        let mut doc = Document::from_text("a\nb");
        let mut ed = multi(&[1, 3]);
        ed.type_text(&mut doc, "x", 0.0, &mut out);
        let p = std::env::temp_dir().join(format!("myedit-coalesce-{}.txt", std::process::id()));
        doc.save_as_blocking(&p, Default::default()).unwrap();
        ed.type_text(&mut doc, "y", 0.1, &mut out);
        ed.undo(&mut doc, &mut out);
        assert_eq!(all(&doc), "ax\nbx");
        assert!(!doc.is_dirty());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn overlapping_word_deletes_merge_carets() {
        let mut doc = Document::from_text("hola mundo");
        // Two carets inside the same word: Ctrl+Backspace from both.
        let mut ed = multi(&[7, 9]);
        let mut out = EditorOutput::default();
        key(
            &mut ed,
            &mut doc,
            Key::Backspace,
            Modifiers::COMMAND,
            &mut out,
        );
        assert_eq!(all(&doc), "hola o");
        assert_eq!(carets(&ed), vec![5]);
        // Delete at the end of the document and in the middle.
        let mut doc = Document::from_text("ab\ncd");
        let mut ed = multi(&[1, 5]);
        key(&mut ed, &mut doc, Key::Delete, Modifiers::NONE, &mut out);
        assert_eq!(all(&doc), "a\ncd");
        assert_eq!(carets(&ed), vec![1, 4]);
    }

    #[test]
    fn multi_cursor_enter_keeps_indentation_and_overwrite() {
        let mut doc = Document::from_text("  ab\n\tcd");
        let mut ed = multi(&[3, 7]);
        let mut out = EditorOutput::default();
        key(&mut ed, &mut doc, Key::Enter, Modifiers::NONE, &mut out);
        assert_eq!(all(&doc), "  a\n  b\n\tc\n\td");
        let mut doc = Document::from_text("abc\nxyz");
        let mut ed = multi(&[1, 5]);
        ed.overwrite = true;
        ed.type_text(&mut doc, "__", 0.0, &mut out);
        assert_eq!(all(&doc), "a__\nx__");
        ed.type_text(&mut doc, "!", 5.0, &mut out);
        assert_eq!(all(&doc), "a__!\nx__!", "overwrite stops at line end");
        // Adjacent carets in overwrite mode: overlapping edits merge
        // without typing the text twice.
        let mut doc = Document::from_text("abcdef");
        let mut ed = multi(&[1, 2]);
        ed.overwrite = true;
        ed.type_text(&mut doc, "XY", 0.0, &mut out);
        assert_eq!(all(&doc), "aXYef");
    }

    #[test]
    fn paste_distributes_lines_and_copy_joins() {
        let ctx = egui::Context::default();
        let mut doc = Document::from_text("a=1\r\nb=2\r\nc=3");
        let mut ed = multi(&[2, 7, 12]);
        let mut out = EditorOutput::default();
        ed.paste(&mut doc, "X\nY\nZ\n", &mut out);
        assert_eq!(all(&doc), "a=X1\r\nb=Y2\r\nc=Z3");
        // Other line counts paste everything at every caret.
        ed.paste(&mut doc, "p\nq", &mut out);
        assert_eq!(all(&doc), "a=Xp\r\nq1\r\nb=Yp\r\nq2\r\nc=Zp\r\nq3");
        // Copy of several selections: joined with the document's newline.
        let mut doc = Document::from_text("uno dos tres");
        let mut ed = Editor {
            sels: Selections::from_vec(vec![Sel::new(0, 3), Sel::new(8, 12)], 1),
            ..Editor::default()
        };
        let joined = format!("uno{}tres", doc.newline());
        assert_eq!(ed.joined_text(&doc), Some(joined));
        assert_eq!(ed.copy_selection(&ctx, &mut doc, true), None);
        assert_eq!(all(&doc), " dos ");
        assert_eq!(carets(&ed), vec![0, 5]);
        ed.undo(&mut doc, &mut out);
        assert_eq!(all(&doc), "uno dos tres");
    }

    #[test]
    fn column_selection_typing_pads_short_lines() {
        let mut doc = Document::from_text("abcdef\nab\n\tx\nabcdef");
        let mut ed = Editor::default();
        let mut out = EditorOutput::default();
        let b = BoxSel {
            anchor_line: 0,
            anchor_col: 4,
            head_line: 3,
            head_col: 4,
        };
        ed.set_box(&mut doc, b, &mut out);
        assert_eq!(ed.selection_count(), 4);
        ed.type_text(&mut doc, "|", 0.0, &mut out);
        assert_eq!(all(&doc), "abcd|ef\nab  |\n\t|x\nabcd|ef");
        ed.undo(&mut doc, &mut out);
        assert_eq!(all(&doc), "abcdef\nab\n\tx\nabcdef");
        // A box with width replaces the selected columns.
        let b = BoxSel {
            anchor_line: 0,
            anchor_col: 1,
            head_line: 1,
            head_col: 3,
        };
        ed.set_box(&mut doc, b, &mut out);
        assert_eq!(ed.joined_text(&doc).as_deref(), Some("bc\nb"));
        ed.type_text(&mut doc, "-", 9.0, &mut out);
        assert_eq!(all(&doc), "a-def\na-\n\tx\nabcdef");
        // Keyboard: Alt+Shift+Down twice from a caret, then type.
        let mut doc = Document::from_text("xx\nxx\nxx");
        let mut ed = Editor::at(1);
        let alt_shift = Modifiers::ALT | Modifiers::SHIFT;
        key(&mut ed, &mut doc, Key::ArrowDown, alt_shift, &mut out);
        key(&mut ed, &mut doc, Key::ArrowDown, alt_shift, &mut out);
        assert_eq!(carets(&ed), vec![1, 4, 7]);
        key(&mut ed, &mut doc, Key::ArrowRight, alt_shift, &mut out);
        assert_eq!(ed.joined_text(&doc).as_deref(), Some("x\nx\nx"));
        ed.type_text(&mut doc, "o", 0.0, &mut out);
        assert_eq!(all(&doc), "xo\nxo\nxo");
        assert_eq!(ed.caret(), 8, "primary is the head's line");
    }

    #[test]
    fn caret_above_below_and_escape() {
        let mut doc = Document::from_text("abcdef\nab\nabcdef");
        let mut ed = Editor::at(4);
        let mut out = EditorOutput::default();
        let ca = Modifiers::CTRL | Modifiers::COMMAND | Modifiers::ALT;
        key(&mut ed, &mut doc, Key::ArrowDown, ca, &mut out);
        key(&mut ed, &mut doc, Key::ArrowDown, ca, &mut out);
        // Short middle line clamps; the column is kept for the next line.
        assert_eq!(carets(&ed), vec![4, 9, 14]);
        key(&mut ed, &mut doc, Key::ArrowDown, ca, &mut out);
        assert_eq!(ed.selection_count(), 3, "no line below the last");
        // Arrows move every caret.
        key(&mut ed, &mut doc, Key::ArrowLeft, Modifiers::NONE, &mut out);
        assert_eq!(carets(&ed), vec![3, 8, 13]);
        assert!(ed.has_multi());
        key(&mut ed, &mut doc, Key::Escape, Modifiers::NONE, &mut out);
        assert_eq!(carets(&ed), vec![13]);
        assert!(!ed.has_multi());
    }

    #[test]
    fn next_and_all_occurrences() {
        let ctx = egui::Context::default();
        let mut doc = Document::from_text("foo bar foo foobar foo");
        let mut ed = Editor::at(1);
        let mut out = EditorOutput::default();
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        key(&mut ed, &mut doc, Key::D, ctrl, &mut out);
        assert_eq!(ed.selection(), 0..3, "first Ctrl+D selects the word");
        key(&mut ed, &mut doc, Key::D, ctrl, &mut out);
        key(&mut ed, &mut doc, Key::D, ctrl, &mut out);
        // Whole words: "foobar" is skipped.
        let r: Vec<_> = ed.sels.as_slice().iter().map(|s| s.range()).collect();
        assert_eq!(r, vec![0..3, 8..11, 19..22]);
        key(&mut ed, &mut doc, Key::D, ctrl, &mut out);
        assert_eq!(out.message.as_deref(), Some("No hay más coincidencias"));
        ed.type_text(&mut doc, "X", 0.0, &mut out);
        assert_eq!(all(&doc), "X bar X foobar X");
        // Alt+F3 from a selection (not whole words): background search.
        let mut doc = Document::from_text("ab ab xab ab");
        let mut ed = Editor::default();
        ed.select(&mut doc, 3..5);
        key(&mut ed, &mut doc, Key::F3, Modifiers::ALT, &mut out);
        for _ in 0..1000 {
            ed.poll_occurrences(&ctx, &mut doc, &mut out);
            if ed.occ.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(ed.selection_count(), 4);
        assert_eq!(ed.selection(), 3..5, "the primary stays where it was");
        assert_eq!(out.message.as_deref(), Some("4 selecciones"));
        key(&mut ed, &mut doc, Key::Delete, Modifiers::NONE, &mut out);
        assert_eq!(all(&doc), "  x ");
    }

    #[test]
    fn thousands_of_cursors_edit_and_undo_in_one_step() {
        let n = 20_000u64;
        let mut doc = Document::from_text(&"linea\n".repeat(n as usize));
        let mut ed = Editor {
            sels: Selections::from_vec((0..n).map(|i| Sel::caret(i * 6 + 5)).collect(), 0),
            ..Editor::default()
        };
        let mut out = EditorOutput::default();
        ed.type_text(&mut doc, ";", 0.0, &mut out);
        assert_eq!(doc.byte_len(), n * 7);
        assert_eq!(doc.line(n - 1).as_deref(), Some("linea;"));
        assert!(doc.undo_is_bulk());
        ed.undo(&mut doc, &mut out);
        assert_eq!(doc.byte_len(), n * 6);
        assert!(!doc.can_undo());
    }

    #[test]
    fn soft_tabs_reach_the_next_tab_stop() {
        let mut doc = Document::from_text(
            "ab
",
        );
        let mut ed = multi(&[1, 3]);
        let mut out = EditorOutput::default();
        ed.display.insert_spaces = true;
        ed.display.tab_width = 4;
        key(&mut ed, &mut doc, Key::Tab, Modifiers::NONE, &mut out);
        // Column 1 -> 3 spaces; the caret at the start of line 2 -> 4.
        assert_eq!(
            all(&doc),
            "a   b
    "
        );
        ed.display.insert_spaces = false;
        key(&mut ed, &mut doc, Key::Tab, Modifiers::NONE, &mut out);
        assert_eq!(
            all(&doc),
            "a   	b
    	"
        );
    }

    #[test]
    fn bracket_jumps_toggle_and_select() {
        let mut doc = Document::from_text("f(a, [b]) { x }");
        let mut ed = Editor::at(1);
        ed.goto_bracket(&mut doc, false).unwrap();
        assert_eq!(ed.caret(), 8);
        ed.goto_bracket(&mut doc, false).unwrap();
        assert_eq!(ed.caret(), 1);
        ed.goto_bracket(&mut doc, true).unwrap();
        assert_eq!(ed.selection(), 1..9);
        let mut ed = Editor::at(3);
        assert!(ed.goto_bracket(&mut doc, false).is_err());
        // XML tags when there is no bracket.
        let mut doc = Document::from_text("<r><a>x</a></r>");
        let mut ed = Editor::at(1);
        ed.display
            .hl
            .set_manual(crate::highlight::language_index("xml"));
        ed.goto_bracket(&mut doc, false).unwrap();
        assert_eq!(ed.caret(), 13, "name of </r>");
        ed.goto_bracket(&mut doc, false).unwrap();
        assert_eq!(ed.caret(), 1);
        ed.goto_bracket(&mut doc, true).unwrap();
        assert_eq!(ed.selection(), 0..15);
    }
}
