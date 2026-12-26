//! The object model behind the prelude: every `__host(target, name, args)`
//! call of a macro is answered here, on the UI thread, against a [`Host`]
//! (the application, or a plain list of documents in tests).
//!
//! Coordinates follow EmEditor: `Y` is the 1-based line, `X` the 1-based
//! column, in characters for `eePosLogical` (a tab is one character) or in
//! display cells for `eePosView` (tabs expanded, wide characters count 2).
//!
//! Edits are made on the [`Document`] directly (the editor's own key
//! handling is not involved) and the selection is written back to the
//! [`Editor`]; by default all the edits of one run on a document form one
//! undo step ([`Session::one_undo`]).

use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

use myedit_core::{Document, Encoding, LineEnding, LoadState, Matcher, SaveOptions, SearchQuery};
use serde_json::{json, Value};

use super::eeids::{self, Target};
use crate::editor::{edit_error_text, Editor, EditorOutput};
use crate::text::{
    count_chars, decode, first_non_blank, indentation, next_pos, next_word, normalize_newlines,
    prev_pos, prev_word, word_at, TAB_WIDTH,
};

/// `document.Text` above this size is reported in the output panel.
pub const TEXT_WARN: u64 = 64 << 20;
/// `document.Text` / `selection.Text` above this size is refused.
pub const TEXT_MAX: u64 = 512 << 20;
/// `eeFindSelectAll` / `eeFindCount` stop after this many matches.
const MAX_MATCHES: usize = 1_000_000;

// Flags (see prelude.js).
const F_NEXT: u64 = 0x1;
const F_CASE: u64 = 0x2;
const F_ESC: u64 = 0x4;
const F_SEL_ONLY: u64 = 0x8;
const F_REPLACE_ALL: u64 = 0x10;
const F_WORD: u64 = 0x40;
const F_AROUND: u64 = 0x80;
const F_REGEX: u64 = 0x100;
const F_RECURSIVE: u64 = 0x400;
const F_DOT_NL: u64 = 0x10000;
const F_COUNT: u64 = 0x80000;
const F_BOOKMARK: u64 = 0x100000;
const F_SELECT_ALL: u64 = 0x200000;
const F_EXTRACT: u64 = 0x8000000;
const POS_VIEW: i64 = 0;
const LINE_HOME_TEXT: i64 = 4;
const STATUS_ENABLED: i64 = 1;
const STATUS_LATCHED: i64 = 2;

/// A "Buscar / reemplazar en archivos" request from a macro.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilesSearch {
    pub query: String,
    pub replacement: Option<String>,
    pub folder: PathBuf,
    /// File name patterns (`*.txt`), empty = every file.
    pub include: String,
    pub regex: bool,
    pub match_case: bool,
    pub whole_word: bool,
    pub recursive: bool,
}

/// What the model needs from the application.
pub trait Host {
    /// Open documents, in tab order.
    fn doc_ids(&self) -> Vec<u64>;
    fn active_id(&self) -> u64;
    fn activate(&mut self, id: u64) -> bool;
    fn tab(&mut self, id: u64) -> Option<(&mut Document, &mut Editor)>;
    fn tab_ref(&self, id: u64) -> Option<(&Document, &Editor)>;
    /// A document was edited by the macro (results become stale...).
    fn edited(&mut self, _id: u64) {}
    fn new_file(&mut self) -> u64;
    fn open_file(&mut self, path: &Path, enc: Option<Encoding>) -> Result<u64, String>;
    /// Closes a tab (the model checks for unsaved changes first).
    fn close(&mut self, id: u64) -> Result<(), String>;
    /// Runs a command of the registry on the active document.
    fn run_command(&mut self, id: &str) -> Result<(), String>;
    /// `(enabled, checked)` of a registry command, `None` if unknown.
    fn command_status(&self, id: &str) -> Option<(bool, bool)>;
    /// A background job (transformation, replace...) must finish before
    /// the macro goes on.
    fn busy(&self) -> bool {
        false
    }
    fn output(&mut self, text: &str);
    fn output_clear(&mut self);
    fn output_visible(&self) -> bool;
    fn set_output_visible(&mut self, v: bool);
    fn status(&self) -> String;
    fn set_status(&mut self, s: &str);
    fn clipboard_get(&mut self) -> Option<String>;
    fn clipboard_set(&mut self, s: &str);
    fn find_in_files(&mut self, req: FilesSearch) -> Result<(), String>;
    /// File of `editor.GetProfileString` & co.
    fn profile_path(&self) -> Option<PathBuf> {
        None
    }
    /// Rows of a page (PageUp / PageDown).
    fn page_rows(&self, _id: u64) -> u64 {
        30
    }
    /// The document's read-only mode (My Edit's per-tab lock), `None`
    /// when the host has none.
    fn read_only(&self, _id: u64) -> Option<bool> {
        None
    }
    fn set_read_only(&mut self, _id: u64, _on: bool) -> Result<(), String> {
        Err("document.ReadOnly: no disponible".into())
    }
    /// Why the document cannot be edited (read-only, a read-only range, a
    /// locked view...), the macro's own run excluded; `None`: editable.
    fn lock(&self, _id: u64) -> Option<String> {
        None
    }
    /// Starts the host's own save of `id` (to `target` for SaveAs): the
    /// one the user's Ctrl+S runs (range write-back, verification,
    /// backups, events). `None`: the host has none (the model saves
    /// itself).
    fn start_save(
        &mut self,
        _id: u64,
        _target: Option<&Path>,
        _opts: SaveOptions,
    ) -> Option<Result<(), String>> {
        None
    }
    /// The save started by [`start_save`](Self::start_save): `None` while
    /// it runs, then its outcome.
    fn save_done(&mut self, _id: u64) -> Option<Result<(), String>> {
        Some(Ok(()))
    }
    /// `editor.ExecutePlugin`: runs the EmEditor plug-in named `name`
    /// (file name without extension or plug-in name).
    fn execute_plugin(&mut self, name: &str) -> Result<(), String> {
        Err(format!(
            "editor.ExecutePlugin(\"{name}\"): los plug-ins de EmEditor no están disponibles"
        ))
    }
    /// `editor.Compare`: compares `left` (the active document when `None`)
    /// with `right` side by side; with `report`, writes a report there.
    fn compare(
        &mut self,
        _left: Option<&Path>,
        _right: &Path,
        _report: Option<&Path>,
    ) -> Result<(), String> {
        Err("editor.Compare: no disponible".into())
    }
    /// The active string (link-like text) under the caret of `id`:
    /// `(text, destination)`.
    fn active_string(&self, _id: u64) -> Option<(String, String)> {
        None
    }
}

/// A modal question from the macro, answered by the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    Alert(String),
    Confirm(String, String),
    Prompt(String, String),
}

/// The result of one call.
#[derive(Debug)]
pub enum Dispatch {
    Reply(Result<Value, String>),
    /// Answer after the user closes the dialog.
    Ask(Ask),
    /// Not possible yet (document loading, background job): try again on a
    /// later frame.
    Wait,
}

/// State of one macro run.
pub struct Session {
    /// All the edits of the run on a document are one undo step.
    pub one_undo: bool,
    /// Documents with an undo group opened by the session.
    groups: Vec<u64>,
    /// `document.Saved = true`: close without asking.
    discard: HashSet<u64>,
    last_find: Option<(String, u64)>,
    /// Goal column of consecutive LineUp/LineDown: `(doc, head, x)`.
    goal: Option<(u64, u64, u32)>,
    /// Edits made by the run (for the status message).
    pub edits: u64,
    /// Document whose `Save` / `SaveAs` runs through the host's save flow.
    saving: Option<u64>,
}

