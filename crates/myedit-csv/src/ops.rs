//! Column tools as streaming record rewrites.
//!
//! An operation is a [`RowOp`]: it sees every record in order as an
//! editable [`Row`] and emits zero or more rows. [`rewrite_plan`] runs it
//! over a snapshot into a [`ReplacePlan`] (installed with
//! `Document::apply_replace_plan` as **one undo step**; memory stays
//! bounded because the new text past 256 MB is spilled to a temp file by
//! the core). [`drive`] runs it into any sink (a new document, the
//! clipboard).
//!
//! Untouched cells are copied byte for byte (their quoting is kept); new
//! or changed values are quoted only when needed (delimiter, quote or line
//! break inside). Blank lines pass through unchanged.

use std::collections::BTreeSet;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64};

use myedit_core::{ReplacePlan, Snapshot};
use myedit_json::CsvDialect;
use regex::Regex;

use crate::record::{decode_str, for_each_record, Cell, RecordRef, Row};
use crate::CsvError;

/// Writes rows, keeping terminators: each row ends with its own (the
/// default one when it has none and another row follows).
pub struct RowSink<'a> {
    emit: &'a mut dyn FnMut(&[u8]),
    in_d: CsvDialect,
    out_d: CsvDialect,
    default_eol: Vec<u8>,
    prev_eol: Option<Vec<u8>>,
    scratch: Vec<u8>,
    rows: u64,
}

impl<'a> RowSink<'a> {
    pub fn new(
        emit: &'a mut dyn FnMut(&[u8]),
        in_d: CsvDialect,
        out_d: CsvDialect,
        default_eol: &[u8],
    ) -> RowSink<'a> {
        RowSink {
            emit,
            in_d,
            out_d,
            default_eol: default_eol.to_vec(),
            prev_eol: None,
            scratch: Vec::new(),
            rows: 0,
        }
    }

    fn sep(&mut self) {
        if let Some(prev) = self.prev_eol.take() {
            if prev.is_empty() {
                (self.emit)(&self.default_eol);
            } else {
                (self.emit)(&prev);
            }
        }
    }

    /// Writes `row` (cells written with the output dialect).
    pub fn push(&mut self, row: &Row) {
        self.sep();
        self.scratch.clear();
        row.write(&self.in_d, &self.out_d, &mut self.scratch);
        (self.emit)(&self.scratch);
        self.prev_eol = Some(row.eol.clone());
        self.rows += 1;
    }

    /// Writes raw record bytes and a terminator as they are.
    pub fn push_raw(&mut self, bytes: &[u8], eol: &[u8]) {
        self.sep();
        (self.emit)(bytes);
        self.prev_eol = Some(eol.to_vec());
        self.rows += 1;
    }

    pub fn default_eol(&self) -> &[u8] {
        &self.default_eol
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Ends the output: the last row keeps its own terminator.
    pub fn end(&mut self) {
        if let Some(prev) = self.prev_eol.take() {
            (self.emit)(&prev);
        }
    }
}

/// A streaming record rewrite.
pub trait RowOp: Send {
    /// Called for every record in order; emits its replacement (default:
    /// the row as modified by [`RowOp::edit`]).
    fn row(&mut self, row: &mut Row, out: &mut RowSink<'_>) -> Result<(), CsvError> {
        self.edit(row)?;
        out.push(row);
        Ok(())
    }

    /// In-place change of one row (used by the default [`RowOp::row`]).
    fn edit(&mut self, _row: &mut Row) -> Result<(), CsvError> {
        Ok(())
    }

    /// Rows held back until the end (stateful operations).
    fn finish(&mut self, _out: &mut RowSink<'_>) -> Result<(), CsvError> {
        Ok(())
    }

    /// Blank records are handed to the op instead of being copied.
    fn wants_blank(&self) -> bool {
        false
    }
}

/// Runs `op` over every record of `snap`, writing to `emit` with `out_d`.
/// `eol` is the terminator of rows that have none (new rows).
#[allow(clippy::too_many_arguments)]
pub fn drive(
    snap: &Snapshot,
    in_d: &CsvDialect,
    out_d: &CsvDialect,
    eol: &[u8],
    op: &mut dyn RowOp,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    emit: &mut dyn FnMut(&[u8]),
) -> Result<u64, CsvError> {
    let mut sink = RowSink::new(emit, *in_d, *out_d, eol);
    let mut row = Row::default();
    let mut err = None;
    let blank = op.wants_blank();
    let done = for_each_record(
        snap,
        0..snap.len(),
        in_d,
        cancel,
        progress,
        |r: RecordRef| {
            if r.bytes.is_empty() && !blank && !(in_d.header && r.index == 0) {
                sink.push_raw(r.bytes, r.eol);
                return true;
            }
            row.load(&r, in_d);
            match op.row(&mut row, &mut sink) {
                Ok(()) => true,
                Err(e) => {
                    err = Some(e);
                    false
                }
            }
        },
    )?;
    if let Some(e) = err {
        return Err(e);
    }
    if !done {
        return Err(CsvError::cancelled());
    }
    op.finish(&mut sink)?;
    sink.end();
    Ok(sink.rows())
}

