//! SQL dumps: MySQL / MariaDB (`mysqldump`, extended multi-row inserts,
//! backslash escapes), PostgreSQL (`pg_dump`, `COPY … FROM stdin` blocks
//! and `--inserts`) and SQLite (`.dump`). Each `INSERT` tuple or `COPY`
//! line is a record of its table; tables get their columns from
//! `CREATE TABLE` or from the statement's column list.
//!
//! **Layout.** Strings may hold `;`, quotes and line breaks, and whether a
//! backslash escapes depends on the dialect, so record boundaries are found
//! by one sequential streaming pass of a small lexer (memchr-accelerated,
//! bounded memory). It records, for every chunk, where the first record
//! starting in it begins and in which statement context (table, column set,
//! `INSERT` or `COPY`). Filtering then runs chunks in parallel from those
//! clean points, exactly like JSON and CSV.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path as FsPath;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use memchr::{memchr, memchr2, memchr3};

use crate::detect::skip_bom;
use crate::records::{cell_value, ColType};
use crate::scan::{
    chunk_count_of, chunk_range_of, count_nl, Control, Layout, RecordKind, RecordRef, CHUNK,
};
use crate::value::{InvalidJson, JVal};
use crate::{Mode, Source};

/// Bytes read per block by the lexer.
const BLOCK: u64 = 4 << 20;
/// Longest `CREATE TABLE` / statement header kept to parse columns.
const MAX_DDL: usize = 1 << 20;

/// SQL dialect of a dump (decides whether `\` escapes in strings).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SqlDialect {
    MySql,
    Postgres,
    Sqlite,
    Generic,
}

impl SqlDialect {
    pub fn label(self) -> &'static str {
        match self {
            SqlDialect::MySql => "MySQL/MariaDB",
            SqlDialect::Postgres => "PostgreSQL",
            SqlDialect::Sqlite => "SQLite",
            SqlDialect::Generic => "SQL genérico",
        }
    }

    fn backslash(self) -> bool {
        self == SqlDialect::MySql
    }
}

fn find_ci(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

/// A line of `head` starts with `kw` (case-insensitive).
fn line_starts_with(head: &[u8], kw: &[u8]) -> bool {
    head.split(|&c| c == b'\n').any(|l| {
        let l = l.trim_ascii_start();
        l.len() >= kw.len() && l[..kw.len()].eq_ignore_ascii_case(kw)
    })
}

/// Detects a SQL dump: a `.sql` file, or any file whose first lines hold
/// `CREATE TABLE` and `INSERT INTO` / `COPY … FROM stdin` statements.
pub fn sniff_sql(path: Option<&FsPath>, head: &[u8], _total_len: u64) -> Option<SqlDialect> {
    let ext = path
        .and_then(|p| p.extension())
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let body = &head[skip_bom(head)..];
    let creates = line_starts_with(body, b"CREATE TABLE");
    let inserts = line_starts_with(body, b"INSERT INTO")
        || line_starts_with(body, b"INSERT IGNORE INTO")
        || line_starts_with(body, b"REPLACE INTO")
        || (line_starts_with(body, b"COPY ") && find_ci(body, b"FROM stdin").is_some());
    let by_ext = matches!(ext.as_str(), "sql" | "dump");
    if !(creates || inserts) || (!by_ext && !(creates && inserts)) {
        return None;
    }
    let dialect = if find_ci(body, b"MySQL dump").is_some()
        || find_ci(body, b"MariaDB dump").is_some()
        || find_ci(body, b"ENGINE=").is_some()
        || memchr::memmem::find(body, b"/*!40").is_some()
        || memchr(b'`', body).is_some()
    {
        SqlDialect::MySql
    } else if find_ci(body, b"PostgreSQL database dump").is_some()
        || find_ci(body, b"FROM stdin").is_some()
        || find_ci(body, b"search_path").is_some()
    {
        SqlDialect::Postgres
    } else if find_ci(body, b"PRAGMA foreign_keys").is_some()
        || find_ci(body, b"BEGIN TRANSACTION").is_some()
    {
        SqlDialect::Sqlite
    } else {
        SqlDialect::Generic
    };
    Some(dialect)
}

/// Columns of a statement (or of its table's `CREATE TABLE`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColSet {
    pub table: u32,
    pub names: Vec<String>,
    /// Declared types (`Unknown` when not declared).
    pub types: Vec<ColType>,
}

/// One table of the dump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlTable {
    pub name: String,
    /// Its main column set (from `CREATE TABLE`, else the first statement).
    pub colset: u32,
    /// Has a `CREATE TABLE`.
    pub declared: bool,
    /// Records (rows) seen.
    pub rows: u64,
    /// Bytes of row data.
    pub bytes: u64,
    first_chunk: usize,
    last_chunk: usize,
}

/// Where the first record starting in a chunk begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChunkStart {
    pos: u64,
    table: u32,
    colset: u32,
    copy: bool,
}

/// Layout data of a SQL dump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlLayout {
    pub dialect: SqlDialect,
    pub tables: Vec<SqlTable>,
    pub colsets: Vec<ColSet>,
    starts: Vec<Option<ChunkStart>>,
    /// Line number at each chunk start.
    lines_at: Vec<u64>,
}

impl SqlLayout {
    /// Index of a table by name (case-insensitive).
    pub fn table(&self, name: &str) -> Option<usize> {
        self.tables
            .iter()
            .position(|t| t.name.eq_ignore_ascii_case(name))
    }

    /// The table with most row data (the default choice).
    pub fn biggest(&self) -> Option<usize> {
        (0..self.tables.len()).max_by_key(|&i| (self.tables[i].bytes, std::cmp::Reverse(i)))
    }

    /// Column set of a record.
    pub fn colset_of(&self, meta: u32) -> Option<&ColSet> {
        self.colsets.get((meta >> 1) as usize)
    }

    /// A record (tuple or COPY line) as an object; `want(column)` picks the
    /// columns to decode.
    pub(crate) fn row_value<'a>(
        &'a self,
        bytes: &'a [u8],
        meta: u32,
        want: &dyn Fn(usize) -> bool,
    ) -> Result<JVal<'a>, InvalidJson> {
        let cs = self.colset_of(meta);
        let names = cs.map_or(&[][..], |c| c.names.as_slice());
        let types = cs.map_or(&[][..], |c| c.types.as_slice());
        let mut out = Vec::new();
        let mut extra = 0usize;
        let mut push = |c: usize, v: JVal<'a>| {
            let name: Cow<'a, str> = match names.get(c) {
                Some(n) => Cow::Borrowed(n.as_str()),
                None => {
                    extra += 1;
                    Cow::Owned(format!("col{}", c + 1))
                }
            };
            out.push((name, v));
        };
        let n = if meta & 1 == 1 {
            copy_fields(bytes, &|c| want(c) || c >= names.len(), &mut |c, v| {
                let ty = types.get(c).copied().unwrap_or_default();
                let v = match v {
                    None => JVal::Null,
                    Some(s) => copy_value(s, ty),
                };
                push(c, v)
            })
        } else {
            tuple_values(
                bytes,
                self.dialect,
                &|c| want(c) || c >= names.len(),
                &mut |c, v| push(c, v),
            )?
        };
        Ok(JVal::Obj(out, n.max(names.len())))
    }
}