impl Default for Session {
    fn default() -> Self {
        Session {
            one_undo: true,
            groups: Vec::new(),
            discard: HashSet::new(),
            last_find: None,
            goal: None,
            edits: 0,
            saving: None,
        }
    }
}

impl Session {
    pub fn new(one_undo: bool) -> Session {
        Session {
            one_undo,
            ..Default::default()
        }
    }

    /// Opens the run's undo group on `doc` before its first edit.
    fn touch(&mut self, id: u64, doc: &mut Document) {
        self.edits += 1;
        if self.one_undo && !self.groups.contains(&id) {
            doc.begin_undo_group();
            self.groups.push(id);
        }
    }

    /// Closes the run's undo group on `doc` (before undo, redo, save).
    fn release(&mut self, id: u64, doc: &mut Document) {
        if let Some(i) = self.groups.iter().position(|g| *g == id) {
            self.groups.remove(i);
            doc.end_undo_group();
        }
    }

    /// End of the run: closes the undo groups still open.
    pub fn finish(&mut self, host: &mut dyn Host) {
        for id in std::mem::take(&mut self.groups) {
            if let Some((doc, _)) = host.tab(id) {
                doc.end_undo_group();
            }
        }
    }
}

// ----------------------------------------------------------------------
// Arguments
// ----------------------------------------------------------------------

fn num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(*b as u8 as f64),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn int(a: &[Value], i: usize, def: i64) -> i64 {
    num(a.get(i)).map_or(def, |f| f as i64)
}

fn flags(a: &[Value], i: usize) -> u64 {
    num(a.get(i)).map_or(0, |f| f as i64 as u64)
}

fn boolean(a: &[Value], i: usize) -> bool {
    match a.get(i) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        _ => false,
    }
}

fn string(a: &[Value], i: usize) -> Option<String> {
    match a.get(i)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        v => Some(v.to_string()),
    }
}

fn doc_id(a: &[Value]) -> Result<u64, String> {
    num(a.first())
        .map(|f| f as u64)
        .ok_or_else(|| "documento no válido".to_string())
}

// ----------------------------------------------------------------------
// Positions
// ----------------------------------------------------------------------

/// Characters of `r` as `(absolute offset, len, char)`, stopping when `f`
/// returns false. Reads in windows so huge lines are not copied.
fn walk_chars(doc: &Document, r: Range<u64>, mut f: impl FnMut(u64, u64, Option<char>) -> bool) {
    let mut at = r.start;
    while at < r.end {
        let end = (at + (64 << 10)).min(r.end);
        let b = doc.bytes(at..end);
        let mut next = end;
        let mut stop = false;
        decode(&b, |o, l, c| {
            if stop || next != end {
                return;
            }
            // A char cut at the window end is read again with the next one.
            if end < r.end && o + l >= b.len() && c.is_none() {
                next = at + o as u64;
                return;
            }
            if !f(at + o as u64, l as u64, c) {
                stop = true;
            }
        });
        if stop {
            return;
        }
        if next == at {
            next = end;
        }
        at = next;
    }
}

/// Width of a character in display cells at column `x`.
fn cell_width(c: Option<char>, x: u32) -> u32 {
    match c {
        None => 1,
        Some('\t') => TAB_WIDTH - x % TAB_WIDTH,
        Some(c) if c.is_control() => 2,
        Some(c) => crate::text::char_width(c),
    }
}

/// 0-based line and its range, for an offset.
fn line_of(doc: &Document, off: u64) -> Option<(u64, Range<u64>)> {
    let l = doc.line_of_offset(off)?;
    Some((l, doc.line_range(l)?))
}

/// 1-based column of `off` (characters, or cells with `view`).
fn column(doc: &Document, off: u64, view: bool) -> Option<u32> {
    let (_, r) = line_of(doc, off)?;
    let off = off.min(r.end);
    if !view {
        return Some(count_chars(doc, r.start..off) as u32 + 1);
    }
    let mut x = 0u32;
    walk_chars(doc, r.start..off, |_, _, c| {
        x += cell_width(c, x);
        true
    });
    Some(x + 1)
}

/// Offset of 1-based column `x` on 0-based line `line` (clamped to the
/// line). With `view`, `x` is in cells and the nearest character boundary
/// is taken, like a click.
fn offset_at(doc: &Document, line: u64, x: i64, view: bool) -> Option<u64> {
    let r = doc.line_range(line)?;
    let want = (x.max(1) - 1) as u64;
    let mut found = r.end;
    if view {
        let mut col = 0u32;
        walk_chars(doc, r.clone(), |o, _, c| {
            let w = cell_width(c, col);
            if (want as f32) < col as f32 + w as f32 / 2.0 {
                found = o;
                return false;
            }
            col += w;
            true
        });
    } else {
        let mut n = 0u64;
        walk_chars(doc, r.clone(), |o, _, _| {
            if n == want {
                found = o;
                return false;
            }
            n += 1;
            true
        });
    }
    Some(found)
}

/// Last line index (0-based); `None` while the index is incomplete.
fn last_line(doc: &Document) -> Option<u64> {
    let lc = doc.line_count();
    lc.complete.then(|| lc.known.max(1) - 1)
}

/// Offset of 1-based `(x, y)`.
fn point(doc: &Document, kind: i64, x: i64, y: i64) -> Option<u64> {
    let last = last_line(doc)?;
    let line = (y.max(1) as u64 - 1).min(last);
    offset_at(doc, line, x, kind == POS_VIEW)
}

/// Offset of the 0-based character position `pos` from the start.
fn offset_of_char(doc: &Document, pos: i64) -> u64 {
    let want = pos.max(0) as u64;
    let mut n = 0u64;
    let mut found = doc.byte_len();
    walk_chars(doc, 0..doc.byte_len(), |o, _, _| {
        if n == want {
            found = o;
            return false;
        }
        n += 1;
        true
    });
    found
}

fn ready(doc: &Document) -> Result<(), Dispatch> {
    match doc.load_state() {
        LoadState::Ready => Ok(()),
        LoadState::Failed(e) => Err(Dispatch::Reply(Err(format!(
            "No se pudo cargar el documento: {e}"
        )))),
        _ => Err(Dispatch::Wait),
    }
}

// ----------------------------------------------------------------------
// Encodings (EmEditor code pages)
// ----------------------------------------------------------------------

const CODEPAGES: &[(u32, &str)] = &[
    (874, "windows-874"),
    (932, "Shift_JIS"),
    (936, "GBK"),
    (949, "EUC-KR"),
    (950, "Big5"),
    (1250, "windows-1250"),
    (1251, "windows-1251"),
    (1252, "windows-1252"),
    (1253, "windows-1253"),
    (1254, "windows-1254"),
    (1255, "windows-1255"),
    (1256, "windows-1256"),
    (1257, "windows-1257"),
    (1258, "windows-1258"),
    (20866, "KOI8-R"),
    (20932, "EUC-JP"),
    (28592, "ISO-8859-2"),
    (28595, "ISO-8859-5"),
    (28597, "ISO-8859-7"),
    (28605, "ISO-8859-15"),
    (50220, "ISO-2022-JP"),
    (54936, "gb18030"),
];

pub fn codepage_of(e: Encoding) -> u32 {
    match e {
        Encoding::Utf8 => 65001,
        Encoding::Utf16Le => 65537,
        Encoding::Utf16Be => 65538,
        Encoding::Windows1252 => 1252,
        Encoding::Utf7 => 65000,
        Encoding::Other(enc) => CODEPAGES
            .iter()
            .find(|(_, n)| myedit_core::encoding_rs::Encoding::for_label(n.as_bytes()) == Some(enc))
            .map_or(0, |(cp, _)| *cp),
    }
}

