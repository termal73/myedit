//! CSV / TSV grid view of a document ("modo CSV"): cells aligned in
//! columns with separator lines, a column header bar (index and name; a
//! click selects the column), frozen header rows and first columns,
//! hidden columns, adjustable widths, cell navigation and selection,
//! inline cell editing that quotes correctly, and clipboard support.
//!
//! The view is virtualised like the text editor: every frame reads only
//! the records it shows. It scrolls by document line; a record that spans
//! several lines (line breaks inside quotes) is one grid row. Where a
//! record starts is found from the background validation's checkpoints
//! (when the document has multi-line records), so huge files work.
//!
//! Column widths come from the visible rows plus a sampled estimate
//! computed in a worker thread ([`myedit_csv::analyze::sample_widths`]):
//! the UI thread never scans the whole file.
//!
//! The grid uses the text editor's widget id of its pane, so editor-scoped
//! commands (undo, transformations, find…) keep working while it has the
//! keyboard focus; its cell / column selection is mirrored into the
//! editor's multiple selections ([`CsvView::selection_ranges`]).

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::mpsc;
use std::time::Duration;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CursorIcon, Event, EventFilter, FontId, Id, Key, Rect,
    Sense, Stroke, TextEdit, Ui,
};
use myedit_core::Document;
use myedit_csv::record::{records_in, split_fields, FieldSpan, RecordRef, Row};
use myedit_csv::validate::Report;
use myedit_csv::CsvDialect;

use crate::editor::{edit_error_text, Editor};
use crate::scroll;

const SCROLLBAR: f32 = 14.0;
const CELL_PAD: f32 = 5.0;
/// Auto widths (characters).
const MIN_W: f32 = 3.0;
const MAX_AUTO_W: u16 = 48;
/// Bytes read at once when looking for records.
const READ_WINDOW: u64 = 64 << 10;
/// A visible record longer than this is shown cut.
const MAX_VIS_RECORD: u64 = 1 << 20;
/// Rows mirrored into the editor's selections.
pub const MAX_SYNC_ROWS: usize = 10_000;
/// Re-sample widths at most this often (seconds) after edits.
const RESAMPLE_EVERY: f64 = 3.0;

/// Column header labels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeaderLabels {
    /// 1, 2, 3…
    #[default]
    One,
    /// A, B, C…
    Letters,
    /// 0, 1, 2…
    Zero,
}

pub fn column_label(c: usize, l: HeaderLabels) -> String {
    match l {
        HeaderLabels::One => (c + 1).to_string(),
        HeaderLabels::Zero => c.to_string(),
        HeaderLabels::Letters => {
            let mut n = c + 1;
            let mut s = Vec::new();
            while n > 0 {
                let r = (n - 1) % 26;
                s.push(b'A' + r as u8);
                n = (n - 1) / 26;
            }
            s.reverse();
            String::from_utf8(s).unwrap_or_default()
        }
    }
}

/// A cell: the line where its record starts and its column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellPos {
    pub line: u64,
    pub col: usize,
}

/// One record read for display.
#[derive(Clone, Debug)]
pub struct VisRow {
    /// Line where it starts.
    pub line: u64,
    /// Document offset of its first byte.
    pub start: u64,
    /// Bytes without the terminator.
    pub bytes: Vec<u8>,
    pub spans: Vec<FieldSpan>,
    /// Lines it spans.
    pub lines: u64,
}

impl VisRow {
    pub fn value(&self, c: usize, d: &CsvDialect) -> String {
        self.spans
            .get(c)
            .map(|s| myedit_csv::record::decode_str(&self.bytes[s.range()], d.quote).into_owned())
            .unwrap_or_default()
    }

    fn raw(&self, c: usize) -> String {
        self.spans
            .get(c)
            .map(|s| String::from_utf8_lossy(&self.bytes[s.range()]).into_owned())
            .unwrap_or_default()
    }

    /// Document range of the value of cell `c` (inside the quotes).
    pub fn value_range(&self, c: usize, d: &CsvDialect) -> Option<Range<u64>> {
        let s = self.spans.get(c)?;
        let r = s.inner(&self.bytes, d.quote);
        Some(self.start + r.start as u64..self.start + r.end as u64)
    }

    /// An editable [`Row`] of this record.
    pub fn row(&self, d: &CsvDialect) -> Row {
        let mut row = Row::default();
        let r = RecordRef {
            start: self.start,
            bytes: &self.bytes,
            eol: &[],
            index: if self.line == 0 { 0 } else { 1 },
            lines: self.lines as u32,
            cut: false,
        };
        row.load(&r, d);
        row
    }
}

/// Where the record containing `line` starts (a line number). Without
/// checkpoints (no multi-line records known) every line starts one.
pub fn record_start_line(
    doc: &Document,
    line: u64,
    d: &CsvDialect,
    report: Option<&Report>,
) -> u64 {
    let Some(rep) = report.filter(|r| r.multiline > 0) else {
        return line;
    };
    let Some(off) = doc.offset_of_line(line) else {
        return line;
    };
    let mut at = rep.checkpoint_before(off);
    let len = doc.byte_len();
    // Walk records from the checkpoint up to `off` (at most ~1 MB).
    while at < off {
        let buf = doc.bytes(at..(at + READ_WINDOW * 4).min(len));
        let recs = records_in(&buf, d, at + buf.len() as u64 >= len);
        if recs.is_empty() {
            return line;
        }
        let mut last_start = at;
        for (r, eol) in &recs {
            let s = at + r.start as u64;
            let e = at + (r.end + eol) as u64;
            if s <= off && off < e.max(s + 1) {
                return doc.line_of_offset(s).unwrap_or(line);
            }
            last_start = e;
        }
        if last_start <= at {
            return line;
        }
        at = last_start;
    }
    line
}

/// Reads up to `max` records starting at line `line` (a record start).
pub fn read_rows(doc: &Document, line: u64, max: usize, d: &CsvDialect) -> Vec<VisRow> {
    let mut out = Vec::new();
    let len = doc.byte_len();
    let Some(mut off) = doc.offset_of_line(line) else {
        return out;
    };
    let mut line = line;
    let mut window = READ_WINDOW;
    while out.len() < max && off < len {
        let end = (off + window).min(len);
        let buf = doc.bytes(off..end);
        let complete = end >= len;
        let recs = records_in(&buf, d, complete);
        if recs.is_empty() {
            if window < MAX_VIS_RECORD {
                window *= 4;
                continue;
            }
            // A record longer than the cap: show its first line only.
            let nl = memchr::memchr(b'\n', &buf).unwrap_or(buf.len());
            let body = buf[..nl].strip_suffix(b"\r").unwrap_or(&buf[..nl]).to_vec();
            let mut spans = Vec::new();
            split_fields(&body, d, &mut spans);
            out.push(VisRow {
                line,
                start: off,
                bytes: body,
                spans,
                lines: 1,
            });
            off += (nl + 1) as u64;
            line += 1;
            window = READ_WINDOW;
            continue;
        }
        let mut consumed = 0usize;
        for (r, eol) in recs {
            if out.len() >= max {
                break;
            }
            let body = buf[r.clone()].to_vec();
            let lines = memchr::memchr_iter(b'\n', &body).count() as u64 + 1;
            let mut spans = Vec::new();
            split_fields(&body, d, &mut spans);
            out.push(VisRow {
                line,
                start: off + r.start as u64,
                bytes: body,
                spans,
                lines,
            });
            line += lines;
            consumed = r.end + eol;
        }
        if consumed == 0 {
            break;
        }
        off += consumed as u64;
        window = READ_WINDOW;
    }
    out
}

/// Per-frame options of the grid.
pub struct CsvConfig<'a> {
    pub font_size: f32,
    pub request_focus: bool,
    pub interactive: bool,
    pub read_only: Option<&'a str>,
    pub pane: u8,
    pub passive: bool,
    /// Validation of the current version (record starts, problems).
    pub report: Option<&'a Report>,
    /// Lines with problems (marked in the gutter).
    pub problem_lines: &'a BTreeSet<u64>,
}