/// The rewrite of the whole document by `op` as a plan (one undo step).
pub fn rewrite_plan(
    snap: &Snapshot,
    in_d: &CsvDialect,
    out_d: &CsvDialect,
    eol: &[u8],
    op: &mut dyn RowOp,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<ReplacePlan, CsvError> {
    let mut res = Ok(0);
    let plan = snap.plan_replace_stream(0..snap.len(), |emit| {
        res = drive(snap, in_d, out_d, eol, op, cancel, progress, emit);
        match &res {
            Ok(_) => Ok(()),
            Err(e) => Err(io::Error::from(e.clone())),
        }
    });
    res?;
    Ok(plan?)
}

/// Runs `op` into a `String` (small documents, previews, tests).
pub fn rewrite_text(
    snap: &Snapshot,
    in_d: &CsvDialect,
    out_d: &CsvDialect,
    eol: &[u8],
    op: &mut dyn RowOp,
) -> Result<String, CsvError> {
    let mut out = Vec::new();
    drive(snap, in_d, out_d, eol, op, None, None, &mut |b| {
        out.extend_from_slice(b)
    })?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

// ----------------------------------------------------------------------
// Rearranging columns
// ----------------------------------------------------------------------

/// Source of an output column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Src {
    /// Input column (empty when the row is shorter).
    Col(usize),
    /// A new column: `header` in the header row, `value` elsewhere.
    New { header: String, value: String },
}

/// Output columns from input columns: insert, delete, move, duplicate,
/// extract, reorder. Input columns from `rest` on (past the known width)
/// are appended unchanged when `rest` is set.
#[derive(Clone, Debug)]
pub struct Permute {
    pub map: Vec<Src>,
    pub rest: Option<usize>,
}

impl Permute {
    fn identity(width: usize) -> Vec<Src> {
        (0..width).map(Src::Col).collect()
    }

    /// Deletes `cols`.
    pub fn delete(cols: &BTreeSet<usize>, width: usize) -> Permute {
        let width = width.max(cols.iter().next_back().map_or(0, |c| c + 1));
        Permute {
            map: (0..width)
                .filter(|c| !cols.contains(c))
                .map(Src::Col)
                .collect(),
            rest: Some(width),
        }
    }

    /// Inserts a new column before column `at` (at the end when `at >=
    /// width`).
    pub fn insert(at: usize, header: &str, value: &str, width: usize) -> Permute {
        let width = width.max(at);
        let mut map = Self::identity(width);
        map.insert(
            at.min(width),
            Src::New {
                header: header.into(),
                value: value.into(),
            },
        );
        Permute {
            map,
            rest: Some(width),
        }
    }

    /// Moves `cols` (kept in their order) to stand before input column
    /// `before` (`width` = at the end).
    pub fn move_to(cols: &BTreeSet<usize>, before: usize, width: usize) -> Permute {
        let width = width.max(cols.iter().next_back().map_or(0, |c| c + 1));
        let mut map = Vec::with_capacity(width);
        let block: Vec<Src> = cols.iter().map(|&c| Src::Col(c)).collect();
        let mut placed = false;
        for c in 0..width {
            if c == before && !placed {
                map.extend(block.iter().cloned());
                placed = true;
            }
            if !cols.contains(&c) {
                map.push(Src::Col(c));
            }
        }
        if !placed {
            map.extend(block);
        }
        Permute {
            map,
            rest: Some(width),
        }
    }

    /// Moves the block of `cols` one position left (`-1`) or right (`1`).
    pub fn shift(cols: &BTreeSet<usize>, dir: i32, width: usize) -> Option<Permute> {
        let first = *cols.iter().next()?;
        let last = *cols.iter().next_back()?;
        if dir < 0 {
            if first == 0 {
                return None;
            }
            // Before the nearest unselected column on the left.
            let target = (0..first).rev().find(|c| !cols.contains(c))?;
            Some(Self::move_to(cols, target, width))
        } else {
            let target = (last + 1..width).find(|c| !cols.contains(c))?;
            Some(Self::move_to(cols, target + 1, width))
        }
    }

    /// Copies of `cols` right after the last of them.
    pub fn duplicate(cols: &BTreeSet<usize>, width: usize) -> Permute {
        let last = cols.iter().next_back().copied().unwrap_or(0);
        let width = width.max(last + 1);
        let mut map = Self::identity(width);
        let copies: Vec<Src> = cols.iter().map(|&c| Src::Col(c)).collect();
        let at = last + 1;
        map.splice(at..at, copies);
        Permute {
            map,
            rest: Some(width),
        }
    }

    /// Only `cols`, in the given order.
    pub fn extract(cols: &[usize]) -> Permute {
        Permute {
            map: cols.iter().map(|&c| Src::Col(c)).collect(),
            rest: None,
        }
    }
}

impl RowOp for Permute {
    fn edit(&mut self, row: &mut Row) -> Result<(), CsvError> {
        let mut cells = Vec::with_capacity(self.map.len() + 2);
        // Trailing cells made up for source columns the row lacks are not
        // written (a short row stays short).
        let mut real = 0;
        for s in &self.map {
            if matches!(s, Src::New { .. }) || matches!(s, Src::Col(c) if *c < row.cells.len()) {
                real = cells.len() + 1;
            }
            cells.push(match s {
                Src::Col(c) => row
                    .cells
                    .get(*c)
                    .cloned()
                    .unwrap_or_else(|| Cell::Val(String::new())),
                Src::New { header, value } => Cell::Val(if row.header {
                    header.clone()
                } else {
                    value.clone()
                }),
            });
        }
        cells.truncate(real);
        if let Some(w) = self.rest {
            if row.cells.len() > w {
                cells.extend(row.cells[w..].iter().cloned());
            }
        }
        row.cells = cells;
        Ok(())
    }
}

// ----------------------------------------------------------------------
// Combining and splitting
// ----------------------------------------------------------------------

/// Joins the values of `cols` with `sep` into one column placed where the
/// first of them was; the originals are removed unless `keep`.
pub struct Combine {
    pub cols: Vec<usize>,
    pub sep: String,
    /// Header of the new column (`None`: the headers joined with `sep`).
    pub header: Option<String>,
    pub keep: bool,
    pub dialect: CsvDialect,
}

impl RowOp for Combine {
    fn edit(&mut self, row: &mut Row) -> Result<(), CsvError> {
        if self.cols.is_empty() {
            return Ok(());
        }
        let d = self.dialect;
        let joined = match (&self.header, row.header) {
            (Some(h), true) => h.clone(),
            _ => self
                .cols
                .iter()
                .map(|&c| row.value(c, &d).into_owned())
                .collect::<Vec<_>>()
                .join(&self.sep),
        };
        let at = *self.cols.iter().min().expect("non-empty");
        row.pad(at);
        let set: BTreeSet<usize> = self.cols.iter().copied().collect();
        let mut cells = Vec::with_capacity(row.cells.len() + 1);
        let mut joined = Some(joined);
        for (i, c) in row.cells.drain(..).enumerate() {
            if i == at {
                cells.push(Cell::Val(joined.take().unwrap_or_default()));
            }
            if self.keep || !set.contains(&i) {
                cells.push(c);
            }
        }
        if let Some(j) = joined {
            cells.push(Cell::Val(j));
        }
        row.cells = cells;
        Ok(())
    }
}

/// How [`Split`] cuts a value.
#[derive(Clone, Debug)]
pub enum SplitMode {
    /// At each occurrence of a text.
    Delimiter(String),
    /// At each match of a regex, or into its capture groups when it has
    /// some.
    Regex(Regex),
    /// Into pieces of these widths (characters); the last piece takes the
    /// rest.
    Fixed(Vec<usize>),
}

impl SplitMode {
    /// The pieces of `v` (at most `max`; 0 = unlimited).
    pub fn pieces(&self, v: &str, max: usize) -> Vec<String> {
        let lim = if max == 0 { usize::MAX } else { max };
        match self {
            SplitMode::Delimiter(s) if s.is_empty() => vec![v.to_string()],
            SplitMode::Delimiter(s) => v.splitn(lim, s.as_str()).map(String::from).collect(),
            SplitMode::Regex(re) => {
                if re.captures_len() > 1 {
                    match re.captures(v) {
                        Some(c) => (1..c.len())
                            .take(lim)
                            .map(|i| c.get(i).map_or("", |m| m.as_str()).to_string())
                            .collect(),
                        None => vec![v.to_string()],
                    }
                } else {
                    re.splitn(v, lim).map(String::from).collect()
                }
            }
            SplitMode::Fixed(ws) => {
                let chars: Vec<char> = v.chars().collect();
                let mut out = Vec::new();
                let mut at = 0;
                for (i, w) in ws.iter().enumerate() {
                    if at >= chars.len() || out.len() + 1 >= lim {
                        break;
                    }
                    let end = if i + 1 == ws.len() {
                        chars.len()
                    } else {
                        (at + w).min(chars.len())
                    };
                    out.push(chars[at..end].iter().collect());
                    at = end;
                }
                if at < chars.len() {
                    out.push(chars[at..].iter().collect());
                }
                if out.is_empty() {
                    out.push(String::new());
                }
                out
            }
        }
    }
}

/// Splits column `col` into `parts` columns (named `<header>_1`…).
pub struct Split {
    pub col: usize,
    pub mode: SplitMode,
    pub parts: usize,
    pub keep: bool,
    pub dialect: CsvDialect,
}

impl RowOp for Split {
    fn edit(&mut self, row: &mut Row) -> Result<(), CsvError> {
        let n = self.parts.max(1);
        let v = row.value(self.col, &self.dialect).into_owned();
        let mut pieces = if row.header {
            let base = if v.trim().is_empty() {
                format!("col{}", self.col + 1)
            } else {
                v.clone()
            };
            (1..=n).map(|i| format!("{base}_{i}")).collect()
        } else {
            self.mode.pieces(&v, n)
        };
        pieces.resize(n, String::new());
        row.pad(self.col + 1);
        let new: Vec<Cell> = pieces.into_iter().map(Cell::Val).collect();
        if self.keep {
            row.cells.splice(self.col + 1..self.col + 1, new);
        } else {
            row.cells.splice(self.col..self.col + 1, new);
        }
        Ok(())
    }
}

/// Most pieces [`SplitMode::pieces`] gives for a value of `col` (capped at
/// 256), for [`Split::parts`].
pub fn max_split_parts(
    snap: &Snapshot,
    d: &CsvDialect,
    col: usize,
    mode: &SplitMode,
    cancel: Option<&AtomicBool>,
) -> Result<usize, CsvError> {
    let mut max = 1;
    let mut row = Row::default();
    let done = for_each_record(snap, 0..snap.len(), d, cancel, None, |r| {
        if d.header && r.index == 0 {
            return true;
        }
        row.load(&r, d);
        let n = mode.pieces(&row.value(col, d), 257).len();
        max = max.max(n.min(256));
        true
    })?;
    if !done {
        return Err(CsvError::cancelled());
    }
    Ok(max)
}

// ----------------------------------------------------------------------
// Values
// ----------------------------------------------------------------------

/// What [`Fill`] writes.
#[derive(Clone, Debug)]
pub enum FillKind {
    Value(String),
    /// `prefix` + number (zero-padded to `pad` digits) + `suffix`.
    Sequence {
        start: f64,
        step: f64,
        pad: usize,
        prefix: String,
        suffix: String,
        decimal_comma: bool,
    },
}

/// Fills column `col` of the data rows (all, or only the empty cells).
pub struct Fill {
    pub col: usize,
    pub kind: FillKind,
    pub only_empty: bool,
    pub dialect: CsvDialect,
    n: u64,
}

impl Fill {
    pub fn new(col: usize, kind: FillKind, only_empty: bool, dialect: CsvDialect) -> Fill {
        Fill {
            col,
            kind,
            only_empty,
            dialect,
            n: 0,
        }
    }
}

impl RowOp for Fill {
    fn edit(&mut self, row: &mut Row) -> Result<(), CsvError> {
        if row.header {
            return Ok(());
        }
        let k = self.n;
        self.n += 1;
        if self.only_empty && !row.value(self.col, &self.dialect).is_empty() {
            return Ok(());
        }
        let v = match &self.kind {
            FillKind::Value(v) => v.clone(),
            FillKind::Sequence {
                start,
                step,
                pad,
                prefix,
                suffix,
                decimal_comma,
            } => {
                let x = start + step * k as f64;
                let mut n = crate::values::format_number(x, *decimal_comma);
                let neg = n.starts_with('-');
                let digits = n.trim_start_matches('-').len();
                if digits < *pad {
                    let zeros = "0".repeat(pad - digits);
                    n = if neg {
                        format!("-{zeros}{}", &n[1..])
                    } else {
                        format!("{zeros}{n}")
                    };
                }
                format!("{prefix}{n}{suffix}")
            }
        };
        row.set(self.col, v);
        Ok(())
    }
}

/// A per-value function (trim, case, clear…).
pub type CellFn = Box<dyn Fn(&str) -> String + Send>;

/// Applies `f` to the values of `cols` (`None`: every column) of the data
/// rows (the header too when `header`). Unchanged values keep their raw
/// text.
pub struct MapCells {
    pub cols: Option<BTreeSet<usize>>,
    pub header: bool,
    pub f: CellFn,
    pub dialect: CsvDialect,
}

impl RowOp for MapCells {
    fn edit(&mut self, row: &mut Row) -> Result<(), CsvError> {
        if row.header && !self.header {
            return Ok(());
        }
        let n = match &self.cols {
            Some(c) => c.iter().next_back().map_or(0, |m| m + 1),
            None => row.len(),
        };
        for i in 0..n.min(row.len().max(n)) {
            if self.cols.as_ref().is_some_and(|c| !c.contains(&i)) {
                continue;
            }
            if i >= row.len() {
                // Short row: only write when the function makes something
                // of an empty value.
                let v = (self.f)("");
                if !v.is_empty() {
                    row.set(i, v);
                }
                continue;
            }
            let old = row.value(i, &self.dialect);
            let new = (self.f)(&old);
            if new != old {
                row.set(i, new);
            }
        }
        Ok(())
    }
}

/// Trims the values (both sides, start or end).
pub fn trim_fn(kind: i8) -> CellFn {
    Box::new(move |s: &str| match kind {
        k if k < 0 => s.trim_start().to_string(),
        k if k > 0 => s.trim_end().to_string(),
        _ => s.trim().to_string(),
    })
}

/// Replaces line breaks inside values by `with`.
pub fn newline_fn(with: String) -> CellFn {
    Box::new(move |s: &str| {
        if s.contains(['\n', '\r']) {
            s.replace("\r\n", &with).replace(['\n', '\r'], &with)
        } else {
            s.to_string()
        }
    })
}

/// How [`Requote`] writes every cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuoteMode {
    /// Quotes only where needed ("quitar comillas innecesarias").
    Minimal,
    /// Every cell quoted ("entrecomillar todo").
    All,
}