pub fn encoding_of(cp: u32) -> Option<Encoding> {
    Some(match cp {
        65001 => Encoding::Utf8,
        65537 => Encoding::Utf16Le,
        65538 => Encoding::Utf16Be,
        1252 => Encoding::Windows1252,
        65000 => Encoding::Utf7,
        cp => {
            let name = CODEPAGES.iter().find(|(c, _)| *c == cp)?.1;
            Encoding::Other(myedit_core::encoding_rs::Encoding::for_label(
                name.as_bytes(),
            )?)
        }
    })
}

// ----------------------------------------------------------------------
// Find / replace
// ----------------------------------------------------------------------

/// `\n`, `\t`, `\r`, `\\`, `\0`... in plain text (eeFindReplaceEscSeq).
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('\\') => out.push('\\'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// EmEditor regex replacement (`\1`, `\0`, `\n`, `\t`, `\\`) to the syntax
/// of the `regex` crate (`${1}`, literal `$` as `$$`); `$1` stays a group.
pub fn regex_replacement(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some(d @ '0'..='9') => out += &format!("${{{d}}}"),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('$') => out += "$$",
                Some(o) => out.push(o),
                None => out.push('\\'),
            },
            '$' => match it.peek() {
                Some('$') => {
                    it.next();
                    out += "$$";
                }
                Some(d) if d.is_ascii_digit() || *d == '{' => out.push('$'),
                Some('&') => {
                    it.next();
                    out += "${0}";
                }
                _ => out += "$$",
            },
            c => out.push(c),
        }
    }
    out
}

pub fn matcher(find: &str, f: u64) -> Result<Matcher, String> {
    let q = if f & F_REGEX != 0 {
        let p = if f & F_DOT_NL != 0 {
            format!("(?s){find}")
        } else {
            find.to_string()
        };
        SearchQuery::regex(p)
    } else if f & F_ESC != 0 {
        SearchQuery::plain(unescape(find))
    } else {
        SearchQuery::plain(find.to_string())
    };
    let q = if f & F_CASE != 0 {
        q
    } else {
        q.case_insensitive()
    };
    let q = if f & F_WORD != 0 { q.whole_word() } else { q };
    q.compile().map_err(|e| match e {
        myedit_core::SearchError::EmptyPattern => "Find: la cadena a buscar está vacía".into(),
        myedit_core::SearchError::Regex(e) => format!("Expresión regular no válida: {e}"),
        myedit_core::SearchError::Invalid(e) => e,
    })
}

/// All matches inside `r`.
fn matches_in(doc: &Document, m: &Matcher, r: Range<u64>, cap: usize) -> Vec<Range<u64>> {
    let mut out = Vec::new();
    let mut from = r.start;
    while from <= r.end && out.len() < cap {
        let Some(hit) = doc.find_next(m, from) else {
            break;
        };
        if hit.end > r.end {
            break;
        }
        from = if hit.is_empty() {
            next_pos(doc, hit.end).max(hit.end + 1)
        } else {
            hit.end
        };
        out.push(hit);
    }
    out
}

// ----------------------------------------------------------------------
// Dispatch
// ----------------------------------------------------------------------

fn reply(v: Value) -> Dispatch {
    Dispatch::Reply(Ok(v))
}

fn fail(msg: impl Into<String>) -> Dispatch {
    Dispatch::Reply(Err(msg.into()))
}

/// Answers one call of the object model.
pub fn dispatch(
    host: &mut dyn Host,
    s: &mut Session,
    target: &str,
    name: &str,
    args: &[Value],
) -> Dispatch {
    match target {
        "ui" => ui(host, name, args),
        "out" => output(host, name, args),
        "clip" => clipboard(host, name, args),
        "shell" => match name {
            "GetEnv" => reply(json!(string(args, 0)
                .and_then(std::env::var_os)
                .map(|v| v.to_string_lossy().into_owned())
                .unwrap_or_default())),
            _ => fail(format!("shell.{name} no está disponible en My Edit")),
        },
        "editor" => editor(host, s, name, args),
        "doc" | "sel" => {
            if host.busy() {
                return Dispatch::Wait;
            }
            let id = match doc_id(args) {
                Ok(id) => id,
                Err(e) => return fail(e),
            };
            if host.tab_ref(id).is_none() {
                return fail("El documento ya está cerrado");
            }
            if target == "doc" {
                document(host, s, id, name, &args[1..])
            } else {
                selection(host, s, id, name, &args[1..])
            }
        }
        _ => fail(format!("objeto desconocido «{target}»")),
    }
}

fn ui(host: &mut dyn Host, name: &str, a: &[Value]) -> Dispatch {
    let text = |i| string(a, i).unwrap_or_default();
    match name {
        "alert" => Dispatch::Ask(Ask::Alert(text(0))),
        "confirm" => Dispatch::Ask(Ask::Confirm(text(0), text(1))),
        "prompt" => Dispatch::Ask(Ask::Prompt(text(0), text(1))),
        "getStatus" => reply(json!(host.status())),
        "setStatus" => {
            host.set_status(&text(0));
            reply(Value::Null)
        }
        _ => fail(format!("{name} no está disponible en My Edit")),
    }
}

fn output(host: &mut dyn Host, name: &str, a: &[Value]) -> Dispatch {
    let text = string(a, 0).unwrap_or_default();
    match name {
        "Clear" => host.output_clear(),
        "Write" => host.output(&text),
        "writeln" => host.output(&format!("{text}\n")),
        "SetFocus" => host.set_output_visible(true),
        "Visible" => return reply(json!(host.output_visible())),
        "setVisible" => host.set_output_visible(boolean(a, 0)),
        _ => return fail(format!("OutputBar.{name} no está disponible en My Edit")),
    }
    reply(Value::Null)
}

fn clipboard(host: &mut dyn Host, name: &str, a: &[Value]) -> Dispatch {
    match name {
        "getData" => reply(json!(host.clipboard_get().unwrap_or_default())),
        "setData" => {
            host.clipboard_set(&string(a, 1).unwrap_or_default());
            reply(json!(true))
        }
        "clearData" => {
            host.clipboard_set("");
            reply(Value::Null)
        }
        _ => fail(format!(
            "clipboardData.{name} no está disponible en My Edit"
        )),
    }
}

