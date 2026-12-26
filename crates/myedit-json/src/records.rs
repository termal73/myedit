//! The record-source abstraction: every format (JSON, CSV, SQL dump) lays
//! its records out in a [`Layout`] and turns one record's bytes into the
//! same value model ([`JVal`]), so the schema, the query language, filter
//! jobs, preview and export are shared.

use std::borrow::Cow;
use std::path::Path as FsPath;

use crate::csv::{fields as csv_fields, sniff_csv, text, CsvDialect, CsvLayout};
use crate::detect::{detect, Mode};
use crate::scan::{Layout, RecordKind};
use crate::sql::{sniff_sql, SqlDialect, SqlLayout};
use crate::value::{parse, InvalidJson, JVal, Need};

/// What kind of records a file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Json(Mode),
    Csv(CsvDialect),
    Sql(SqlDialect),
}

impl From<Mode> for Format {
    fn from(m: Mode) -> Format {
        Format::Json(m)
    }
}

impl Format {
    /// Short name: "JSON", "CSV", "TSV" or "SQL".
    pub fn name(&self) -> &'static str {
        match self {
            Format::Json(_) => "JSON",
            Format::Csv(d) if d.delimiter == b'\t' => "TSV",
            Format::Csv(_) => "CSV",
            Format::Sql(_) => "SQL",
        }
    }

    /// Spanish description for the panel header.
    pub fn label(&self) -> String {
        match self {
            Format::Json(m) => m.label().to_string(),
            Format::Csv(d) => d.label(),
            Format::Sql(d) => format!("volcado SQL ({})", d.label()),
        }
    }

    /// Records are rows with named columns (CSV and SQL).
    pub fn is_tabular(&self) -> bool {
        !matches!(self, Format::Json(_))
    }
}

/// Detects the record format of a file: JSON / JSON Lines first, then SQL
/// dumps, then CSV / TSV. `head` is the start of the file (up to
/// [`crate::SNIFF_BYTES`]).
pub fn detect_format(path: Option<&FsPath>, head: &[u8], total_len: u64) -> Option<Format> {
    if let Some(m) = detect(path, head, total_len) {
        return Some(Format::Json(m));
    }
    if let Some(d) = sniff_sql(path, head, total_len) {
        return Some(Format::Sql(d));
    }
    sniff_csv(path, head, total_len).map(Format::Csv)
}

/// Inferred type of a column (CSV / SQL).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColType {
    /// No non-empty value seen yet.
    #[default]
    Unknown,
    Int,
    Decimal,
    Bool,
    Date,
    DateTime,
    Text,
}

impl ColType {
    /// Spanish label.
    pub fn label(self) -> &'static str {
        match self {
            ColType::Unknown => "vacío",
            ColType::Int => "entero",
            ColType::Decimal => "decimal",
            ColType::Bool => "bool",
            ColType::Date => "fecha",
            ColType::DateTime => "fecha y hora",
            ColType::Text => "texto",
        }
    }
}

/// Counts of cell classes in a column.
#[derive(Clone, Debug, Default)]
pub struct TypeTally {
    pub n: [u64; 7],
}

impl TypeTally {
    pub fn add(&mut self, t: ColType) {
        self.n[t as usize] += 1;
    }

    /// The narrowest type covering every non-empty value.
    pub fn decide(&self) -> ColType {
        let has = |t: ColType| self.n[t as usize] > 0;
        let kinds = [
            ColType::Int,
            ColType::Decimal,
            ColType::Bool,
            ColType::Date,
            ColType::DateTime,
            ColType::Text,
        ];
        let seen: Vec<ColType> = kinds.iter().copied().filter(|&t| has(t)).collect();
        match seen.as_slice() {
            [] => ColType::Unknown,
            [t] => *t,
            [ColType::Int, ColType::Decimal] => ColType::Decimal,
            [ColType::Date, ColType::DateTime] => ColType::DateTime,
            _ => ColType::Text,
        }
    }
}

