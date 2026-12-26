//! Records and fields: RFC 4180 parsing (lenient with malformed quoting),
//! quoting, the editable [`Row`] and the record stream over a snapshot.
//!
//! A *record* is one CSV row: one line, or several when a quoted field
//! holds line breaks. Records are handed out without their terminator; the
//! terminator (`\n`, `\r\n` or nothing for an unterminated last record) is
//! kept apart so rewrites preserve it.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;

use memchr::{memchr, memchr2};
use myedit_core::Snapshot;
use myedit_json::CsvDialect;

use crate::CsvError;

/// A record longer than this (an unterminated quote swallowing the rest of
/// the file) is cut at its line ends instead of growing further.
pub const MAX_RECORD: usize = 16 << 20;

/// Where one field of a record is (offsets inside the record bytes; the
/// raw text, quotes included).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FieldSpan {
    pub start: usize,
    pub end: usize,
    /// The field starts with the quote character.
    pub quoted: bool,
}

impl FieldSpan {
    pub fn range(&self) -> Range<usize> {
        self.start..self.end
    }

    /// The value inside the quotes (for display / caret placement): the
    /// raw text without its opening and closing quote.
    pub fn inner(&self, rec: &[u8], q: u8) -> Range<usize> {
        if !self.quoted || self.end <= self.start {
            return self.range();
        }
        let s = self.start + 1;
        let e = if self.end > s && rec[self.end - 1] == q {
            self.end - 1
        } else {
            self.end
        };
        s..e.max(s)
    }
}

/// Quoting problems found while splitting a record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuoteIssues {
    /// A quote inside an unquoted field (`ab"c`).
    pub stray: Option<usize>,
    /// Text between a closing quote and the delimiter (`"ab"c`).
    pub after_close: Option<usize>,
    /// A quoted field never closed.
    pub unterminated: Option<usize>,
}

impl QuoteIssues {
    pub fn any(&self) -> bool {
        self.stray.is_some() || self.after_close.is_some() || self.unterminated.is_some()
    }
}

/// Splits one record (without terminator) into field spans; returns the
/// quoting problems seen. An empty record has one empty field.
pub fn split_fields(rec: &[u8], d: &CsvDialect, out: &mut Vec<FieldSpan>) -> QuoteIssues {
    out.clear();
    let (dl, q) = (d.delimiter, d.quote);
    let n = rec.len();
    let mut issues = QuoteIssues::default();
    let mut i = 0;
    loop {
        if i < n && rec[i] == q {
            let start = i;
            let mut j = i + 1;
            let mut closed = false;
            while j < n {
                match memchr(q, &rec[j..]) {
                    None => {
                        j = n;
                        break;
                    }
                    Some(k) => {
                        let at = j + k;
                        if at + 1 < n && rec[at + 1] == q {
                            j = at + 2;
                            continue;
                        }
                        j = at + 1;
                        closed = true;
                        break;
                    }
                }
            }
            if !closed {
                issues.unterminated.get_or_insert(start);
            }
            let end = match memchr(dl, &rec[j.min(n)..]) {
                Some(k) => j + k,
                None => n,
            };
            if end > j {
                issues.after_close.get_or_insert(j);
            }
            out.push(FieldSpan {
                start,
                end,
                quoted: true,
            });
            if end >= n {
                return issues;
            }
            i = end + 1;
        } else {
            let end = memchr(dl, &rec[i.min(n)..]).map_or(n, |k| i + k);
            if issues.stray.is_none() {
                if let Some(k) = memchr(q, &rec[i.min(n)..end]) {
                    issues.stray = Some(i + k);
                }
            }
            out.push(FieldSpan {
                start: i,
                end,
                quoted: false,
            });
            if end >= n {
                return issues;
            }
            i = end + 1;
        }
    }
}