/// `[(config, name) -> value]` of GetProfileString & co.
fn profile(host: &dyn Host) -> serde_json::Map<String, Value> {
    host.profile_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn profile_key(a: &[Value]) -> String {
    format!(
        "{}/{}",
        string(a, 1).unwrap_or_default(),
        string(a, 2).unwrap_or_default()
    )
}

fn write_profile(host: &dyn Host, key: String, v: Value) -> Dispatch {
    let Some(path) = host.profile_path() else {
        return fail("No hay carpeta de configuración");
    };
    let mut map = profile(host);
    map.insert(key, v);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match std::fs::write(&path, Value::Object(map).to_string()) {
        Ok(()) => reply(Value::Null),
        Err(e) => fail(format!("No se pudo guardar {}: {e}", path.display())),
    }
}

/// Splits `C:\dir\*.txt` into the folder and the file pattern.
fn split_pattern(p: &str) -> (PathBuf, String) {
    // Both separators on every platform (EmEditor macros use `\`).
    match p.rfind(['/', '\\']) {
        Some(i) if p[i + 1..].contains(['*', '?']) => {
            (PathBuf::from(&p[..i]), p[i + 1..].to_string())
        }
        None if p.contains(['*', '?']) => (PathBuf::new(), p.to_string()),
        _ => (PathBuf::from(p), String::new()),
    }
}

fn editor(host: &mut dyn Host, s: &mut Session, name: &str, a: &[Value]) -> Dispatch {
    match name {
        "DocumentIds" => reply(json!(host.doc_ids())),
        "ActiveId" => reply(json!(host.active_id())),
        "NewFile" => reply(json!(host.new_file())),
        "OpenFile" => {
            let Some(path) = string(a, 0).filter(|p| !p.is_empty()) else {
                return fail("editor.OpenFile: falta el nombre del archivo");
            };
            let enc = num(a.get(1)).and_then(|cp| encoding_of(cp as u32));
            match host.open_file(Path::new(&path), enc) {
                Ok(id) => reply(json!(id)),
                Err(e) => fail(e),
            }
        }
        "ExecuteCommandByID" => execute_command(host, s, a),
        "QueryStatusByID" => {
            let cmd = match a.first() {
                Some(Value::String(c)) => Some(c.clone()),
                v => num(v).and_then(|n| match eeids::lookup(n as u32)?.1 {
                    Target::Command(c) => Some(c.to_string()),
                    _ => None,
                }),
            };
            let st = cmd.and_then(|c| host.command_status(&c));
            reply(json!(match st {
                Some((en, ch)) =>
                    (if en { STATUS_ENABLED } else { 0 }) | (if ch { STATUS_LATCHED } else { 0 }),
                None => 0,
            }))
        }
        "FindInFiles" | "ReplaceInFiles" => {
            let replace = name == "ReplaceInFiles";
            let off = replace as usize;
            let query = string(a, 0).unwrap_or_default();
            let (folder, include) = split_pattern(&string(a, 1 + off).unwrap_or_default());
            let f = flags(a, 2 + off);
            let req = FilesSearch {
                query,
                replacement: replace.then(|| string(a, 1).unwrap_or_default()),
                folder,
                include,
                regex: f & F_REGEX != 0,
                match_case: f & F_CASE != 0,
                whole_word: f & F_WORD != 0,
                recursive: f & F_RECURSIVE != 0,
            };
            match host.find_in_files(req) {
                Ok(()) => reply(Value::Null),
                Err(e) => fail(e),
            }
        }
        "GetProfileString" => {
            let v = profile(host).get(&profile_key(a)).cloned();
            reply(match v {
                Some(Value::String(s)) => json!(s),
                Some(v) => json!(v.to_string()),
                None => json!(string(a, 3).unwrap_or_default()),
            })
        }
        "GetProfileInt" => {
            let v = profile(host).get(&profile_key(a)).and_then(Value::as_i64);
            reply(json!(v.unwrap_or(int(a, 3, 0))))
        }
        "WriteProfileString" => write_profile(host, profile_key(a), json!(string(a, 3))),
        "WriteProfileInt" => write_profile(host, profile_key(a), json!(int(a, 3, 0))),
        "ExecutePlugin" => {
            let Some(name) = string(a, 0).filter(|n| !n.trim().is_empty()) else {
                return fail("editor.ExecutePlugin: falta el nombre del plug-in");
            };
            match host.execute_plugin(name.trim()) {
                Ok(()) => reply(Value::Null),
                Err(e) => fail(e),
            }
        }
        // editor.Compare(nFlags, strFile1, strFile2, strReport): an empty
        // first file is the active document.
        "Compare" => {
            let file = |i| string(a, i).filter(|p: &String| !p.is_empty());
            let Some(right) = file(2).or_else(|| file(1).filter(|_| file(2).is_none())) else {
                return fail("editor.Compare: falta el archivo con el que comparar");
            };
            let left = file(2).and(file(1));
            let report = file(3);
            match host.compare(
                left.as_deref().map(Path::new),
                Path::new(&right),
                report.as_deref().map(Path::new),
            ) {
                Ok(()) => reply(Value::Null),
                Err(e) => fail(e),
            }
        }
        "RunMacro" => fail("editor.RunMacro no está disponible dentro de una macro"),
        "FullName" => reply(json!(std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default())),
        "Path" => reply(json!(std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.display().to_string()))
            .unwrap_or_default())),
        "Version" => reply(json!(crate::app::VERSION)),
        // Spanish (Spain): the language of My Edit.
        "LangID" => reply(json!(3082)),
        _ => fail(format!("editor.{name} no está disponible en My Edit")),
    }
}

fn execute_command(host: &mut dyn Host, s: &mut Session, a: &[Value]) -> Dispatch {
    let (label, target) = match a.first() {
        Some(Value::String(c)) => (c.clone(), Target::Command("")),
        v => match num(v) {
            Some(n) => match eeids::lookup(n as u32) {
                Some((name, t)) => (format!("{} ({name})", n as u32), t),
                None => {
                    return fail(format!(
                        "editor.ExecuteCommandByID({}): este comando de EmEditor no tiene equivalente en My Edit",
                        n as u32
                    ))
                }
            },
            None => return fail("editor.ExecuteCommandByID: falta el identificador"),
        },
    };
    match target {
        Target::NoOp => reply(Value::Null),
        Target::Selection(method, extend) => {
            let id = host.active_id();
            selection(host, s, id, method, &[json!(extend), json!(1)])
        }
        Target::Command(cmd) => {
            let cmd = if cmd.is_empty() { label.as_str() } else { cmd };
            // Commands act on the active document's selection: close the
            // run's undo group there so the command's own step nests.
            match host.run_command(cmd) {
                Ok(()) => {
                    let id = host.active_id();
                    host.edited(id);
                    reply(Value::Null)
                }
                Err(e) => fail(format!("editor.ExecuteCommandByID({label}): {e}")),
            }
        }
    }
}

// ----------------------------------------------------------------------
// document
// ----------------------------------------------------------------------

fn line_ending_name(le: LineEnding) -> &'static str {
    match le {
        LineEnding::CrLf => "CRLF",
        LineEnding::Lf => "LF",
        LineEnding::Cr => "CR",
    }
}

/// The error a macro gets for an edit of a locked document (EmEditor
/// raises "the document is read-only").
pub fn locked_error(reason: &str) -> String {
    format!("El documento es de solo lectura: {reason}")
}

fn check_lock(host: &dyn Host, id: u64) -> Result<(), String> {
    match host.lock(id) {
        Some(r) => Err(locked_error(&r)),
        None => Ok(()),
    }
}

/// Replaces `r` with `text` and leaves the caret after it.
fn edit(
    host: &mut dyn Host,
    s: &mut Session,
    id: u64,
    r: Range<u64>,
    text: &str,
) -> Result<u64, String> {
    check_lock(host, id)?;
    let Some((doc, ed)) = host.tab(id) else {
        return Err("El documento ya está cerrado".into());
    };
    if r.is_empty() && text.is_empty() {
        return Ok(r.start);
    }
    s.touch(id, doc);
    let res = if r.is_empty() {
        doc.insert(r.start, text)
    } else if text.is_empty() {
        doc.delete(r.clone())
    } else {
        doc.replace(r.clone(), text)
    };
    res.map_err(edit_error_text)?;
    let end = r.start + text.len() as u64;
    ed.set_selection_ranges(doc, &[end..end], 0);
    s.goal = None;
    host.edited(id);
    Ok(end)
}