fn copy_value(s: Cow<'_, str>, ty: ColType) -> JVal<'_> {
    if ty == ColType::Bool {
        match s.as_ref() {
            "t" | "true" => return JVal::Bool(true),
            "f" | "false" => return JVal::Bool(false),
            _ => {}
        }
    }
    let ty = match ty {
        ColType::Date | ColType::DateTime => ColType::Text,
        t => t,
    };
    if s.is_empty() {
        return JVal::Str(s);
    }
    cell_value(s, ty, false)
}

/// Splits a `COPY` text-format line: tab-separated, `\N` is null,
/// backslash escapes. Returns the field count.
fn copy_fields<'a>(
    line: &'a [u8],
    want: &dyn Fn(usize) -> bool,
    f: &mut dyn FnMut(usize, Option<Cow<'a, str>>),
) -> usize {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut col = 0;
    for field in line.split(|&c| c == b'\t') {
        if want(col) {
            if field == b"\\N" {
                f(col, None);
            } else if memchr(b'\\', field).is_none() {
                f(col, Some(String::from_utf8_lossy(field)));
            } else {
                let mut o = Vec::with_capacity(field.len());
                let mut i = 0;
                while i < field.len() {
                    let c = field[i];
                    if c != b'\\' || i + 1 >= field.len() {
                        o.push(c);
                        i += 1;
                        continue;
                    }
                    let e = field[i + 1];
                    i += 2;
                    match e {
                        b'b' => o.push(8),
                        b'f' => o.push(12),
                        b'n' => o.push(b'\n'),
                        b'r' => o.push(b'\r'),
                        b't' => o.push(b'\t'),
                        b'v' => o.push(11),
                        b'x' => {
                            let h: Vec<u8> = field[i..]
                                .iter()
                                .take(2)
                                .take_while(|c| c.is_ascii_hexdigit())
                                .copied()
                                .collect();
                            i += h.len();
                            o.push(
                                u8::from_str_radix(std::str::from_utf8(&h).unwrap_or("0"), 16)
                                    .unwrap_or(0),
                            );
                        }
                        b'0'..=b'7' => {
                            let mut v = (e - b'0') as u32;
                            let mut k = 0;
                            while k < 2 && i < field.len() && (b'0'..=b'7').contains(&field[i]) {
                                v = v * 8 + (field[i] - b'0') as u32;
                                i += 1;
                                k += 1;
                            }
                            o.push(v as u8);
                        }
                        other => o.push(other),
                    }
                }
                f(
                    col,
                    Some(Cow::Owned(String::from_utf8_lossy(&o).into_owned())),
                );
            }
        }
        col += 1;
    }
    col
}

/// Byte-level cursor over a source, block by block.
struct Cur<'s, S: Source + ?Sized> {
    src: &'s S,
    len: u64,
    base: u64,
    buf: Cow<'s, [u8]>,
    i: usize,
    ctl: Option<&'s Control>,
}

impl<'s, S: Source + ?Sized> Cur<'s, S> {
    fn new(src: &'s S, at: u64, ctl: Option<&'s Control>) -> Self {
        let len = src.len();
        let mut c = Cur {
            src,
            len,
            base: at,
            buf: Cow::Borrowed(&[]),
            i: 0,
            ctl,
        };
        c.load(at);
        c
    }

    fn load(&mut self, at: u64) {
        let end = (at + BLOCK).min(self.len);
        if let Some(ctl) = self.ctl {
            ctl.done.store(at, Ordering::Relaxed);
        }
        self.base = at;
        self.buf = self.src.read(at..end);
        self.i = 0;
    }

    #[inline]
    fn pos(&self) -> u64 {
        self.base + self.i as u64
    }

    fn cancelled(&self) -> bool {
        self.ctl.is_some_and(|c| c.cancelled())
    }

    /// Makes sure a byte is available; false at the end.
    #[inline]
    fn fill(&mut self) -> bool {
        if self.i < self.buf.len() {
            return true;
        }
        let p = self.pos();
        if p >= self.len {
            return false;
        }
        self.load(p);
        !self.buf.is_empty()
    }

    #[inline]
    fn peek(&mut self) -> Option<u8> {
        if self.fill() {
            Some(self.buf[self.i])
        } else {
            None
        }
    }

    /// Byte `k` positions ahead.
    fn peek_at(&mut self, k: usize) -> Option<u8> {
        if self.i + k < self.buf.len() {
            return Some(self.buf[self.i + k]);
        }
        let p = self.pos() + k as u64;
        (p < self.len).then(|| self.src.read(p..p + 1)[0])
    }

    #[inline]
    fn bump(&mut self) {
        self.i += 1;
    }

    fn seek(&mut self, at: u64) {
        if at >= self.base && at <= self.base + self.buf.len() as u64 {
            self.i = (at - self.base) as usize;
        } else {
            self.load(at);
        }
    }