/// The value of a raw field: quotes removed and `""` turned into `"`
/// (text after a closing quote is kept, leniently).
pub fn decode<'a>(raw: &'a [u8], q: u8) -> Cow<'a, [u8]> {
    if raw.first() != Some(&q) {
        return Cow::Borrowed(raw);
    }
    let body = &raw[1..];
    let mut out: Option<Vec<u8>> = None;
    let mut i = 0;
    let mut seg = 0;
    while i < body.len() {
        match memchr(q, &body[i..]) {
            None => break,
            Some(k) => {
                let at = i + k;
                if at + 1 < body.len() && body[at + 1] == q {
                    let o = out.get_or_insert_with(Vec::new);
                    o.extend_from_slice(&body[seg..=at]);
                    i = at + 2;
                    seg = i;
                    continue;
                }
                // Closing quote: the rest (lenient tail) follows.
                if out.is_none() && at + 1 == body.len() {
                    return Cow::Borrowed(&body[..at]);
                }
                let mut o = out.take().unwrap_or_default();
                o.extend_from_slice(&body[seg..at]);
                o.extend_from_slice(&body[at + 1..]);
                return Cow::Owned(o);
            }
        }
    }
    match out {
        Some(mut o) => {
            o.extend_from_slice(&body[seg..]);
            Cow::Owned(o)
        }
        None => Cow::Borrowed(body),
    }
}

/// [`decode`] as text (invalid UTF-8 replaced).
pub fn decode_str(raw: &[u8], q: u8) -> Cow<'_, str> {
    match decode(raw, q) {
        Cow::Borrowed(b) => String::from_utf8_lossy(b),
        Cow::Owned(v) => Cow::Owned(match String::from_utf8(v) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        }),
    }
}

/// Whether `value` must be quoted to be written as one field.
pub fn needs_quotes(value: &str, d: &CsvDialect) -> bool {
    value
        .bytes()
        .any(|b| b == d.delimiter || b == d.quote || b == b'\n' || b == b'\r')
}

/// `value` quoted with every quote doubled.
pub fn quote_always(value: &str, d: &CsvDialect) -> String {
    let q = d.quote as char;
    let mut s = String::with_capacity(value.len() + 2);
    s.push(q);
    for c in value.chars() {
        if c == q {
            s.push(q);
        }
        s.push(c);
    }
    s.push(q);
    s
}

/// `value` as a field: quoted only when it has to be.
pub fn quote<'a>(value: &'a str, d: &CsvDialect) -> Cow<'a, str> {
    if needs_quotes(value, d) {
        Cow::Owned(quote_always(value, d))
    } else {
        Cow::Borrowed(value)
    }
}

/// Formats `cells` as one record (no terminator).
pub fn format_record<S: AsRef<str>>(cells: &[S], d: &CsvDialect) -> String {
    let mut out = String::new();
    for (i, c) in cells.iter().enumerate() {
        if i > 0 {
            out.push(d.delimiter as char);
        }
        out.push_str(&quote(c.as_ref(), d));
    }
    out
}

/// The decoded values of one record.
pub fn record_values(rec: &[u8], d: &CsvDialect) -> Vec<String> {
    let mut spans = Vec::new();
    split_fields(rec, d, &mut spans);
    spans
        .iter()
        .map(|s| decode_str(&rec[s.range()], d.quote).into_owned())
        .collect()
}

/// Parses `text` (e.g. the clipboard) into rows of values with `d`; a
/// trailing line break does not add an empty row.
pub fn parse_text(text: &str, d: &CsvDialect) -> Vec<Vec<String>> {
    let bytes = text.as_bytes();
    let mut rows = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let (end, next) = record_end(bytes, at, d);
        let mut rec = &bytes[at..end];
        if rec.last() == Some(&b'\r') {
            rec = &rec[..rec.len() - 1];
        }
        rows.push(record_values(rec, d));
        at = next;
    }
    rows
}

/// End of the record starting at `at` in `buf` (index of its `\n`, or the
/// buffer end) and where the next one starts.
pub fn record_end(buf: &[u8], at: usize, d: &CsvDialect) -> (usize, usize) {
    let mut st = St::FieldStart;
    let mut i = at;
    loop {
        match scan(&buf[i..], &mut st, d) {
            Some(k) => {
                let e = i + k;
                if st == St::Quoted {
                    i = e + 1;
                    continue;
                }
                return (e, e + 1);
            }
            None => return (buf.len(), buf.len()),
        }
    }
}

/// State of the line-level quote scanner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum St {
    #[default]
    FieldStart,
    Unquoted,
    Quoted,
    QuoteInQuoted,
}