fn document(host: &mut dyn Host, s: &mut Session, id: u64, name: &str, a: &[Value]) -> Dispatch {
    // Members that work while the document loads.
    match name {
        "Activate" => {
            host.activate(id);
            return reply(Value::Null);
        }
        "FullName" | "Name" | "Path" => {
            let (doc, _) = host.tab_ref(id).unwrap();
            let p = doc.path().map(Path::to_path_buf);
            return reply(json!(match (name, p) {
                ("FullName", Some(p)) => p.display().to_string(),
                ("Name", Some(p)) => p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                ("Path", Some(p)) => p
                    .parent()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default(),
                _ => String::new(),
            }));
        }
        "Index" => {
            let i = host.doc_ids().iter().position(|d| *d == id).unwrap_or(0);
            return reply(json!(i + 1));
        }
        "ConfigName" => {
            let (doc, _) = host.tab_ref(id).unwrap();
            let ext = doc
                .path()
                .and_then(|p| p.extension())
                .map(|e| e.to_string_lossy().to_ascii_lowercase());
            return reply(json!(config_name(ext.as_deref())));
        }
        "setConfigName" => return reply(Value::Null),
        "Saved" => {
            let (doc, _) = host.tab_ref(id).unwrap();
            return reply(json!(!doc.is_dirty() || s.discard.contains(&id)));
        }
        "setSaved" => {
            if boolean(a, 0) {
                s.discard.insert(id);
            } else {
                s.discard.remove(&id);
            }
            return reply(Value::Null);
        }
        "ReadOnly" => {
            if let Some(ro) = host.read_only(id) {
                return reply(json!(ro));
            }
            let (doc, _) = host.tab_ref(id).unwrap();
            let ro = doc
                .path()
                .and_then(|p| std::fs::metadata(p).ok())
                .is_some_and(|m| m.permissions().readonly());
            return reply(json!(ro));
        }
        "setReadOnly" => {
            return match host.set_read_only(id, boolean(a, 0)) {
                Ok(()) => reply(Value::Null),
                Err(e) => fail(e),
            }
        }
        "ActiveString" => {
            return reply(json!(host
                .active_string(id)
                .map(|(t, _)| t)
                .unwrap_or_default()))
        }
        "Encoding" => {
            let (doc, _) = host.tab_ref(id).unwrap();
            return reply(json!(codepage_of(doc.encoding())));
        }
        "Unicode" => {
            let (doc, _) = host.tab_ref(id).unwrap();
            return reply(json!(matches!(
                doc.encoding(),
                Encoding::Utf8 | Encoding::Utf16Le | Encoding::Utf16Be
            )));
        }
        "setEncoding" => {
            // Changes what Save writes: a locked tab refuses it.
            if let Err(e) = check_lock(host, id) {
                return fail(e);
            }
            let cp = int(a, 0, 0) as u32;
            let Some(enc) = encoding_of(cp) else {
                return fail(format!(
                    "document.Encoding: código de página {cp} no admitido"
                ));
            };
            let (doc, _) = host.tab(id).unwrap();
            let bom = doc.has_bom() && !enc.bom().is_empty();
            doc.set_encoding(enc, bom);
            return reply(Value::Null);
        }
        "LineEnding" => {
            let (doc, _) = host.tab_ref(id).unwrap();
            return reply(json!(line_ending_name(doc.line_ending())));
        }
        "Length" => {
            let (doc, _) = host.tab_ref(id).unwrap();
            return reply(json!(doc.byte_len()));
        }
        "Close" => {
            let dirty = host.tab_ref(id).unwrap().0.is_dirty();
            if dirty && !s.discard.contains(&id) {
                return fail("document.Close: el documento tiene cambios sin guardar (guárdalo o pon document.Saved = true)");
            }
            if let Some((doc, _)) = host.tab(id) {
                s.release(id, doc);
            }
            return match host.close(id) {
                Ok(()) => reply(Value::Null),
                Err(e) => fail(e),
            };
        }
        _ => {}
    }
    if let Err(d) = ready(host.tab_ref(id).unwrap().0) {
        return d;
    }
    match name {
        "getText" => {
            let (doc, _) = host.tab_ref(id).unwrap();
            let len = doc.byte_len();
            if len > TEXT_MAX {
                return fail(format!(
                    "document.Text: el documento tiene {} MB; el máximo es {} MB (usa GetLine)",
                    len >> 20,
                    TEXT_MAX >> 20
                ));
            }
            let text = doc.text(0..len).into_owned();
            if len > TEXT_WARN {
                host.output(&format!(
                    "Aviso: document.Text copia {} MB del documento a la macro\n",
                    len >> 20
                ));
            }
            reply(json!(text))
        }
        "setText" => {
            let text = string(a, 0).unwrap_or_default();
            let len = host.tab_ref(id).unwrap().0.byte_len();
            match edit(host, s, id, 0..len, &text) {
                Ok(_) => {
                    let (doc, ed) = host.tab(id).unwrap();
                    ed.set_selection_ranges(doc, &[0..0], 0);
                    reply(Value::Null)
                }
                Err(e) => fail(e),
            }
        }
        "write" | "writeln" => {
            let mut text = string(a, 0).unwrap_or_default();
            let (doc, ed) = host.tab_ref(id).unwrap();
            if name == "writeln" {
                text += doc.newline();
            }
            let r = ed.selection();
            match edit(host, s, id, r, &text) {
                Ok(_) => reply(Value::Null),
                Err(e) => fail(e),
            }
        }
        "GetLines" => match last_line(host.tab_ref(id).unwrap().0) {
            Some(l) => reply(json!(l + 1)),
            None => Dispatch::Wait,
        },
        "GetLine" => {
            let (doc, _) = host.tab_ref(id).unwrap();
            let Some(last) = last_line(doc) else {
                return Dispatch::Wait;
            };
            let y = int(a, 0, 1);
            if y < 1 || y as u64 > last + 1 {
                return reply(json!(""));
            }
            let line = y as u64 - 1;
            let r = doc.line_range(line).unwrap_or(0..0);
            let mut text = doc.text(r.clone()).into_owned();
            if flags(a, 1) & 1 != 0 {
                let next = doc.offset_of_line(line + 1).unwrap_or(r.end);
                text += &doc.text(r.end..next);
            }
            reply(json!(text))
        }
        "Undo" | "Redo" => {
            if let Err(e) = check_lock(host, id) {
                return fail(e);
            }
            let (doc, ed) = host.tab(id).unwrap();
            s.release(id, doc);
            let mut out = EditorOutput::default();
            if name == "Undo" {
                ed.undo(doc, &mut out);
            } else {
                ed.redo(doc, &mut out);
            }
            host.edited(id);
            reply(Value::Null)
        }
        "BeginUndoGroup" => {
            host.tab(id).unwrap().0.begin_undo_group();
            reply(Value::Null)
        }
        "EndUndoGroup" => {
            host.tab(id).unwrap().0.end_undo_group();
            reply(Value::Null)
        }
        "Save" | "SaveAs" => save(host, s, id, name, a),
        "Reload" => {
            let (doc, ed) = host.tab(id).unwrap();
            s.release(id, doc);
            match doc.reload() {
                Ok(()) => {
                    ed.reset(doc);
                    reply(Value::Null)
                }
                Err(e) => fail(format!("document.Reload: {e}")),
            }
        }
        _ => fail(format!("document.{name} no está disponible en My Edit")),
    }
}

/// A configuration name like EmEditor's, from the file extension.
fn config_name(ext: Option<&str>) -> &'static str {
    match ext {
        Some("js" | "jsee" | "mjs") => "JavaScript",
        Some("json" | "jsonl") => "JSON",
        Some("csv") => "CSV",
        Some("tsv") => "TSV",
        Some("xml" | "xsd" | "xsl") => "XML",
        Some("html" | "htm") => "HTML",
        Some("py") => "Python",
        Some("rs") => "Rust",
        Some("md") => "Markdown",
        Some("sql") => "SQL",
        Some("ps1") => "PowerShell",
        Some("c" | "h" | "cpp" | "hpp" | "cc") => "C++",
        _ => "Text",
    }
}