    /// Advances to the next byte in `set` (1–3 bytes); returns it, not consumed.
    fn find(&mut self, a: u8, b: Option<u8>, c: Option<u8>) -> Option<u8> {
        loop {
            if !self.fill() {
                return None;
            }
            let hay = &self.buf[self.i..];
            let j = match (b, c) {
                (None, _) => memchr(a, hay),
                (Some(b), None) => memchr2(a, b, hay),
                (Some(b), Some(c)) => memchr3(a, b, c, hay),
            };
            match j {
                Some(j) => {
                    self.i += j;
                    return Some(self.buf[self.i]);
                }
                None => self.i = self.buf.len(),
            }
        }
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_ascii_whitespace() {
                self.bump();
            } else {
                break;
            }
        }
    }

    /// Skips white space and comments (`--`, `#` in MySQL, `/* */`).
    fn skip_ws_comments(&mut self, d: SqlDialect) {
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b'-') if self.peek_at(1) == Some(b'-') => {
                    self.find(b'\n', None, None);
                }
                Some(b'#') if d == SqlDialect::MySql => {
                    self.find(b'\n', None, None);
                }
                Some(b'/') if self.peek_at(1) == Some(b'*') => {
                    self.bump();
                    self.bump();
                    self.skip_block_comment();
                }
                _ => return,
            }
        }
    }

    fn skip_block_comment(&mut self) {
        while self.find(b'*', None, None).is_some() {
            self.bump();
            if self.peek() == Some(b'/') {
                self.bump();
                return;
            }
        }
    }

    /// After an opening quote `q`: skips to after the closing one.
    fn skip_quoted(&mut self, q: u8, backslash: bool) {
        loop {
            let found = if backslash {
                self.find(q, Some(b'\\'), None)
            } else {
                self.find(q, None, None)
            };
            match found {
                None => return,
                Some(b'\\') => {
                    self.bump();
                    if self.fill() {
                        self.bump();
                    }
                }
                Some(_) => {
                    self.bump();
                    if self.peek() == Some(q) {
                        self.bump();
                        continue;
                    }
                    return;
                }
            }
        }
    }

    /// At a `(`: skips the parenthesised tuple (string-aware).
    fn skip_tuple(&mut self, d: SqlDialect) {
        self.bump();
        let mut depth = 1u32;
        while let Some(c) = self.find(b'\'', Some(b'('), Some(b')')) {
            self.bump();
            match c {
                b'\'' => {
                    // E'…' strings take backslash escapes in PostgreSQL.
                    let e = d == SqlDialect::Postgres
                        && self.pos() >= 2
                        && matches!(
                            self.src.read(self.pos() - 2..self.pos() - 1).first(),
                            Some(b'E' | b'e')
                        );
                    self.skip_quoted(b'\'', d.backslash() || e);
                }
                b'(' => depth += 1,
                _ => {
                    depth -= 1;
                    if depth == 0 {
                        return;
                    }
                }
            }
        }
    }

    /// Skips the rest of a statement through its `;` (strings, quoted
    /// identifiers, comments and `$tag$` bodies respected). With `capture`,
    /// copies the text (up to [`MAX_DDL`]).
    fn skip_statement(&mut self, d: SqlDialect, capture: Option<&mut Vec<u8>>) {
        let start = self.pos();
        while let Some(c) = self.peek() {
            match c {
                b';' => {
                    self.bump();
                    break;
                }
                b'\'' => {
                    self.bump();
                    self.skip_quoted(b'\'', d.backslash());
                }
                b'"' => {
                    self.bump();
                    self.skip_quoted(b'"', d.backslash());
                }
                b'`' => {
                    self.bump();
                    self.skip_quoted(b'`', false);
                }
                b'-' if self.peek_at(1) == Some(b'-') => {
                    self.find(b'\n', None, None);
                }
                b'/' if self.peek_at(1) == Some(b'*') => {
                    self.bump();
                    self.bump();
                    self.skip_block_comment();
                }
                b'$' if d == SqlDialect::Postgres => {
                    // $tag$ … $tag$
                    let mut tag = vec![b'$'];
                    let mut k = 1;
                    while let Some(x) = self.peek_at(k) {
                        if x == b'$' {
                            tag.push(b'$');
                            break;
                        }
                        if !(x.is_ascii_alphanumeric() || x == b'_') || k > 64 {
                            tag.clear();
                            break;
                        }
                        tag.push(x);
                        k += 1;
                    }
                    if tag.len() >= 2 && tag.last() == Some(&b'$') {
                        for _ in 0..tag.len() {
                            self.bump();
                        }
                        // Find the closing tag.
                        'body: while self.find(b'$', None, None).is_some() {
                            for (j, &t) in tag.iter().enumerate() {
                                if self.peek_at(j) != Some(t) {
                                    self.bump();
                                    continue 'body;
                                }
                            }
                            for _ in 0..tag.len() {
                                self.bump();
                            }
                            break;
                        }
                    } else {
                        self.bump();
                    }
                }
                _ => {
                    // Plain text: jump to the next interesting byte.
                    self.bump();
                    while let Some(x) = self.peek() {
                        if matches!(x, b';' | b'\'' | b'"' | b'`' | b'-' | b'/' | b'$') {
                            break;
                        }
                        self.bump();
                    }
                }
            }
        }
        if let Some(cap) = capture {
            let end = self.pos().min(start + MAX_DDL as u64);
            cap.extend_from_slice(&self.src.read(start..end));
        }
    }

    /// A bare word (ASCII letters, digits, `_`), lower-cased.
    fn word(&mut self) -> String {
        let mut w = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == b'_' {
                w.push(c.to_ascii_lowercase() as char);
                self.bump();
                if w.len() > 64 {
                    break;
                }
            } else {
                break;
            }
        }
        w
    }

    /// An identifier, possibly quoted and qualified (`schema.table`): the
    /// last part.
    fn ident(&mut self) -> Option<String> {
        let mut last = None;
        loop {
            self.skip_ws();
            let c = self.peek()?;
            let part = match c {
                b'`' | b'"' | b'[' => {
                    let close = if c == b'[' { b']' } else { c };
                    self.bump();
                    let mut v = Vec::new();
                    loop {
                        let x = self.peek()?;
                        self.bump();
                        if x == close {
                            if close != b']' && self.peek() == Some(close) {
                                self.bump();
                                v.push(x);
                                continue;
                            }
                            break;
                        }
                        v.push(x);
                        if v.len() > 4096 {
                            return None;
                        }
                    }
                    String::from_utf8_lossy(&v).into_owned()
                }
                c if c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 || c == b'$' => {
                    let mut v = Vec::new();
                    while let Some(x) = self.peek() {
                        if x.is_ascii_alphanumeric() || x == b'_' || x >= 0x80 || x == b'$' {
                            v.push(x);
                            self.bump();
                        } else {
                            break;
                        }
                    }
                    String::from_utf8_lossy(&v).into_owned()
                }
                _ => return last,
            };
            last = Some(part);
            if self.peek() == Some(b'.') {
                self.bump();
                continue;
            }
            return last;
        }
    }

    /// At `(`: a list of identifiers.
    fn ident_list(&mut self) -> Option<Vec<String>> {
        self.bump();
        let mut v = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b')') {
                self.bump();
                return Some(v);
            }
            v.push(self.ident()?);
            self.skip_ws();
            match self.peek()? {
                b',' => self.bump(),
                b')' => {
                    self.bump();
                    return Some(v);
                }
                _ => return None,
            }
        }
    }
}

/// Table and column-set bookkeeping (built in the sequential pass, read
/// back when chunks are scanned).
trait Catalog {
    fn create(&mut self, name: &str, cols: Vec<(String, ColType)>);
    /// (table, column set) for an `INSERT`/`COPY` into `name`.
    fn resolve(&mut self, name: &str, cols: Option<Vec<String>>) -> Option<(u32, u32)>;
}

#[derive(Default)]
struct Builder {
    tables: Vec<SqlTable>,
    colsets: Vec<ColSet>,
    by_name: HashMap<String, usize>,
    sets: HashMap<(u32, Vec<String>), u32>,
}

impl Builder {
    fn add_colset(&mut self, table: u32, names: Vec<String>, types: Vec<ColType>) -> u32 {
        if let Some(&c) = self.sets.get(&(table, names.clone())) {
            return c;
        }
        let id = self.colsets.len() as u32;
        self.sets.insert((table, names.clone()), id);
        self.colsets.push(ColSet {
            table,
            names,
            types,
        });
        id
    }

    fn table_id(&mut self, name: &str) -> usize {
        let key = name.to_lowercase();
        if let Some(&t) = self.by_name.get(&key) {
            return t;
        }
        let t = self.tables.len();
        self.by_name.insert(key, t);
        self.tables.push(SqlTable {
            name: name.to_string(),
            colset: u32::MAX,
            declared: false,
            rows: 0,
            bytes: 0,
            first_chunk: usize::MAX,
            last_chunk: 0,
        });
        t
    }
}

impl Catalog for Builder {
    fn create(&mut self, name: &str, cols: Vec<(String, ColType)>) {
        let t = self.table_id(name);
        if self.tables[t].declared {
            return;
        }
        let (names, types) = cols.into_iter().unzip();
        let cs = self.add_colset(t as u32, names, types);
        self.tables[t].colset = cs;
        self.tables[t].declared = true;
    }

    fn resolve(&mut self, name: &str, cols: Option<Vec<String>>) -> Option<(u32, u32)> {
        let t = self.table_id(name);
        let main = self.tables[t].colset;
        let cs = match cols {
            None if main != u32::MAX => main,
            None => self.add_colset(t as u32, Vec::new(), Vec::new()),
            Some(names) => {
                // Declared types by name when the table was created.
                let types = names
                    .iter()
                    .map(|n| {
                        self.colsets
                            .get(main as usize)
                            .and_then(|m| {
                                m.names
                                    .iter()
                                    .position(|x| x.eq_ignore_ascii_case(n))
                                    .map(|i| m.types[i])
                            })
                            .unwrap_or_default()
                    })
                    .collect();
                self.add_colset(t as u32, names, types)
            }
        };
        if self.tables[t].colset == u32::MAX {
            self.tables[t].colset = cs;
        }
        Some((t as u32, cs))
    }
}

/// Read-only lookups when scanning a chunk.
struct Lookup<'a>(&'a SqlLayout, &'a HashMap<(u32, Vec<String>), u32>);

