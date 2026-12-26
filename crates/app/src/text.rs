//! Text logic of the view that does not depend on egui: character cells,
//! display rows of a line (virtual segments + optional wrapping), caret
//! stepping, word boundaries and column calculation.
//!
//! Positions are byte offsets into the [`Document`]. A "char" starts at every
//! byte that is not a UTF-8 continuation byte, like
//! [`Document::is_char_boundary`]; invalid bytes are shown as one cell each.

use std::ops::Range;

use myedit_core::{Document, DISPLAY_SEGMENT_BYTES};

/// Default columns per tab stop.
pub const TAB_WIDTH: u32 = 4;

thread_local! {
    /// Columns per tab stop of the document being laid out (set by the
    /// app for the active tab every frame; the layout runs on the UI
    /// thread).
    static TAB: std::cell::Cell<u32> = const { std::cell::Cell::new(TAB_WIDTH) };
}

/// Columns per tab stop used by the layout on this thread.
pub fn tab_width() -> u32 {
    TAB.with(|t| t.get())
}

/// Sets the tab width (1-16) used by the layout on this thread.
pub fn set_tab_width(w: u32) {
    TAB.with(|t| t.set(w.clamp(1, 16)));
}

thread_local! {
    /// "Sangría del ajuste": wrapped rows start at the line's indentation.
    static WRAP_INDENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn wrap_indent() -> bool {
    WRAP_INDENT.with(|t| t.get())
}

pub fn set_wrap_indent(on: bool) {
    WRAP_INDENT.with(|t| t.set(on));
}

/// Max bytes scanned around the caret for word operations and smart Home.
const WORD_SCAN: u64 = 64 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellKind {
    /// Regular printable character.
    Text,
    Tab,
    /// Control character, drawn as `^X`.
    Control,
    /// Byte that is not valid UTF-8, drawn as U+FFFD.
    Invalid,
}

/// One displayed character.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    /// Byte offset relative to the segment start.
    pub off: u32,
    /// Length in bytes.
    pub len: u8,
    /// Column (in cells) where it starts, relative to the segment start.
    pub x: u32,
    /// Width in cells.
    pub w: u32,
    pub ch: char,
    pub kind: CellKind,
}

/// Display width (in cells) of a printable character: 2 for East Asian wide
/// and emoji ranges, 1 otherwise.
pub fn char_width(c: char) -> u32 {
    let u = c as u32;
    let wide = matches!(u,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD);
    if wide {
        2
    } else {
        1
    }
}

/// Decodes `bytes` into `(offset, len, Some(char) | None for an invalid byte)`.
pub fn decode(bytes: &[u8], mut f: impl FnMut(usize, usize, Option<char>)) {
    let mut pos = 0;
    for chunk in bytes.utf8_chunks() {
        for (i, c) in chunk.valid().char_indices() {
            f(pos + i, c.len_utf8(), Some(c));
        }
        pos += chunk.valid().len();
        for _ in chunk.invalid() {
            f(pos, 1, None);
            pos += 1;
        }
    }
}

/// Builds the cells for a run of bytes (tabs expand relative to column 0).
pub fn build_cells(bytes: &[u8]) -> Vec<Cell> {
    let mut cells = Vec::with_capacity(bytes.len());
    let mut x = 0u32;
    let tab = tab_width();
    decode(bytes, |off, len, c| {
        let (ch, w, kind) = match c {
            None => ('\u{FFFD}', 1, CellKind::Invalid),
            Some('\t') => ('\t', tab - x % tab, CellKind::Tab),
            Some(c) if c.is_control() => (c, 2, CellKind::Control),
            Some(c) => (c, char_width(c), CellKind::Text),
        };
        cells.push(Cell {
            off: off as u32,
            len: len as u8,
            x,
            w,
            ch,
            kind,
        });
        x += w;
    });
    cells
}

/// A display row: cells `first..last` of a segment, starting at column `x0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowSpan {
    pub first: usize,
    pub last: usize,
    pub x0: u32,
}