fn digits(s: &[u8]) -> bool {
    !s.is_empty() && s.iter().all(u8::is_ascii_digit)
}

/// An integer without superfluous leading zeros (`007` is a code, not 7).
fn int_text(s: &str) -> bool {
    let b = s.as_bytes();
    let b = b.strip_prefix(b"-").unwrap_or(b);
    digits(b) && (b.len() == 1 || b[0] != b'0')
}

/// A decimal number (`-12.5`, `3e8`, `12,5` with a decimal comma).
fn decimal_text(s: &str, decimal_comma: bool) -> Option<f64> {
    let b = s.as_bytes();
    let body = b.strip_prefix(b"-").unwrap_or(b);
    let sep = if decimal_comma { b',' } else { b'.' };
    let (int, rest) = match body.iter().position(|&c| c == sep) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let (frac, exp) = match rest {
        Some(r) => match r.iter().position(|&c| c == b'e' || c == b'E') {
            Some(i) => (Some(&r[..i]), Some(&r[i + 1..])),
            None => (Some(r), None),
        },
        None => match int.iter().position(|&c| c == b'e' || c == b'E') {
            Some(_) => return None,
            None => (None, None),
        },
    };
    if !digits(int) || (int.len() > 1 && int[0] == b'0') {
        return None;
    }
    if frac.is_some_and(|f| !digits(f)) {
        return None;
    }
    if let Some(e) = exp {
        let e = e
            .strip_prefix(b"-")
            .or_else(|| e.strip_prefix(b"+"))
            .unwrap_or(e);
        if !digits(e) {
            return None;
        }
    }
    if frac.is_none() && exp.is_none() {
        return None;
    }
    let t = if decimal_comma {
        s.replace(',', ".")
    } else {
        s.to_string()
    };
    t.parse::<f64>().ok().filter(|x| x.is_finite())
}

fn exp_ok(s: &str) -> bool {
    let b = s.as_bytes();
    let b = b.strip_prefix(b"-").unwrap_or(b);
    let Some(i) = b.iter().position(|&c| c == b'e' || c == b'E') else {
        return false;
    };
    let (m, e) = (&b[..i], &b[i + 1..]);
    let e = e
        .strip_prefix(b"-")
        .or_else(|| e.strip_prefix(b"+"))
        .unwrap_or(e);
    digits(m) && (m.len() == 1 || m[0] != b'0') && digits(e)
}

/// `YYYY-MM-DD`.
pub fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && digits(&b[0..4])
        && b[4] == b'-'
        && digits(&b[5..7])
        && b[7] == b'-'
        && digits(&b[8..10])
        && (1..=12).contains(&((b[5] - b'0') * 10 + b[6] - b'0'))
        && (1..=31).contains(&((b[8] - b'0') * 10 + b[9] - b'0'))
}

/// `YYYY-MM-DD[T ]HH:MM[:SS[.fff]][Z|±HH[:MM]]`.
pub fn is_datetime(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 16
        || !s.is_char_boundary(10)
        || !is_date(&s[..10])
        || !matches!(b[10], b'T' | b' ')
    {
        return false;
    }
    let t = &b[11..];
    if !(digits(&t[0..2]) && t[2] == b':' && digits(&t[3..5])) {
        return false;
    }
    let mut r = &t[5..];
    if r.first() == Some(&b':') {
        if r.len() < 3 || !digits(&r[1..3]) {
            return false;
        }
        r = &r[3..];
        if r.first() == Some(&b'.') {
            let n = r[1..].iter().take_while(|c| c.is_ascii_digit()).count();
            if n == 0 {
                return false;
            }
            r = &r[1 + n..];
        }
    }
    match r {
        [] | [b'Z'] => true,
        [b'+' | b'-', rest @ ..] => {
            let rest: Vec<u8> = rest.iter().copied().filter(|&c| c != b':').collect();
            (rest.len() == 2 || rest.len() == 4) && digits(&rest)
        }
        _ => false,
    }
}

