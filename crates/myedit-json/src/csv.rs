//! CSV / TSV records: dialect sniffing, an RFC 4180 row scanner that is
//! lenient with malformed quoting, and the parallel layout.
//!
//! **Chunk boundaries.** A quoted field may hold line breaks, so a chunk
//! cannot know on its own whether it starts inside a field. In RFC 4180 a
//! quote inside a quoted field is doubled (`""`), so every quote toggles the
//! "inside quotes" state and the state at a chunk start is the parity of the
//! quotes before it: one parallel pass counts quotes per chunk and a prefix
//! XOR gives every chunk's start state. The same pass checks, for both
//! possible start states, that every quote sits where RFC 4180 allows it (an
//! opening quote at the start of a field, a closing one before a delimiter,
//! a line break, another quote or the end). If any chunk is malformed under
//! its computed state (a stray `"` inside an unquoted field, text after a
//! closing quote) parity no longer equals the lenient parse, and the start
//! states are computed with one sequential pass of the lenient scanner
//! instead. Either way every chunk is then split into rows independently.

use std::borrow::Cow;
use std::path::Path as FsPath;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use memchr::{memchr, memchr2};

use crate::detect::skip_bom;
use crate::records::{classify_cell, ColType, TypeTally};
use crate::scan::{
    chunk_count_of, chunk_range_of, count_nl, par_map, Control, Layout, RecordKind, RecordRef,
    CHUNK,
};
use crate::{Mode, Source};

/// Bytes read at a time when following a row past its chunk.
const EXTEND: u64 = 1 << 20;
/// Rows examined when sniffing the dialect.
const SNIFF_ROWS: usize = 200;
/// Bytes of rows used to guess the column types at layout time.
const TYPE_SAMPLE: u64 = 1 << 20;
/// Widest row handled (more fields are ignored).
pub const MAX_COLUMNS: usize = 4096;

/// How a CSV file is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CsvDialect {
    /// `,` `;` `\t` or `|`.
    pub delimiter: u8,
    /// `"` (RFC 4180) or `'`.
    pub quote: u8,
    /// The first row holds the column names.
    pub header: bool,
    /// Decimals are written `12,5` (with a `;` or tab delimiter).
    pub decimal_comma: bool,
}

impl Default for CsvDialect {
    fn default() -> Self {
        CsvDialect {
            delimiter: b',',
            quote: b'"',
            header: true,
            decimal_comma: false,
        }
    }
}

impl CsvDialect {
    /// Spanish name of the delimiter.
    pub fn delimiter_name(&self) -> &'static str {
        delimiter_name(self.delimiter)
    }

    /// Spanish description for the panel header.
    pub fn label(&self) -> String {
        format!(
            "{} · separador {}{}",
            if self.delimiter == b'\t' {
                "TSV"
            } else {
                "CSV"
            },
            self.delimiter_name(),
            if self.header {
                " · con cabecera"
            } else {
                " · sin cabecera"
            }
        )
    }
}

/// Spanish name of a delimiter byte.
pub fn delimiter_name(d: u8) -> &'static str {
    match d {
        b',' => "coma",
        b';' => "punto y coma",
        b'\t' => "tabulador",
        b'|' => "barra vertical",
        _ => "otro",
    }
}

/// State of the lenient row scanner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum St {
    /// At the start of a field.
    #[default]
    FieldStart,
    /// Inside an unquoted field (quotes are literal here).
    Unquoted,
    /// Inside a quoted field.
    Quoted,
    /// Just after a quote inside a quoted field: closes it unless another
    /// quote follows (`""`).
    QuoteInQuoted,
}

/// Finds row ends, keeping the scanner state across buffers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rows {
    pub st: St,
    d: u8,
    q: u8,
}

impl Rows {
    pub fn new(d: &CsvDialect, st: St) -> Rows {
        Rows {
            st,
            d: d.delimiter,
            q: d.quote,
        }
    }