/// Layout of one display segment of a line (see
/// [`Document::display_segment`]), split into rows when wrapping.
#[derive(Clone, Debug)]
pub struct SegLayout {
    pub line: u64,
    pub seg: u64,
    /// Absolute byte range of the segment (without line terminator).
    pub start: u64,
    pub end: u64,
    /// True if this is the last segment of the line.
    pub last_seg: bool,
    pub cells: Vec<Cell>,
    pub rows: Vec<RowSpan>,
}

/// Number of display segments of a line of `len` bytes.
pub fn seg_count_for_len(len: u64) -> u64 {
    len.div_ceil(DISPLAY_SEGMENT_BYTES).max(1)
}

/// Absolute start offset of segment `k` of the line `r` (snapped back to a
/// char boundary exactly like the core does).
pub fn seg_boundary(doc: &Document, r: &Range<u64>, k: u64) -> u64 {
    let off = r
        .start
        .saturating_add(k.saturating_mul(DISPLAY_SEGMENT_BYTES))
        .min(r.end);
    let mut o = off;
    for _ in 0..3 {
        if o <= r.start || doc.is_char_boundary(o) {
            break;
        }
        o -= 1;
    }
    o
}

/// Segment of line range `r` containing absolute offset `off`.
pub fn seg_of_offset(doc: &Document, r: &Range<u64>, off: u64) -> u64 {
    let count = seg_count_for_len(r.end - r.start);
    let rel = off.saturating_sub(r.start);
    let k = (rel / DISPLAY_SEGMENT_BYTES).min(count - 1);
    // Boundaries are snapped backwards, so `off` may already be in `k + 1`.
    if k + 1 < count && off >= seg_boundary(doc, r, k + 1) {
        k + 1
    } else {
        k
    }
}

impl SegLayout {
    /// Lays out segment `seg` of `line`. `wrap` is the row width in cells.
    pub fn build(doc: &Document, line: u64, seg: u64, wrap: Option<u32>) -> Option<SegLayout> {
        let r = doc.line_range(line)?;
        let count = seg_count_for_len(r.end - r.start);
        if seg >= count {
            return None;
        }
        let start = seg_boundary(doc, &r, seg);
        let end = seg_boundary(doc, &r, seg + 1);
        let bytes = doc.bytes(start..end);
        let cells = build_cells(&bytes);
        let indent = if wrap.is_some() && seg == 0 && wrap_indent() {
            cells
                .iter()
                .find(|c| !(c.ch == ' ' || c.kind == CellKind::Tab))
                .map_or(0, |c| c.x)
        } else {
            0
        };
        let rows = wrap_rows_indented(&cells, wrap, indent);
        Some(SegLayout {
            line,
            seg,
            start,
            end,
            last_seg: seg + 1 == count,
            cells,
            rows,
        })
    }

    pub fn row_count(&self) -> u32 {
        self.rows.len() as u32
    }

    /// Absolute offset of cell `i` (or the segment end for `i == len`).
    pub fn offset_of_cell(&self, i: usize) -> u64 {
        self.cells
            .get(i)
            .map_or(self.end, |c| self.start + u64::from(c.off))
    }

    /// Index of the cell starting at or containing `off` (cells.len() at end).
    pub fn cell_index(&self, off: u64) -> usize {
        if off >= self.end {
            return self.cells.len();
        }
        let rel = off.saturating_sub(self.start) as u32;
        let i = self.cells.partition_point(|c| c.off <= rel);
        i.saturating_sub(1)
    }

    /// Row containing absolute offset `off`.
    pub fn row_of_offset(&self, off: u64) -> u32 {
        let i = self.cell_index(off);
        let r = self.rows.partition_point(|r| r.first <= i);
        (r.max(1) - 1) as u32
    }

    /// Column (cells, relative to the row start) of `off` in row `row`.
    pub fn x_in_row(&self, row: u32, off: u64) -> u32 {
        let span = self.rows[row as usize];
        let i = self.cell_index(off).clamp(span.first, span.last);
        self.col_at(span, i)
    }