/// A calendar date with an optional time, to compare by value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DateKey {
    /// Milliseconds since 1970-01-01 of the wall time as written.
    wall: i64,
    /// Minutes east of UTC, when the text says it.
    zone: Option<i64>,
}

impl DateKey {
    /// By instant when both carry a zone; else by the time as written.
    pub(crate) fn order(self, o: DateKey) -> std::cmp::Ordering {
        match (self.zone, o.zone) {
            (Some(a), Some(b)) => (self.wall - a * 60_000).cmp(&(o.wall - b * 60_000)),
            _ => self.wall.cmp(&o.wall),
        }
    }
}

/// Reads a text that is a whole date: `YYYY-M-D` or `D-M-YYYY` with `-`, `/`
/// or `.` (also `D/M/YY`; month first when only that reading is valid, as
/// `12/31/2024`), then optionally `T`, a space or a comma and
/// `H:MM[:SS[.fff]]`, `AM`/`PM` and a zone. `None` for anything else.
pub(crate) fn date_key(s: &str) -> Option<DateKey> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 6 || b.len() > 48 || !b[0].is_ascii_digit() || !s.is_ascii() {
        return None;
    }
    let end = b
        .iter()
        .position(|c| !c.is_ascii_digit() && !matches!(c, b'-' | b'/' | b'.'))
        .unwrap_or(b.len());
    let sep = *b[..end].iter().find(|c| !c.is_ascii_digit())? as char;
    let mut parts = s[..end].split(sep);
    let (x, y, z) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || ![x, y, z].iter().all(|p| digits(p.as_bytes())) {
        return None;
    }
    let n = |p: &str| p.parse::<i64>().ok();
    let (year, month, day) = match (x.len(), y.len(), z.len()) {
        (4, 1..=2, 1..=2) => (n(x)?, n(y)?, n(z)?),
        (1..=2, 1..=2, zl) if zl == 4 || (zl == 2 && sep == '/') => {
            let year = match (zl, n(z)?) {
                (4, v) => v,
                // As Excel does: 00-29 is 20xx, 30-99 is 19xx.
                (_, v) if v < 30 => 2000 + v,
                (_, v) => 1900 + v,
            };
            let (a, c) = (n(x)?, n(y)?);
            if c > 12 && a <= 12 {
                (year, a, c)
            } else {
                (year, c, a)
            }
        }
        _ => return None,
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last = match month {
        2 => 28 + i64::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if !(1..=last).contains(&day) {
        return None;
    }
    // Days since 1970-01-01, counting years from March.
    let y = year - i64::from(month <= 2);
    let (era, m) = (y.div_euclid(400), (month + 9) % 12);
    let yoe = y - era * 400;
    let days =
        era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * m + 2) / 5 + day - 1 - 719_468;
    let (time, zone) = match &s[end..] {
        "" => (0, None),
        rest => {
            let t = rest.strip_prefix(['T', 't', ' ', ',']).unwrap_or("");
            time_key(t.trim_start())?
        }
    };
    Some(DateKey {
        wall: days * 86_400_000 + time,
        zone,
    })
}

/// Whether a text starts as an ISO date (`YYYY-` or just `YYYY`), so that its
/// text order is its date order even when [`date_key`] cannot read it whole.
pub(crate) fn iso_like(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 4 && digits(&b[..4]) && matches!(b.get(4), None | Some(b'-'))
}