    /// Scans `buf[i..]`: the index of the `\n` that ends the current row, or
    /// `None` when the buffer ends first (the state carries over).
    pub fn next_eol(&mut self, buf: &[u8], mut i: usize) -> Option<usize> {
        let n = buf.len();
        while i < n {
            match self.st {
                St::Quoted => {
                    let j = memchr(self.q, &buf[i..])?;
                    i += j + 1;
                    self.st = St::QuoteInQuoted;
                }
                St::QuoteInQuoted | St::FieldStart => {
                    let c = buf[i];
                    i += 1;
                    self.st = if c == self.q {
                        St::Quoted
                    } else if c == self.d {
                        St::FieldStart
                    } else if c == b'\n' {
                        self.st = St::FieldStart;
                        return Some(i - 1);
                    } else {
                        St::Unquoted
                    };
                }
                St::Unquoted => {
                    let j = memchr2(self.d, b'\n', &buf[i..])?;
                    let c = buf[i + j];
                    i += j + 1;
                    self.st = St::FieldStart;
                    if c == b'\n' {
                        return Some(i - 1);
                    }
                }
            }
        }
        None
    }
}

/// Strips the `\r` of a CRLF row end.
fn strip_cr(b: &[u8]) -> &[u8] {
    b.strip_suffix(b"\r").unwrap_or(b)
}

/// Calls `f(column, raw)` for every field of one row (without its line
/// break). `want(column)` false skips decoding that field. Quoted fields
/// are unquoted (`""` → `"`); text after a closing quote is kept (lenient).
pub(crate) fn fields<'a>(
    rec: &'a [u8],
    d: &CsvDialect,
    want: &dyn Fn(usize) -> bool,
    f: &mut dyn FnMut(usize, Cow<'a, [u8]>),
) -> usize {
    let (dl, q) = (d.delimiter, d.quote);
    let n = rec.len();
    let mut i = 0;
    let mut col = 0;
    loop {
        if col >= MAX_COLUMNS {
            return col;
        }
        let wanted = want(col);
        if i < n && rec[i] == q {
            // Quoted field.
            let mut j = i + 1;
            let mut owned: Option<Vec<u8>> = None;
            let mut seg_start = j;
            let end_content;
            loop {
                match memchr(q, &rec[j..]) {
                    None => {
                        // Unterminated: the rest is the field.
                        if let Some(o) = owned.as_mut() {
                            o.extend_from_slice(&rec[seg_start..n]);
                        }
                        end_content = n;
                        j = n;
                        break;
                    }
                    Some(k) => {
                        let at = j + k;
                        if at + 1 < n && rec[at + 1] == q {
                            if wanted {
                                let o = owned.get_or_insert_with(Vec::new);
                                o.extend_from_slice(&rec[seg_start..=at]);
                            }
                            j = at + 2;
                            seg_start = j;
                            continue;
                        }
                        if let Some(o) = owned.as_mut() {
                            o.extend_from_slice(&rec[seg_start..at]);
                        }
                        end_content = at;
                        j = at + 1;
                        break;
                    }
                }
            }
            // Lenient: anything up to the delimiter after the closing quote.
            let tail_end = memchr(dl, &rec[j.min(n)..]).map_or(n, |k| j + k);
            if wanted {
                let v = match owned {
                    Some(mut o) => {
                        o.extend_from_slice(&rec[j.min(n)..tail_end]);
                        Cow::Owned(o)
                    }
                    None if tail_end > j => {
                        let mut o = rec[i + 1..end_content].to_vec();
                        o.extend_from_slice(&rec[j..tail_end]);
                        Cow::Owned(o)
                    }
                    None => Cow::Borrowed(&rec[i + 1..end_content]),
                };
                f(col, v);
            }
            col += 1;
            if tail_end >= n {
                return col;
            }
            i = tail_end + 1;
        } else {
            let e = memchr(dl, &rec[i.min(n)..]).map_or(n, |k| i + k);
            if wanted {
                f(col, Cow::Borrowed(&rec[i.min(n)..e]));
            }
            col += 1;
            if e >= n {
                return col;
            }
            i = e + 1;
        }
    }
}

/// The fields of one row as text.
pub fn split_row(rec: &[u8], d: &CsvDialect) -> Vec<String> {
    let mut out = Vec::new();
    fields(strip_cr(rec), d, &|_| true, &mut |_, v| {
        out.push(String::from_utf8_lossy(&v).into_owned())
    });
    out
}