pub struct Requote {
    pub mode: QuoteMode,
    pub dialect: CsvDialect,
}

impl RowOp for Requote {
    fn edit(&mut self, row: &mut Row) -> Result<(), CsvError> {
        for i in 0..row.len() {
            let raw_quoted = matches!(row.cells[i], Cell::Span(s, _) if row.buf.get(s) == Some(&self.dialect.quote));
            let v = row.value(i, &self.dialect).into_owned();
            row.cells[i] = match self.mode {
                QuoteMode::All => Cell::Quoted(v),
                QuoteMode::Minimal if raw_quoted => Cell::Val(v),
                QuoteMode::Minimal => continue,
            };
        }
        Ok(())
    }
}

/// Pads every row to `width` cells ("igualar el número de columnas").
pub struct PadColumns {
    pub width: usize,
}

impl RowOp for PadColumns {
    fn edit(&mut self, row: &mut Row) -> Result<(), CsvError> {
        row.pad(self.width);
        Ok(())
    }
}

/// A row held by [`CombineLines`]: its key, the values of each column,
/// its terminator.
type Held = (Vec<String>, Vec<Vec<String>>, Vec<u8>);

/// Merges consecutive rows whose `keys` columns are equal: the other
/// columns' different values are joined with `sep` ("combinar líneas").
pub struct CombineLines {
    pub keys: Vec<usize>,
    pub sep: String,
    pub dialect: CsvDialect,
    held: Option<Held>,
}