/// `H:MM[:SS[.fff]][ AM|PM][ Z|UTC|±HH[:MM]]`: milliseconds and zone.
fn time_key(s: &str) -> Option<(i64, Option<i64>)> {
    fn num(s: &mut &str, max: i64) -> Option<i64> {
        let l = s.bytes().take_while(u8::is_ascii_digit).count();
        if !(1..=2).contains(&l) {
            return None;
        }
        let v = s[..l].parse().ok()?;
        *s = &s[l..];
        (v <= max).then_some(v)
    }
    let mut s = s;
    let mut h = num(&mut s, 23)?;
    s = s.strip_prefix(':')?;
    let mut ms = num(&mut s, 59)? * 60_000;
    if let Some(r) = s.strip_prefix(':') {
        s = r;
        ms += num(&mut s, 60)? * 1000;
        if let Some(r) = s.strip_prefix(['.', ',']) {
            let l = r.bytes().take_while(u8::is_ascii_digit).count();
            if l == 0 {
                return None;
            }
            ms += format!("{:0<3}", &r[..l.min(3)]).parse::<i64>().ok()?;
            s = &r[l..];
        }
    }
    s = s.trim_start();
    if let Some(half) = s.get(..2).map(str::to_ascii_uppercase) {
        if half == "AM" || half == "PM" {
            if !(1..=12).contains(&h) {
                return None;
            }
            h = h % 12 + 12 * i64::from(half == "PM");
            s = s[2..].trim_start();
        }
    }
    let zone = match s {
        "" => None,
        _ if ["Z", "UTC", "GMT"]
            .iter()
            .any(|z| s.eq_ignore_ascii_case(z)) =>
        {
            Some(0)
        }
        _ => {
            let sign = match s.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let d: String = s[1..].chars().filter(|&c| c != ':').collect();
            if !matches!(d.len(), 2 | 4) || !digits(d.as_bytes()) {
                return None;
            }
            let min = d.get(2..).filter(|m| !m.is_empty()).unwrap_or("0");
            Some(sign * (d[..2].parse::<i64>().ok()? * 60 + min.parse::<i64>().ok()?))
        }
    };
    Some((h * 3_600_000 + ms, zone))
}

/// Classifies the text of a cell.
pub fn classify_cell(s: &str, decimal_comma: bool) -> ColType {
    if s.is_empty() {
        return ColType::Unknown;
    }
    let t = s.trim();
    if int_text(t) {
        return ColType::Int;
    }
    if decimal_text(t, decimal_comma).is_some() || (!decimal_comma && exp_ok(t)) {
        return ColType::Decimal;
    }
    if t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false") {
        return ColType::Bool;
    }
    if is_date(t) {
        return ColType::Date;
    }
    if is_datetime(t) {
        return ColType::DateTime;
    }
    ColType::Text
}

fn int_value<'a>(t: &str) -> Option<JVal<'a>> {
    if !int_text(t) {
        return None;
    }
    if let Ok(i) = t.parse::<i64>() {
        return Some(JVal::Int(i));
    }
    t.parse::<u64>().ok().map(JVal::UInt)
}

/// Value of a cell read as `ty` (`Unknown`: by its own look). Empty cells
/// are null; cells that do not fit the column type stay text.
pub(crate) fn cell_value(s: Cow<'_, str>, ty: ColType, decimal_comma: bool) -> JVal<'_> {
    if s.is_empty() {
        return JVal::Null;
    }
    let ty = if ty == ColType::Unknown {
        classify_cell(&s, decimal_comma)
    } else {
        ty
    };
    let t = s.trim();
    let v = match ty {
        ColType::Int => int_value(t),
        ColType::Decimal => int_value(t).or_else(|| {
            decimal_text(t, decimal_comma)
                .or_else(|| {
                    (!decimal_comma && exp_ok(t))
                        .then(|| t.parse().ok())
                        .flatten()
                })
                .map(JVal::Float)
        }),
        ColType::Bool => {
            if t.eq_ignore_ascii_case("true") {
                Some(JVal::Bool(true))
            } else if t.eq_ignore_ascii_case("false") {
                Some(JVal::Bool(false))
            } else {
                None
            }
        }
        _ => None,
    };
    v.unwrap_or(JVal::Str(s))
}

/// A row as (column, value) pairs.
pub(crate) type Fields<'a> = Vec<(Cow<'a, str>, JVal<'a>)>;

/// Reads records of one layout into values. Built once per job.
pub(crate) enum Reader<'l> {
    Json,
    Csv {
        csv: &'l CsvLayout,
        want: Vec<bool>,
        all: bool,
    },
    Sql {
        sql: &'l SqlLayout,
        /// Per column set: which columns the filter reads.
        want: Vec<Vec<bool>>,
        all: bool,
    },
}