/// Bytes to text, borrowing when valid UTF-8.
pub(crate) fn text(b: Cow<'_, [u8]>) -> Cow<'_, str> {
    match b {
        Cow::Borrowed(s) => String::from_utf8_lossy(s),
        Cow::Owned(v) => match String::from_utf8(v) {
            Ok(s) => Cow::Owned(s),
            Err(e) => Cow::Owned(String::from_utf8_lossy(e.as_bytes()).into_owned()),
        },
    }
}

/// Complete rows at the start of `head` (a cut last row is dropped).
fn head_rows<'h>(head: &'h [u8], d: &CsvDialect, complete: bool, max: usize) -> Vec<&'h [u8]> {
    let mut rows = Vec::new();
    let mut r = Rows::new(d, St::FieldStart);
    let mut s = skip_bom(head);
    let mut i = s;
    while rows.len() < max {
        match r.next_eol(head, i) {
            Some(e) => {
                let row = strip_cr(&head[s..e]);
                if !row.is_empty() {
                    rows.push(row);
                }
                i = e + 1;
                s = i;
            }
            None => {
                if complete && s < head.len() {
                    let row = strip_cr(&head[s..]);
                    if !row.is_empty() {
                        rows.push(row);
                    }
                }
                break;
            }
        }
    }
    rows
}

fn field_count(row: &[u8], d: &CsvDialect) -> usize {
    fields(row, d, &|_| false, &mut |_, _| {})
}

/// Whether a value looks like data rather than a column name.
fn typed(s: &str, decimal_comma: bool) -> bool {
    !matches!(
        classify_cell(s, decimal_comma),
        ColType::Text | ColType::Unknown
    )
}

fn guess_header(rows: &[&[u8]], d: &CsvDialect) -> bool {
    let Some(first) = rows.first() else {
        return true;
    };
    let names = split_row(first, d);
    if names.iter().any(|n| n.trim().is_empty()) {
        return false;
    }
    if names.iter().any(|n| typed(n.trim(), d.decimal_comma)) {
        return false;
    }
    let mut uniq = std::collections::HashSet::new();
    if !names.iter().all(|n| uniq.insert(n.as_str())) {
        return false;
    }
    let body: Vec<Vec<String>> = rows[1..].iter().map(|r| split_row(r, d)).collect();
    if body.is_empty() {
        return true;
    }
    // A column whose values are typed (numbers, dates…) under a text name.
    for c in 0..names.len() {
        let vals: Vec<&str> = body
            .iter()
            .filter_map(|r| r.get(c))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if !vals.is_empty()
            && vals.iter().filter(|v| typed(v, d.decimal_comma)).count() * 10 >= vals.len() * 8
        {
            return true;
        }
    }
    // All text: a header if its values never appear again in their column.
    names.iter().enumerate().all(|(c, n)| {
        body.iter()
            .all(|r| r.get(c).is_none_or(|v| v.as_str() != n.as_str()))
    })
}

/// Detects CSV / TSV content. `head` is the start of the file (up to
/// [`crate::SNIFF_BYTES`]). Files named `.csv` `.tsv` `.tab` `.psv` are
/// always CSV (the dialect is sniffed); others only when at least 4 rows
/// split consistently into 2 or more fields.
pub fn sniff_csv(path: Option<&FsPath>, head: &[u8], total_len: u64) -> Option<CsvDialect> {
    let ext = path
        .and_then(|p| p.extension())
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let by_ext = matches!(ext.as_str(), "csv" | "tsv" | "tab" | "psv");
    let body = &head[skip_bom(head)..];
    if body.iter().all(|c| c.is_ascii_whitespace()) {
        return None;
    }
    // Binary content is never CSV.
    if memchr(0, &body[..body.len().min(64 << 10)]).is_some() {
        return None;
    }
    let complete = head.len() as u64 >= total_len;
    let quote = sniff_quote(body);
    let mut best: Option<(f64, usize, CsvDialect)> = None;
    let order: &[u8] = match ext.as_str() {
        "tsv" | "tab" => b"\t,;|",
        "psv" => b"|,;\t",
        _ => b",;\t|",
    };
    for &delim in order {
        let d = CsvDialect {
            delimiter: delim,
            quote,
            header: true,
            decimal_comma: false,
        };
        let rows = head_rows(head, &d, complete, SNIFF_ROWS);
        if rows.is_empty() {
            continue;
        }
        let counts: Vec<usize> = rows.iter().map(|r| field_count(r, &d)).collect();
        let mut freq = std::collections::HashMap::new();
        for &c in &counts {
            *freq.entry(c).or_insert(0usize) += 1;
        }
        let (&mode, &hits) = freq
            .iter()
            .max_by_key(|(c, n)| (**n, **c))
            .expect("non-empty");
        if mode < 2 {
            continue;
        }
        let consistency = hits as f64 / counts.len() as f64;
        let enough = if by_ext {
            consistency >= 0.5
        } else {
            rows.len() >= 4 && consistency >= 0.9 && (mode >= 3 || delim != b',')
        };
        if !enough {
            continue;
        }
        let better = match &best {
            None => true,
            Some((c, m, _)) => consistency > *c + 0.05 || (consistency >= *c - 0.05 && mode > *m),
        };
        if better {
            best = Some((consistency, mode, d));
        }
    }
    let mut d = match best {
        Some((_, _, d)) => d,
        None if by_ext => CsvDialect {
            delimiter: if matches!(ext.as_str(), "tsv" | "tab") {
                b'\t'
            } else if ext == "psv" {
                b'|'
            } else {
                b','
            },
            quote,
            header: true,
            decimal_comma: false,
        },
        None => return None,
    };
    let rows = head_rows(head, &d, complete, SNIFF_ROWS);
    d.decimal_comma = d.delimiter != b',' && sniff_decimal_comma(&rows, &d);
    d.header = guess_header(&rows, &d);
    Some(d)
}