impl CombineLines {
    pub fn new(keys: Vec<usize>, sep: String, dialect: CsvDialect) -> CombineLines {
        CombineLines {
            keys,
            sep,
            dialect,
            held: None,
        }
    }

    fn flush(&mut self, out: &mut RowSink<'_>) {
        if let Some((_, cols, eol)) = self.held.take() {
            let vals: Vec<String> = cols.into_iter().map(|v| v.join(&self.sep)).collect();
            out.push(&Row::from_values(&vals, &eol));
        }
    }
}

impl RowOp for CombineLines {
    fn row(&mut self, row: &mut Row, out: &mut RowSink<'_>) -> Result<(), CsvError> {
        if row.header {
            out.push(row);
            return Ok(());
        }
        let d = self.dialect;
        let vals = row.values(&d);
        let key: Vec<String> = self
            .keys
            .iter()
            .map(|&k| vals.get(k).cloned().unwrap_or_default())
            .collect();
        match &mut self.held {
            Some((k, cols, eol)) if *k == key => {
                for (i, v) in vals.into_iter().enumerate() {
                    if i >= cols.len() {
                        cols.push(vec![v]);
                    } else if !self.keys.contains(&i) && !cols[i].contains(&v) && !v.is_empty() {
                        cols[i].retain(|x| !x.is_empty());
                        cols[i].push(v);
                    }
                }
                *eol = row.eol.clone();
            }
            _ => {
                self.flush(out);
                self.held = Some((
                    key,
                    vals.into_iter().map(|v| vec![v]).collect(),
                    row.eol.clone(),
                ));
            }
        }
        Ok(())
    }