/// Something the grid asks the application to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CsvAction {
    /// Run a command by id (context menus).
    Command(&'static str),
    /// A column was clicked in the header bar.
    ColumnClicked(usize),
    /// Open the "Editar celda" dialog.
    EditCellDialog,
}

#[derive(Default)]
pub struct CsvOutput {
    pub message: Option<String>,
    pub edited: bool,
    pub activated: bool,
    /// The cell / column selection changed (mirror it into the editor).
    pub selection_changed: bool,
    pub actions: Vec<CsvAction>,
}

struct InlineEdit {
    pos: CellPos,
    text: String,
    focus: bool,
}

/// Grid state of one tab in CSV mode.
pub struct CsvView {
    pub dialect: CsvDialect,
    pub frozen_rows: u8,
    pub frozen_cols: u8,
    pub hidden: BTreeSet<usize>,
    /// Widths set by the user (characters).
    pub widths: HashMap<usize, f32>,
    /// Sampled + seen widths (characters).
    auto: Vec<u16>,
    pub show_raw: bool,
    pub labels: HeaderLabels,
    pub cur: CellPos,
    pub anchor: CellPos,
    /// Whole columns selected (the cell rectangle is ignored then).
    pub sel_cols: BTreeSet<usize>,
    pub top_line: u64,
    scroll_x: f32,
    edit: Option<InlineEdit>,
    reveal: bool,
    sample: Option<mpsc::Receiver<Vec<u16>>>,
    sampled: Option<(u64, f64)>,
    resize: Option<(usize, f32, f32)>,
    press: Option<CellPos>,
    page_rows: usize,
    vbar_grab: Option<f32>,
    hbar_grab: Option<f32>,
    wheel_px: f32,
    /// Column names (header record), refreshed each frame.
    pub names: Vec<String>,
    /// Widest record seen.
    pub ncols: usize,
    /// Pending F2 (from the app's pre-dispatch).
    pub pending_edit: bool,
}

impl CsvView {
    pub fn new(dialect: CsvDialect) -> CsvView {
        CsvView {
            dialect,
            frozen_rows: if dialect.header { 1 } else { 0 },
            frozen_cols: 0,
            hidden: BTreeSet::new(),
            widths: HashMap::new(),
            auto: Vec::new(),
            show_raw: false,
            labels: HeaderLabels::One,
            cur: CellPos::default(),
            anchor: CellPos::default(),
            sel_cols: BTreeSet::new(),
            top_line: 0,
            scroll_x: 0.0,
            edit: None,
            reveal: true,
            sample: None,
            sampled: None,
            resize: None,
            press: None,
            page_rows: 30,
            vbar_grab: None,
            hbar_grab: None,
            wheel_px: 0.0,
            names: Vec::new(),
            ncols: 0,
            pending_edit: false,
        }
    }

    pub fn id(pane: u8) -> Id {
        Editor::pane_id(pane)
    }

    /// The dialect changed: widths and names are recomputed.
    pub fn set_dialect(&mut self, d: CsvDialect) {
        if d != self.dialect {
            self.dialect = d;
            self.auto.clear();
            self.sampled = None;
            self.sample = None;
            self.names.clear();
        }
    }

    /// The text of the inline cell editor, while it is open.
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn editing_text(&self) -> Option<&str> {
        self.edit.as_ref().map(|e| e.text.as_str())
    }

    /// Selected columns: the whole-column selection, else the columns of
    /// the cell rectangle.
    pub fn selected_columns(&self) -> BTreeSet<usize> {
        if !self.sel_cols.is_empty() {
            return self.sel_cols.clone();
        }
        let (a, b) = (
            self.anchor.col.min(self.cur.col),
            self.anchor.col.max(self.cur.col),
        );
        (a..=b).collect()
    }

    /// Lines of the rectangle's first and last records.
    pub fn row_span(&self) -> (u64, u64) {
        (
            self.anchor.line.min(self.cur.line),
            self.anchor.line.max(self.cur.line),
        )
    }

    pub fn select_columns(&mut self, cols: BTreeSet<usize>) {
        if let Some(&c) = cols.iter().next() {
            self.cur.col = c;
            self.anchor = self.cur;
        }
        self.sel_cols = cols;
    }

    /// Moves the cursor to `pos` (extending the rectangle with `extend`).
    pub fn goto(&mut self, pos: CellPos, extend: bool) {
        self.cur = pos;
        if !extend {
            self.anchor = pos;
        }
        self.sel_cols.clear();
        self.reveal = true;
    }

    /// Width of column `c` in characters.
    pub fn width_chars(&self, c: usize) -> f32 {
        match self.widths.get(&c) {
            Some(w) => *w,
            None => (self.auto.get(c).copied().unwrap_or(6) as f32).clamp(MIN_W, MAX_AUTO_W as f32),
        }
    }

    pub fn reset_width(&mut self, cols: &BTreeSet<usize>) {
        for c in cols {
            self.widths.remove(c);
        }
    }

    pub fn adjust_width(&mut self, cols: &BTreeSet<usize>, delta: f32) {
        for &c in cols {
            let w = self.width_chars(c);
            self.widths.insert(c, (w + delta).clamp(1.0, 400.0));
        }
    }

    /// Name of column `c` ("Columna N" without a header).
    pub fn name(&self, c: usize) -> String {
        self.names
            .get(c)
            .filter(|n| !n.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| format!("Columna {}", c + 1))
    }