/// Scans `buf` from state `st` until a `\n` reached outside quotes or, when
/// inside quotes, the first `\n` (the state then stays `Quoted`): returns
/// the index of that `\n`, or `None` at the buffer end.
fn scan(buf: &[u8], st: &mut St, d: &CsvDialect) -> Option<usize> {
    let (dl, q) = (d.delimiter, d.quote);
    let n = buf.len();
    let mut i = 0;
    while i < n {
        match *st {
            St::Quoted => {
                let k = memchr2(q, b'\n', &buf[i..])?;
                let c = buf[i + k];
                i += k + 1;
                if c == b'\n' {
                    return Some(i - 1);
                }
                *st = St::QuoteInQuoted;
            }
            St::QuoteInQuoted | St::FieldStart => {
                let c = buf[i];
                i += 1;
                *st = if c == q {
                    St::Quoted
                } else if c == dl {
                    St::FieldStart
                } else if c == b'\n' {
                    *st = St::FieldStart;
                    return Some(i - 1);
                } else {
                    St::Unquoted
                };
            }
            St::Unquoted => {
                let k = memchr2(dl, b'\n', &buf[i..])?;
                let c = buf[i + k];
                i += k + 1;
                *st = St::FieldStart;
                if c == b'\n' {
                    return Some(i - 1);
                }
            }
        }
    }
    None
}

/// Whether a line (body plus its `\n`) leaves the scanner inside a quoted
/// field, starting from `st` (updated).
pub fn line_continues(line: &[u8], st: &mut St, d: &CsvDialect) -> bool {
    let body = line.strip_suffix(b"\n").unwrap_or(line);
    // Scan the body: no `\n` inside a line.
    let _ = scan(body, st, d);
    let cont = *st == St::Quoted;
    if !cont {
        *st = St::FieldStart;
    }
    cont
}

/// One record of a stream.
pub struct RecordRef<'a> {
    /// Document offset of its first byte.
    pub start: u64,
    /// Its bytes without the terminator (inner line breaks included).
    pub bytes: &'a [u8],
    /// `\n`, `\r\n` or empty (unterminated last record).
    pub eol: &'a [u8],
    /// 0-based record number.
    pub index: u64,
    /// Number of lines it spans.
    pub lines: u32,
    /// It was cut at [`MAX_RECORD`] (an unterminated quote).
    pub cut: bool,
}

fn split_eol(line: &[u8]) -> (&[u8], &[u8]) {
    if let Some(b) = line.strip_suffix(b"\r\n") {
        (b, &line[b.len()..])
    } else if let Some(b) = line.strip_suffix(b"\n") {
        (b, &line[b.len()..])
    } else {
        (line, &[])
    }
}