fn sniff_quote(body: &[u8]) -> u8 {
    let sample = &body[..body.len().min(64 << 10)];
    let dq = memchr::memchr_iter(b'"', sample).count();
    if dq > 0 {
        return b'"';
    }
    // `'text'` fields right after a delimiter or a line start.
    let mut sq = 0;
    for (i, &c) in sample.iter().enumerate() {
        if c == b'\'' && (i == 0 || matches!(sample[i - 1], b',' | b';' | b'\t' | b'|' | b'\n')) {
            sq += 1;
        }
    }
    if sq >= 4 {
        b'\''
    } else {
        b'"'
    }
}

fn sniff_decimal_comma(rows: &[&[u8]], d: &CsvDialect) -> bool {
    let (mut comma, mut dot) = (0, 0);
    for r in rows.iter().take(100) {
        for v in split_row(r, d) {
            let t = v.trim();
            let body = t.strip_prefix('-').unwrap_or(t);
            let mut parts = body.splitn(2, [',', '.']);
            let (a, b) = (parts.next().unwrap_or(""), parts.next());
            if let Some(b) = b {
                let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
                if digits(a) && digits(b) {
                    if body.contains(',') {
                        comma += 1;
                    } else {
                        dot += 1;
                    }
                }
            }
        }
    }
    comma > 0 && dot == 0
}

/// Layout data of a CSV file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CsvLayout {
    pub dialect: CsvDialect,
    /// Column names (from the header, `col1`… otherwise or past it).
    pub columns: Vec<String>,
    /// Type used to read each column in filters (from a sample at layout
    /// time, then from the full analysis).
    pub col_types: Vec<ColType>,
    /// Byte range of the header row.
    pub header: Option<std::ops::Range<u64>>,
    /// Scanner state at each chunk start.
    pub(crate) starts: Vec<St>,
    /// The quoting was not RFC 4180 clean: start states came from a
    /// sequential pass.
    pub sequential: bool,
}

impl CsvLayout {
    /// Column index of a name.
    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c == name)
    }
}

/// Column names from a header row: blanks become `colN`, duplicates get a
/// `_2`, `_3`… suffix.
fn column_names(raw: &[String], width: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for i in 0..raw.len().max(width) {
        let base = raw
            .get(i)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("col{}", i + 1));
        let mut name = base.clone();
        let mut n = 2;
        while out.contains(&name) {
            name = format!("{base}_{n}");
            n += 1;
        }
        out.push(name);
    }
    out
}

/// Reads the row starting at `start` (up to its line break, CR stripped).
fn row_at<S: Source + ?Sized>(src: &S, d: &CsvDialect, start: u64) -> std::ops::Range<u64> {
    let len = src.len();
    let mut r = Rows::new(d, St::FieldStart);
    let mut pos = start;
    while pos < len {
        let w = src.read(pos..(pos + EXTEND).min(len));
        if let Some(e) = r.next_eol(&w, 0) {
            let end = pos + e as u64;
            let cr = end > start && src.read(end - 1..end).first() == Some(&b'\r');
            return start..end - cr as u64;
        }
        pos += w.len() as u64;
    }
    let cr = len > start && src.read(len - 1..len).first() == Some(&b'\r');
    start..len - cr as u64
}