fn save(host: &mut dyn Host, s: &mut Session, id: u64, name: &str, a: &[Value]) -> Dispatch {
    // Started earlier through the host: wait for it to end.
    if s.saving == Some(id) {
        return match host.save_done(id) {
            None => Dispatch::Wait,
            Some(r) => {
                s.saving = None;
                match r {
                    Ok(()) => {
                        s.discard.remove(&id);
                        reply(Value::Null)
                    }
                    Err(e) => fail(format!("document.{name}: {e}")),
                }
            }
        };
    }
    let (doc, _) = host.tab(id).unwrap();
    s.release(id, doc);
    if doc.is_saving() {
        return Dispatch::Wait;
    }
    let target = string(a, 0).filter(|p| !p.is_empty()).map(PathBuf::from);
    let mut opts = SaveOptions::default();
    if name == "SaveAs" {
        if let Some(enc) = num(a.get(1)).and_then(|cp| encoding_of(cp as u32)) {
            opts.encoding = Some(enc);
            opts.bom = Some(doc.has_bom() && !enc.bom().is_empty());
        }
    }
    if target.is_none() && doc.path().is_none() {
        return fail(format!(
            "document.{name}: el documento no tiene archivo; indica la ruta"
        ));
    }
    match host.start_save(id, target.as_deref(), opts.clone()) {
        Some(Ok(())) => {
            s.saving = Some(id);
            return Dispatch::Wait;
        }
        Some(Err(e)) => return fail(format!("document.{name}: {e}")),
        None => {}
    }
    let (doc, _) = host.tab(id).unwrap();
    let res = match (&target, doc.path()) {
        (Some(t), _) => doc.save_as_blocking(t, opts),
        (None, Some(_)) => doc.save_blocking_with(opts),
        (None, None) => {
            return fail(format!(
                "document.{name}: el documento no tiene archivo; indica la ruta"
            ))
        }
    };
    match res {
        Ok(_) => {
            s.discard.remove(&id);
            reply(Value::Null)
        }
        Err(e) => fail(format!("document.{name}: {e}")),
    }
}

// ----------------------------------------------------------------------
// selection
// ----------------------------------------------------------------------

/// Primary selection as `(anchor, head)`.
fn sel_of(ed: &Editor) -> (u64, u64) {
    (ed.anchor(), ed.caret())
}

fn set_sel(host: &mut dyn Host, id: u64, anchor: u64, head: u64) {
    if let Some((doc, ed)) = host.tab(id) {
        ed.set_selection_ranges(doc, &[anchor..head], 0);
    }
}

/// A caret movement, as the editor's keys and the selection methods do it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    CharLeft,
    CharRight,
    WordLeft,
    WordRight,
    /// Lines up (< 0) or down, keeping the display column.
    Vertical(i64),
    /// Start of line; `true`: smart (first non-blank, then column 1).
    Home(bool),
    End,
    DocStart,
    DocEnd,
}

/// Goal column of consecutive vertical moves: `(head after the move, x)`.
pub type Goal = Option<(u64, u32)>;

/// One step of `op` on the selection `anchor..head` (the anchor follows
/// unless `extend`). Like the editor's arrows, Left/Right without extend
/// on a selection only collapse it to that side.
pub fn nav(
    doc: &Document,
    anchor: u64,
    head: u64,
    op: Nav,
    extend: bool,
    goal: Goal,
) -> (u64, u64, Goal) {
    let collapse = |start: bool| {
        let p = if start {
            anchor.min(head)
        } else {
            anchor.max(head)
        };
        (p, p, None)
    };
    let put = |h: u64| (if extend { anchor } else { h }, h, None);
    match op {
        Nav::CharLeft | Nav::WordLeft if !extend && anchor != head => collapse(true),
        Nav::CharRight | Nav::WordRight if !extend && anchor != head => collapse(false),
        Nav::CharLeft => put(prev_pos(doc, head)),
        Nav::CharRight => put(next_pos(doc, head)),
        Nav::WordLeft => put(prev_word(doc, head)),
        Nav::WordRight => put(next_word(doc, head)),
        Nav::Home(smart) => put(home_of(doc, head, smart)),
        Nav::End => put(line_of(doc, head).map_or(head, |(_, r)| r.end)),
        Nav::DocStart => put(0),
        Nav::DocEnd => put(doc.byte_len()),
        Nav::Vertical(dy) => {
            let Some((line, r)) = line_of(doc, head) else {
                return (anchor, head, goal);
            };
            let x = match goal {
                Some((h, x)) if h == head => x,
                _ => column(doc, head, true).unwrap_or(1),
            };
            let last = last_line(doc).unwrap_or(line);
            let target = (line as i64 + dy).clamp(0, last as i64) as u64;
            let new = if target == line {
                // At the first / last line: its start / end.
                if dy < 0 {
                    r.start.min(head)
                } else {
                    r.end.max(head)
                }
            } else {
                offset_at(doc, target, x as i64, true).unwrap_or(head)
            };
            (if extend { anchor } else { new }, new, Some((new, x)))
        }
    }
}

/// Applies `op` `n` times to the selection of document `id`.
fn move_sel(host: &mut dyn Host, s: &mut Session, id: u64, op: Nav, extend: bool, n: i64) {
    let (doc, ed) = host.tab_ref(id).unwrap();
    let (mut a, mut h) = sel_of(ed);
    let mut goal = match s.goal {
        Some((d, gh, x)) if d == id => Some((gh, x)),
        _ => None,
    };
    for _ in 0..n.max(1) {
        (a, h, goal) = nav(doc, a, h, op, extend, goal);
    }
    s.goal = goal.map(|(gh, x)| (id, gh, x));
    set_sel(host, id, a, h);
}

/// Smart Home of the editor: first non-blank, then column 1.
fn home_of(doc: &Document, head: u64, smart: bool) -> u64 {
    let Some((_, r)) = line_of(doc, head) else {
        return head;
    };
    if !smart {
        return r.start;
    }
    let fnb = first_non_blank(doc, &r);
    if head == fnb {
        r.start
    } else {
        fnb
    }
}

fn sel_text(doc: &Document, ed: &Editor) -> Result<String, String> {
    let r = ed.selection();
    if r.end - r.start > TEXT_MAX {
        return Err(format!(
            "selection.Text: la selección tiene {} MB; el máximo es {} MB",
            (r.end - r.start) >> 20,
            TEXT_MAX >> 20
        ));
    }
    Ok(doc.text(r).into_owned())
}