    fn finish(&mut self, out: &mut RowSink<'_>) -> Result<(), CsvError> {
        self.flush(out);
        Ok(())
    }
}

/// Adds a header row (`names`) or removes the first row.
pub enum HeaderOp {
    Add(Vec<String>),
    Remove,
}

impl RowOp for HeaderOp {
    fn row(&mut self, row: &mut Row, out: &mut RowSink<'_>) -> Result<(), CsvError> {
        if row.index == 0 {
            match self {
                HeaderOp::Add(names) => {
                    let eol = if row.eol.is_empty() {
                        out.default_eol().to_vec()
                    } else {
                        row.eol.clone()
                    };
                    out.push(&Row::from_values(names, &eol));
                }
                HeaderOp::Remove => return Ok(()),
            }
        }
        out.push(row);
        Ok(())
    }

    fn wants_blank(&self) -> bool {
        true
    }
}

/// Pads the raw text of every cell with spaces to the column width
/// ("alinear columnas"); `right` aligns to the right. The last cell of a
/// row is not padded on the right.
pub struct Align {
    pub widths: Vec<usize>,
    pub right: bool,
    pub dialect: CsvDialect,
}

impl RowOp for Align {
    fn edit(&mut self, row: &mut Row) -> Result<(), CsvError> {
        let n = row.len();
        for i in 0..n {
            let raw = row.raw(i, &self.dialect).into_owned();
            let w = self.widths.get(i).copied().unwrap_or(0);
            let len = raw.chars().count();
            if len >= w || (i + 1 == n && !self.right) {
                continue;
            }
            let pad = " ".repeat(w - len);
            row.cells[i] = Cell::Raw(if self.right {
                format!("{pad}{raw}")
            } else {
                format!("{raw}{pad}")
            });
        }
        Ok(())
    }
}

/// Values written in columns of fixed width separated by `gap` spaces (no
/// quoting; line breaks become spaces).
pub struct ToFixed {
    pub widths: Vec<usize>,
    pub gap: usize,
    pub dialect: CsvDialect,
}

impl RowOp for ToFixed {
    fn row(&mut self, row: &mut Row, out: &mut RowSink<'_>) -> Result<(), CsvError> {
        let n = row.len();
        let mut line = String::new();
        for i in 0..n {
            let v = row.value(i, &self.dialect).replace(['\r', '\n'], " ");
            line.push_str(&v);
            if i + 1 < n {
                let w = self.widths.get(i).copied().unwrap_or(0);
                let len = v.chars().count();
                line.push_str(&" ".repeat(w.saturating_sub(len) + self.gap));
            }
        }
        let line = line.trim_end().to_string();
        out.push_raw(line.as_bytes(), &row.eol.clone());
        Ok(())
    }
}