    fn col_at(&self, span: RowSpan, i: usize) -> u32 {
        if i < span.last {
            self.cells[i].x - span.x0
        } else if span.last > span.first {
            let c = self.cells[span.last - 1];
            c.x + c.w - span.x0
        } else {
            0
        }
    }

    /// Width of a row in cells.
    pub fn row_width(&self, row: u32) -> u32 {
        let span = self.rows[row as usize];
        self.col_at(span, span.last)
    }

    /// Absolute offset of the first char of a row.
    pub fn row_start(&self, row: u32) -> u64 {
        self.offset_of_cell(self.rows[row as usize].first)
    }

    /// Last caret position that still belongs to `row`: the line end for the
    /// last row of the line, otherwise the start of its last cell (the row
    /// end is the start of the next row or segment).
    pub fn row_end(&self, row: u32) -> u64 {
        let span = self.rows[row as usize];
        if row as usize + 1 == self.rows.len() && (self.last_seg || span.last == span.first) {
            self.end
        } else {
            self.offset_of_cell(span.last.saturating_sub(1).max(span.first))
        }
    }

    /// Caret offset closest to column `x` (cells, may be fractional) in `row`.
    pub fn offset_at_x(&self, row: u32, x: f32) -> u64 {
        let span = self.rows[row as usize];
        for i in span.first..span.last {
            let c = self.cells[i];
            let mid = (c.x - span.x0) as f32 + c.w as f32 / 2.0;
            if x < mid {
                return self.offset_of_cell(i);
            }
        }
        self.row_end(row)
    }
}

/// Splits cells into rows of at most `wrap` columns, breaking after
/// whitespace when possible.
#[cfg(test)]
pub fn wrap_rows(cells: &[Cell], wrap: Option<u32>) -> Vec<RowSpan> {
    wrap_rows_indented(cells, wrap, 0)
}

/// Like [`wrap_rows`], with continuation rows indented by `indent` columns
/// ("Sangría del ajuste": the line's own indentation). The indent is
/// expressed through `x0`, so every column computation shifts with it.
pub fn wrap_rows_indented(cells: &[Cell], wrap: Option<u32>, indent: u32) -> Vec<RowSpan> {
    let Some(width) = wrap.map(|w| w.max(1)) else {
        return vec![RowSpan {
            first: 0,
            last: cells.len(),
            x0: 0,
        }];
    };
    let mut rows = Vec::new();
    let mut first = 0;
    let mut last_space: Option<usize> = None;
    let mut i = 0;
    let indent = indent.min(width / 2);
    let row_x0 = |first: usize| {
        let x = cells[first].x;
        if first == 0 {
            x
        } else {
            x - indent.min(x)
        }
    };
    while i < cells.len() {
        let c = cells[i];
        let x0 = row_x0(first);
        if c.x + c.w - x0 > width && i > first {
            let brk = match last_space {
                Some(s) if s >= first && s < i => s + 1,
                _ => i,
            };
            rows.push(RowSpan {
                first,
                last: brk,
                x0,
            });
            first = brk;
            last_space = None;
            i = brk;
            continue;
        }
        if c.ch == ' ' || c.kind == CellKind::Tab {
            last_space = Some(i);
        }
        i += 1;
    }
    let x0 = if first < cells.len() {
        row_x0(first)
    } else {
        cells.get(first).map_or(0, |c| c.x)
    };
    rows.push(RowSpan {
        first,
        last: cells.len(),
        x0,
    });
    rows
}

/// Next caret position after `off` (one char, or one line terminator).
pub fn next_pos(doc: &Document, off: u64) -> u64 {
    let len = doc.byte_len();
    if off >= len {
        return len;
    }
    if let Some(line) = doc.line_of_offset(off) {
        if let Some(r) = doc.line_range(line) {
            if off >= r.end {
                return doc.offset_of_line(line + 1).unwrap_or(len);
            }
        }
    }
    let b = doc.bytes(off..(off + 4).min(len));
    let mut step = 1;
    decode(&b, |o, l, _| {
        if o == 0 {
            step = l;
        }
    });
    ceil_boundary(doc, off + step as u64)
}