impl Catalog for Lookup<'_> {
    fn create(&mut self, _: &str, _: Vec<(String, ColType)>) {}
    fn resolve(&mut self, name: &str, cols: Option<Vec<String>>) -> Option<(u32, u32)> {
        let t = self.0.table(name)? as u32;
        let cs = match cols {
            None => self.0.tables[t as usize].colset,
            Some(names) => *self.1.get(&(t, names))?,
        };
        Some((t, cs))
    }
}

#[derive(Clone, Copy, Debug)]
enum Ctx {
    Top,
    Values { table: u32, colset: u32 },
    Copy { table: u32, colset: u32 },
}

/// Called per record: (start, end, table, colset, copy) → keep going.
type OnRecord<'f> = dyn FnMut(u64, u64, u32, u32, bool) -> bool + 'f;

/// Runs the statement machine from `ctx` until the end or `on_record`
/// returns false.
fn run<S: Source + ?Sized>(
    cur: &mut Cur<'_, S>,
    d: SqlDialect,
    mut ctx: Ctx,
    cat: &mut dyn Catalog,
    rec: &mut OnRecord<'_>,
) {
    let mut n = 0u32;
    loop {
        n = n.wrapping_add(1);
        if n.is_multiple_of(4096) && cur.cancelled() {
            return;
        }
        match ctx {
            Ctx::Values { table, colset } => {
                cur.skip_ws();
                match cur.peek() {
                    Some(b'(') => {
                        let s = cur.pos();
                        cur.skip_tuple(d);
                        if !rec(s, cur.pos(), table, colset, false) {
                            return;
                        }
                        cur.skip_ws();
                        match cur.peek() {
                            Some(b',') => cur.bump(),
                            Some(b';') => {
                                cur.bump();
                                ctx = Ctx::Top;
                            }
                            None => return,
                            _ => {
                                cur.skip_statement(d, None);
                                ctx = Ctx::Top;
                            }
                        }
                    }
                    Some(b';') => {
                        cur.bump();
                        ctx = Ctx::Top;
                    }
                    None => return,
                    _ => {
                        cur.skip_statement(d, None);
                        ctx = Ctx::Top;
                    }
                }
            }
            Ctx::Copy { table, colset } => {
                let s = cur.pos();
                let end_mark = cur.peek() == Some(b'\\')
                    && cur.peek_at(1) == Some(b'.')
                    && matches!(cur.peek_at(2), None | Some(b'\n' | b'\r'));
                let found = cur.find(b'\n', None, None);
                let e = cur.pos();
                if found.is_some() {
                    cur.bump();
                }
                if end_mark {
                    ctx = Ctx::Top;
                    continue;
                }
                if e > s && !rec(s, e, table, colset, true) {
                    return;
                }
                if found.is_none() {
                    return;
                }
            }
            Ctx::Top => {
                cur.skip_ws_comments(d);
                let Some(c) = cur.peek() else { return };
                if !c.is_ascii_alphabetic() {
                    cur.skip_statement(d, None);
                    continue;
                }
                let w = cur.word();
                ctx = match w.as_str() {
                    "create" => {
                        let start = cur.pos();
                        let mut is_table = false;
                        for _ in 0..5 {
                            cur.skip_ws();
                            let w2 = cur.word();
                            if w2 == "table" {
                                is_table = true;
                                break;
                            }
                            if !matches!(
                                w2.as_str(),
                                "or" | "replace"
                                    | "temporary"
                                    | "temp"
                                    | "unlogged"
                                    | "global"
                                    | "local"
                            ) {
                                break;
                            }
                        }
                        if is_table {
                            cur.seek(start);
                            let mut text = Vec::new();
                            cur.skip_statement(d, Some(&mut text));
                            if let Some((name, cols)) = parse_create(&text) {
                                cat.create(&name, cols);
                            }
                        } else {
                            cur.skip_statement(d, None);
                        }
                        Ctx::Top
                    }
                    "insert" | "replace" => insert_header(cur, d, cat).unwrap_or(Ctx::Top),
                    "copy" => copy_header(cur, d, cat).unwrap_or(Ctx::Top),
                    _ => {
                        cur.skip_statement(d, None);
                        Ctx::Top
                    }
                };
            }
        }
    }
}

/// After `INSERT`/`REPLACE`: up to `VALUES`, or skips the statement.
fn insert_header<S: Source + ?Sized>(
    cur: &mut Cur<'_, S>,
    d: SqlDialect,
    cat: &mut dyn Catalog,
) -> Option<Ctx> {
    let mut ok = false;
    for _ in 0..6 {
        cur.skip_ws();
        let w = cur.word();
        if w == "into" {
            ok = true;
            break;
        }
        if !matches!(
            w.as_str(),
            "ignore"
                | "low_priority"
                | "delayed"
                | "high_priority"
                | "or"
                | "replace"
                | "rollback"
                | "abort"
                | "fail"
        ) {
            break;
        }
    }
    let bail = |cur: &mut Cur<'_, S>| {
        cur.skip_statement(d, None);
        None
    };
    if !ok {
        return bail(cur);
    }
    let Some(name) = cur.ident() else {
        return bail(cur);
    };
    cur.skip_ws();
    let cols = if cur.peek() == Some(b'(') {
        match cur.ident_list() {
            Some(c) => Some(c),
            None => return bail(cur),
        }
    } else {
        None
    };
    cur.skip_ws();
    let w = cur.word();
    if w != "values" && w != "value" {
        return bail(cur);
    }
    match cat.resolve(&name, cols) {
        Some((table, colset)) => Some(Ctx::Values { table, colset }),
        None => bail(cur),
    }
}

/// After `COPY`: `name [(cols)] FROM stdin …;` then the data lines.
fn copy_header<S: Source + ?Sized>(
    cur: &mut Cur<'_, S>,
    d: SqlDialect,
    cat: &mut dyn Catalog,
) -> Option<Ctx> {
    let name = cur.ident();
    cur.skip_ws();
    let cols = if cur.peek() == Some(b'(') {
        cur.ident_list()
    } else {
        None
    };
    let mut rest = Vec::new();
    cur.skip_statement(d, Some(&mut rest));
    let stdin = find_ci(&rest, b"stdin").is_some();
    if !stdin {
        return None;
    }
    // The data starts on the next line.
    if cur.find(b'\n', None, None).is_some() {
        cur.bump();
    }
    let (table, colset) = cat.resolve(&name?, cols)?;
    Some(Ctx::Copy { table, colset })
}