    fn poll_sample(&mut self, ctx: &egui::Context, doc: &mut Document) {
        if let Some(rx) = &self.sample {
            if let Ok(w) = rx.try_recv() {
                for (i, x) in w.into_iter().enumerate() {
                    if i >= self.auto.len() {
                        self.auto.push(x);
                    } else {
                        self.auto[i] = self.auto[i].max(x);
                    }
                }
                self.sample = None;
            }
            return;
        }
        let now = ctx.input(|i| i.time);
        let due = match self.sampled {
            None => true,
            Some((v, t)) => v != doc.version() && now - t > RESAMPLE_EVERY,
        };
        if !due
            || !matches!(
                doc.load_state(),
                myedit_core::LoadState::Ready | myedit_core::LoadState::Indexing { .. }
            )
        {
            return;
        }
        self.sampled = Some((doc.version(), now));
        let snap = doc.snapshot();
        let d = self.dialect;
        let (tx, rx) = mpsc::channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            let w = myedit_csv::analyze::sample_widths(&snap, &d, MAX_AUTO_W as usize);
            let _ = tx.send(w);
            c.request_repaint();
        });
        self.sample = Some(rx);
    }

    /// Byte ranges of the selected cells' values (at most
    /// [`MAX_SYNC_ROWS`] rows), primary = the cursor cell, for the editor's
    /// multiple selections.
    pub fn selection_ranges(
        &self,
        doc: &Document,
        report: Option<&Report>,
    ) -> (Vec<Range<u64>>, usize, bool) {
        let d = self.dialect;
        let cols = self.selected_columns();
        let (first, last) = if self.sel_cols.is_empty() {
            self.row_span()
        } else {
            let start = if d.header { 1 } else { 0 };
            (record_start_line(doc, start, &d, report), u64::MAX)
        };
        let mut out = Vec::new();
        let mut primary = 0;
        let mut line = first;
        let mut cut = false;
        'outer: loop {
            let rows = read_rows(doc, line, 256, &d);
            if rows.is_empty() {
                break;
            }
            for r in &rows {
                if r.line > last {
                    break 'outer;
                }
                if out.len() / cols.len().max(1) >= MAX_SYNC_ROWS {
                    cut = true;
                    break 'outer;
                }
                for &c in &cols {
                    if let Some(rg) = r.value_range(c, &d) {
                        if r.line == self.cur.line && c == self.cur.col {
                            primary = out.len();
                        }
                        out.push(rg);
                    }
                }
                line = r.line + r.lines;
            }
        }
        (out, primary, cut)
    }

    /// The selected cells as tab-separated text (rectangle), or `None`
    /// with a whole-column selection (copied by a background job).
    pub fn copy_text(&self, doc: &Document) -> Option<String> {
        if !self.sel_cols.is_empty() {
            return None;
        }
        let d = self.dialect;
        let tsv = CsvDialect {
            delimiter: b'\t',
            ..d
        };
        let (first, last) = self.row_span();
        let (c0, c1) = (
            self.anchor.col.min(self.cur.col),
            self.anchor.col.max(self.cur.col),
        );
        let rows = read_rows(doc, first, (last - first + 1).min(100_000) as usize, &d);
        let mut out = String::new();
        for r in rows.iter().filter(|r| r.line <= last) {
            let vals: Vec<String> = (c0..=c1).map(|c| r.value(c, &d)).collect();
            out.push_str(&myedit_csv::record::format_record(&vals, &tsv));
            out.push('\n');
        }
        if rows.len() == 1 && c0 == c1 {
            out.pop();
            return Some(rows[0].value(c0, &d));
        }
        Some(out)
    }

    /// Writes `value` into cell `pos` (quoted as needed) as one undo step.
    pub fn set_cell(&self, doc: &mut Document, pos: CellPos, value: &str) -> Result<bool, String> {
        self.edit_rows(doc, pos.line, 1, |_, row| {
            row.set(pos.col, value.to_string());
        })
    }

    /// Rewrites `n` records from line `line` with `f(k, row)`, replacing
    /// only the records that change, as one undo step. Records missing at
    /// the end are appended.
    pub fn edit_rows(
        &self,
        doc: &mut Document,
        line: u64,
        n: usize,
        mut f: impl FnMut(usize, &mut Row),
    ) -> Result<bool, String> {
        let d = self.dialect;
        let rows = read_rows(doc, line, n, &d);
        let mut edits: Vec<(Range<u64>, String)> = Vec::new();
        for (k, r) in rows.iter().enumerate() {
            let mut row = r.row(&d);
            f(k, &mut row);
            let mut out = Vec::new();
            row.write(&d, &d, &mut out);
            if out != r.bytes {
                edits.push((
                    r.start..r.start + r.bytes.len() as u64,
                    String::from_utf8_lossy(&out).into_owned(),
                ));
            }
        }
        // New records past the end of the document.
        if rows.len() < n {
            let mut text = String::new();
            let len = doc.byte_len();
            let eol = doc.newline();
            let ends_with_eol = len > 0 && doc.bytes(len - 1..len).first() == Some(&b'\n');
            if len > 0 && !ends_with_eol {
                text.push_str(eol);
            }
            for k in rows.len()..n {
                let mut row = Row::default();
                f(k, &mut row);
                let mut out = Vec::new();
                row.write(&d, &d, &mut out);
                text.push_str(&String::from_utf8_lossy(&out));
                text.push_str(eol);
            }
            edits.push((len..len, text));
        }
        if edits.is_empty() {
            return Ok(false);
        }
        doc.break_undo_coalescing();
        let r = doc.apply_edits(&edits);
        doc.break_undo_coalescing();
        r.map_err(edit_error_text)?;
        Ok(true)
    }

    /// Clears the cells of the rectangle (one undo step).
    pub fn clear_cells(&self, doc: &mut Document) -> Result<bool, String> {
        let (first, last) = self.row_span();
        let (c0, c1) = (
            self.anchor.col.min(self.cur.col),
            self.anchor.col.max(self.cur.col),
        );
        let n = self.rows_between(doc, first, last);
        self.edit_rows(doc, first, n, |_, row| {
            for c in c0..=c1 {
                if c < row.len() {
                    row.set(c, String::new());
                }
            }
        })
    }

    fn rows_between(&self, doc: &Document, first: u64, last: u64) -> usize {
        read_rows(
            doc,
            first,
            ((last - first) + 1).min(1_000_000) as usize,
            &self.dialect,
        )
        .iter()
        .filter(|r| r.line <= last)
        .count()
    }

    /// Pastes `text` at the cursor: one value fills every selected cell;
    /// several (tab or CSV separated, several lines) overwrite a rectangle
    /// from the cursor, adding records at the end if needed.
    pub fn paste(&mut self, doc: &mut Document, text: &str) -> Result<bool, String> {
        let d = self.dialect;
        let pd = if text.contains('\t') {
            CsvDialect {
                delimiter: b'\t',
                ..d
            }
        } else {
            d
        };
        let rows = myedit_csv::record::parse_text(text, &pd);
        if rows.is_empty() {
            return Ok(false);
        }
        if rows.len() == 1 && rows[0].len() == 1 {
            let v = rows[0][0].clone();
            let (first, last) = self.row_span();
            let (c0, c1) = (
                self.anchor.col.min(self.cur.col),
                self.anchor.col.max(self.cur.col),
            );
            let n = self.rows_between(doc, first, last).max(1);
            return self.edit_rows(doc, first, n, |_, row| {
                for c in c0..=c1 {
                    row.set(c, v.clone());
                }
            });
        }
        let at = self.cur;
        let r = self.edit_rows(doc, at.line, rows.len(), |k, row| {
            for (j, v) in rows[k].iter().enumerate() {
                row.set(at.col + j, v.clone());
            }
        });
        let w = rows.iter().map(Vec::len).max().unwrap_or(1);
        self.anchor = at;
        let lines = read_rows(doc, at.line, rows.len(), &d);
        if let Some(l) = lines.last() {
            self.cur = CellPos {
                line: l.line,
                col: at.col + w - 1,
            };
        }
        r
    }

    // ------------------------------------------------------------------
    // Navigation
    // ------------------------------------------------------------------

    fn next_record_line(&self, doc: &Document, line: u64) -> Option<u64> {
        let r = read_rows(doc, line, 2, &self.dialect);
        r.get(1).map(|x| x.line)
    }

    fn prev_record_line(&self, doc: &Document, line: u64, report: Option<&Report>) -> Option<u64> {
        if line == 0 {
            return None;
        }
        Some(record_start_line(doc, line - 1, &self.dialect, report))
    }

    fn last_record_line(&self, doc: &Document, report: Option<&Report>) -> u64 {
        let lc = doc.line_count();
        let n = lc.known.max(1);
        let mut l = n - 1;
        // A final empty line (trailing terminator) is not a record.
        if l > 0 && doc.line_len(l) == Some(0) {
            l -= 1;
        }
        record_start_line(doc, l, &self.dialect, report)
    }

    fn move_rows(&self, doc: &Document, from: u64, n: i64, report: Option<&Report>) -> u64 {
        if n > 0 {
            let rows = read_rows(doc, from, n as usize + 1, &self.dialect);
            rows.last().map_or(from, |r| r.line)
        } else {
            let mut l = from;
            for _ in 0..(-n) {
                match self.prev_record_line(doc, l, report) {
                    Some(p) => l = p,
                    None => break,
                }
            }
            l
        }
    }

    fn row_len(&self, doc: &Document, line: u64) -> usize {
        read_rows(doc, line, 1, &self.dialect)
            .first()
            .map_or(1, |r| r.spans.len())
    }

    fn visible_col(&self, c: usize, dir: i64, ncols: usize) -> usize {
        let mut c = c as i64;
        loop {
            c += dir;
            if c < 0 {
                return self.first_visible_col();
            }
            if c as usize >= ncols {
                return self.cur.col;
            }
            if !self.hidden.contains(&(c as usize)) {
                return c as usize;
            }
        }
    }

    fn first_visible_col(&self) -> usize {
        (0..).find(|c| !self.hidden.contains(c)).unwrap_or(0)
    }

    /// A key press handled as if typed in the grid (scripts, e2e).
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn press(
        &mut self,
        doc: &mut Document,
        key: Key,
        m: egui::Modifiers,
        report: Option<&Report>,
    ) -> CsvOutput {
        let mut out = CsvOutput::default();
        self.handle_key(doc, key, m, report, None, &mut out);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_key(
        &mut self,
        doc: &mut Document,
        key: Key,
        m: egui::Modifiers,
        report: Option<&Report>,
        read_only: Option<&str>,
        out: &mut CsvOutput,
    ) {
        let ncols = self.ncols.max(1);
        let ext = m.shift;
        let cur = self.cur;
        let mut goto = |s: &mut CsvView, p: CellPos, extend: bool| {
            s.goto(p, extend);
            out.selection_changed = true;
        };
        match key {
            Key::ArrowRight if m.command => {
                let n = self.row_len(doc, cur.line).max(1);
                goto(self, CellPos { col: n - 1, ..cur }, ext);
            }
            Key::ArrowLeft if m.command => goto(
                self,
                CellPos {
                    col: self.first_visible_col(),
                    ..cur
                },
                ext,
            ),
            Key::ArrowUp if m.command => {
                let first = if self.dialect.header {
                    self.next_record_line(doc, 0).unwrap_or(0)
                } else {
                    0
                };
                let line = if cur.line > first { first } else { 0 };
                goto(self, CellPos { line, ..cur }, ext);
            }
            Key::ArrowDown if m.command => {
                let line = self.last_record_line(doc, report);
                goto(self, CellPos { line, ..cur }, ext);
            }
            Key::ArrowRight => {
                let c = self.visible_col(cur.col, 1, ncols);
                goto(self, CellPos { col: c, ..cur }, ext);
            }
            Key::ArrowLeft => {
                let c = self.visible_col(cur.col, -1, ncols);
                goto(self, CellPos { col: c, ..cur }, ext);
            }
            Key::ArrowDown => {
                if let Some(l) = self.next_record_line(doc, cur.line) {
                    goto(self, CellPos { line: l, ..cur }, ext);
                }
            }
            Key::ArrowUp => {
                if let Some(l) = self.prev_record_line(doc, cur.line, report) {
                    goto(self, CellPos { line: l, ..cur }, ext);
                }
            }
            Key::PageDown => {
                let l = self.move_rows(
                    doc,
                    cur.line,
                    self.page_rows.saturating_sub(2).max(1) as i64,
                    report,
                );
                goto(self, CellPos { line: l, ..cur }, ext);
            }
            Key::PageUp => {
                let l = self.move_rows(
                    doc,
                    cur.line,
                    -(self.page_rows.saturating_sub(2).max(1) as i64),
                    report,
                );
                goto(self, CellPos { line: l, ..cur }, ext);
            }
            Key::Home if m.command => goto(
                self,
                CellPos {
                    line: 0,
                    col: self.first_visible_col(),
                },
                ext,
            ),
            Key::End if m.command => {
                let line = self.last_record_line(doc, report);
                let col = self.row_len(doc, line).max(1) - 1;
                goto(self, CellPos { line, col }, ext);
            }
            Key::Home => goto(
                self,
                CellPos {
                    col: self.first_visible_col(),
                    ..cur
                },
                ext,
            ),
            Key::End => {
                let n = self.row_len(doc, cur.line).max(1);
                goto(self, CellPos { col: n - 1, ..cur }, ext);
            }
            Key::Tab => {
                if m.shift {
                    if cur.col > self.first_visible_col() {
                        let c = self.visible_col(cur.col, -1, ncols);
                        goto(self, CellPos { col: c, ..cur }, false);
                    } else if let Some(l) = self.prev_record_line(doc, cur.line, report) {
                        let n = self.row_len(doc, l).max(1);
                        goto(
                            self,
                            CellPos {
                                line: l,
                                col: n - 1,
                            },
                            false,
                        );
                    }
                } else {
                    let n = self.row_len(doc, cur.line).max(ncols);
                    if cur.col + 1 < n {
                        let c = self.visible_col(cur.col, 1, n);
                        goto(self, CellPos { col: c, ..cur }, false);
                    } else if let Some(l) = self.next_record_line(doc, cur.line) {
                        goto(
                            self,
                            CellPos {
                                line: l,
                                col: self.first_visible_col(),
                            },
                            false,
                        );
                    }
                }
            }
            Key::Enter if m.alt => out.actions.push(CsvAction::EditCellDialog),
            Key::Enter => {
                let l = if m.shift {
                    self.prev_record_line(doc, cur.line, report)
                } else {
                    self.next_record_line(doc, cur.line)
                };
                if let Some(l) = l {
                    goto(self, CellPos { line: l, ..cur }, false);
                }
            }
            Key::F2 => self.start_edit(doc, None),
            Key::Delete | Key::Backspace if m.is_none() => {
                if let Some(r) = read_only {
                    out.message = Some(r.to_string());
                    return;
                }
                if !self.sel_cols.is_empty() {
                    out.actions.push(CsvAction::Command("csv.clear_columns"));
                    return;
                }
                match self.clear_cells(doc) {
                    Ok(e) => out.edited |= e,
                    Err(e) => out.message = Some(e),
                }
                if key == Key::Backspace {
                    self.start_edit(doc, Some(String::new()));
                }
            }
            Key::A if m.command => {
                self.anchor = CellPos { line: 0, col: 0 };
                let line = self.last_record_line(doc, report);
                self.cur = CellPos {
                    line,
                    col: ncols - 1,
                };
                self.sel_cols.clear();
                out.selection_changed = true;
            }
            Key::Escape if !self.sel_cols.is_empty() || self.anchor != self.cur => {
                self.anchor = self.cur;
                self.sel_cols.clear();
                out.selection_changed = true;
            }
            _ => {}
        }
    }

    /// Starts inline editing of the cursor cell (`text`: replace its value
    /// with this, e.g. the first typed character).
    pub fn start_edit(&mut self, doc: &Document, text: Option<String>) {
        let v = match text {
            Some(t) => t,
            None => read_rows(doc, self.cur.line, 1, &self.dialect)
                .first()
                .map(|r| r.value(self.cur.col, &self.dialect))
                .unwrap_or_default(),
        };
        self.anchor = self.cur;
        self.sel_cols.clear();
        self.edit = Some(InlineEdit {
            pos: self.cur,
            text: v,
            focus: true,
        });
        self.reveal = true;
    }

    /// Value of the cursor cell.
    pub fn current_value(&self, doc: &Document) -> String {
        read_rows(doc, self.cur.line, 1, &self.dialect)
            .first()
            .map(|r| r.value(self.cur.col, &self.dialect))
            .unwrap_or_default()
    }

    // ------------------------------------------------------------------
    // Drawing
    // ------------------------------------------------------------------

    pub fn show(&mut self, ui: &mut Ui, doc: &mut Document, cfg: &CsvConfig) -> CsvOutput {
        let mut out = CsvOutput::default();
        let ctx = ui.ctx().clone();
        self.poll_sample(&ctx, doc);
        if self.sample.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let d = self.dialect;
        let id = Self::id(cfg.pane);
        let font = FontId::monospace(cfg.font_size);
        let (row_h, char_w) = ctx.fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, 'M')));
        let row_h = row_h + 4.0;
        let rect = ui.available_rect_before_wrap();
        ui.allocate_rect(rect, Sense::hover());
        let lc = doc.line_count();
        let total_lines = lc.known.max(lc.estimated).max(1);
        let gutter_w = (crate::editor::digits(total_lines) as f32 + 1.5) * char_w + 6.0;
        let header_h = row_h + 2.0;
        let grid = Rect::from_min_max(
            rect.min,
            pos2(rect.right() - SCROLLBAR, rect.bottom() - SCROLLBAR),
        );
        let vbar = Rect::from_min_max(
            pos2(grid.right(), rect.top()),
            pos2(rect.right(), grid.bottom()),
        );
        let hbar = Rect::from_min_max(
            pos2(grid.left() + gutter_w, grid.bottom()),
            pos2(grid.right(), rect.bottom()),
        );

        // Frozen rows: the first records of the document.
        let frozen: Vec<VisRow> = if self.frozen_rows > 0 {
            read_rows(doc, 0, self.frozen_rows as usize, &d)
        } else {
            Vec::new()
        };
        if d.header {
            let first = if let Some(f) = frozen.first() {
                f.clone()
            } else {
                read_rows(doc, 0, 1, &d)
                    .into_iter()
                    .next()
                    .unwrap_or(VisRow {
                        line: 0,
                        start: 0,
                        bytes: Vec::new(),
                        spans: Vec::new(),
                        lines: 1,
                    })
            };
            self.names = (0..first.spans.len()).map(|c| first.value(c, &d)).collect();
        } else {
            self.names.clear();
        }
        let body_first_line = frozen.last().map_or(0, |r| r.line + r.lines);
        let body_top = grid.top() + header_h + frozen.len() as f32 * row_h;
        let vis_rows = (((grid.bottom() - body_top) / row_h).floor() as usize).max(1);
        self.page_rows = vis_rows;
        if self.top_line < body_first_line {
            self.top_line = body_first_line;
        }

        // Focus and input.
        let resp = ui.interact(grid, id, Sense::click_and_drag());
        if cfg.passive {
            out.activated = cfg.interactive && (resp.clicked() || resp.drag_started());
        } else if (cfg.request_focus && self.edit.is_none())
            || resp.clicked()
            || resp.drag_started()
        {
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
                        escape: true,
                    },
                )
            });
        }

        // Wheel.
        if ui.rect_contains_pointer(rect) && cfg.interactive {
            let (dx, dy, shift) = ui.input(|i| {
                (
                    i.smooth_scroll_delta.x,
                    i.smooth_scroll_delta.y,
                    i.modifiers.shift,
                )
            });
            if shift && dy != 0.0 {
                self.scroll_x = (self.scroll_x - dy).max(0.0);
            } else {
                if dx != 0.0 {
                    self.scroll_x = (self.scroll_x - dx).max(0.0);
                }
                if dy != 0.0 {
                    self.wheel_px -= dy;
                    let n = (self.wheel_px / row_h).trunc();
                    self.wheel_px -= n * row_h;
                    if n != 0.0 {
                        let l = self.move_rows(doc, self.top_line, n as i64, cfg.report);
                        self.top_line = l.max(body_first_line);
                    }
                }
            }
        }

        // Keyboard (not while the inline editor has the keys).
        if self.pending_edit {
            self.pending_edit = false;
            if cfg.read_only.is_none() {
                self.start_edit(doc, None);
            }
        }
        if focused && self.edit.is_none() {
            let events = ui.input(|i| i.events.clone());
            for ev in events {
                match ev {
                    Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => self.handle_key(doc, key, modifiers, cfg.report, cfg.read_only, &mut out),
                    Event::Text(t) => {
                        if let Some(r) = cfg.read_only {
                            out.message = Some(r.to_string());
                        } else if !t.chars().all(char::is_control) {
                            self.start_edit(doc, Some(t));
                        }
                    }
                    Event::Copy | Event::Cut => {
                        let cut = matches!(ev, Event::Cut);
                        match self.copy_text(doc) {
                            Some(t) => {
                                ctx.copy_text(t);
                                if cut {
                                    if let Some(r) = cfg.read_only {
                                        out.message = Some(r.to_string());
                                    } else {
                                        match self.clear_cells(doc) {
                                            Ok(e) => out.edited |= e,
                                            Err(e) => out.message = Some(e),
                                        }
                                    }
                                }
                            }
                            None => out.actions.push(CsvAction::Command(if cut {
                                "csv.cut_columns"
                            } else {
                                "csv.copy_columns"
                            })),
                        }
                    }
                    Event::Paste(t) => {
                        if let Some(r) = cfg.read_only {
                            out.message = Some(r.to_string());
                        } else {
                            match self.paste(doc, &t) {
                                Ok(e) => {
                                    out.edited |= e;
                                    out.selection_changed = true;
                                }
                                Err(e) => out.message = Some(e),
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Rows of the body.
        self.top_line = record_start_line(doc, self.top_line, &d, cfg.report).max(body_first_line);
        let mut rows = read_rows(doc, self.top_line, vis_rows + 1, &d);
        // Keep the cursor visible.
        if self.reveal {
            self.reveal = false;
            let cur_line = self.cur.line;
            if cur_line >= body_first_line {
                let inside = rows.iter().take(vis_rows).any(|r| r.line == cur_line);
                if !inside {
                    if cur_line < self.top_line {
                        self.top_line = cur_line;
                    } else {
                        self.top_line = self
                            .move_rows(doc, cur_line, -(vis_rows as i64 - 1), cfg.report)
                            .max(body_first_line);
                    }
                    rows = read_rows(doc, self.top_line, vis_rows + 1, &d);
                }
            }
        }

        // Columns.
        let mut ncols = self.names.len();
        for r in frozen.iter().chain(rows.iter()) {
            ncols = ncols.max(r.spans.len());
            for (c, s) in r.spans.iter().enumerate() {
                if c >= self.auto.len() {
                    self.auto.resize(c + 1, 0);
                }
                let v = if self.show_raw {
                    r.raw(c)
                } else {
                    myedit_csv::record::decode_str(&r.bytes[s.range()], d.quote).into_owned()
                };
                let w = v
                    .lines()
                    .map(|l| l.chars().count())
                    .max()
                    .unwrap_or(0)
                    .min(MAX_AUTO_W as usize) as u16;
                if w > self.auto[c] {
                    self.auto[c] = w;
                }
            }
        }
        // The header bar shows "label name": room for both.
        for c in 0..self.names.len() {
            let need = (column_label(c, self.labels).len() + 1 + self.names[c].chars().count())
                .min(MAX_AUTO_W as usize) as u16;
            if c >= self.auto.len() {
                self.auto.resize(c + 1, 0);
            }
            self.auto[c] = self.auto[c].max(need);
        }
        ncols = ncols.max(self.cur.col + 1).max(1);
        self.ncols = ncols;
        let col_px = |s: &CsvView, c: usize| s.width_chars(c) * char_w + 2.0 * CELL_PAD;
        let frozen_cols: Vec<usize> = (0..ncols.min(self.frozen_cols as usize))
            .filter(|c| !self.hidden.contains(c))
            .collect();
        let frozen_w: f32 = frozen_cols.iter().map(|&c| col_px(self, c)).sum();
        let x0 = grid.left() + gutter_w;
        let scroll_left = x0 + frozen_w;
        let total_w: f32 = (self.frozen_cols as usize..ncols)
            .filter(|c| !self.hidden.contains(c))
            .map(|c| col_px(self, c))
            .sum();
        let view_w = (grid.right() - scroll_left).max(1.0);
        let max_sx = (total_w - view_w + char_w * 4.0).max(0.0);
        // Reveal the cursor column horizontally.
        if out.selection_changed || self.edit.as_ref().is_some_and(|e| e.focus) {
            let c = self.cur.col;
            if c >= self.frozen_cols as usize && !self.hidden.contains(&c) {
                let left: f32 = (self.frozen_cols as usize..c)
                    .filter(|x| !self.hidden.contains(x))
                    .map(|x| col_px(self, x))
                    .sum();
                let w = col_px(self, c);
                if left < self.scroll_x {
                    self.scroll_x = left;
                } else if left + w > self.scroll_x + view_w {
                    self.scroll_x = left + w - view_w;
                }
            }
        }
        self.scroll_x = self.scroll_x.clamp(0.0, max_sx);
        // Column x ranges on screen.
        let mut xs: Vec<(usize, f32, f32)> = Vec::new();
        let mut x = x0;
        for &c in &frozen_cols {
            let w = col_px(self, c);
            xs.push((c, x, x + w));
            x += w;
        }
        let mut x = scroll_left - self.scroll_x;
        for c in self.frozen_cols as usize..ncols {
            if self.hidden.contains(&c) {
                continue;
            }
            let w = col_px(self, c);
            if x + w >= scroll_left && x <= grid.right() {
                xs.push((c, x, x + w));
            }
            x += w;
            if x > grid.right() {
                break;
            }
        }
        let col_at = |px: f32| -> Option<(usize, f32, f32)> {
            xs.iter().copied().find(|(_, a, b)| px >= *a && px < *b)
        };

        // Row y positions: frozen then body.
        let mut ys: Vec<(VisRow, f32)> = Vec::new();
        let mut y = grid.top() + header_h;
        for r in &frozen {
            ys.push((r.clone(), y));
            y += row_h;
        }
        for r in rows.iter().take(vis_rows) {
            ys.push((r.clone(), y));
            y += row_h;
        }
        let row_at =
            |py: f32| -> Option<usize> { ys.iter().position(|(_, y)| py >= *y && py < *y + row_h) };

        // Mouse: header bar (select / resize columns), cells.
        let header_rect = Rect::from_min_max(
            pos2(x0, grid.top()),
            pos2(grid.right(), grid.top() + header_h),
        );
        let hresp = ui.interact(header_rect, id.with("hdr"), Sense::click_and_drag());
        let pointer = ui.input(|i| i.pointer.interact_pos());
        let (shift, command) = ui.input(|i| (i.modifiers.shift, i.modifiers.command));
        if cfg.interactive && !cfg.passive {
            if let Some(p) = hresp.hover_pos() {
                let near = xs.iter().find(|(_, _, b)| (p.x - b).abs() < 4.0);
                if near.is_some() || self.resize.is_some() {
                    ctx.set_cursor_icon(CursorIcon::ResizeHorizontal);
                }
            }
            if hresp.drag_started() {
                if let Some(p) = pointer {
                    if let Some((c, a, b)) =
                        xs.iter().copied().find(|(_, _, b)| (p.x - b).abs() < 4.0)
                    {
                        self.resize = Some((c, p.x, (b - a)));
                    }
                }
            }
            if let (Some((c, sx, sw)), Some(p)) = (self.resize, pointer) {
                if hresp.dragged() {
                    let w = ((sw + p.x - sx - 2.0 * CELL_PAD) / char_w).clamp(1.0, 400.0);
                    self.widths.insert(c, w);
                }
            }
            if hresp.drag_stopped() {
                self.resize = None;
            }
            if hresp.double_clicked() {
                if let Some(p) = pointer {
                    if let Some((c, _, _)) =
                        xs.iter().copied().find(|(_, _, b)| (p.x - b).abs() < 4.0)
                    {
                        self.widths.remove(&c);
                    }
                }
            } else if hresp.clicked() && self.resize.is_none() {
                if let Some((c, _, _)) = pointer.and_then(|p| col_at(p.x)) {
                    let mut cols = if command {
                        self.sel_cols.clone()
                    } else {
                        BTreeSet::new()
                    };
                    if shift {
                        let a = self.sel_cols.iter().next().copied().unwrap_or(self.cur.col);
                        cols.extend(a.min(c)..=a.max(c));
                    } else if command && cols.contains(&c) {
                        cols.remove(&c);
                    } else {
                        cols.insert(c);
                    }
                    self.cur.col = c;
                    self.anchor.col = c;
                    self.sel_cols = cols;
                    out.selection_changed = true;
                    out.actions.push(CsvAction::ColumnClicked(c));
                    resp.request_focus();
                }
            }
            hresp.context_menu(|ui| {
                if let Some((c, _, _)) = pointer.and_then(|p| col_at(p.x)) {
                    if !self.sel_cols.contains(&c) {
                        self.sel_cols = std::iter::once(c).collect();
                        self.cur.col = c;
                        self.anchor.col = c;
                        out.selection_changed = true;
                    }
                }
                column_menu(ui, &mut out.actions);
            });
        }
        if cfg.interactive && !cfg.passive {
            let pressed = ui.input(|i| i.pointer.primary_pressed());
            if let Some(p) = resp.interact_pointer_pos() {
                if let (Some(i), Some((c, _, _))) = (row_at(p.y), col_at(p.x)) {
                    let pos = CellPos {
                        line: ys[i].0.line,
                        col: c,
                    };
                    if pressed && !resp.dragged() && resp.contains_pointer() {
                        if self.edit.is_some() {
                            self.commit_edit(doc, cfg.read_only, &mut out);
                        }
                        self.goto(pos, shift);
                        self.press = Some(pos);
                        out.selection_changed = true;
                    } else if resp.dragged() && self.press.is_some() {
                        if self.cur != pos {
                            self.cur = pos;
                            self.sel_cols.clear();
                            out.selection_changed = true;
                        }
                        if p.y > grid.bottom() - row_h {
                            self.top_line = self.move_rows(doc, self.top_line, 1, cfg.report);
                        }
                    }
                }
            }
            if !resp.dragged() && !resp.is_pointer_button_down_on() {
                self.press = None;
            }
            if resp.double_clicked() && cfg.read_only.is_none() {
                self.start_edit(doc, None);
            }
            resp.context_menu(|ui| {
                cell_menu(ui, &mut out.actions);
            });
        }

        // Scrollbars.
        let vresp = ui.interact(vbar, id.with("vbar"), Sense::click_and_drag());
        let max_top = total_lines.saturating_sub(vis_rows as u64 / 2);
        let frac = if max_top == 0 {
            0.0
        } else {
            self.top_line as f64 / max_top as f64
        };
        let (toff, tlen) = scroll::thumb(vbar.height(), frac, vis_rows as f64, total_lines as f64);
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
                let l = (f * max_top as f64).round() as u64;
                self.top_line = record_start_line(doc, l, &d, cfg.report).max(body_first_line);
            }
        } else {
            self.vbar_grab = None;
        }
        let hresp2 = ui.interact(hbar, id.with("hbar"), Sense::click_and_drag());
        let hfrac = if max_sx <= 0.0 {
            0.0
        } else {
            (self.scroll_x / max_sx) as f64
        };
        let (hoff, hlen) = scroll::thumb(
            hbar.width(),
            hfrac,
            view_w as f64,
            (total_w + char_w * 4.0).max(view_w) as f64,
        );
        if hresp2.is_pointer_button_down_on() {
            if let Some(p) = hresp2.interact_pointer_pos() {
                let grab = *self.hbar_grab.get_or_insert_with(|| {
                    let t0 = hbar.left() + hoff;
                    if (t0..=t0 + hlen).contains(&p.x) {
                        p.x - t0
                    } else {
                        hlen / 2.0
                    }
                });
                let f = scroll::fraction_for_thumb(hbar.width(), hlen, p.x - grab - hbar.left());
                self.scroll_x = (f as f32 * max_sx).clamp(0.0, max_sx);
            }
        } else {
            self.hbar_grab = None;
        }

        // Paint.
        let vis = ui.visuals().clone();
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, vis.extreme_bg_color);
        let fg = vis.text_color();
        let weak = vis.weak_text_color();
        let line_col = vis
            .widgets
            .noninteractive
            .bg_stroke
            .color
            .gamma_multiply(0.8);
        let sel_bg = vis.selection.bg_fill.gamma_multiply(0.55);
        let head_bg = vis.faint_bg_color;
        let dark = vis.dark_mode;
        let tint = |c: usize| -> Color32 {
            if c % 2 == 1 {
                if dark {
                    Color32::from_white_alpha(6)
                } else {
                    Color32::from_black_alpha(6)
                }
            } else {
                Color32::TRANSPARENT
            }
        };
        let (r0, r1) = self.row_span();
        let (c0, c1) = (
            self.anchor.col.min(self.cur.col),
            self.anchor.col.max(self.cur.col),
        );
        let selected = |line: u64, c: usize| -> bool {
            if !self.sel_cols.is_empty() {
                self.sel_cols.contains(&c)
            } else {
                line >= r0 && line <= r1 && c >= c0 && c <= c1
            }
        };
        let num_col = Color32::from_rgb(
            if dark { 120 } else { 30 },
            if dark { 170 } else { 90 },
            if dark { 255 } else { 190 },
        );
        let frozen_bottom = grid.top() + header_h + frozen.len() as f32 * row_h;
        let body_clip = Rect::from_min_max(pos2(scroll_left, grid.top()), grid.max);
        for (ri, (r, y)) in ys.iter().enumerate() {
            let is_frozen = ri < frozen.len();
            let is_header_row = d.header && r.line == 0;
            let row_rect = Rect::from_min_max(pos2(x0, *y), pos2(grid.right(), y + row_h));
            if is_frozen {
                painter.rect_filled(row_rect, 0.0, head_bg);
            }
            // Gutter: line number.
            let gut = Rect::from_min_max(pos2(grid.left(), *y), pos2(x0, y + row_h));
            painter.rect_filled(gut, 0.0, head_bg);
            let mark = cfg.problem_lines.contains(&r.line);
            painter.text(
                pos2(x0 - 4.0, y + row_h / 2.0),
                Align2::RIGHT_CENTER,
                (r.line + 1).to_string(),
                font.clone(),
                if mark {
                    vis.error_fg_color
                } else if r.line == self.cur.line {
                    fg
                } else {
                    weak
                },
            );
            for &(c, a, b) in &xs {
                let clip = if c < self.frozen_cols as usize {
                    Rect::from_min_max(pos2(a, *y), pos2(b, y + row_h))
                } else {
                    Rect::from_min_max(
                        pos2(a.max(scroll_left), *y),
                        pos2(b.min(grid.right()), y + row_h),
                    )
                };
                if clip.width() <= 0.0 {
                    continue;
                }
                let cell = Rect::from_min_max(pos2(a, *y), pos2(b, y + row_h));
                let p = painter.with_clip_rect(clip.intersect(if c < self.frozen_cols as usize {
                    grid
                } else {
                    body_clip
                }));
                if !is_frozen {
                    p.rect_filled(cell, 0.0, tint(c));
                }
                if selected(r.line, c) {
                    p.rect_filled(cell, 0.0, sel_bg);
                }
                if c < r.spans.len() {
                    let text = if self.show_raw {
                        r.raw(c)
                    } else {
                        r.value(c, &d)
                    };
                    let shown: String = text
                        .replace("\r\n", "\n")
                        .chars()
                        .take(400)
                        .map(|ch| match ch {
                            '\n' => '⏎',
                            '\r' => '␍',
                            '\t' => '→',
                            c if c.is_control() => '·',
                            c => c,
                        })
                        .collect();
                    let numeric = !is_header_row
                        && myedit_csv::values::parse_number(&text, d.decimal_comma).is_some();
                    let (anchor, px) = if numeric {
                        (Align2::RIGHT_CENTER, b - CELL_PAD)
                    } else {
                        (Align2::LEFT_CENTER, a + CELL_PAD)
                    };
                    let color = if is_header_row {
                        vis.strong_text_color()
                    } else if numeric {
                        num_col
                    } else {
                        fg
                    };
                    p.text(
                        pos2(px, y + row_h / 2.0),
                        anchor,
                        shown,
                        font.clone(),
                        color,
                    );
                }
                // Cell separators.
                p.vline(b - 0.5, *y..=y + row_h, Stroke::new(1.0, line_col));
                if self.cur.line == r.line && self.cur.col == c && self.sel_cols.is_empty() {
                    p.rect_stroke(
                        cell.shrink(1.0),
                        0.0,
                        Stroke::new(if focused { 2.0 } else { 1.0 }, vis.selection.stroke.color),
                        egui::StrokeKind::Inside,
                    );
                }
            }
            painter.hline(
                x0..=grid.right(),
                y + row_h - 0.5,
                Stroke::new(1.0, line_col),
            );
        }
        if !frozen.is_empty() {
            painter.hline(
                grid.left()..=grid.right(),
                frozen_bottom,
                Stroke::new(2.0, line_col),
            );
        }
        if !frozen_cols.is_empty() {
            painter.vline(
                scroll_left,
                grid.top()..=grid.bottom(),
                Stroke::new(2.0, line_col),
            );
        }
        // Header bar.
        let hb = Rect::from_min_max(grid.min, pos2(grid.right(), grid.top() + header_h));
        painter.rect_filled(hb, 0.0, head_bg);
        let small = FontId::proportional((cfg.font_size * 0.8).max(8.0));
        for &(c, a, b) in &xs {
            let clip = if c < self.frozen_cols as usize {
                Rect::from_min_max(pos2(a, hb.top()), pos2(b, hb.bottom()))
            } else {
                Rect::from_min_max(
                    pos2(a.max(scroll_left), hb.top()),
                    pos2(b.min(grid.right()), hb.bottom()),
                )
            };
            if clip.width() <= 0.0 {
                continue;
            }
            let p = painter.with_clip_rect(clip);
            let full = Rect::from_min_max(pos2(a, hb.top()), pos2(b, hb.bottom()));
            if self.sel_cols.contains(&c) || (self.sel_cols.is_empty() && c >= c0 && c <= c1) {
                p.rect_filled(full, 0.0, sel_bg);
            }
            let label = column_label(c, self.labels);
            let gal = p.layout_no_wrap(label, small.clone(), weak);
            let lw = gal.size().x;
            p.galley(
                pos2(a + CELL_PAD, hb.center().y - gal.size().y / 2.0),
                gal,
                weak,
            );
            if d.header {
                p.text(
                    pos2(a + CELL_PAD * 2.0 + lw, hb.center().y),
                    Align2::LEFT_CENTER,
                    self.name(c),
                    font.clone(),
                    vis.strong_text_color(),
                );
            }
            p.vline(b - 0.5, hb.top()..=hb.bottom(), Stroke::new(1.0, line_col));
        }
        if !self.hidden.is_empty() {
            painter.text(
                pos2(grid.left() + 2.0, hb.center().y),
                Align2::LEFT_CENTER,
                format!("{} ocultas", self.hidden.len()),
                small.clone(),
                weak,
            );
        }
        painter.hline(
            grid.left()..=grid.right(),
            hb.bottom(),
            Stroke::new(1.0, line_col),
        );
        // Scrollbars.
        painter.rect_filled(vbar, 0.0, vis.extreme_bg_color);
        let col = if vresp.hovered() || vresp.is_pointer_button_down_on() {
            vis.widgets.hovered.bg_fill
        } else {
            vis.widgets.inactive.bg_fill
        };
        painter.rect_filled(
            Rect::from_min_size(
                pos2(vbar.left() + 2.0, vbar.top() + toff),
                vec2(vbar.width() - 4.0, tlen),
            ),
            4.0,
            col,
        );
        painter.rect_filled(hbar, 0.0, vis.extreme_bg_color);
        let col = if hresp2.hovered() || hresp2.is_pointer_button_down_on() {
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

        // Inline editor over the cell.
        if let Some(e) = &self.edit {
            let pos = e.pos;
            let cell = ys
                .iter()
                .find(|(r, _)| r.line == pos.line)
                .and_then(|(_, y)| {
                    xs.iter().find(|(c, _, _)| *c == pos.col).map(|(_, a, b)| {
                        Rect::from_min_max(pos2(*a, *y), pos2(b.max(a + 160.0), y + row_h))
                    })
                });
            match cell {
                Some(cell) => {
                    let mut commit = false;
                    let mut cancel = false;
                    let mut move_after: Option<Key> = None;
                    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(cell));
                    let ed = self.edit.as_mut().expect("checked");
                    let r = child.add(
                        TextEdit::singleline(&mut ed.text)
                            .id(id.with("cell-edit"))
                            .font(font.clone())
                            .desired_width(cell.width())
                            .margin(vec2(CELL_PAD - 1.0, 1.0)),
                    );
                    if ed.focus {
                        r.request_focus();
                        ed.focus = false;
                    }
                    let (enter, tab, esc, shift_k) = ui.input(|i| {
                        (
                            i.key_pressed(Key::Enter),
                            i.key_pressed(Key::Tab),
                            i.key_pressed(Key::Escape),
                            i.modifiers.shift,
                        )
                    });
                    if r.lost_focus() {
                        if esc {
                            cancel = true;
                        } else {
                            commit = true;
                            if enter {
                                move_after = Some(if shift_k {
                                    Key::ArrowUp
                                } else {
                                    Key::ArrowDown
                                });
                            } else if tab {
                                move_after = Some(Key::Tab);
                            }
                        }
                    } else if r.has_focus() && tab {
                        commit = true;
                        move_after = Some(Key::Tab);
                    }
                    if commit {
                        self.commit_edit(doc, cfg.read_only, &mut out);
                        resp.request_focus();
                        if let Some(k) = move_after {
                            let m = if shift_k && k == Key::Tab {
                                egui::Modifiers::SHIFT
                            } else {
                                egui::Modifiers::NONE
                            };
                            self.handle_key(doc, k, m, cfg.report, cfg.read_only, &mut out);
                        }
                    } else if cancel {
                        self.edit = None;
                        resp.request_focus();
                    }
                }
                None => {
                    // Scrolled away: keep the value.
                    self.commit_edit(doc, cfg.read_only, &mut out);
                }
            }
        }
        out
    }

    fn commit_edit(&mut self, doc: &mut Document, read_only: Option<&str>, out: &mut CsvOutput) {
        let Some(e) = self.edit.take() else { return };
        if let Some(r) = read_only {
            out.message = Some(r.to_string());
            return;
        }
        match self.set_cell(doc, e.pos, &e.text) {
            Ok(changed) => out.edited |= changed,
            Err(m) => out.message = Some(m),
        }
        self.goto(e.pos, false);
        out.selection_changed = true;
    }
}

/// Context menu of the column header bar.
fn column_menu(ui: &mut Ui, actions: &mut Vec<CsvAction>) {
    let items: &[(&str, &'static str)] = &[
        ("Ordenar A → Z", "csv.sort_asc"),
        ("Ordenar Z → A", "csv.sort_desc"),
        ("Ordenación avanzada…", "csv.sort"),
        ("", ""),
        ("Insertar columna a la izquierda", "csv.insert_left"),
        ("Insertar columna a la derecha", "csv.insert_right"),
        ("Duplicar columnas", "csv.duplicate_columns"),
        ("Eliminar columnas", "csv.delete_columns"),
        ("Mover a la izquierda", "csv.move_left"),
        ("Mover a la derecha", "csv.move_right"),
        ("", ""),
        ("Copiar columnas", "csv.copy_columns"),
        ("Cortar columnas", "csv.cut_columns"),
        ("Pegar columnas", "csv.paste_columns"),
        ("", ""),
        ("Combinar columnas…", "csv.combine"),
        ("Dividir columna…", "csv.split"),
        ("Rellenar columna…", "csv.fill"),
        ("Flash Fill", "csv.flash_fill"),
        ("", ""),
        ("Ocultar columnas", "csv.hide_columns"),
        ("Mostrar todas las columnas", "csv.unhide_columns"),
        ("Restablecer el ancho", "csv.reset_width"),
        ("", ""),
        ("Filtrar por esta columna", "csv.filter_column"),
        ("Consultar en el panel Datos", "csv.datos_column"),
        ("Estadísticas de las columnas", "csv.statistics"),
    ];
    menu_items(ui, items, actions);
}

/// Context menu of the cells.
fn cell_menu(ui: &mut Ui, actions: &mut Vec<CsvAction>) {
    let items: &[(&str, &'static str)] = &[
        ("Editar celda…", "csv.edit_cell"),
        ("Borrar el contenido", "csv.clear_cells"),
        ("", ""),
        ("Seleccionar la columna", "csv.select_column"),
        ("Insertar columna a la izquierda", "csv.insert_left"),
        ("Eliminar columnas", "csv.delete_columns"),
        ("", ""),
        ("Inmovilizar hasta esta celda", "csv.freeze_here"),
        ("Filtrar por esta columna", "csv.filter_column"),
    ];
    menu_items(ui, items, actions);
}

fn menu_items(ui: &mut Ui, items: &[(&str, &'static str)], actions: &mut Vec<CsvAction>) {
    for (label, id) in items {
        if label.is_empty() {
            ui.separator();
        } else if ui.button(*label).clicked() {
            actions.push(CsvAction::Command(id));
            ui.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(t: &str) -> Document {
        Document::from_text(t)
    }

    #[test]
    fn labels() {
        assert_eq!(column_label(0, HeaderLabels::Letters), "A");
        assert_eq!(column_label(25, HeaderLabels::Letters), "Z");
        assert_eq!(column_label(26, HeaderLabels::Letters), "AA");
        assert_eq!(column_label(0, HeaderLabels::Zero), "0");
        assert_eq!(column_label(0, HeaderLabels::One), "1");
    }

    #[test]
    fn rows_and_cell_edits_quote() {
        let mut d0 = doc("a,b\r\n1,\"x\r\ny\"\r\n2,z\r\n");
        let v = CsvView::new(CsvDialect::default());
        let rows = read_rows(&d0, 0, 10, &v.dialect);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].lines, 2);
        assert_eq!(rows[2].line, 3);
        assert_eq!(rows[1].value(1, &v.dialect), "x\r\ny");
        v.set_cell(&mut d0, CellPos { line: 3, col: 1 }, "p,q")
            .unwrap();
        assert_eq!(
            d0.text(0..d0.byte_len()),
            "a,b\r\n1,\"x\r\ny\"\r\n2,\"p,q\"\r\n"
        );
        v.set_cell(&mut d0, CellPos { line: 0, col: 3 }, "d")
            .unwrap();
        assert_eq!(
            d0.text(0..d0.byte_len()),
            "a,b,,d\r\n1,\"x\r\ny\"\r\n2,\"p,q\"\r\n"
        );
        d0.undo();
        assert_eq!(
            d0.text(0..d0.byte_len()),
            "a,b\r\n1,\"x\r\ny\"\r\n2,\"p,q\"\r\n"
        );
    }

    #[test]
    fn paste_rectangle_and_clear() {
        let mut d0 = doc("a,b\n1,2\n");
        let mut v = CsvView::new(CsvDialect::default());
        v.goto(CellPos { line: 1, col: 1 }, false);
        v.paste(&mut d0, "x\ty\nz\tw\n").unwrap();
        assert_eq!(d0.text(0..d0.byte_len()), "a,b\n1,x,y\n,z,w\n");
        assert_eq!(v.copy_text(&d0).unwrap(), "x\ty\nz\tw\n");
        v.clear_cells(&mut d0).unwrap();
        assert_eq!(d0.text(0..d0.byte_len()), "a,b\n1,,\n,,\n");
    }

    #[test]
    fn record_start_with_checkpoints() {
        let t = "h\n\"a\nb\nc\",1\nx,2\n";
        let mut d0 = doc(t);
        let snap = d0.snapshot();
        let rep = myedit_csv::validate::validate(&snap, &CsvDialect::default(), None, None, None);
        assert_eq!(
            record_start_line(&d0, 2, &CsvDialect::default(), Some(&rep)),
            1
        );
        assert_eq!(
            record_start_line(&d0, 4, &CsvDialect::default(), Some(&rep)),
            4
        );
        let mut v = CsvView::new(CsvDialect::default());
        v.goto(CellPos { line: 1, col: 0 }, false);
        let (r, p, cut) = v.selection_ranges(&d0, Some(&rep));
        assert_eq!(r.len(), 1);
        assert_eq!(&t[r[0].start as usize..r[0].end as usize], "a\nb\nc");
        assert_eq!((p, cut), (0, false));
        v.select_columns([1].into_iter().collect());
        let (r, _, _) = v.selection_ranges(&d0, Some(&rep));
        assert_eq!(r.len(), 2);
    }
}