/// Width in characters of the raw text (`raw`) or the value of each column
/// (capped at `cap`), over the whole document.
pub fn column_widths(
    snap: &Snapshot,
    d: &CsvDialect,
    raw: bool,
    cap: usize,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<Vec<usize>, CsvError> {
    let mut w: Vec<usize> = Vec::new();
    let mut row = Row::default();
    let done = for_each_record(snap, 0..snap.len(), d, cancel, progress, |r| {
        if r.bytes.is_empty() {
            return true;
        }
        row.load(&r, d);
        if w.len() < row.len() {
            w.resize(row.len(), 0);
        }
        for (i, x) in w.iter_mut().enumerate().take(row.len()) {
            let len = if raw {
                row.raw(i, d).chars().count()
            } else {
                row.value(i, d)
                    .lines()
                    .map(|l| l.chars().count())
                    .max()
                    .unwrap_or(0)
            };
            *x = (*x).max(len.min(cap));
        }
        true
    })?;
    if !done {
        return Err(CsvError::cancelled());
    }
    Ok(w)
}

/// Column counts: (widest row, most frequent count, data columns that are
/// empty in every data row).
pub fn column_survey(
    snap: &Snapshot,
    d: &CsvDialect,
    cancel: Option<&AtomicBool>,
) -> Result<(usize, usize, BTreeSet<usize>), CsvError> {
    let mut max = 0;
    let mut freq = std::collections::HashMap::new();
    let mut nonempty: Vec<bool> = Vec::new();
    let mut row = Row::default();
    let done = for_each_record(snap, 0..snap.len(), d, cancel, None, |r| {
        if r.bytes.is_empty() {
            return true;
        }
        row.load(&r, d);
        max = max.max(row.len());
        *freq.entry(row.len()).or_insert(0u64) += 1;
        if nonempty.len() < row.len() {
            nonempty.resize(row.len(), false);
        }
        if !row.header {
            for (i, ne) in nonempty.iter_mut().enumerate().take(row.len()) {
                if !*ne && !row.value(i, d).trim().is_empty() {
                    *ne = true;
                }
            }
        }
        true
    })?;
    if !done {
        return Err(CsvError::cancelled());
    }
    let mode = freq
        .into_iter()
        .max_by_key(|(c, n)| (*n, *c))
        .map_or(0, |(c, _)| c);
    let empty = (0..max)
        .filter(|&i| !nonempty.get(i).copied().unwrap_or(false))
        .collect();
    Ok((max, mode, empty))
}

/// Inserts `rows` (from the clipboard) as new columns before column `at`:
/// data row `k` gets `rows[k]`; other rows get empty cells. When
/// `header_names` is set the header row gets them.
pub struct PasteColumns {
    pub at: usize,
    pub rows: Vec<Vec<String>>,
    pub width: usize,
    pub header_names: Option<Vec<String>>,
    k: usize,
}

impl PasteColumns {
    pub fn new(at: usize, rows: Vec<Vec<String>>, header_names: Option<Vec<String>>) -> Self {
        let width = rows.iter().map(Vec::len).max().unwrap_or(0);
        PasteColumns {
            at,
            rows,
            width,
            header_names,
            k: 0,
        }
    }
}

impl RowOp for PasteColumns {
    fn edit(&mut self, row: &mut Row) -> Result<(), CsvError> {
        let vals: Vec<String> = if row.header {
            let mut h = self.header_names.clone().unwrap_or_default();
            h.resize(self.width, String::new());
            h
        } else {
            let mut v = self.rows.get(self.k).cloned().unwrap_or_default();
            self.k += 1;
            v.resize(self.width, String::new());
            v
        };
        row.pad(self.at);
        let at = self.at.min(row.len());
        row.cells.splice(at..at, vals.into_iter().map(Cell::Val));
        Ok(())
    }
}

/// A Flash Fill program applied to the empty cells of column `col`.
pub struct FlashFillOp {
    pub col: usize,
    pub program: crate::flashfill::Program,
    pub dialect: CsvDialect,
    pub only_empty: bool,
}

impl RowOp for FlashFillOp {
    fn edit(&mut self, row: &mut Row) -> Result<(), CsvError> {
        if row.header {
            return Ok(());
        }
        if self.only_empty && !row.value(self.col, &self.dialect).is_empty() {
            return Ok(());
        }
        let vals = row.values(&self.dialect);
        if let Some(v) = self.program.run(&vals) {
            row.set(self.col, v);
        }
        Ok(())
    }
}

// ----------------------------------------------------------------------
// Whole-document conversions
// ----------------------------------------------------------------------

/// Transposition is limited to this many bytes of input…
pub const TRANSPOSE_MAX_BYTES: u64 = 64 << 20;
/// …and this many cells.
pub const TRANSPOSE_MAX_CELLS: u64 = 4_000_000;

/// Rows become columns. Bounded: refuses documents over
/// [`TRANSPOSE_MAX_BYTES`] or [`TRANSPOSE_MAX_CELLS`] with a message that
/// says so.
pub fn transpose_text(snap: &Snapshot, d: &CsvDialect, eol: &str) -> Result<String, CsvError> {
    if snap.len() > TRANSPOSE_MAX_BYTES {
        return Err(CsvError::new(format!(
            "Transponer está limitado a documentos de hasta {} MB (este tiene {} MB): el resultado se construye en memoria",
            TRANSPOSE_MAX_BYTES >> 20,
            snap.len().div_ceil(1 << 20)
        )));
    }
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut cells = 0u64;
    let mut too_many = false;
    let mut row = Row::default();
    for_each_record(snap, 0..snap.len(), d, None, None, |r| {
        if r.bytes.is_empty() {
            return true;
        }
        row.load(&r, d);
        cells += row.len() as u64;
        if cells > TRANSPOSE_MAX_CELLS {
            too_many = true;
            return false;
        }
        rows.push(row.values(d));
        true
    })?;
    if too_many {
        return Err(CsvError::new(format!(
            "Transponer está limitado a {} celdas; este documento tiene más",
            TRANSPOSE_MAX_CELLS
        )));
    }
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    if (width as u64).saturating_mul(rows.len() as u64) > TRANSPOSE_MAX_CELLS {
        return Err(CsvError::new(format!(
            "Transponer está limitado a {} celdas ({} filas × {} columnas al rellenar)",
            TRANSPOSE_MAX_CELLS,
            rows.len(),
            width
        )));
    }
    let mut out = String::new();
    for c in 0..width {
        let vals: Vec<&str> = rows
            .iter()
            .map(|r| r.get(c).map_or("", String::as_str))
            .collect();
        out.push_str(&crate::record::format_record(&vals, d));
        if c + 1 < width {
            out.push_str(eol);
        }
    }
    if !out.is_empty() {
        out.push_str(eol);
    }
    Ok(out)
}

/// Column boundaries (character positions where a new column starts) of
/// fixed-width text: positions after a run of spaces that is blank in at
/// least 90 % of the sampled lines (lines shorter than it count as blank).
pub fn detect_fixed_cuts(lines: &[&str]) -> Vec<usize> {
    let lines: Vec<Vec<char>> = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.chars().collect())
        .collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let width = lines.iter().map(Vec::len).max().unwrap_or(0);
    let need = (lines.len() * 9).div_ceil(10);
    let blank: Vec<bool> = (0..width)
        .map(|c| {
            lines
                .iter()
                .filter(|l| l.get(c).is_none_or(|ch| *ch == ' '))
                .count()
                >= need
        })
        .collect();
    let mut cuts = Vec::new();
    for c in 1..width {
        if blank[c - 1] && !blank[c] {
            cuts.push(c);
        }
    }
    cuts
}