/// Streams the records of `range` (which must start on a record start and
/// end on a line boundary) with bounded memory. `f` returns false to stop.
/// Returns `Ok(false)` if stopped or cancelled.
pub fn for_each_record(
    snap: &Snapshot,
    range: Range<u64>,
    d: &CsvDialect,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    mut f: impl FnMut(RecordRef<'_>) -> bool,
) -> Result<bool, CsvError> {
    let mut pending: Vec<u8> = Vec::new();
    let mut pend_start = 0u64;
    let mut pend_lines = 0u32;
    let mut st = St::FieldStart;
    let mut index = 0u64;
    let mut stopped = false;
    let finished = snap.for_each_line(range, cancel, progress, |start, line| {
        let cont = line_continues(line, &mut st, d);
        if pending.is_empty() && !cont {
            let (body, eol) = split_eol(line);
            let r = RecordRef {
                start,
                bytes: body,
                eol,
                index,
                lines: 1,
                cut: false,
            };
            index += 1;
            if !f(r) {
                stopped = true;
                return false;
            }
            return true;
        }
        if pending.is_empty() {
            pend_start = start;
            pend_lines = 0;
        }
        pending.extend_from_slice(line);
        pend_lines += 1;
        let cut = cont && pending.len() > MAX_RECORD;
        if cont && !cut && line.ends_with(b"\n") {
            return true;
        }
        if cut {
            st = St::FieldStart;
        }
        let (body, eol) = split_eol(&pending);
        let r = RecordRef {
            start: pend_start,
            bytes: body,
            eol,
            index,
            lines: pend_lines,
            cut: cut || cont,
        };
        index += 1;
        let go = f(r);
        pending.clear();
        if !go {
            stopped = true;
        }
        go
    });
    if !finished && !stopped {
        return Ok(false);
    }
    if stopped {
        return Ok(false);
    }
    if !pending.is_empty() {
        let (body, eol) = split_eol(&pending);
        let r = RecordRef {
            start: pend_start,
            bytes: body,
            eol,
            index,
            lines: pend_lines,
            cut: true,
        };
        if !f(r) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Records of an in-memory buffer (the start of a document, a window),
/// each as (start offset in `buf`, body range, eol length). A record cut
/// by the end of `buf` is returned only when `complete`.
pub fn records_in(buf: &[u8], d: &CsvDialect, complete: bool) -> Vec<(Range<usize>, usize)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < buf.len() {
        let (end, next) = record_end(buf, at, d);
        if end == buf.len() && !complete {
            break;
        }
        let mut body_end = end;
        let mut eol = (next - end).min(1);
        if body_end > at && buf[body_end - 1] == b'\r' && end < buf.len() {
            body_end -= 1;
            eol += 1;
        }
        out.push((at..body_end, eol));
        at = next;
    }
    out
}

/// One cell of a [`Row`] being rewritten.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cell {
    /// Raw field text of the input record (kept byte for byte).
    Span(usize, usize),
    /// A new value, quoted on output only if needed.
    Val(String),
    /// A new value always written quoted.
    Quoted(String),
    /// Raw field text written verbatim (already quoted as needed).
    Raw(String),
}

/// An editable record: its raw bytes, cells referring to them or holding
/// new values, and its terminator.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub buf: Vec<u8>,
    pub cells: Vec<Cell>,
    pub eol: Vec<u8>,
    /// 0-based record number in the input.
    pub index: u64,
    /// The header record (first record of a dialect with a header).
    pub header: bool,
    spans: Vec<FieldSpan>,
}

impl Row {
    /// Loads `r` (reusing the buffers).
    pub fn load(&mut self, r: &RecordRef<'_>, d: &CsvDialect) {
        self.buf.clear();
        self.buf.extend_from_slice(r.bytes);
        self.eol.clear();
        self.eol.extend_from_slice(r.eol);
        self.index = r.index;
        self.header = d.header && r.index == 0;
        split_fields(&self.buf, d, &mut self.spans);
        self.cells.clear();
        self.cells
            .extend(self.spans.iter().map(|s| Cell::Span(s.start, s.end)));
    }

    /// A row made of values.
    pub fn from_values<S: AsRef<str>>(vals: &[S], eol: &[u8]) -> Row {
        Row {
            cells: vals
                .iter()
                .map(|v| Cell::Val(v.as_ref().to_string()))
                .collect(),
            eol: eol.to_vec(),
            ..Row::default()
        }
    }

    pub fn len(&self) -> usize {
        self.cells.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Value of cell `i` (empty past the end).
    pub fn value(&self, i: usize, d: &CsvDialect) -> Cow<'_, str> {
        match self.cells.get(i) {
            None => Cow::Borrowed(""),
            Some(Cell::Span(s, e)) => decode_str(&self.buf[*s..*e], d.quote),
            Some(Cell::Val(v)) | Some(Cell::Quoted(v)) => Cow::Borrowed(v),
            Some(Cell::Raw(r)) => decode_str(r.as_bytes(), d.quote),
        }
    }