/// Smallest char boundary `>= off` (stray UTF-8 continuation bytes are not
/// boundaries; the caret must never rest on one).
fn ceil_boundary(doc: &Document, off: u64) -> u64 {
    // At most 3 bytes ahead (a long run of stray bytes is crossed in steps).
    doc.ceil_char_boundary(off)
}

/// Largest char boundary `<= off`.
fn floor_boundary(doc: &Document, off: u64) -> u64 {
    doc.floor_char_boundary(off)
}

/// Previous caret position before `off`.
pub fn prev_pos(doc: &Document, off: u64) -> u64 {
    if off == 0 {
        return 0;
    }
    if let Some(line) = doc.line_of_offset(off) {
        if let Some(r) = doc.line_range(line) {
            if off <= r.start && line > 0 {
                return doc.line_range(line - 1).map_or(off - 1, |p| p.end);
            }
        }
    }
    let from = off.saturating_sub(4);
    let b = doc.bytes(from..off);
    for k in 1..=b.len() {
        let tail = &b[b.len() - k..];
        if let Ok(s) = std::str::from_utf8(tail) {
            if s.chars().count() == 1 {
                return floor_boundary(doc, off - k as u64);
            }
        }
    }
    floor_boundary(doc, off - 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CharClass {
    Space,
    Word,
    Punct,
}

pub fn char_class(c: Option<char>) -> CharClass {
    match c {
        Some(c) if c.is_whitespace() => CharClass::Space,
        Some(c) if c.is_alphanumeric() || c == '_' => CharClass::Word,
        _ => CharClass::Punct,
    }
}

/// Chars of `bytes` as `(offset, len, class)`.
fn classes(bytes: &[u8]) -> Vec<(usize, usize, CharClass)> {
    let mut v = Vec::new();
    decode(bytes, |o, l, c| v.push((o, l, char_class(c))));
    v
}

/// Word boundary after byte index `i` of `bytes`: skips whitespace, then a
/// run of word or punctuation characters.
pub fn next_word_in(bytes: &[u8], i: usize) -> usize {
    let cs = classes(bytes);
    let mut k = cs.partition_point(|c| c.0 < i);
    while k < cs.len() && cs[k].2 == CharClass::Space {
        k += 1;
    }
    if k < cs.len() {
        let cls = cs[k].2;
        while k < cs.len() && cs[k].2 == cls {
            k += 1;
        }
    }
    cs.get(k).map_or(bytes.len(), |c| c.0)
}

/// Word boundary before byte index `i` of `bytes`.
pub fn prev_word_in(bytes: &[u8], i: usize) -> usize {
    let cs = classes(bytes);
    let mut k = cs.partition_point(|c| c.0 < i);
    while k > 0 && cs[k - 1].2 == CharClass::Space {
        k -= 1;
    }
    if k > 0 {
        let cls = cs[k - 1].2;
        while k > 0 && cs[k - 1].2 == cls {
            k -= 1;
        }
    }
    cs.get(k).map_or(bytes.len(), |c| c.0)
}

/// Range of the word (or run of spaces / punctuation) around byte index `i`.
pub fn word_at_in(bytes: &[u8], i: usize) -> Range<usize> {
    let cs = classes(bytes);
    if cs.is_empty() {
        return i..i;
    }
    let mut k = cs.partition_point(|c| c.0 + c.1 <= i).min(cs.len() - 1);
    // At the end of a word, prefer the word to the left.
    if k > 0 && cs[k].0 == i && cs[k].2 != CharClass::Word && cs[k - 1].2 == CharClass::Word {
        k -= 1;
    }
    let cls = cs[k].2;
    let (mut a, mut b) = (k, k + 1);
    while a > 0 && cs[a - 1].2 == cls {
        a -= 1;
    }
    while b < cs.len() && cs[b].2 == cls {
        b += 1;
    }
    cs[a].0..cs.get(b).map_or(bytes.len(), |c| c.0)
}

/// Line containing `off` and its range.
fn line_at(doc: &Document, off: u64) -> Option<(u64, Range<u64>)> {
    let line = doc.line_of_offset(off)?;
    Some((line, doc.line_range(line)?))
}

/// Ctrl+Right: next word boundary (crosses to the next line at line end).
pub fn next_word(doc: &Document, off: u64) -> u64 {
    let Some((_, r)) = line_at(doc, off) else {
        return next_pos(doc, off);
    };
    if off >= r.end {
        return next_pos(doc, off);
    }
    let end = r.end.min(off + WORD_SCAN);
    let b = doc.bytes(off..end);
    ceil_boundary(doc, off + next_word_in(&b, 0) as u64)
}

/// Ctrl+Left: previous word boundary.
pub fn prev_word(doc: &Document, off: u64) -> u64 {
    let Some((_, r)) = line_at(doc, off) else {
        return prev_pos(doc, off);
    };
    if off <= r.start {
        return prev_pos(doc, off);
    }
    let start = ceil_boundary(doc, r.start.max(off.saturating_sub(WORD_SCAN))).min(off);
    let b = doc.bytes(start..off);
    floor_boundary(doc, start + prev_word_in(&b, b.len()) as u64)
}

/// Word range around `off` (double-click).
pub fn word_at(doc: &Document, off: u64) -> Range<u64> {
    let Some((_, r)) = line_at(doc, off) else {
        return off..off;
    };
    let start = ceil_boundary(doc, r.start.max(off.saturating_sub(WORD_SCAN))).min(off);
    let end = floor_boundary(doc, r.end.min(off + WORD_SCAN)).max(off);
    let b = doc.bytes(start..end);
    let w = word_at_in(&b, (off - start) as usize);
    floor_boundary(doc, start + w.start as u64)..ceil_boundary(doc, start + w.end as u64)
}

/// Offset of the first non-blank character of the line `r`.
pub fn first_non_blank(doc: &Document, r: &Range<u64>) -> u64 {
    let b = doc.bytes(r.start..r.end.min(r.start + WORD_SCAN));
    let n = b.iter().take_while(|&&c| c == b' ' || c == b'\t').count();
    r.start + n as u64
}

/// Leading whitespace of the line `r` (for auto-indent), capped at 256 bytes.
pub fn indentation(doc: &Document, r: &Range<u64>) -> String {
    let b = doc.bytes(r.start..r.end.min(r.start + 256));
    b.iter()
        .take_while(|&&c| c == b' ' || c == b'\t')
        .map(|&c| c as char)
        .collect()
}

/// Number of chars in `range` (counts non-continuation bytes, i.e. every
/// char start, like [`Document::is_char_boundary`]).
pub fn count_chars(doc: &Document, range: Range<u64>) -> u64 {
    doc.chunks(range)
        .map(|c| c.iter().filter(|&&b| (b & 0xC0) != 0x80).count() as u64)
        .sum()
}

/// Converts the line endings of pasted text to `newline`.
pub fn normalize_newlines(text: &str, newline: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\r' => {
                if it.peek() == Some(&'\n') {
                    it.next();
                }
                out.push_str(newline);
            }
            '\n' => out.push_str(newline),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_expand_tabs_and_wide_chars() {
        let cells = build_cells("a\tb日\u{1}".as_bytes());
        let xs: Vec<(u32, u32)> = cells.iter().map(|c| (c.x, c.w)).collect();
        assert_eq!(xs, vec![(0, 1), (1, 3), (4, 1), (5, 2), (7, 2)]);
        assert_eq!(cells[3].off, 3);
        assert_eq!(cells[4].kind, CellKind::Control);
    }

    /// A long run of stray continuation bytes (binary data): every caret
    /// step looks at a few bytes, never the whole run.
    #[test]
    fn caret_steps_are_bounded_in_long_invalid_runs() {
        let p = std::env::temp_dir().join(format!(
            "myedit-app-run-{}-{}.bin",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        let mut bytes = b"a".to_vec();
        bytes.extend(std::iter::repeat_n(0x80u8, 4 << 20));
        std::fs::write(&p, &bytes).unwrap();
        let opts = myedit_core::OpenOptions {
            binary: true,
            ..Default::default()
        };
        let doc = Document::open_with(&p, &opts).unwrap();
        let mid = 2 << 20;
        let t = std::time::Instant::now();
        for i in 0..1000 {
            let n = next_pos(&doc, mid + i);
            assert!(n > mid + i && n <= mid + i + 4);
            let b = prev_pos(&doc, mid + i);
            assert!(b < mid + i && b + 4 >= mid + i);
        }
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        drop(doc);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn caret_moves_never_land_inside_invalid_sequences() {
        let p = std::env::temp_dir().join(format!("myedit-app-invalid-{}.txt", std::process::id()));
        // Stray continuation bytes (not char boundaries) and a truncated sequence.
        std::fs::write(&p, b"ab\x80\x80cd \xC3\xA9x\xE2\x82 yz").unwrap();
        let opts = myedit_core::OpenOptions {
            encoding: Some(myedit_core::Encoding::Utf8),
            ..Default::default()
        };
        let doc = Document::open_with(&p, &opts).unwrap();
        let len = doc.byte_len();
        let mut off = 0;
        while off < len {
            let n = next_pos(&doc, off);
            assert!(n > off && doc.is_char_boundary(n), "next_pos({off}) = {n}");
            off = n;
        }
        while off > 0 {
            let n = prev_pos(&doc, off);
            assert!(n < off && doc.is_char_boundary(n), "prev_pos({off}) = {n}");
            off = n;
        }
        for o in 0..=len {
            if !doc.is_char_boundary(o) {
                continue;
            }
            assert!(doc.is_char_boundary(next_word(&doc, o)), "next_word({o})");
            assert!(doc.is_char_boundary(prev_word(&doc, o)), "prev_word({o})");
            let w = word_at(&doc, o);
            assert!(
                doc.is_char_boundary(w.start) && doc.is_char_boundary(w.end),
                "word_at({o}) = {w:?}"
            );
        }
        drop(doc);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn invalid_bytes_are_one_cell_each() {
        let cells = build_cells(b"a\xFF\xFEb");
        assert_eq!(cells.len(), 4);
        assert_eq!(cells[1].kind, CellKind::Invalid);
        assert_eq!(cells[3].off, 3);
    }

    #[test]
    fn wrap_breaks_after_spaces() {
        let cells = build_cells(b"hello world foo");
        let rows = wrap_rows(&cells, Some(8));
        assert_eq!(rows.len(), 3);
        assert_eq!((rows[0].first, rows[0].last), (0, 6));
        assert_eq!((rows[1].first, rows[1].last), (6, 12));
        assert_eq!(rows[1].x0, 6);
        let long = build_cells(b"abcdefghij");
        let rows = wrap_rows(&long, Some(4));
        assert_eq!(
            rows.iter().map(|r| r.last - r.first).collect::<Vec<_>>(),
            vec![4, 4, 2]
        );
        assert_eq!(wrap_rows(&[], Some(4)).len(), 1);
        // Wrap indent: continuation rows start at the line's indentation.
        let ind = build_cells(b"    aaaa bbbb cccc");
        let rows = wrap_rows_indented(&ind, Some(10), 4);
        assert_eq!(rows.len(), 3);
        // Row 2 starts at "bbbb" (column 9) drawn at column 4.
        assert_eq!(ind[rows[1].first].x - rows[1].x0, 4);
        assert!(rows.iter().all(|r| r.last > r.first));
    }

    #[test]
    fn caret_steps_over_chars_and_crlf() {
        let doc = Document::from_text("añb\r\nx");
        assert_eq!(next_pos(&doc, 0), 1);
        assert_eq!(next_pos(&doc, 1), 3);
        assert_eq!(next_pos(&doc, 4), 6);
        assert_eq!(prev_pos(&doc, 6), 4);
        assert_eq!(prev_pos(&doc, 3), 1);
        assert_eq!(prev_pos(&doc, 0), 0);
        assert_eq!(next_pos(&doc, 7), 7);
    }

    #[test]
    fn word_boundaries() {
        let s = b"foo_bar  baz(1)";
        assert_eq!(next_word_in(s, 0), 7);
        assert_eq!(next_word_in(s, 7), 12);
        assert_eq!(next_word_in(s, 12), 13);
        assert_eq!(prev_word_in(s, 12), 9);
        assert_eq!(prev_word_in(s, 9), 0);
        assert_eq!(word_at_in(s, 2), 0..7);
        assert_eq!(word_at_in(s, 7), 0..7);
        assert_eq!(word_at_in(s, 8), 7..9);
        let doc = Document::from_text("uno dos\ntres");
        assert_eq!(next_word(&doc, 4), 7);
        assert_eq!(next_word(&doc, 7), 8);
        assert_eq!(prev_word(&doc, 8), 7);
        assert_eq!(word_at(&doc, 9), 8..12);
    }

    #[test]
    fn columns_count_chars() {
        let doc = Document::from_text("x\r\nañ日z");
        let r = doc.line_range(1).unwrap();
        assert_eq!(count_chars(&doc, r.start..r.start + 3), 2);
        assert_eq!(count_chars(&doc, r.clone()), 4);
        assert_eq!(first_non_blank(&Document::from_text("  \tx"), &(0..4)), 3);
    }

    #[test]
    fn segments_of_long_lines() {
        let n = DISPLAY_SEGMENT_BYTES as usize;
        // A 2-byte char straddling the first segment boundary.
        let text = format!("{}é{}", "a".repeat(n - 1), "b".repeat(n));
        let doc = Document::from_text(&text);
        let r = doc.line_range(0).unwrap();
        assert_eq!(seg_count_for_len(r.end), 3);
        assert_eq!(seg_boundary(&doc, &r, 1), n as u64 - 1);
        assert_eq!(seg_of_offset(&doc, &r, n as u64 - 1), 1);
        assert_eq!(seg_of_offset(&doc, &r, n as u64 - 2), 0);
        assert_eq!(seg_of_offset(&doc, &r, r.end), 2);
        let l0 = SegLayout::build(&doc, 0, 0, None).unwrap();
        let l1 = SegLayout::build(&doc, 0, 1, None).unwrap();
        assert_eq!(l0.end, l1.start);
        assert_eq!(l1.cells[0].ch, 'é');
        assert!(SegLayout::build(&doc, 0, 3, None).is_none());
    }

    #[test]
    fn layout_hit_testing() {
        let doc = Document::from_text("ab\tc\nhello world");
        let l = SegLayout::build(&doc, 0, 0, None).unwrap();
        assert_eq!(l.x_in_row(0, 3), 4);
        assert_eq!(l.x_in_row(0, 4), 5);
        assert_eq!(l.offset_at_x(0, 2.4), 2);
        assert_eq!(l.offset_at_x(0, 3.5), 3);
        assert_eq!(l.offset_at_x(0, 99.0), 4);
        let w = SegLayout::build(&doc, 1, 0, Some(8)).unwrap();
        assert_eq!(w.row_count(), 2);
        assert_eq!(w.row_of_offset(5 + 6), 1);
        assert_eq!(w.row_of_offset(5 + 5), 0);
        assert_eq!(w.row_start(1), 11);
        assert_eq!(w.row_end(0), 10);
        assert_eq!(w.row_end(1), 16);
        assert_eq!(w.x_in_row(1, 16), 5);
    }

    #[test]
    fn newline_normalisation() {
        assert_eq!(
            normalize_newlines("a\nb\r\nc\rd", "\r\n"),
            "a\r\nb\r\nc\r\nd"
        );
        assert_eq!(normalize_newlines("a\r\n", "\n"), "a\n");
    }
}