/// Cuts a fixed-width line at `cuts` into trimmed values.
pub fn cut_fixed(line: &str, cuts: &[usize]) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    for &c in cuts.iter().chain(std::iter::once(&usize::MAX)) {
        let e = c.min(chars.len());
        let s = at.min(e);
        out.push(chars[s..e].iter().collect::<String>().trim().to_string());
        at = c;
        if c >= chars.len() {
            break;
        }
    }
    out
}

/// Fixed-width text to CSV with `d` (a plan over the lines: one undo step).
pub fn fixed_to_csv_plan(
    snap: &Snapshot,
    cuts: &[usize],
    d: &CsvDialect,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<ReplacePlan, CsvError> {
    let plan = snap.plan_map_lines_in(0..snap.len(), cancel, progress, |l| {
        if l.trim().is_empty() {
            return myedit_core::LineEdit::Keep;
        }
        myedit_core::LineEdit::Replace(crate::record::format_record(&cut_fixed(l, cuts), d))
    })?;
    plan.ok_or_else(CsvError::cancelled)
}

/// Decoded value of a raw field (helper for callers holding raw text).
pub fn value_of(raw: &str, d: &CsvDialect) -> String {
    decode_str(raw.as_bytes(), d.quote).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use myedit_core::Document;

    fn d() -> CsvDialect {
        CsvDialect::default()
    }

    fn run(text: &str, op: &mut dyn RowOp) -> String {
        let mut doc = Document::from_text(text);
        let snap = doc.snapshot();
        rewrite_text(&snap, &d(), &d(), b"\n", op).unwrap()
    }

    fn set(v: &[usize]) -> BTreeSet<usize> {
        v.iter().copied().collect()
    }

    const T: &str =
        "id,name,note\r\n1,\"Ana, M\",\"line1\r\nline2\"\r\n2,Luis,\"say \"\"hi\"\"\"\r\n";

    #[test]
    fn delete_move_duplicate_keep_quoting_and_crlf() {
        let out = run(T, &mut Permute::delete(&set(&[0]), 3));
        assert_eq!(
            out,
            "name,note\r\n\"Ana, M\",\"line1\r\nline2\"\r\nLuis,\"say \"\"hi\"\"\"\r\n"
        );
        let out = run(T, &mut Permute::shift(&set(&[2]), -1, 3).unwrap());
        assert_eq!(
            out,
            "id,note,name\r\n1,\"line1\r\nline2\",\"Ana, M\"\r\n2,\"say \"\"hi\"\"\",Luis\r\n"
        );
        let out = run(T, &mut Permute::duplicate(&set(&[1]), 3));
        assert!(out.starts_with("id,name,name,note\r\n1,\"Ana, M\",\"Ana, M\","));
        let out = run(T, &mut Permute::insert(1, "nuevo", "x", 3));
        assert!(out.starts_with("id,nuevo,name,note\r\n1,x,\"Ana, M\""));
        // Move is a round trip.
        let there = run(T, &mut Permute::move_to(&set(&[0]), 3, 3));
        let mut doc = Document::from_text(&there);
        let snap = doc.snapshot();
        let back = rewrite_text(
            &snap,
            &d(),
            &d(),
            b"\n",
            &mut Permute::move_to(&set(&[2]), 0, 3),
        )
        .unwrap();
        assert_eq!(back, T);
    }

    #[test]
    fn combine_split_round_trip() {
        let text = "a,b\nx y,1\nz,2\n";
        let mut c = Combine {
            cols: vec![0, 1],
            sep: "|".into(),
            header: Some("ab".into()),
            keep: false,
            dialect: d(),
        };
        let out = run(text, &mut c);
        assert_eq!(out, "ab\nx y|1\nz|2\n");
        let mut s = Split {
            col: 0,
            mode: SplitMode::Delimiter("|".into()),
            parts: 2,
            keep: false,
            dialect: d(),
        };
        assert_eq!(run(&out, &mut s), "ab_1,ab_2\nx y,1\nz,2\n");
        let mut s = Split {
            col: 0,
            mode: SplitMode::Regex(Regex::new(r"(\w+) (\w+)").unwrap()),
            parts: 2,
            keep: true,
            dialect: d(),
        };
        assert_eq!(run(text, &mut s), "a,a_1,a_2,b\nx y,x,y,1\nz,z,,2\n");
        assert_eq!(
            SplitMode::Fixed(vec![2, 2]).pieces("abcdef", 0),
            vec!["ab", "cdef"]
        );
    }

    #[test]
    fn values_need_quoting_after_edit() {
        let mut f = Fill::new(1, FillKind::Value("a,b".into()), false, d());
        assert_eq!(run("h,v\n1,x\n", &mut f), "h,v\n1,\"a,b\"\n");
        let mut f = Fill::new(
            0,
            FillKind::Sequence {
                start: 1.0,
                step: 1.0,
                pad: 3,
                prefix: "N".into(),
                suffix: String::new(),
                decimal_comma: false,
            },
            false,
            d(),
        );
        assert_eq!(run("id\na\nb\n", &mut f), "id\nN001\nN002\n");
        let mut m = MapCells {
            cols: Some(set(&[1])),
            header: false,
            f: newline_fn(" ".into()),
            dialect: d(),
        };
        assert_eq!(
            run(T, &mut m),
            "id,name,note\r\n1,\"Ana, M\",\"line1\r\nline2\"\r\n2,Luis,\"say \"\"hi\"\"\"\r\n"
        );
        let mut m = MapCells {
            cols: Some(set(&[2])),
            header: false,
            f: newline_fn(" ".into()),
            dialect: d(),
        };
        assert!(run(T, &mut m).contains("1,\"Ana, M\",line1 line2\r\n"));
    }

    #[test]
    fn requote_align_pad_header() {
        let t = "\"a\",\"b c\"\n\"x,y\",z\n";
        let mut q = Requote {
            mode: QuoteMode::Minimal,
            dialect: d(),
        };
        assert_eq!(run(t, &mut q), "a,b c\n\"x,y\",z\n");
        let mut q = Requote {
            mode: QuoteMode::All,
            dialect: d(),
        };
        assert_eq!(run(t, &mut q), "\"a\",\"b c\"\n\"x,y\",\"z\"\n");
        let mut doc = Document::from_text("a,bb\nccc,d\n");
        let snap = doc.snapshot();
        let w = column_widths(&snap, &d(), true, 100, None, None).unwrap();
        let mut al = Align {
            widths: w,
            right: false,
            dialect: d(),
        };
        assert_eq!(run("a,bb\nccc,d\n", &mut al), "a  ,bb\nccc,d\n");
        assert_eq!(run("a\nb,c\n", &mut PadColumns { width: 2 }), "a,\nb,c\n");
        assert_eq!(
            run("1,2\n", &mut HeaderOp::Add(vec!["x".into(), "y".into()])),
            "x,y\n1,2\n"
        );
        assert_eq!(run("x,y\n1,2", &mut HeaderOp::Remove), "1,2");
    }

    #[test]
    fn convert_dialect_requotes() {
        let tsv = CsvDialect {
            delimiter: b'\t',
            ..d()
        };
        let mut doc = Document::from_text("a,\"b\tc\",\"d,e\"\n");
        let snap = doc.snapshot();
        let out = rewrite_text(&snap, &d(), &tsv, b"\n", &mut PadColumns { width: 0 }).unwrap();
        assert_eq!(out, "a\t\"b\tc\"\td,e\n");
    }

    #[test]
    fn transpose_and_limits() {
        let mut doc = Document::from_text("a,b,c\n1,2\n");
        let snap = doc.snapshot();
        assert_eq!(transpose_text(&snap, &d(), "\n").unwrap(), "a,1\nb,2\nc,\n");
        let big = "x,".repeat(2_100_000) + "\n" + &"y,".repeat(2_100_000) + "\n";
        let mut doc = Document::from_text(&big);
        let snap = doc.snapshot();
        let e = transpose_text(&snap, &d(), "\n").unwrap_err();
        assert!(e.0.contains("limitado"), "{e}");
    }

    #[test]
    fn combine_lines_and_fixed_width() {
        let t = "k,v\na,1\na,2\nb,3\n";
        let mut c = CombineLines::new(vec![0], ";".into(), d());
        assert_eq!(run(t, &mut c), "k,v\na,1;2\nb,3\n");
        let mut doc = Document::from_text("ab,c\nd,eeee\n");
        let snap = doc.snapshot();
        let w = column_widths(&snap, &d(), false, 100, None, None).unwrap();
        let out = rewrite_text(
            &snap,
            &d(),
            &d(),
            b"\n",
            &mut ToFixed {
                widths: w,
                gap: 1,
                dialect: d(),
            },
        )
        .unwrap();
        assert_eq!(out, "ab c\nd  eeee\n");
        let cuts = detect_fixed_cuts(&out.lines().collect::<Vec<_>>());
        assert_eq!(cuts, vec![3]);
        assert_eq!(cut_fixed("d  eeee", &cuts), vec!["d", "eeee"]);
    }

    #[test]
    fn paste_columns_and_survey() {
        let mut p = PasteColumns::new(
            1,
            vec![vec!["p".into()], vec!["q".into()]],
            Some(vec!["P".into()]),
        );
        assert_eq!(
            run("h,i\n1,2\n3,4\n5,6\n", &mut p),
            "h,P,i\n1,p,2\n3,q,4\n5,,6\n"
        );
        let mut doc = Document::from_text("a,b,c\n1,,\n2,,x,y\n");
        let snap = doc.snapshot();
        let (max, mode, empty) = column_survey(&snap, &d(), None).unwrap();
        assert_eq!((max, mode), (4, 3));
        assert_eq!(empty, set(&[1]));
    }
}