fn selection(host: &mut dyn Host, s: &mut Session, id: u64, name: &str, a: &[Value]) -> Dispatch {
    if let Err(d) = ready(host.tab_ref(id).unwrap().0) {
        return d;
    }
    let extend = boolean(a, 0);
    let count = int(a, 1, 1);
    let nul = || reply(Value::Null);
    match name {
        "getText" => {
            let (doc, ed) = host.tab_ref(id).unwrap();
            match sel_text(doc, ed) {
                Ok(t) => reply(json!(t)),
                Err(e) => fail(e),
            }
        }
        "setText" => {
            let text = string(a, 0).unwrap_or_default();
            let r = host.tab_ref(id).unwrap().1.selection();
            match edit(host, s, id, r, &text) {
                Ok(_) => nul(),
                Err(e) => fail(e),
            }
        }
        "IsEmpty" => reply(json!(host.tab_ref(id).unwrap().1.selection().is_empty())),
        "Mode" => reply(json!(0)),
        "setMode" => {
            if int(a, 0, 0) & 0xff == 0 {
                nul()
            } else {
                fail("selection.Mode: solo se admite eeModeStream")
            }
        }
        "Count" => reply(json!(host.tab_ref(id).unwrap().1.selection_count())),
        "Sum" => {
            let (doc, ed) = host.tab_ref(id).unwrap();
            let text = match sel_text(doc, ed) {
                Ok(t) => t,
                Err(e) => return fail(e),
            };
            let sum: f64 = text
                .split(|c: char| c.is_whitespace() || c == ';' || c == '\t')
                .filter_map(|t| t.trim().replace(',', ".").parse::<f64>().ok())
                .sum();
            reply(json!(sum))
        }
        "GetActivePointX" | "GetActivePointY" | "GetAnchorPointX" | "GetAnchorPointY"
        | "GetTopPointX" | "GetTopPointY" | "GetBottomPointX" | "GetBottomPointY" => {
            let (doc, ed) = host.tab_ref(id).unwrap();
            let (anchor, head) = sel_of(ed);
            let off = match &name[3..name.len() - 6] {
                "Active" => head,
                "Anchor" => anchor,
                "Top" => anchor.min(head),
                _ => anchor.max(head),
            };
            let kind = int(a, 0, 2);
            let v = if name.ends_with('Y') {
                doc.line_of_offset(off).map(|l| l as i64 + 1)
            } else {
                column(doc, off, kind == POS_VIEW).map(i64::from)
            };
            match v {
                Some(v) => reply(json!(v)),
                None => Dispatch::Wait,
            }
        }
        "SetActivePoint" | "SetAnchorPoint" => {
            let (doc, ed) = host.tab_ref(id).unwrap();
            let Some(off) = point(doc, int(a, 0, 2), int(a, 1, 1), int(a, 2, 1)) else {
                return Dispatch::Wait;
            };
            let (anchor, _) = sel_of(ed);
            if name == "SetAnchorPoint" {
                let (_, head) = sel_of(ed);
                set_sel(host, id, off, head);
            } else if boolean(a, 3) {
                set_sel(host, id, anchor, off);
            } else {
                set_sel(host, id, off, off);
            }
            nul()
        }
        "GetActivePos" | "GetAnchorPos" => {
            let (doc, ed) = host.tab_ref(id).unwrap();
            let (anchor, head) = sel_of(ed);
            let off = if name == "GetActivePos" { head } else { anchor };
            reply(json!(count_chars(doc, 0..off)))
        }
        "SetActivePos" | "SetAnchorPos" => {
            let (doc, ed) = host.tab_ref(id).unwrap();
            let off = offset_of_char(doc, int(a, 0, 0));
            let (anchor, head) = sel_of(ed);
            match (name, boolean(a, 1)) {
                ("SetAnchorPos", _) => set_sel(host, id, off, head),
                (_, true) => set_sel(host, id, anchor, off),
                _ => set_sel(host, id, off, off),
            }
            nul()
        }
        "CharLeft" | "CharRight" | "WordLeft" | "WordRight" | "LineUp" | "LineDown" | "PageUp"
        | "PageDown" => {
            let page = host.page_rows(id).max(2) as i64 - 1;
            let op = match name {
                "CharLeft" => Nav::CharLeft,
                "CharRight" => Nav::CharRight,
                "WordLeft" => Nav::WordLeft,
                "WordRight" => Nav::WordRight,
                "LineUp" => Nav::Vertical(-1),
                "LineDown" => Nav::Vertical(1),
                "PageUp" => Nav::Vertical(-page),
                _ => Nav::Vertical(page),
            };
            move_sel(host, s, id, op, extend, count);
            nul()
        }
        "StartOfLine" | "EndOfLine" | "StartOfDocument" | "EndOfDocument" => {
            let op = match name {
                "StartOfLine" => Nav::Home(int(a, 1, 0) & LINE_HOME_TEXT != 0),
                "EndOfLine" => Nav::End,
                "StartOfDocument" => Nav::DocStart,
                _ => Nav::DocEnd,
            };
            move_sel(host, s, id, op, extend, 1);
            nul()
        }
        "SelectAll" => {
            let len = host.tab_ref(id).unwrap().0.byte_len();
            set_sel(host, id, 0, len);
            nul()
        }
        "SelectLine" => {
            let (doc, ed) = host.tab_ref(id).unwrap();
            let head = ed.caret();
            let Some((l, r)) = line_of(doc, head) else {
                return Dispatch::Wait;
            };
            let end = doc.offset_of_line(l + 1).unwrap_or(r.end);
            set_sel(host, id, r.start, end);
            nul()
        }
        "SelectWord" => {
            let (doc, ed) = host.tab_ref(id).unwrap();
            let w = word_at(doc, ed.caret());
            set_sel(host, id, w.start, w.end);
            nul()
        }
        "Collapse" => {
            let head = host.tab_ref(id).unwrap().1.caret();
            set_sel(host, id, head, head);
            nul()
        }
        "Delete" | "DeleteLeft" => {
            for _ in 0..count.max(1) {
                let (doc, ed) = host.tab_ref(id).unwrap();
                let r = ed.selection();
                let r = if !r.is_empty() {
                    r
                } else if name == "Delete" {
                    r.start..next_pos(doc, r.start)
                } else {
                    prev_pos(doc, r.start)..r.start
                };
                if r.is_empty() {
                    break;
                }
                if let Err(e) = edit(host, s, id, r, "") {
                    return fail(e);
                }
            }
            nul()
        }
        "NewLine" => {
            for _ in 0..count.max(1) {
                let (doc, ed) = host.tab_ref(id).unwrap();
                let r = ed.selection();
                let indent = line_of(doc, r.start)
                    .map(|(_, lr)| {
                        let mut i = indentation(doc, &lr);
                        i.truncate((r.start - lr.start) as usize);
                        i
                    })
                    .unwrap_or_default();
                let text = format!("{}{indent}", doc.newline());
                if let Err(e) = edit(host, s, id, r, &text) {
                    return fail(e);
                }
            }
            nul()
        }
        "Copy" | "Cut" => {
            let (doc, ed) = host.tab_ref(id).unwrap();
            let text = match sel_text(doc, ed) {
                Ok(t) => t,
                Err(e) => return fail(e),
            };
            if text.is_empty() {
                return nul();
            }
            host.clipboard_set(&text);
            if name == "Cut" {
                let r = host.tab_ref(id).unwrap().1.selection();
                if let Err(e) = edit(host, s, id, r, "") {
                    return fail(e);
                }
            }
            nul()
        }
        "Paste" => {
            let text = host.clipboard_get().unwrap_or_default();
            let (doc, ed) = host.tab_ref(id).unwrap();
            let text = normalize_newlines(&text, doc.newline());
            let r = ed.selection();
            match edit(host, s, id, r, &text) {
                Ok(_) => nul(),
                Err(e) => fail(e),
            }
        }
        "Tabify" | "Untabify" | "Indent" | "UnIndent" | "Duplicate" => {
            let cmd = match name {
                "Tabify" => "convert.tabify",
                "Untabify" => "convert.untabify",
                "Indent" => "edit.indent",
                "UnIndent" => "edit.outdent",
                _ => "edit.duplicate_selection",
            };
            let times = if name.ends_with("dent") {
                count.max(1)
            } else {
                1
            };
            if host.active_id() != id {
                host.activate(id);
            }
            if let Some((doc, _)) = host.tab(id) {
                s.touch(id, doc);
            }
            for _ in 0..times {
                if let Err(e) = host.run_command(cmd) {
                    return fail(format!("selection.{name}: {e}"));
                }
            }
            host.edited(id);
            nul()
        }
        "Find" => find(host, s, id, a),
        "FindRepeat" => match s.last_find.clone() {
            Some((q, f)) => {
                let f = (f & !F_NEXT) | (flags(a, 0) & F_NEXT);
                find(host, s, id, &[json!(q), json!(f)])
            }
            None => reply(json!(0)),
        },
        "Replace" => replace(host, s, id, a),
        _ => fail(format!("selection.{name} no está disponible en My Edit")),
    }
}