    /// Raw text of cell `i` as it would be written with `d`.
    pub fn raw(&self, i: usize, d: &CsvDialect) -> Cow<'_, str> {
        match self.cells.get(i) {
            None => Cow::Borrowed(""),
            Some(Cell::Span(s, e)) => String::from_utf8_lossy(&self.buf[*s..*e]),
            Some(Cell::Val(v)) => quote(v, d),
            Some(Cell::Quoted(v)) => Cow::Owned(quote_always(v, d)),
            Some(Cell::Raw(r)) => Cow::Borrowed(r),
        }
    }

    /// Sets cell `i`, padding with empty cells.
    pub fn set(&mut self, i: usize, v: String) {
        self.pad(i + 1);
        self.cells[i] = Cell::Val(v);
    }

    /// At least `n` cells.
    pub fn pad(&mut self, n: usize) {
        while self.cells.len() < n {
            self.cells.push(Cell::Val(String::new()));
        }
    }

    /// The decoded values.
    pub fn values(&self, d: &CsvDialect) -> Vec<String> {
        (0..self.cells.len())
            .map(|i| self.value(i, d).into_owned())
            .collect()
    }

    /// Appends the record (no terminator) written with `out_d`; raw cells
    /// are copied as they are when the input dialect `in_d` has the same
    /// delimiter and quote, re-quoted otherwise.
    pub fn write(&self, in_d: &CsvDialect, out_d: &CsvDialect, out: &mut Vec<u8>) {
        let same = in_d.delimiter == out_d.delimiter && in_d.quote == out_d.quote;
        for (i, c) in self.cells.iter().enumerate() {
            if i > 0 {
                out.push(out_d.delimiter);
            }
            match c {
                Cell::Span(s, e) if same => out.extend_from_slice(&self.buf[*s..*e]),
                Cell::Span(s, e) => {
                    let v = decode_str(&self.buf[*s..*e], in_d.quote);
                    out.extend_from_slice(quote(&v, out_d).as_bytes());
                }
                Cell::Val(v) => out.extend_from_slice(quote(v, out_d).as_bytes()),
                Cell::Quoted(v) => out.extend_from_slice(quote_always(v, out_d).as_bytes()),
                Cell::Raw(r) => out.extend_from_slice(r.as_bytes()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d() -> CsvDialect {
        CsvDialect::default()
    }

    #[test]
    fn split_and_decode() {
        let rec = br#"a,"b,c","d""e",,"x"y"#;
        let mut sp = Vec::new();
        let iss = split_fields(rec, &d(), &mut sp);
        let vals: Vec<String> = sp
            .iter()
            .map(|s| decode_str(&rec[s.range()], b'"').into_owned())
            .collect();
        assert_eq!(vals, ["a", "b,c", "d\"e", "", "xy"]);
        assert!(iss.after_close.is_some());
        assert!(iss.stray.is_none());
        let mut sp = Vec::new();
        assert!(split_fields(b"ab\"c,d", &d(), &mut sp).stray.is_some());
        assert!(split_fields(b"\"abc", &d(), &mut sp).unterminated.is_some());
        split_fields(b"", &d(), &mut sp);
        assert_eq!(sp.len(), 1);
    }

    #[test]
    fn quoting_round_trips() {
        for v in ["plain", "a,b", "say \"hi\"", "line\nbreak", "cr\r\nlf", ""] {
            let f = quote(v, &d());
            let back = decode_str(f.as_bytes(), b'"');
            assert_eq!(back, v);
        }
        assert_eq!(quote("a,b", &d()), "\"a,b\"");
        assert_eq!(quote("x", &d()), "x");
    }

    #[test]
    fn records_with_embedded_newlines() {
        let text = "h1,h2\r\n1,\"a\r\nb\"\r\n2,c";
        let mut doc = myedit_core::Document::from_text(text);
        let snap = doc.snapshot();
        let mut got = Vec::new();
        for_each_record(&snap, 0..snap.len(), &d(), None, None, |r| {
            got.push((
                String::from_utf8_lossy(r.bytes).into_owned(),
                r.eol.to_vec(),
                r.lines,
            ));
            true
        })
        .unwrap();
        assert_eq!(
            got,
            vec![
                ("h1,h2".into(), b"\r\n".to_vec(), 1),
                ("1,\"a\r\nb\"".into(), b"\r\n".to_vec(), 2),
                ("2,c".into(), vec![], 1)
            ]
        );
        let rs = records_in(text.as_bytes(), &d(), true);
        assert_eq!(rs.len(), 3);
        assert_eq!(&text[rs[1].0.clone()], "1,\"a\r\nb\"");
        assert_eq!(rs[1].1, 2);
    }

    #[test]
    fn parse_clipboard_text() {
        let tsv = CsvDialect {
            delimiter: b'\t',
            ..d()
        };
        assert_eq!(
            parse_text("a\tb\nc\t\"d\ne\"\n", &tsv),
            vec![vec!["a", "b"], vec!["c", "d\ne"]]
        );
    }
}