impl<'l> Reader<'l> {
    /// A reader returning what `need` asks for.
    pub fn new(layout: &'l Layout, need: &Need) -> Reader<'l> {
        match &layout.kind {
            RecordKind::Csv(c) => Reader::Csv {
                csv: c,
                want: c.columns.iter().map(|n| need.wants(n)).collect(),
                all: need.is_all(),
            },
            RecordKind::Sql(s, _) => Reader::Sql {
                sql: s,
                want: s
                    .colsets
                    .iter()
                    .map(|cs| cs.names.iter().map(|n| need.wants(n)).collect())
                    .collect(),
                all: need.is_all(),
            },
            _ => Reader::Json,
        }
    }

    /// A reader returning every field.
    pub fn all(layout: &'l Layout) -> Reader<'l> {
        Reader::new(layout, &Need::everything())
    }

    pub fn is_tabular(&self) -> bool {
        !matches!(self, Reader::Json)
    }

    /// The record as a value (an object for CSV / SQL rows).
    pub fn value<'a>(
        &'a self,
        bytes: &'a [u8],
        meta: u32,
        need: &Need,
    ) -> Result<JVal<'a>, InvalidJson>
    where
        'l: 'a,
    {
        match self {
            Reader::Json => parse(bytes, need),
            Reader::Csv { csv, want, all } => {
                let mut out = Vec::new();
                let d = &csv.dialect;
                let n = csv_fields(
                    bytes,
                    d,
                    &|c| *all || want.get(c).copied().unwrap_or(false),
                    &mut |c, v| {
                        let Some(name) = csv.columns.get(c) else {
                            return;
                        };
                        let ty = csv.col_types.get(c).copied().unwrap_or_default();
                        out.push((
                            Cow::Borrowed(name.as_str()),
                            cell_value(text(v), ty, d.decimal_comma),
                        ));
                    },
                );
                Ok(JVal::Obj(out, n.min(csv.columns.len())))
            }
            Reader::Sql { sql, want, all } => {
                let cs = (meta >> 1) as usize;
                let w = want.get(cs);
                sql.row_value(bytes, meta, &|c| {
                    *all || w.and_then(|w| w.get(c)).copied().unwrap_or(false)
                })
            }
        }
    }

    /// Every field of a tabular record as (name, value); `None` for JSON.
    pub fn fields<'a>(
        &'a self,
        bytes: &'a [u8],
        meta: u32,
    ) -> Option<Result<Fields<'a>, InvalidJson>>
    where
        'l: 'a,
    {
        if !self.is_tabular() {
            return None;
        }
        Some(
            self.value(bytes, meta, &Need::everything())
                .map(|v| match v {
                    JVal::Obj(f, _) => f,
                    _ => Vec::new(),
                }),
        )
    }

    /// Raw-byte pre-check for tabular records: false means no match.
    pub fn prefilter(&self, filter: &crate::eval::Filter, bytes: &[u8]) -> bool {
        match self {
            Reader::Json => filter.prefilter(bytes),
            Reader::Csv { .. } => filter.prefilter_tabular(bytes),
            Reader::Sql { .. } => {
                memchr::memchr(b'\\', bytes).is_some()
                    || memchr::memmem::find(bytes, b"char(").is_some()
                    || memchr::memmem::find(bytes, b"CHAR(").is_some()
                    || memchr::memmem::find(bytes, b"unistr(").is_some()
                    || filter.prefilter_tabular(bytes)
            }
        }
    }
}