fn find(host: &mut dyn Host, s: &mut Session, id: u64, a: &[Value]) -> Dispatch {
    let query = string(a, 0).unwrap_or_default();
    let f = flags(a, 1);
    if f & F_EXTRACT != 0 {
        return fail("selection.Find: eeFindExtract no está disponible en My Edit");
    }
    let m = match matcher(&query, f) {
        Ok(m) => m,
        Err(e) => return fail(e),
    };
    s.last_find = Some((query, f));
    let (doc, ed) = host.tab_ref(id).unwrap();
    let sel = ed.selection();
    let len = doc.byte_len();
    let scope = if f & F_SEL_ONLY != 0 {
        sel.clone()
    } else {
        0..len
    };
    if f & (F_COUNT | F_SELECT_ALL | F_BOOKMARK) != 0 {
        let all = matches_in(doc, &m, scope, MAX_MATCHES);
        let n = all.len();
        if f & F_SELECT_ALL != 0 && n > 0 {
            let list: Vec<Range<u64>> = all.into_iter().collect();
            let (doc, ed) = host.tab(id).unwrap();
            ed.set_selection_ranges(doc, &list, 0);
        }
        return reply(json!(n));
    }
    let hit = if f & F_NEXT != 0 {
        let from = if f & F_SEL_ONLY != 0 {
            sel.start
        } else {
            sel.end
        };
        let mut h = doc.find_next(&m, from);
        // An empty match at the caret (`^`, `$`...) would be found forever.
        if h.as_ref()
            .is_some_and(|h| h.is_empty() && h.start == from && sel.is_empty())
        {
            let nf = next_pos(doc, from);
            h = if nf > from {
                doc.find_next(&m, nf)
            } else {
                None
            };
        }
        if h.is_none() && f & F_AROUND != 0 && f & F_SEL_ONLY == 0 {
            h = doc.find_next(&m, 0).filter(|h| h.start < from);
        }
        h
    } else {
        let before = sel.start;
        let mut h = if before == 0 {
            None
        } else {
            doc.find_prev(&m, before)
        };
        if h.is_none() && f & F_AROUND != 0 && f & F_SEL_ONLY == 0 {
            h = doc.find_prev(&m, len + 1).filter(|h| h.start >= before);
        }
        h
    };
    let hit = hit.filter(|h| f & F_SEL_ONLY == 0 || (h.start >= sel.start && h.end <= sel.end));
    match hit {
        Some(h) => {
            set_sel(host, id, h.start, h.end);
            reply(json!(1))
        }
        None => reply(json!(0)),
    }
}

fn replace(host: &mut dyn Host, s: &mut Session, id: u64, a: &[Value]) -> Dispatch {
    let query = string(a, 0).unwrap_or_default();
    let repl = string(a, 1).unwrap_or_default();
    let f = flags(a, 2);
    let m = match matcher(&query, f) {
        Ok(m) => m,
        Err(e) => return fail(e),
    };
    let regex = f & F_REGEX != 0;
    let repl = if regex {
        regex_replacement(&repl)
    } else if f & F_ESC != 0 {
        unescape(&repl)
    } else {
        repl
    };
    s.last_find = Some((query, f));
    if f & F_REPLACE_ALL != 0 {
        if let Err(e) = check_lock(host, id) {
            return fail(e);
        }
        let (doc, ed) = host.tab(id).unwrap();
        if f & F_SEL_ONLY != 0 {
            let r = ed.selection();
            if r.end - r.start > TEXT_MAX {
                return fail("selection.Replace: la selección es demasiado grande");
            }
            let text = doc.text(r.clone()).into_owned();
            let mut tiny = Document::from_text(&text);
            let n = if regex {
                tiny.replace_all(&m, &repl)
            } else {
                let hits = matches_in(&tiny, &m, 0..tiny.byte_len(), usize::MAX);
                tiny.replace_ranges(&hits, &repl).map(|_| hits.len() as u64)
            };
            let n = match n {
                Ok(n) => n,
                Err(e) => return fail(edit_error_text(e)),
            };
            if n > 0 {
                let new = tiny.text(0..tiny.byte_len()).into_owned();
                if let Err(e) = edit(host, s, id, r.clone(), &new) {
                    return fail(e);
                }
                set_sel(host, id, r.start, r.start + new.len() as u64);
            }
            return reply(json!(n));
        }
        s.touch(id, doc);
        let res = if regex {
            doc.replace_all(&m, &repl)
        } else {
            let hits = matches_in(doc, &m, 0..doc.byte_len(), usize::MAX);
            doc.replace_ranges(&hits, &repl).map(|_| hits.len() as u64)
        };
        return match res {
            Ok(n) => {
                let len = doc.byte_len();
                let c = ed.caret().min(len);
                let mut c2 = c;
                while c2 > 0 && !doc.is_char_boundary(c2) {
                    c2 -= 1;
                }
                ed.set_selection_ranges(doc, &[c2..c2], 0);
                host.edited(id);
                reply(json!(n))
            }
            Err(e) => fail(edit_error_text(e)),
        };
    }
    // One replacement: the selection if it is a match, else the next one.
    let (doc, ed) = host.tab_ref(id).unwrap();
    let sel = ed.selection();
    let target = if !sel.is_empty() && sel.end - sel.start <= 1 << 20 {
        let t = doc.text(sel.clone()).into_owned();
        crate::find::replacement_for(&m, &t, &repl, regex).map(|r| (sel.clone(), r))
    } else {
        None
    };
    let target = match target {
        Some(t) => Some(t),
        None => {
            let from = sel.end;
            let mut h = doc.find_next(&m, from);
            if h.is_none() && f & F_AROUND != 0 {
                h = doc.find_next(&m, 0).filter(|h| h.start < from);
            }
            h.and_then(|h| {
                let t = doc.text(h.clone()).into_owned();
                crate::find::replacement_for(&m, &t, &repl, regex)
                    .or_else(|| (!regex).then(|| repl.clone()))
                    .map(|r| (h, r))
            })
        }
    };
    match target {
        Some((r, text)) => match edit(host, s, id, r, &text) {
            Ok(_) => reply(json!(1)),
            Err(e) => fail(e),
        },
        None => reply(json!(0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_syntax_is_converted() {
        assert_eq!(regex_replacement(r"\1-\2"), "${1}-${2}");
        assert_eq!(regex_replacement(r"a\nb\t"), "a\nb\t");
        assert_eq!(regex_replacement("$1 cuesta 5 $"), "$1 cuesta 5 $$");
        assert_eq!(regex_replacement("[$&]"), "[${0}]");
        assert_eq!(regex_replacement("$$5"), "$$5");
        assert_eq!(unescape(r"a\nb\\c\t"), "a\nb\\c\t");
    }

    #[test]
    fn codepages_round_trip() {
        for cp in [65001, 65537, 65538, 1252, 1251, 932, 936, 28605] {
            let e = encoding_of(cp).unwrap();
            assert_eq!(codepage_of(e), cp, "{cp}");
        }
        assert!(encoding_of(12345).is_none());
    }

    #[test]
    fn columns_are_logical_or_view() {
        let doc = Document::from_text("\tab日c\nxyz");
        // Offset 4 is 日 (after tab, a, b).
        assert_eq!(column(&doc, 3, false), Some(4));
        assert_eq!(column(&doc, 3, true), Some(7));
        assert_eq!(column(&doc, 6, true), Some(9));
        assert_eq!(offset_at(&doc, 0, 4, false), Some(3));
        assert_eq!(offset_at(&doc, 0, 7, true), Some(3));
        assert_eq!(offset_at(&doc, 0, 99, false), Some(7));
        assert_eq!(offset_at(&doc, 1, 2, false), Some(9));
    }

    #[test]
    fn files_patterns_are_split() {
        let (d, p) = split_pattern("C:/datos/*.txt");
        assert_eq!(d, PathBuf::from("C:/datos"));
        assert_eq!(p, "*.txt");
        assert_eq!(split_pattern("C:/datos").1, "");
    }
}