/// Splits on commas at depth 0 (string aware).
fn split_top(b: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut q: Option<u8> = None;
    let mut s = 0;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if let Some(qq) = q {
            if c == qq {
                q = None;
            } else if c == b'\\' && qq == b'\'' {
                i += 1;
            }
        } else {
            match c {
                b'\'' | b'"' | b'`' => q = Some(c),
                b'(' => depth += 1,
                b')' => depth -= 1,
                b',' if depth == 0 => {
                    out.push(&b[s..i]);
                    s = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    out.push(&b[s..]);
    out
}

fn sql_type(decl: &str) -> ColType {
    let t = decl.trim_start().to_ascii_lowercase();
    let w: String = t
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ' ')
        .collect();
    let first = w.split_whitespace().next().unwrap_or("");
    match first {
        "int" | "integer" | "bigint" | "smallint" | "tinyint" | "mediumint" | "serial"
        | "bigserial" | "smallserial" | "int2" | "int4" | "int8" => ColType::Int,
        "decimal" | "numeric" | "real" | "double" | "float" | "float4" | "float8" | "money"
        | "dec" | "fixed" => ColType::Decimal,
        "bool" | "boolean" => ColType::Bool,
        "date" => ColType::Date,
        "datetime" | "timestamp" | "timestamptz" => ColType::DateTime,
        "" => ColType::Unknown,
        _ => ColType::Text,
    }
}

/// `CREATE TABLE [IF NOT EXISTS] name (col type, …, PRIMARY KEY …)`.
fn parse_create(text: &[u8]) -> Option<(String, Vec<(String, ColType)>)> {
    let lower: Vec<u8> = text.to_ascii_lowercase();
    let t = memchr::memmem::find(&lower, b"table")? + 5;
    let mut c = Cur::new(text, t as u64, None);
    c.skip_ws();
    let save = c.pos();
    if c.word() == "if" {
        c.skip_ws();
        c.word();
        c.skip_ws();
        c.word();
    } else {
        c.seek(save);
    }
    let name = c.ident()?;
    c.skip_ws();
    if c.peek() != Some(b'(') {
        return Some((name, Vec::new()));
    }
    let open = c.pos() as usize;
    // Matching close paren.
    let mut depth = 0;
    let mut q: Option<u8> = None;
    let mut close = text.len();
    let mut i = open;
    while i < text.len() {
        let ch = text[i];
        if let Some(qq) = q {
            if ch == qq {
                q = None;
            } else if ch == b'\\' && qq == b'\'' {
                i += 1;
            }
        } else {
            match ch {
                b'\'' | b'"' | b'`' => q = Some(ch),
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = i;
                        break;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    let mut cols = Vec::new();
    for item in split_top(&text[open + 1..close]) {
        let it = item.trim_ascii();
        if it.is_empty() {
            continue;
        }
        let first_word: String = it
            .iter()
            .take_while(|c| c.is_ascii_alphabetic())
            .map(|&c| c.to_ascii_lowercase() as char)
            .collect();
        let quoted = matches!(it[0], b'`' | b'"' | b'[');
        if !quoted
            && matches!(
                first_word.as_str(),
                "primary"
                    | "unique"
                    | "key"
                    | "index"
                    | "constraint"
                    | "foreign"
                    | "check"
                    | "fulltext"
                    | "spatial"
                    | "exclude"
                    | "period"
                    | "like"
            )
        {
            continue;
        }
        let mut cc = Cur::new(it, 0, None);
        let Some(col) = cc.ident() else { continue };
        let rest = String::from_utf8_lossy(&it[cc.pos() as usize..]).into_owned();
        cols.push((col, sql_type(&rest)));
    }
    Some((name, cols))
}

/// Unescapes a single-quoted SQL string body.
fn unescape(body: &[u8], backslash: bool) -> Cow<'_, str> {
    let needs = memchr(b'\'', body).is_some() || (backslash && memchr(b'\\', body).is_some());
    if !needs {
        return String::from_utf8_lossy(body);
    }
    let mut o = Vec::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        let c = body[i];
        if c == b'\'' && body.get(i + 1) == Some(&b'\'') {
            o.push(b'\'');
            i += 2;
            continue;
        }
        if backslash && c == b'\\' && i + 1 < body.len() {
            let e = body[i + 1];
            i += 2;
            o.push(match e {
                b'0' => 0,
                b'b' => 8,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'Z' => 26,
                other => other,
            });
            continue;
        }
        o.push(c);
        i += 1;
    }
    Cow::Owned(String::from_utf8_lossy(&o).into_owned())
}

/// A SQL scalar expression inside a tuple.
struct Tup<'a> {
    b: &'a [u8],
    i: usize,
    d: SqlDialect,
}

impl<'a> Tup<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn err(&self, what: &'static str) -> InvalidJson {
        InvalidJson { at: self.i, what }
    }

    /// At a quote: the string body (raw) and whether backslashes escape.
    fn string(&mut self, backslash: bool) -> Result<Cow<'a, str>, InvalidJson> {
        let s = self.i + 1;
        let mut j = s;
        loop {
            // A trailing `\` steps `j` past the end: unterminated.
            let rest = self.b.get(j..).unwrap_or_default();
            let k = if backslash {
                memchr2(b'\'', b'\\', rest)
            } else {
                memchr(b'\'', rest)
            }
            .ok_or_else(|| self.err("texto sin cerrar"))?;
            let at = j + k;
            if self.b[at] == b'\\' {
                j = at + 2;
                continue;
            }
            if self.b.get(at + 1) == Some(&b'\'') {
                j = at + 2;
                continue;
            }
            self.i = at + 1;
            return Ok(unescape(&self.b[s..at], backslash));
        }
    }

    fn word(&mut self) -> &'a [u8] {
        let s = self.i;
        while self.i < self.b.len()
            && (self.b[self.i].is_ascii_alphanumeric() || self.b[self.i] == b'_')
        {
            self.i += 1;
        }
        &self.b[s..self.i]
    }

    /// Raw text up to the next `,` / `)` at this depth.
    fn raw(&mut self, from: usize) -> Result<Cow<'a, str>, InvalidJson> {
        let mut depth = 0;
        while self.i < self.b.len() {
            match self.b[self.i] {
                b'\'' => {
                    // An unterminated string would never advance `i`.
                    self.string(self.d.backslash())?;
                    continue;
                }
                b'(' => depth += 1,
                b')' if depth == 0 => break,
                b')' => depth -= 1,
                b',' if depth == 0 => break,
                _ => {}
            }
            self.i += 1;
        }
        Ok(String::from_utf8_lossy(self.b[from..self.i].trim_ascii()))
    }

    /// One value; functions `char()`, `replace()`, `unistr()` (SQLite
    /// dumps) are evaluated, other expressions are kept as text.
    fn value(&mut self, depth: u32) -> Result<JVal<'a>, InvalidJson> {
        self.ws();
        let start = self.i;
        let Some(&c) = self.b.get(self.i) else {
            return Err(self.err("falta un valor"));
        };
        match c {
            b'\'' => Ok(JVal::Str(self.string(self.d.backslash())?)),
            b'-' | b'+' | b'0'..=b'9' | b'.' => {
                if c == b'0' && matches!(self.b.get(self.i + 1), Some(b'x' | b'X')) {
                    return Ok(JVal::Str(self.raw(start)?));
                }
                self.i += 1;
                while self.i < self.b.len()
                    && matches!(
                        self.b[self.i],
                        b'0'..=b'9' | b'.' | b'e' | b'E' | b'-' | b'+'
                    )
                {
                    self.i += 1;
                }
                let t = std::str::from_utf8(&self.b[start..self.i]).unwrap_or("");
                let t = t.strip_prefix('+').unwrap_or(t);
                if let Ok(v) = t.parse::<i64>() {
                    return Ok(JVal::Int(v));
                }
                if let Ok(v) = t.parse::<u64>() {
                    return Ok(JVal::UInt(v));
                }
                match t.parse::<f64>() {
                    Ok(v) if v.is_finite() => Ok(JVal::Float(v)),
                    _ => Ok(JVal::Str(self.raw(start)?)),
                }
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let w = self.word();
                let lw = w.to_ascii_lowercase();
                // E'…', N'…', X'…', B'…'
                if self.b.get(self.i) == Some(&b'\'') && w.len() == 1 {
                    return match lw[0] {
                        b'e' => Ok(JVal::Str(self.string(true)?)),
                        b'n' => Ok(JVal::Str(self.string(self.d.backslash())?)),
                        _ => {
                            self.string(false)?;
                            Ok(JVal::Str(String::from_utf8_lossy(&self.b[start..self.i])))
                        }
                    };
                }
                match lw.as_slice() {
                    b"null" => return Ok(JVal::Null),
                    b"true" => return Ok(JVal::Bool(true)),
                    b"false" => return Ok(JVal::Bool(false)),
                    _ => {}
                }
                self.ws();
                if self.b.get(self.i) == Some(&b'(') && depth < 16 {
                    let save = self.i;
                    if let Some(v) = self.call(&lw, depth)? {
                        return Ok(v);
                    }
                    self.i = save;
                }
                Ok(JVal::Str(self.raw(start)?))
            }
            _ => Ok(JVal::Str(self.raw(start)?)),
        }
    }

    /// At `(` after a function name.
    fn call(&mut self, name: &[u8], depth: u32) -> Result<Option<JVal<'a>>, InvalidJson> {
        self.i += 1;
        let mut args = Vec::new();
        loop {
            self.ws();
            if self.b.get(self.i) == Some(&b')') {
                self.i += 1;
                break;
            }
            args.push(self.value(depth + 1)?);
            self.ws();
            match self.b.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b')') => {
                    self.i += 1;
                    break;
                }
                _ => return Ok(None),
            }
        }
        let s = |v: &JVal<'a>| match v {
            JVal::Str(s) => Some(s.to_string()),
            JVal::Int(i) => Some(i.to_string()),
            _ => None,
        };
        Ok(match name {
            b"char" => Some(JVal::Str(Cow::Owned(
                args.iter()
                    .filter_map(|a| match a {
                        JVal::Int(i) => u32::try_from(*i).ok().and_then(char::from_u32),
                        _ => None,
                    })
                    .collect(),
            ))),
            b"replace" if args.len() == 3 => match (s(&args[0]), s(&args[1]), s(&args[2])) {
                // Nested calls multiply the size: past the limit the value
                // stays as it is written.
                (Some(a), Some(b), Some(c))
                    if !b.is_empty()
                        && c.len() > b.len()
                        && (a.matches(&b).count().saturating_mul(c.len() - b.len()))
                            .saturating_add(a.len())
                            > MAX_REPLACED =>
                {
                    None
                }
                (Some(a), Some(b), Some(c)) if !b.is_empty() => {
                    Some(JVal::Str(Cow::Owned(a.replace(&b, &c))))
                }
                (Some(a), _, _) => Some(JVal::Str(Cow::Owned(a))),
                _ => None,
            },
            b"unistr" if args.len() == 1 => s(&args[0]).map(|a| JVal::Str(Cow::Owned(unistr(&a)))),
            _ => None,
        })
    }
}