/// Column names of a tabular layout (the selected SQL table's), for column
/// index paths (`.[2]`) and exports.
pub fn layout_columns(layout: &Layout) -> Option<&[String]> {
    match &layout.kind {
        RecordKind::Csv(c) => Some(&c.columns),
        RecordKind::Sql(s, t) => s
            .tables
            .get(*t)
            .map(|t| s.colsets[t.colset as usize].names.as_slice()),
        _ => None,
    }
}

/// Column types of a tabular layout.
pub fn layout_col_types(layout: &Layout) -> Option<&[ColType]> {
    match &layout.kind {
        RecordKind::Csv(c) => Some(&c.col_types),
        RecordKind::Sql(s, t) => s
            .tables
            .get(*t)
            .map(|t| s.colsets[t.colset as usize].types.as_slice()),
        _ => None,
    }
}

/// The value of a JVal as display text (no quotes for strings).
pub(crate) fn display(v: &JVal<'_>) -> String {
    match v {
        JVal::Null => "null".into(),
        JVal::Bool(b) => b.to_string(),
        JVal::Int(i) => i.to_string(),
        JVal::UInt(u) => u.to_string(),
        JVal::Float(f) => f.to_string(),
        JVal::Str(s) => s.to_string(),
        other => crate::value::to_json(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_classes() {
        let c = |s| classify_cell(s, false);
        assert_eq!(c("12"), ColType::Int);
        assert_eq!(c("-0"), ColType::Int);
        assert_eq!(c("007"), ColType::Text);
        assert_eq!(c("12.50"), ColType::Decimal);
        assert_eq!(c("1e9"), ColType::Decimal);
        assert_eq!(c("0.5"), ColType::Decimal);
        assert_eq!(c("12,5"), ColType::Text);
        assert_eq!(classify_cell("12,5", true), ColType::Decimal);
        assert_eq!(c("TRUE"), ColType::Bool);
        assert_eq!(c("2024-02-29"), ColType::Date);
        assert_eq!(c("2024-13-01"), ColType::Text);
        assert_eq!(c("2024-02-29T10:20:30Z"), ColType::DateTime);
        assert_eq!(c("2024-02-29 10:20"), ColType::DateTime);
        assert_eq!(c("2024-02-29T10:20:30.123+01:00"), ColType::DateTime);
        assert_eq!(c("2024-02-29T10:2"), ColType::Text);
        assert_eq!(c(""), ColType::Unknown);
        assert_eq!(c("Ana"), ColType::Text);
        assert_eq!(c(" 42 "), ColType::Int);
        let mut t = TypeTally::default();
        t.add(ColType::Int);
        t.add(ColType::Unknown);
        assert_eq!(t.decide(), ColType::Int);
        t.add(ColType::Decimal);
        assert_eq!(t.decide(), ColType::Decimal);
        t.add(ColType::Text);
        assert_eq!(t.decide(), ColType::Text);
    }

    #[test]
    fn cell_values_follow_the_column_type() {
        let v = |s: &'static str, t| cell_value(Cow::Borrowed(s), t, false);
        assert_eq!(v("12", ColType::Int), JVal::Int(12));
        assert_eq!(v("12", ColType::Text), JVal::Str("12".into()));
        assert_eq!(v("x", ColType::Int), JVal::Str("x".into()));
        assert_eq!(v("", ColType::Text), JVal::Null);
        assert_eq!(v("3", ColType::Decimal), JVal::Int(3));
        assert_eq!(v("3.5", ColType::Decimal), JVal::Float(3.5));
        assert_eq!(
            v("18446744073709551615", ColType::Int),
            JVal::UInt(u64::MAX)
        );
        assert_eq!(v("false", ColType::Unknown), JVal::Bool(false));
        assert_eq!(
            cell_value(Cow::Borrowed("1,25"), ColType::Decimal, true),
            JVal::Float(1.25)
        );
    }
}