impl Layout {
    /// Lays out a CSV file with the given dialect: a parallel quote-parity
    /// pass (or a sequential one for malformed quoting). `None` if cancelled.
    pub fn build_csv<S: Source + ?Sized>(
        src: &S,
        dialect: CsvDialect,
        ctl: &Control,
    ) -> Option<Layout> {
        Layout::build_csv_with(src, dialect, CHUNK, false, ctl)
    }

    /// [`Layout::build_csv`] with an explicit chunk size, optionally forcing
    /// the sequential pass (tests compare both).
    pub fn build_csv_with<S: Source + ?Sized>(
        src: &S,
        dialect: CsvDialect,
        chunk: u64,
        force_sequential: bool,
        ctl: &Control,
    ) -> Option<Layout> {
        let len = src.len();
        let n = chunk_count_of(len, chunk);
        let bom = skip_bom(&src.read(0..len.min(3))) as u64;
        // Header and a sample of rows for the column count and types.
        let mut header = None;
        let mut names: Vec<String> = Vec::new();
        let mut pos = bom;
        if dialect.header && pos < len {
            let r = row_at(src, &dialect, pos);
            names = split_row(&src.read(r.clone()), &dialect);
            pos = (r.end + 1).min(len);
            // Skip the '\n' after a stripped '\r'.
            if src.read(r.end..(r.end + 1).min(len)).first() == Some(&b'\r') {
                pos = (r.end + 2).min(len);
            }
            header = Some(r);
        }
        let mut width = names.len();
        let mut tally: Vec<TypeTally> = Vec::new();
        let sample_end = (pos + TYPE_SAMPLE).min(len);
        while pos < sample_end {
            if ctl.cancelled() {
                return None;
            }
            let r = row_at(src, &dialect, pos);
            let next = {
                let mut e = r.end;
                if src.read(e..(e + 1).min(len)).first() == Some(&b'\r') {
                    e += 1;
                }
                e + 1
            };
            let bytes = src.read(r.clone());
            if !bytes.is_empty() {
                let w = fields(&bytes, &dialect, &|_| true, &mut |c, v| {
                    if tally.len() <= c {
                        tally.resize_with(c + 1, TypeTally::default);
                    }
                    tally[c].add(classify_cell(&text(v), dialect.decimal_comma));
                });
                width = width.max(w);
            }
            if next <= pos {
                break;
            }
            pos = next;
        }
        let columns = column_names(&names, width);
        let col_types = (0..columns.len())
            .map(|c| tally.get(c).map_or(ColType::Unknown, |t| t.decide()))
            .collect();

        ctl.reset(len);
        let (q, dl) = (dialect.quote, dialect.delimiter);
        let mut sequential = force_sequential;
        let mut starts = Vec::with_capacity(n);
        if !sequential {
            // Pass 1: quote parity, and validity under both start states.
            let p = par_map(n, ctl, |k| {
                let r = chunk_range_of(len, chunk, k);
                let buf = src.read(r.clone());
                let prev = if r.start > 0 {
                    src.read(r.start - 1..r.start).first().copied()
                } else {
                    None
                };
                let after = src.read(r.end..(r.end + 1).min(len)).first().copied();
                let mut odd = false;
                // valid[0]: starting outside quotes; valid[1]: inside.
                let mut valid = [true, true];
                for i in memchr::memchr_iter(q, &buf) {
                    let before = if i > 0 { Some(buf[i - 1]) } else { prev };
                    let next = buf.get(i + 1).copied().or(after);
                    let open_ok = match before {
                        None => true,
                        Some(b) => b == dl || b == b'\n' || b == q,
                    };
                    let close_ok = match next {
                        None => true,
                        Some(b) => b == dl || b == b'\n' || b == b'\r' || b == q,
                    };
                    // Starting outside, even quotes open and odd ones close.
                    if odd {
                        valid[0] &= close_ok;
                        valid[1] &= open_ok;
                    } else {
                        valid[0] &= open_ok;
                        valid[1] &= close_ok;
                    }
                    odd = !odd;
                }
                ctl.done.fetch_add(buf.len() as u64, Ordering::Relaxed);
                (odd, valid, prev)
            })?;
            let mut inq = false;
            for (odd, valid, prev) in &p {
                if !valid[inq as usize] {
                    sequential = true;
                    break;
                }
                starts.push(if inq {
                    St::Quoted
                } else {
                    match prev {
                        None => St::FieldStart,
                        Some(b) if *b == q => St::QuoteInQuoted,
                        Some(b) if *b == dl || *b == b'\n' => St::FieldStart,
                        Some(_) => St::Unquoted,
                    }
                });
                inq ^= odd;
            }
        }
        if sequential {
            starts.clear();
            ctl.reset(len);
            let mut r = Rows::new(&dialect, St::FieldStart);
            for k in 0..n {
                if ctl.cancelled() {
                    return None;
                }
                starts.push(r.st);
                let range = chunk_range_of(len, chunk, k);
                let buf = src.read(range);
                let mut i = 0;
                while let Some(e) = r.next_eol(&buf, i) {
                    i = e + 1;
                }
                ctl.done.fetch_add(buf.len() as u64, Ordering::Relaxed);
            }
        }
        Some(Layout {
            mode: Mode::Document,
            kind: RecordKind::Csv(Arc::new(CsvLayout {
                dialect,
                columns,
                col_types,
                header,
                starts,
                sequential,
            })),
            len,
            chunk,
            starts: Vec::new(),
            chunks: 0..n,
            first_line: 0,
        })
    }
}