/// Longest text a growing `replace(...)` of a dump may give.
const MAX_REPLACED: usize = 16 << 20;

/// SQLite `unistr()`: `\XXXX`, `\uXXXX`, `\+XXXXXX`, `\UXXXXXXXX`, `\\`.
fn unistr(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let n = match it.peek() {
            Some('\\') => {
                it.next();
                out.push('\\');
                continue;
            }
            Some('u') => {
                it.next();
                4
            }
            Some('+') => {
                it.next();
                6
            }
            Some('U') => {
                it.next();
                8
            }
            _ => 4,
        };
        let h: String = (0..n).filter_map(|_| it.next()).collect();
        out.push(
            u32::from_str_radix(&h, 16)
                .ok()
                .and_then(char::from_u32)
                .unwrap_or('\u{fffd}'),
        );
    }
    out
}

/// Values of a `(…)` tuple. Returns the value count.
fn tuple_values<'a>(
    bytes: &'a [u8],
    d: SqlDialect,
    want: &dyn Fn(usize) -> bool,
    f: &mut dyn FnMut(usize, JVal<'a>),
) -> Result<usize, InvalidJson> {
    let mut t = Tup { b: bytes, i: 0, d };
    t.ws();
    if t.b.get(t.i) != Some(&b'(') {
        return Err(t.err("se esperaba «(»"));
    }
    t.i += 1;
    t.ws();
    if t.b.get(t.i) == Some(&b')') {
        return Ok(0);
    }
    let mut col = 0;
    loop {
        if want(col) {
            let v = t.value(0)?;
            f(col, v);
        } else {
            let s = t.i;
            t.raw(s)?;
        }
        col += 1;
        t.ws();
        match t.b.get(t.i) {
            Some(b',') => t.i += 1,
            Some(b')') => return Ok(col),
            _ => return Err(t.err("se esperaba «,» o «)»")),
        }
    }
}

impl Layout {
    /// Lays out a SQL dump: one sequential streaming pass of the statement
    /// lexer. The layout selects the table with most data; see
    /// [`Layout::with_table`]. `None` if cancelled.
    pub fn build_sql<S: Source + ?Sized>(
        src: &S,
        dialect: SqlDialect,
        ctl: &Control,
    ) -> Option<Layout> {
        Layout::build_sql_with(src, dialect, CHUNK, ctl)
    }

    /// [`Layout::build_sql`] with an explicit chunk size (tests).
    pub fn build_sql_with<S: Source + ?Sized>(
        src: &S,
        dialect: SqlDialect,
        chunk: u64,
        ctl: &Control,
    ) -> Option<Layout> {
        let len = src.len();
        let n = chunk_count_of(len, chunk);
        ctl.reset(len);
        let mut b = Builder::default();
        let mut starts: Vec<Option<ChunkStart>> = vec![None; n];
        let bom = skip_bom(&src.read(0..len.min(3))) as u64;
        let mut cur = Cur::new(src, bom, Some(ctl));
        let mut stats: Vec<(u64, u64, usize, usize)> = Vec::new();
        {
            let starts = &mut starts;
            let stats = &mut stats;
            let mut on = |s: u64, e: u64, table: u32, colset: u32, copy: bool| {
                let k = (s / chunk) as usize;
                if k < starts.len() && starts[k].is_none() {
                    starts[k] = Some(ChunkStart {
                        pos: s,
                        table,
                        colset,
                        copy,
                    });
                }
                let t = table as usize;
                if stats.len() <= t {
                    stats.resize(t + 1, (0, 0, usize::MAX, 0));
                }
                let st = &mut stats[t];
                st.0 += 1;
                st.1 += e - s;
                st.2 = st.2.min(k);
                st.3 = st.3.max(((e.max(s + 1) - 1) / chunk) as usize);
                true
            };
            run(&mut cur, dialect, Ctx::Top, &mut b, &mut on);
        }
        if ctl.cancelled() {
            return None;
        }
        // Line numbers at chunk starts (parallel newline count).
        let nls = crate::scan::par_map(n, ctl, |k| {
            count_nl(&src.read(chunk_range_of(len, chunk, k)))
        })?;
        let mut lines_at = Vec::with_capacity(n + 1);
        let mut acc = 0;
        for x in &nls {
            lines_at.push(acc);
            acc += x;
        }
        lines_at.push(acc);
        for (t, st) in stats.iter().enumerate() {
            let tb = &mut b.tables[t];
            tb.rows = st.0;
            tb.bytes = st.1;
            tb.first_chunk = st.2;
            tb.last_chunk = st.3;
        }
        // Tables without any column info get col1… from their first row.
        let sql = SqlLayout {
            dialect,
            tables: b.tables,
            colsets: b.colsets,
            starts,
            lines_at,
        };
        let sel = sql.biggest().unwrap_or(0);
        Some(Layout::sql_table(Arc::new(sql), len, chunk, sel))
    }

    fn sql_table(sql: Arc<SqlLayout>, len: u64, chunk: u64, t: usize) -> Layout {
        let chunks = match sql.tables.get(t) {
            Some(tb) if tb.rows > 0 => tb.first_chunk..tb.last_chunk + 1,
            _ => 0..0,
        };
        let first_line = sql.lines_at.get(chunks.start).copied().unwrap_or(0);
        Layout {
            mode: Mode::Document,
            kind: RecordKind::Sql(sql, t),
            len,
            chunk,
            starts: Vec::new(),
            chunks,
            first_line,
        }
    }