/// Calls `f` for every row starting in chunk `k`; returns the chunk's line
/// breaks.
pub(crate) fn chunk_rows<S: Source + ?Sized>(
    layout: &Layout,
    csv: &CsvLayout,
    src: &S,
    k: usize,
    f: &mut dyn FnMut(RecordRef<'_>),
) -> u64 {
    let len = layout.len;
    let r = chunk_range_of(len, layout.chunk, k);
    let (cs, ce) = (r.start, r.end);
    let buf = src.read(r);
    let nl = count_nl(&buf);
    let d = &csv.dialect;
    let st = csv.starts[k];
    let at_row_start =
        cs == 0 || (st == St::FieldStart && src.read(cs - 1..cs).first() == Some(&b'\n'));
    let mut i = if cs == 0 { skip_bom(&buf) } else { 0 };
    if !at_row_start {
        let mut rows = Rows::new(d, st);
        match rows.next_eol(&buf, 0) {
            Some(e) => i = e + 1,
            None => return nl,
        }
    }
    let mut rel = count_nl(&buf[..i]);
    let mut counted = i;
    while i < buf.len() {
        let s = i;
        let mut rows = Rows::new(d, St::FieldStart);
        let (end, next) = match rows.next_eol(&buf, s) {
            Some(e) => (cs + e as u64, e + 1),
            None => {
                // Follow the row past the chunk end.
                let mut pos = ce;
                let mut end = len;
                while pos < len {
                    let w = src.read(pos..(pos + EXTEND).min(len));
                    if let Some(e) = rows.next_eol(&w, 0) {
                        end = pos + e as u64;
                        break;
                    }
                    pos += w.len() as u64;
                }
                (end, buf.len())
            }
        };
        rel += count_nl(&buf[counted..s]);
        counted = s;
        let start = cs + s as u64;
        let is_header = csv.header.as_ref().is_some_and(|h| h.start == start);
        if !is_header {
            let bytes: Cow<'_, [u8]> = if end <= ce {
                Cow::Borrowed(&buf[s..(end - cs) as usize])
            } else {
                src.read(start..end)
            };
            let row = strip_cr(&bytes);
            if !row.is_empty() {
                f(RecordRef {
                    start,
                    bytes: row,
                    rel_line: rel,
                    meta: 0,
                });
            }
        }
        i = next;
    }
    nl
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(delim: u8) -> CsvDialect {
        CsvDialect {
            delimiter: delim,
            ..Default::default()
        }
    }

    #[test]
    fn rfc4180_fields() {
        let c = d(b',');
        assert_eq!(split_row(b"a,b,c", &c), ["a", "b", "c"]);
        assert_eq!(split_row(b"\"a,b\",\"c\"\"d\",", &c), ["a,b", "c\"d", ""]);
        assert_eq!(split_row(b"\"multi\nline\",x", &c), ["multi\nline", "x"]);
        assert_eq!(split_row(b",,", &c), ["", "", ""]);
        assert_eq!(split_row(b"\"\"", &c), [""]);
        assert_eq!(split_row(b"\"\"\"\"", &c), ["\""]);
        // Lenient: stray quotes and text after a closing quote.
        assert_eq!(split_row(b"ab\"c,d", &c), ["ab\"c", "d"]);
        assert_eq!(split_row(b"\"ab\"cd,e", &c), ["abcd", "e"]);
        assert_eq!(split_row(b"\"open", &c), ["open"]);
        assert_eq!(split_row(b"x\r", &c), ["x"]);
        assert_eq!(split_row("ñ;\"é;è\"".as_bytes(), &d(b';')), ["ñ", "é;è"]);
    }

    #[test]
    fn row_scanner_handles_quoted_newlines() {
        let c = d(b',');
        let data = b"a,\"x\ny\",b\n\"q\"\"\n\",2\nlast";
        let rows = head_rows(data, &c, true, 100);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], b"a,\"x\ny\",b");
        assert_eq!(rows[1], b"\"q\"\"\n\",2");
        assert_eq!(rows[2], b"last");
    }

    #[test]
    fn sniffing() {
        let p = |n: &str| Some(std::path::PathBuf::from(n));
        let s = |name: &str, t: &str| sniff_csv(p(name).as_deref(), t.as_bytes(), t.len() as u64);
        let x = s("a.csv", "id,nombre,edad\n1,Ana,30\n2,Luis,25\n").unwrap();
        assert_eq!((x.delimiter, x.header), (b',', true));
        let x = s(
            "a.txt",
            "id;nombre;importe\n1;Ana;12,5\n2;Luis;3,25\n3;Eva;1\n4;Pau;7,0\n",
        )
        .unwrap();
        assert_eq!((x.delimiter, x.header, x.decimal_comma), (b';', true, true));
        let x = s("a.tsv", "1\tAna\t30\n2\tLuis\t25\n").unwrap();
        assert_eq!((x.delimiter, x.header), (b'\t', false));
        let x = s("x.dat", "a|b|c\n1|2|3\n4|5|6\n7|8|9\n").unwrap();
        assert_eq!((x.delimiter, x.header), (b'|', true));
        // Quoted delimiters do not confuse the count.
        let x = s(
            "q.csv",
            "name,desc\n\"Ana\",\"a, b; c\"\n\"Luis\",\"x;y;z\"\n\"Eva\",\"w\"\n",
        )
        .unwrap();
        assert_eq!(x.delimiter, b',');
        // Plain prose is not CSV unless named so.
        assert!(s("a.txt", "Hola, qué tal.\nBien, gracias.\n").is_none());
        assert!(s("a.txt", "").is_none());
        // No header: first row has typed values.
        let x = s("n.csv", "1,Ana,2024-01-01\n2,Luis,2024-02-01\n").unwrap();
        assert!(!x.header);
        let x = s("h.csv", "nombre,ciudad\nAna,Bcn\nLuis,Mad\n").unwrap();
        assert!(x.header);
        let x = s("sq.csv", "'a','b'\n'1','x'\n'2','y'\n'3','z'\n").unwrap();
        assert_eq!(x.quote, b'\'');
    }

    /// Every row of a buffer parsed sequentially, as (start, bytes).
    fn sequential_rows(data: &[u8], c: &CsvDialect) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        let mut r = Rows::new(c, St::FieldStart);
        let mut s = skip_bom(data);
        let mut i = s;
        loop {
            match r.next_eol(data, i) {
                Some(e) => {
                    let row = strip_cr(&data[s..e]);
                    if !row.is_empty() {
                        out.push((s as u64, row.to_vec()));
                    }
                    i = e + 1;
                    s = i;
                }
                None => {
                    let row = strip_cr(&data[s..]);
                    if !row.is_empty() {
                        out.push((s as u64, row.to_vec()));
                    }
                    break;
                }
            }
        }
        out
    }

    fn layout_rows(
        data: &Vec<u8>,
        c: &CsvDialect,
        chunk: u64,
        seq: bool,
    ) -> (Vec<(u64, Vec<u8>)>, bool, u64) {
        let ctl = Control::default();
        let l = Layout::build_csv_with(data, *c, chunk, seq, &ctl).unwrap();
        let RecordKind::Csv(info) = &l.kind else {
            panic!()
        };
        let used_seq = info.sequential;
        let mut out = Vec::new();
        let mut lines = 0;
        l.drive(
            data,
            &ctl,
            None,
            Vec::new,
            |a: &mut Vec<(u64, Vec<u8>, u64)>, r| a.push((r.start, r.bytes.to_vec(), r.rel_line)),
            |a, line| {
                for (s, b, rel) in a {
                    // Line numbers agree with a plain count.
                    assert_eq!(line + rel, count_nl(&data[..s as usize]));
                    out.push((s, b));
                }
                lines = line;
            },
        );
        (out, used_seq, lines)
    }

    /// Tiny xorshift generator (no external crates).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
            &v[(self.next() % v.len() as u64) as usize]
        }
    }

    fn random_csv(rng: &mut Rng, rows: usize, malformed: bool) -> Vec<u8> {
        let atoms: &[&str] = &["a", "bb", "12", "-3.5", "", " ", "x y", "ñ", "é"];
        let mut out = Vec::new();
        for _ in 0..rows {
            let cols = 1 + rng.next() % 5;
            for c in 0..cols {
                if c > 0 {
                    out.push(b',');
                }
                match rng.next() % 6 {
                    0 => {
                        // Quoted with delimiters, quotes and line breaks.
                        out.push(b'"');
                        for _ in 0..rng.next() % 4 {
                            out.extend_from_slice(
                                rng.pick(&["\"\"", ",", "\n", "\r\n", "x", "\"\"\"\""])
                                    .as_bytes(),
                            );
                        }
                        out.push(b'"');
                    }
                    1 if malformed => out
                        .extend_from_slice(rng.pick(&["a\"b", "\"x\"y", "\"", "q\"\""]).as_bytes()),
                    _ => out.extend_from_slice(rng.pick(atoms).as_bytes()),
                }
            }
            out.extend_from_slice(if rng.next().is_multiple_of(4) {
                b"\r\n"
            } else {
                b"\n"
            });
        }
        out
    }

    #[test]
    fn chunk_boundaries_match_sequential_parse_property() {
        let c = CsvDialect {
            header: false,
            ..Default::default()
        };
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for case in 0..300 {
            let malformed = case % 3 == 0;
            let rows = 5 + (rng.next() % 60) as usize;
            let data = random_csv(&mut rng, rows, malformed);
            let want = sequential_rows(&data, &c);
            for chunk in [1u64, 2, 3, 5, 7, 16, 61, 4096] {
                let (got, _, _) = layout_rows(&data, &c, chunk, false);
                assert_eq!(
                    got,
                    want,
                    "case {case} chunk {chunk}: {:?}",
                    String::from_utf8_lossy(&data)
                );
                let (got, seq, _) = layout_rows(&data, &c, chunk, true);
                assert!(seq);
                assert_eq!(got, want, "sequential, case {case} chunk {chunk}");
            }
        }
    }

    #[test]
    fn malformed_quoting_falls_back_to_sequential() {
        let c = CsvDialect {
            header: false,
            ..Default::default()
        };
        let data = b"a\"b,c\nd,e\n\"f\ng\",h\n".to_vec();
        let (got, seq, _) = layout_rows(&data, &c, 4, false);
        assert!(seq);
        assert_eq!(got, sequential_rows(&data, &c));
        let clean = b"a,b\n\"c\nd\",e\n".to_vec();
        let (_, seq, _) = layout_rows(&clean, &c, 4, false);
        assert!(!seq);
    }

    #[test]
    fn header_columns_and_types() {
        let data = "\u{feff}id,nombre,,importe,nombre\r\n1,Ana,x,12.5,a\r\n2,\"Luis, el \"\"Gran\"\"\",y,3,b\r\n"
            .as_bytes()
            .to_vec();
        let ctl = Control::default();
        let l = Layout::build_csv(&data, CsvDialect::default(), &ctl).unwrap();
        let RecordKind::Csv(info) = &l.kind else {
            panic!()
        };
        assert_eq!(
            info.columns,
            ["id", "nombre", "col3", "importe", "nombre_2"]
        );
        assert_eq!(info.col_types[0], ColType::Int);
        assert_eq!(info.col_types[3], ColType::Decimal);
        assert_eq!(info.col_types[1], ColType::Text);
        let mut n = 0;
        l.drive(&data, &ctl, None, || 0, |a, _| *a += 1, |a, _| n += a);
        assert_eq!(n, 2);
    }
}