    /// The same SQL dump layout with another table selected.
    pub fn with_table(&self, table: usize) -> Option<Layout> {
        match &self.kind {
            RecordKind::Sql(s, _) if table < s.tables.len() => {
                Some(Layout::sql_table(s.clone(), self.len, self.chunk, table))
            }
            _ => None,
        }
    }

    /// The SQL dump data, when this is one.
    pub fn sql(&self) -> Option<(&SqlLayout, usize)> {
        match &self.kind {
            RecordKind::Sql(s, t) => Some((s, *t)),
            _ => None,
        }
    }

    /// The CSV data, when this is one.
    pub fn csv(&self) -> Option<&crate::csv::CsvLayout> {
        match &self.kind {
            RecordKind::Csv(c) => Some(c),
            _ => None,
        }
    }
}

/// Calls `f` for every record of the selected table starting in chunk `k`.
pub(crate) fn chunk_rows<S: Source + ?Sized>(
    layout: &Layout,
    sql: &SqlLayout,
    table: usize,
    src: &S,
    k: usize,
    f: &mut dyn FnMut(RecordRef<'_>),
) -> u64 {
    let r = chunk_range_of(layout.len, layout.chunk, k);
    let (cs, ce) = (r.start, r.end);
    let nl = sql.lines_at[k + 1] - sql.lines_at[k];
    let Some(st) = sql.starts[k] else {
        return nl;
    };
    let sets: HashMap<(u32, Vec<String>), u32> = sql
        .colsets
        .iter()
        .enumerate()
        .map(|(i, c)| ((c.table, c.names.clone()), i as u32))
        .collect();
    let mut cat = Lookup(sql, &sets);
    let mut cur = Cur::new(src, st.pos, None);
    let ctx = if st.copy {
        Ctx::Copy {
            table: st.table,
            colset: st.colset,
        }
    } else {
        Ctx::Values {
            table: st.table,
            colset: st.colset,
        }
    };
    let mut counted = cs;
    let mut rel = 0u64;
    let table = table as u32;
    let mut on = |s: u64, e: u64, t: u32, c: u32, copy: bool| {
        if s >= ce {
            return false;
        }
        if t == table {
            rel += count_nl(&src.read(counted..s));
            counted = s;
            let bytes = src.read(s..e);
            f(RecordRef {
                start: s,
                bytes: &bytes,
                rel_line: rel,
                meta: (c << 1) | copy as u32,
            });
        }
        true
    };
    run(&mut cur, sql.dialect, ctx, &mut cat, &mut on);
    nl
}

/// Every value of a record as display text: (column, text, is_null).
pub fn row_texts(sql: &SqlLayout, bytes: &[u8], meta: u32) -> Vec<(String, String, bool)> {
    match sql.row_value(bytes, meta, &|_| true) {
        Ok(JVal::Obj(f, _)) => f
            .into_iter()
            .map(|(k, v)| {
                let null = matches!(v, JVal::Null);
                (k.into_owned(), crate::records::display(&v), null)
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// A value as a SQL literal.
pub(crate) fn sql_literal(v: &JVal<'_>, out: &mut String) {
    match v {
        JVal::Null => out.push_str("NULL"),
        JVal::Bool(b) => out.push_str(if *b { "TRUE" } else { "FALSE" }),
        JVal::Int(i) => out.push_str(&i.to_string()),
        JVal::UInt(u) => out.push_str(&u.to_string()),
        JVal::Float(f) => out.push_str(&f.to_string()),
        JVal::Str(s) => {
            out.push('\'');
            out.push_str(&s.replace('\'', "''"));
            out.push('\'');
        }
        other => {
            out.push('\'');
            out.push_str(&crate::value::to_json(other).replace('\'', "''"));
            out.push('\'');
        }
    }
}

/// Quotes an identifier for an `INSERT` (double quotes, standard SQL;
/// backticks for MySQL).
pub(crate) fn sql_ident(name: &str, d: SqlDialect) -> String {
    if d == SqlDialect::MySql {
        format!("`{}`", name.replace('`', "``"))
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

#[cfg(test)]
pub(crate) fn classify(s: &str) -> ColType {
    crate::records::classify_cell(s, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MYSQL: &str = r#"-- MySQL dump 10.13  Distrib 8.0.36
/*!40101 SET NAMES utf8mb4 */;
DROP TABLE IF EXISTS `clientes`;
CREATE TABLE `clientes` (
  `id` int NOT NULL AUTO_INCREMENT,
  `nombre` varchar(100) DEFAULT 'x;y',
  `saldo` decimal(10,2) DEFAULT NULL,
  `nota` text,
  `alta` date,
  PRIMARY KEY (`id`),
  KEY `idx_nombre` (`nombre`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
LOCK TABLES `clientes` WRITE;
/*!40000 ALTER TABLE `clientes` DISABLE KEYS */;
INSERT INTO `clientes` VALUES (1,'Ana','10.50','It\'s; a \"test\"\nline2','2024-01-02'),(2,'Luis O''Neil',-3.25,NULL,'2023-12-31'),(3,'(paren)',0,'back\\slash',NULL);
INSERT INTO `clientes` (`nombre`,`id`) VALUES ('Eva',4);
/*!40000 ALTER TABLE `clientes` ENABLE KEYS */;
UNLOCK TABLES;
CREATE TABLE `vacia` (`a` int);
INSERT INTO `pedidos` VALUES (10,1,99.9),(11,2,0.5);
"#;

    const PG: &str = "--\n-- PostgreSQL database dump\n--\nSET search_path = public;\nCREATE FUNCTION f() RETURNS trigger AS $body$\nBEGIN\n  RAISE NOTICE 'x; ''y''';\n  RETURN NULL;\nEND;\n$body$ LANGUAGE plpgsql;\nCREATE TABLE public.personas (\n    id integer NOT NULL,\n    nombre text,\n    activo boolean,\n    nota text\n);\nCOPY public.personas (id, nombre, activo, nota) FROM stdin;\n1\tAna\tt\tuno\\tdos\n2\tJosé\tf\t\\N\n3\tO'Hara\tt\tline\\nbreak\n\\.\n\nINSERT INTO public.personas VALUES (4, E'E\\'s', true, 'it''s');\n";

    const SQLITE: &str = "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nCREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c REAL);\nINSERT INTO t VALUES(1,'uno',1.5);\nINSERT INTO t VALUES(2,replace('dos\\nlineas','\\n',char(10)),NULL);\nINSERT INTO t VALUES(3,'C:\\dir\\',X'0102');\nINSERT INTO \"t\" VALUES(4,unistr('caf\\u00e9'),-2e3);\nCOMMIT;\n";

    fn rows(text: &str, d: SqlDialect, table: &str, chunk: u64) -> Vec<Vec<(String, String)>> {
        let data = text.as_bytes().to_vec();
        let ctl = Control::default();
        let l = Layout::build_sql_with(&data, d, chunk, &ctl).unwrap();
        let (sql, _) = l.sql().unwrap();
        let t = sql
            .table(table)
            .unwrap_or_else(|| panic!("table {table}: {:?}", sql.tables));
        let l = l.with_table(t).unwrap();
        let (sql, _) = l.sql().unwrap();
        let mut out = Vec::new();
        l.drive(
            &data,
            &ctl,
            None,
            Vec::new,
            |a: &mut Vec<Vec<(String, String)>>, r| {
                assert_eq!(
                    &data[r.start as usize..r.start as usize + r.bytes.len()],
                    r.bytes
                );
                a.push(
                    row_texts(sql, r.bytes, r.meta)
                        .into_iter()
                        .map(|(k, v, _)| (k, v))
                        .collect(),
                )
            },
            |a, _| out.extend(a),
        );
        out
    }

    fn kv(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn detects_dialects() {
        let s = |n: &str, t: &str| sniff_sql(Some(FsPath::new(n)), t.as_bytes(), t.len() as u64);
        assert_eq!(s("a.sql", MYSQL), Some(SqlDialect::MySql));
        assert_eq!(s("a.sql", PG), Some(SqlDialect::Postgres));
        assert_eq!(s("a.sql", SQLITE), Some(SqlDialect::Sqlite));
        assert_eq!(s("a.txt", SQLITE), Some(SqlDialect::Sqlite));
        assert_eq!(s("a.txt", "INSERT INTO t VALUES (1);\n"), None);
        assert_eq!(s("a.sql", "SELECT 1;\n"), None);
        assert_eq!(
            s("a.sql", "insert into t values (1);\n"),
            Some(SqlDialect::Generic)
        );
    }

    #[test]
    fn mysql_extended_inserts_and_escapes() {
        for chunk in [7, 64, 1 << 20] {
            let r = rows(MYSQL, SqlDialect::MySql, "clientes", chunk);
            assert_eq!(r.len(), 4, "chunk {chunk}");
            assert_eq!(
                r[0],
                kv(&[
                    ("id", "1"),
                    ("nombre", "Ana"),
                    ("saldo", "10.50"),
                    ("nota", "It's; a \"test\"\nline2"),
                    ("alta", "2024-01-02")
                ])
            );
            assert_eq!(r[1][1], ("nombre".into(), "Luis O'Neil".into()));
            assert_eq!(r[1][2], ("saldo".into(), "-3.25".into()));
            assert_eq!(r[1][3], ("nota".into(), "null".into()));
            assert_eq!(r[2][1].1, "(paren)");
            assert_eq!(r[2][3].1, "back\\slash");
            // A column list in a different order.
            assert_eq!(r[3], kv(&[("nombre", "Eva"), ("id", "4")]));
            let p = rows(MYSQL, SqlDialect::MySql, "pedidos", chunk);
            assert_eq!(p.len(), 2);
            assert_eq!(p[1], kv(&[("col1", "11"), ("col2", "2"), ("col3", "0.5")]));
        }
        let data = MYSQL.as_bytes().to_vec();
        let l = Layout::build_sql(&data, SqlDialect::MySql, &Control::default()).unwrap();
        let (sql, sel) = l.sql().unwrap();
        assert_eq!(sql.tables[sel].name, "clientes");
        let t = &sql.tables[sql.table("clientes").unwrap()];
        assert_eq!(t.rows, 4);
        let cs = &sql.colsets[t.colset as usize];
        assert_eq!(cs.names, ["id", "nombre", "saldo", "nota", "alta"]);
        assert_eq!(
            cs.types,
            [
                ColType::Int,
                ColType::Text,
                ColType::Decimal,
                ColType::Text,
                ColType::Date
            ]
        );
        assert_eq!(sql.tables[sql.table("vacia").unwrap()].rows, 0);
    }

    #[test]
    fn postgres_copy_and_inserts() {
        for chunk in [5, 33, 1 << 20] {
            let r = rows(PG, SqlDialect::Postgres, "personas", chunk);
            assert_eq!(r.len(), 4, "chunk {chunk}");
            assert_eq!(
                r[0],
                kv(&[
                    ("id", "1"),
                    ("nombre", "Ana"),
                    ("activo", "true"),
                    ("nota", "uno\tdos")
                ])
            );
            assert_eq!(r[1][1].1, "José");
            assert_eq!(r[1][3].1, "null");
            assert_eq!(r[2][1].1, "O'Hara");
            assert_eq!(r[2][3].1, "line\nbreak");
            assert_eq!(
                r[3],
                kv(&[
                    ("id", "4"),
                    ("nombre", "E's"),
                    ("activo", "true"),
                    ("nota", "it's")
                ])
            );
        }
        let data = PG.as_bytes().to_vec();
        let l = Layout::build_sql(&data, SqlDialect::Postgres, &Control::default()).unwrap();
        let (sql, _) = l.sql().unwrap();
        // The function body did not produce a table.
        assert_eq!(sql.tables.len(), 1);
    }

    #[test]
    fn sqlite_dump_functions_and_backslashes() {
        for chunk in [3, 50, 1 << 20] {
            let r = rows(SQLITE, SqlDialect::Sqlite, "t", chunk);
            assert_eq!(r.len(), 4, "chunk {chunk}");
            assert_eq!(r[0], kv(&[("a", "1"), ("b", "uno"), ("c", "1.5")]));
            assert_eq!(r[1][1].1, "dos\nlineas");
            assert_eq!(r[2][1].1, "C:\\dir\\");
            assert_eq!(r[2][2].1, "X'0102'");
            assert_eq!(r[3][1].1, "café");
            assert_eq!(r[3][2].1, "-2000");
        }
    }

    #[test]
    fn create_table_parsing() {
        let (n, c) = parse_create(b"CREATE TABLE IF NOT EXISTS \"my tab\" (\"a b\" INT, c VARCHAR(10) DEFAULT ',', CONSTRAINT pk PRIMARY KEY (a), d timestamp with time zone)").unwrap();
        assert_eq!(n, "my tab");
        let names: Vec<&str> = c.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(names, ["a b", "c", "d"]);
        assert_eq!(c[2].1, ColType::DateTime);
        assert_eq!(classify("12"), ColType::Int);
    }

    #[test]
    fn trailing_backslash_is_unterminated_not_panic() {
        // Wanted column: `string()` must not slice past the end.
        let t = "CREATE TABLE `t` (`a` int, `b` text);\nINSERT INTO `t` VALUES (1,'abc\\";
        let r = rows(t, SqlDialect::MySql, "t", 1 << 20);
        assert!(r.iter().all(|row| row.is_empty()), "{r:?}");
        let mut t = Tup {
            b: b"'abc\\",
            i: 0,
            d: SqlDialect::MySql,
        };
        assert_eq!(t.string(true).unwrap_err().what, "texto sin cerrar");
    }

    #[test]
    fn unterminated_string_in_skipped_column_does_not_hang() {
        // Unwanted column: `raw()` must stop on an unterminated string.
        let data =
            b"CREATE TABLE `t` (`a` int, `b` text);\nINSERT INTO `t` VALUES (1,'abc".to_vec();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let ctl = Control::default();
            let l = Layout::build_sql_with(&data, SqlDialect::MySql, 1 << 20, &ctl).unwrap();
            let (sql, _) = l.sql().unwrap();
            let t = sql.table("t").unwrap();
            let l = l.with_table(t).unwrap();
            let mut errs = 0;
            l.drive(
                &data,
                &ctl,
                None,
                Vec::new,
                |a: &mut Vec<bool>, r| {
                    a.push(
                        tuple_values(r.bytes, SqlDialect::MySql, &|c| c == 0, &mut |_, _| {})
                            .is_err(),
                    )
                },
                |a, _| errs += a.iter().filter(|e| **e).count(),
            );
            let _ = tx.send(errs);
        });
        let errs = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("tuple_values/raw hung on an unterminated string");
        assert_eq!(errs, 1);
        let mut t = Tup {
            b: b"x'abc, 2)",
            i: 0,
            d: SqlDialect::MySql,
        };
        assert!(t.raw(0).is_err());
    }
}
