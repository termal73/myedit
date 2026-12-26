//! The editor-side semantics of the `EE_*` messages, free of pointers and
//! Win32: positions in (logical line, UTF-16 column), line text, selection
//! text, regular expressions over UTF-16 buffers and document search.
//! `win::dispatch` decodes the plug-in's arguments and calls these.

use std::ops::Range;

use fancy_regex::{Regex, RegexBuilder};
use myedit_core::{Document, SearchQuery};

use crate::editor::{DocId, EditorHost};
use crate::sdk::*;
use crate::text16::{byte_of_utf16_col, to_utf16, utf16_len};

/// Longest line or selection handed to a plug-in in one call (bytes).
pub const MAX_TEXT_BYTES: u64 = 256 << 20;

/// Lines of `doc` as `EE_GET_LINES` reports them: at least 1, and while
/// the background index runs only the lines already known.
pub fn line_count(doc: &Document) -> u64 {
    doc.line_count().known.max(1)
}

/// `(line, UTF-16 column)` of byte offset `off`.
pub fn pos_of_offset(doc: &Document, off: u64) -> (u64, u64) {
    let off = off.min(doc.byte_len());
    let Some(line) = doc.line_of_offset(off) else {
        return (0, 0);
    };
    let start = doc.offset_of_line(line).unwrap_or(0).min(off);
    let len = (off - start).min(MAX_TEXT_BYTES);
    (line, utf16_len(&doc.bytes(off - len..off)))
}

/// Byte offset of `(line, UTF-16 column)`, clamped to the line (columns
/// past its end land at its end, lines past the end at the document end).
pub fn offset_of_pos(doc: &Document, line: u64, col: u64) -> u64 {
    let Some(r) = doc.line_range(line) else {
        return doc.byte_len();
    };
    let end = r.end.min(r.start + MAX_TEXT_BYTES);
    r.start + byte_of_utf16_col(&doc.bytes(r.start..end), col) as u64
}

/// `GET_LINE_INFO.byteCrLf` values.
pub const CRLF_CR_AND_LF: u8 = 0;
pub const CRLF_CR_ONLY: u8 = 1;
pub const CRLF_LF_ONLY: u8 = 2;
pub const CRLF_END_OF_FILE: u8 = 8;

/// Line `n` in UTF-16 (optionally with its newline) and its newline kind.
pub fn line_text16(doc: &Document, n: u64, with_newline: bool) -> Option<(Vec<u16>, u8)> {
    let r = doc.line_range(n)?;
    let end = r.end.min(r.start + MAX_TEXT_BYTES);
    let len = doc.byte_len();
    let nl = doc.bytes(r.end..(r.end + 2).min(len));
    let (kind, nl_len) = match nl.as_ref() {
        [b'\r', b'\n', ..] => (CRLF_CR_AND_LF, 2),
        [b'\r', ..] => (CRLF_CR_ONLY, 1),
        [b'\n', ..] => (CRLF_LF_ONLY, 1),
        _ => (CRLF_END_OF_FILE, 0),
    };
    let mut text = to_utf16(&doc.bytes(r.start..end));
    if with_newline {
        text.extend(to_utf16(&nl[..nl_len]));
    }
    Some((text, kind))
}

/// Selection `(start, end)` byte range of a document.
pub fn selection_range(host: &dyn EditorHost, id: DocId) -> Option<Range<u64>> {
    let (a, c) = host.selection(id)?;
    Some(a.min(c)..a.max(c))
}

/// UTF-16 text of the selection (`None` when larger than the cap).
pub fn selection_text16(host: &dyn EditorHost, id: DocId) -> Option<Vec<u16>> {
    let r = selection_range(host, id)?;
    if r.end - r.start > MAX_TEXT_BYTES {
        return None;
    }
    Some(to_utf16(&host.document(id)?.bytes(r)))
}

/// `EE_GET_SEL_TYPE`.
pub fn sel_type(host: &dyn EditorHost, id: DocId, need_always: bool) -> u32 {
    let selected = selection_range(host, id).is_some_and(|r| r.start != r.end);
    match (selected, need_always) {
        (true, true) => SEL_TYPE_CHAR | SEL_TYPE_SELECTED,
        (true, false) => SEL_TYPE_CHAR,
        (false, true) => SEL_TYPE_CHAR,
        (false, false) => SEL_TYPE_NONE,
    }
}

/// Character width as `EE_IS_CHAR_HALF_OR_FULL` reports it: 1 halfwidth,
/// 2 fullwidth, 0 for characters that do not advance.
pub fn char_width(c: char) -> u32 {
    match unicode_width::UnicodeWidthChar::width(c) {
        Some(0) => 0,
        Some(1) => 1,
        Some(_) => 2,
        None => 0,
    }
}

/// Width of a UTF-16 unit; surrogates count as fullwidth (per the SDK).
pub fn unit_width(u: u16) -> u32 {
    if (0xD800..0xE000).contains(&u) {
        return 2;
    }
    char::from_u32(u32::from(u)).map_or(1, char_width)
}

/// Total width of a UTF-16 string.
pub fn str_width(units: &[u16]) -> u32 {
    char::decode_utf16(units.iter().copied())
        .map(|c| c.map_or(2, char_width))
        .sum()
}

// ----------------------------------------------------------------------
// Regular expressions over caller UTF-16 buffers (EE_MATCH_REGEX,
// EE_FIND_REGEX).
// ----------------------------------------------------------------------

/// A UTF-16 buffer decoded to UTF-8 with the unit offset of every char.
pub struct Text16 {
    pub text: String,
    /// `(byte, unit)` of each char start, plus the end.
    marks: Vec<(usize, usize)>,
}

impl Text16 {
    pub fn new(units: &[u16]) -> Text16 {
        let mut text = String::with_capacity(units.len());
        let mut marks = Vec::with_capacity(units.len() + 1);
        let mut unit = 0;
        for c in char::decode_utf16(units.iter().copied()) {
            marks.push((text.len(), unit));
            let (c, w) = match c {
                Ok(c) => (c, c.len_utf16()),
                Err(_) => (char::REPLACEMENT_CHARACTER, 1),
            };
            unit += w;
            text.push(c);
        }
        marks.push((text.len(), unit));
        Text16 { text, marks }
    }

    /// UTF-16 unit of a byte offset (a char boundary of `text`).
    pub fn unit_of(&self, byte: usize) -> usize {
        match self.marks.binary_search_by_key(&byte, |m| m.0) {
            Ok(i) => self.marks[i].1,
            Err(i) => self.marks[i.saturating_sub(1)].1,
        }
    }

    /// Byte offset of a UTF-16 unit (snapped back to a char start).
    pub fn byte_of(&self, unit: usize) -> usize {
        match self.marks.binary_search_by_key(&unit, |m| m.1) {
            Ok(i) => self.marks[i].0,
            Err(i) => self.marks[i.saturating_sub(1)].0,
        }
    }
}

/// EmEditor regex flags that matter here (`FLAG_FIND_CASE`,
/// `FLAG_FIND_ONLY_WORD`); the engine-selection bits are ignored.
pub fn compile_regex(pattern: &str, flags: u64) -> Result<Regex, String> {
    let case = flags & u64::from(FLAG_FIND_CASE) != 0;
    let pattern = if flags & u64::from(FLAG_FIND_ONLY_WORD) != 0 {
        format!(r"\b(?:{pattern})\b")
    } else {
        pattern.to_owned()
    };
    RegexBuilder::new(&pattern)
        .case_insensitive(!case)
        .build()
        .map_err(|e| e.to_string())
}

/// One regex match in UTF-16 units: whole match plus capture groups.
#[derive(Debug, PartialEq, Eq)]
pub struct Match16 {
    pub start: usize,
    pub end: usize,
    pub groups: Vec<Option<(usize, usize)>>,
    /// Replacement text (when one was requested).
    pub replaced: Option<Vec<u16>>,
}

/// Converts an EmEditor/Boost replacement (`\1`, `$1`, `\n`, `\t`, `\\`)
/// to the `$`-syntax of the Rust regex crates.
pub fn convert_replacement(r: &str) -> String {
    let mut out = String::with_capacity(r.len());
    let mut it = r.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some(d) if d.is_ascii_digit() => {
                    out.push_str("${");
                    out.push(d);
                    out.push('}');
                }
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('$') => out.push_str("$$"),
                Some(o) => out.push(o),
                None => out.push('\\'),
            },
            '$' => match it.peek() {
                Some(d) if d.is_ascii_digit() => {
                    let d = *d;
                    it.next();
                    out.push_str("${");
                    out.push(d);
                    out.push('}');
                }
                Some('&') => {
                    it.next();
                    out.push_str("${0}");
                }
                _ => out.push_str("$$"),
            },
            c => out.push(c),
        }
    }
    out
}

/// Searches `text` from UTF-16 unit `start_at` (`EE_FIND_REGEX`), or only
/// tests for a match (`EE_MATCH_REGEX` with `start_at == 0`).
pub fn find16(
    re: &Regex,
    text: &Text16,
    start_at: usize,
    replace: Option<&str>,
) -> Result<Option<Match16>, String> {
    let from = text.byte_of(start_at);
    let caps = re
        .captures_from_pos(&text.text, from)
        .map_err(|e| e.to_string())?;
    let Some(caps) = caps else {
        return Ok(None);
    };
    let whole = caps.get(0).ok_or("sin coincidencia")?;
    let groups = (0..caps.len())
        .map(|i| {
            caps.get(i)
                .map(|m| (text.unit_of(m.start()), text.unit_of(m.end())))
        })
        .collect();
    let replaced = replace.map(|r| {
        let mut out = String::new();
        caps.expand(&convert_replacement(r), &mut out);
        out.encode_utf16().collect()
    });
    Ok(Some(Match16 {
        start: text.unit_of(whole.start()),
        end: text.unit_of(whole.end()),
        groups,
        replaced,
    }))
}

// ----------------------------------------------------------------------
// Document search (EE_FINDW / EE_REPLACEW)
// ----------------------------------------------------------------------

/// The query of an `EE_FINDW` / `EE_REPLACEW` call.
pub fn find_query(pattern: &str, flags: u32) -> SearchQuery {
    let mut q = if flags & FLAG_FIND_REG_EXP != 0 {
        SearchQuery::regex(pattern)
    } else if flags & FLAG_FIND_ESCAPE != 0 {
        SearchQuery::plain(unescape(pattern))
    } else {
        SearchQuery::plain(pattern)
    };
    if flags & FLAG_FIND_CASE == 0 {
        q = q.case_insensitive();
    }
    if flags & FLAG_FIND_ONLY_WORD != 0 {
        q = q.whole_word();
    }
    q
}

/// `FLAG_FIND_ESCAPE` sequences of plain searches.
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
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('0') => out.push('\0'),
            Some(o) => out.push(o),
            None => out.push('\\'),
        }
    }
    out
}

/// `EE_FINDW` on document `id`: from the caret forwards (`FLAG_FIND_NEXT`)
/// or backwards, wrapping with `FLAG_FIND_AROUND`; selects the match.
/// With the counting flags returns the number of matches in the document.
pub fn find_in_doc(host: &mut dyn EditorHost, id: DocId, pattern: &str, flags: u32) -> i64 {
    if pattern.is_empty() {
        return 0;
    }
    let Ok(m) = find_query(pattern, flags).compile() else {
        return -1;
    };
    let counting = flags
        & (FLAG_FIND_COUNT | FLAG_FIND_SELECT_ALL | FLAG_FIND_BOOKMARK | FLAG_FIND_EXTRACT)
        != 0;
    let Some(sel) = selection_range(host, id) else {
        return 0;
    };
    let Some(doc) = host.document(id) else {
        return 0;
    };
    if counting {
        let mut n = 0i64;
        let mut at = 0;
        while let Some(r) = doc.find_next(&m, at) {
            n += 1;
            at = if r.end > r.start { r.end } else { r.end + 1 };
            if at > doc.byte_len() {
                break;
            }
        }
        return n;
    }
    let forward = flags & FLAG_FIND_NEXT != 0;
    let around = flags & FLAG_FIND_AROUND != 0;
    let hit = if forward {
        doc.find_next(&m, sel.end)
            .or_else(|| around.then(|| doc.find_next(&m, 0)).flatten())
    } else {
        doc.find_prev(&m, sel.start)
            .or_else(|| around.then(|| doc.find_prev(&m, doc.byte_len())).flatten())
    };
    match hit {
        Some(r) => {
            host.set_selection(id, r.start, r.end);
            1
        }
        None => 0,
    }
}

/// Text of the file at `path` for `EE_INSERT_FILEW`: at most `max` bytes
/// read straight from disk (no document load to wait for), decoded from a
/// BOM (UTF-8, UTF-16 LE/BE), as UTF-8 when valid (a character cut by the
/// cap is dropped) or else with `ansi` (the system code page).
pub fn read_text_file(
    path: &std::path::Path,
    max: u64,
    ansi: &dyn Fn(&[u8]) -> String,
) -> std::io::Result<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(max)
        .read_to_end(&mut bytes)?;
    if let Some((enc, bom)) = myedit_core::encoding_rs::Encoding::for_bom(&bytes) {
        let (text, _) = enc.decode_without_bom_handling(&bytes[bom..]);
        return Ok(text.into_owned());
    }
    match std::str::from_utf8(&bytes) {
        Ok(s) => Ok(s.to_owned()),
        // Only a truncated last character: UTF-8 cut by the cap.
        Err(e) if e.error_len().is_none() && bytes.len() as u64 == max => {
            Ok(String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into_owned())
        }
        Err(_) => Ok(ansi(&bytes)),
    }
}

/// Most edits of one narrowed "replace all" (`EE_REPLACEW`).
const MAX_SCOPED_EDITS: usize = 1_000_000;
/// Window of [`scan_scope`]: bytes read per step.
const SCOPE_WINDOW: u64 = 4 << 20;
/// Extra bytes past a window so a match starting in it is whole.
const SCOPE_OVERLAP: u64 = 1 << 20;
/// Look-behind context read before a window.
const SCOPE_CONTEXT: u64 = 64;

/// Calls `f` with every match of `m` starting at or after `from` that lies
/// inside `scope`, in order, until it returns false. Reads only `scope`
/// (plus a little context before it), in bounded windows. Same algorithm
/// as the app's `find::scan_scope`.
pub fn scan_scope(
    doc: &Document,
    m: &myedit_core::Matcher,
    from: u64,
    scope: Range<u64>,
    mut f: impl FnMut(Range<u64>) -> bool,
) {
    let scope = scope.start..scope.end.min(doc.byte_len());
    let mut cs = from.max(scope.start);
    if cs > scope.end {
        return;
    }
    loop {
        let we = cs.saturating_add(SCOPE_WINDOW).min(scope.end);
        let he = we.saturating_add(SCOPE_OVERLAP).min(scope.end);
        let last = he == scope.end;
        let hs = cs.saturating_sub(SCOPE_CONTEXT);
        let hay = doc.bytes(hs..he);
        let mut at = (cs - hs) as usize;
        let mut next = we;
        while at <= hay.len() {
            let Some((s, e)) = m.find_in(&hay, at) else {
                break;
            };
            let r = hs + s as u64..hs + e as u64;
            if r.start >= we && !last {
                break;
            }
            if !f(r.clone()) {
                return;
            }
            next = next.max(r.end);
            at = if e == s { e + 1 } else { e };
        }
        if last || next >= scope.end {
            return;
        }
        cs = next;
    }
}

/// First match at or after `from` inside `scope` ([`scan_scope`]).
pub fn find_next_in(
    doc: &Document,
    m: &myedit_core::Matcher,
    from: u64,
    scope: Range<u64>,
) -> Option<Range<u64>> {
    let mut hit = None;
    scan_scope(doc, m, from, scope, |r| {
        hit = Some(r);
        false
    });
    hit
}

/// `EE_REPLACEW`: replace all (one undo step), or replace the selection
/// when it is a match and select the next one.
pub fn replace_in_doc(
    host: &mut dyn EditorHost,
    id: DocId,
    pattern: &str,
    replacement: &str,
    flags: u32,
) -> i64 {
    if pattern.is_empty() || host.read_only(id) {
        return 0;
    }
    let query = find_query(pattern, flags);
    let Ok(m) = query.compile() else {
        return -1;
    };
    let regex = flags & FLAG_FIND_REG_EXP != 0;
    let repl = if regex {
        convert_replacement(replacement)
    } else {
        replacement.to_owned()
    };
    let allowed = host.editable_range(id);
    if flags & FLAG_REPLACE_ALL != 0 {
        let re = if regex {
            match regex::Regex::new(&query_pattern_for_replace(&query)) {
                Ok(re) => Some(re),
                Err(_) => return -1,
            }
        } else {
            None
        };
        let Some(doc) = host.document_mut(id) else {
            return 0;
        };
        let Some(scope) = allowed else {
            return match doc.replace_all(&m, &repl) {
                Ok(n) => n as i64,
                Err(_) => -1,
            };
        };
        // Narrowed: only the matches inside, read in bounded windows.
        let mut edits: Vec<(Range<u64>, String)> = Vec::new();
        scan_scope(doc, &m, scope.start, scope, |r| {
            let text = match &re {
                Some(re) => re.replace(&doc.text(r.clone()), repl.as_str()).into_owned(),
                None => repl.clone(),
            };
            edits.push((r, text));
            edits.len() < MAX_SCOPED_EDITS
        });
        if edits.is_empty() {
            return 0;
        }
        return match doc.apply_edits(&edits) {
            Ok(()) => edits.len() as i64,
            Err(_) => -1,
        };
    }
    let Some(sel) = selection_range(host, id) else {
        return 0;
    };
    let outside = |r: &Range<u64>| {
        allowed
            .as_ref()
            .is_some_and(|a| r.start < a.start || r.end > a.end)
    };
    let Some(doc) = host.document_mut(id) else {
        return 0;
    };
    let is_match = sel.start != sel.end && doc.find_next(&m, sel.start) == Some(sel.clone());
    if is_match && outside(&sel) {
        return 0;
    }
    let mut caret = sel.end;
    if is_match {
        let text = if regex {
            let sel_text = doc.text(sel.clone()).into_owned();
            match regex::Regex::new(&query_pattern_for_replace(&query)) {
                Ok(re) => re.replace(&sel_text, repl.as_str()).into_owned(),
                Err(_) => repl.clone(),
            }
        } else {
            repl.clone()
        };
        if doc.replace(sel.clone(), &text).is_err() {
            return 0;
        }
        caret = sel.start + text.len() as u64;
    }
    let next = match &allowed {
        Some(a) => find_next_in(doc, &m, caret, a.clone()),
        None => doc.find_next(&m, caret),
    };
    match next {
        Some(r) => {
            host.set_selection(id, r.start, r.end);
        }
        None => {
            host.set_selection(id, caret, caret);
        }
    }
    i64::from(is_match)
}

fn query_pattern_for_replace(q: &SearchQuery) -> String {
    let mut p = q.pattern.clone();
    if q.whole_word {
        p = format!(r"\b(?:{p})\b");
    }
    if !q.case_sensitive {
        p = format!("(?i){p}");
    }
    format!("^(?:{p})$")
}

/// `EE_INSERT_STRINGW`: replaces every selection with `text` (one undo
/// step), carets after the inserted text. With `overwrite` and an empty
/// selection, as many characters as inserted are replaced (up to the end
/// of the line), like typing in overwrite mode.
pub fn insert_text(
    host: &mut dyn EditorHost,
    id: DocId,
    text: &str,
    keep_dest_eol: bool,
    overwrite: bool,
) -> bool {
    if host.read_only(id) {
        return false;
    }
    let allowed = host.editable_range(id);
    let Some((sels, primary)) = host.selections(id) else {
        return false;
    };
    let Some(doc) = host.document_mut(id) else {
        return false;
    };
    let text = if keep_dest_eol {
        let nl = doc.newline();
        text.replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', nl)
    } else {
        text.to_owned()
    };
    let mut ranges: Vec<Range<u64>> = sels
        .iter()
        .map(|&(a, c)| {
            let mut r = a.min(c)..a.max(c);
            if overwrite && r.is_empty() {
                let end = doc
                    .line_of_offset(r.start)
                    .and_then(|l| doc.line_range(l))
                    .map_or(r.start, |lr| lr.end);
                let avail = doc.text(r.start..end.min(r.start + 4096)).into_owned();
                let n: usize = avail
                    .chars()
                    .take(text.chars().count())
                    .map(char::len_utf8)
                    .sum();
                r.end = r.start + n as u64;
                if let Some(a) = &allowed {
                    // Overwriting stops at the narrowed edge.
                    r.end = r.end.min(a.end.max(r.start));
                }
            }
            r
        })
        .collect();
    // Narrowed: an edit reaching hidden text is refused as a whole.
    if let Some(a) = &allowed {
        if ranges.iter().any(|r| r.start < a.start || r.end > a.end) {
            return false;
        }
    }
    ranges.sort_by_key(|r| r.start);
    let edits: Vec<(Range<u64>, &str)> =
        ranges.iter().map(|r| (r.clone(), text.as_str())).collect();
    if doc.apply_edits(&edits).is_err() {
        return false;
    }
    // New carets: each range start shifted by the growth before it.
    let mut delta: i64 = 0;
    let mut carets = Vec::with_capacity(ranges.len());
    for r in &ranges {
        let start = (r.start as i64 + delta) as u64;
        let c = start + text.len() as u64;
        carets.push((c, c));
        delta += text.len() as i64 - (r.end - r.start) as i64;
    }
    host.set_selections(id, &carets, primary.min(carets.len().saturating_sub(1)))
}

/// Display cells of the first `col` UTF-16 units of a line (tabs to the
/// next multiple of `tab`, East Asian wide characters 2).
pub fn cells_of_col(units: &[u16], col: u64, tab: u32) -> u64 {
    let tab = u64::from(tab.max(1));
    let mut cells = 0u64;
    let mut u = 0u64;
    for c in char::decode_utf16(units.iter().copied()) {
        let c = c.unwrap_or('\u{FFFD}');
        if u >= col {
            break;
        }
        u += c.len_utf16() as u64;
        cells += if c == '\t' {
            tab - cells % tab
        } else {
            u64::from(char_width(c).max(1))
        };
    }
    cells
}

/// Inverse of [`cells_of_col`]: the UTF-16 column at `cells`, rounding to
/// the nearest character edge.
pub fn col_of_cells(units: &[u16], cells: u64, tab: u32) -> u64 {
    let tab = u64::from(tab.max(1));
    let mut at = 0u64;
    let mut u = 0u64;
    for c in char::decode_utf16(units.iter().copied()) {
        let c = c.unwrap_or('\u{FFFD}');
        let w = if c == '\t' {
            tab - at % tab
        } else {
            u64::from(char_width(c).max(1))
        };
        if cells < at + w {
            return if cells - at < w.div_ceil(2) {
                u
            } else {
                u + c.len_utf16() as u64
            };
        }
        at += w;
        u += c.len_utf16() as u64;
    }
    u
}

/// The word at (or just before) byte offset `off`, in UTF-16.
pub fn word_at(doc: &Document, off: u64) -> Option<Vec<u16>> {
    let line = doc.line_of_offset(off)?;
    let r = doc.line_range(line)?;
    let end = r.end.min(r.start + MAX_TEXT_BYTES);
    let text = doc.text(r.start..end).into_owned();
    let at = (off.min(end) - r.start) as usize;
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut s = at.min(text.len());
    while s > 0 && !text.is_char_boundary(s) {
        s -= 1;
    }
    let mut e = s;
    while let Some(c) = text[..s].chars().next_back().filter(|c| is_word(*c)) {
        s -= c.len_utf8();
    }
    while let Some(c) = text[e..].chars().next().filter(|c| is_word(*c)) {
        e += c.len_utf8();
    }
    Some(text[s..e].encode_utf16().collect())
}

/// `CODEPAGE_*` of a document encoding.
pub fn codepage_of(e: myedit_core::Encoding) -> u32 {
    match e {
        myedit_core::Encoding::Utf8 => CODEPAGE_UTF8,
        myedit_core::Encoding::Utf16Le => CODEPAGE_UTF16LE,
        myedit_core::Encoding::Utf16Be => CODEPAGE_UTF16BE,
        myedit_core::Encoding::Windows1252 => 1252,
        myedit_core::Encoding::Utf7 => 65000,
        myedit_core::Encoding::Other(enc) => match enc.name() {
            "Shift_JIS" => 932,
            "GBK" | "gb18030" => 936,
            "Big5" => 950,
            "EUC-KR" => 949,
            "windows-1250" => 1250,
            "windows-1251" => 1251,
            "windows-1253" => 1253,
            "ISO-8859-15" => 28605,
            _ => CODEPAGE_UTF8,
        },
    }
}

/// `EE_SAVE_FILEW` without `bReplace`: writes a UTF-8 copy of the document
/// to `path` without touching the document (WebPreview renders it).
pub fn save_copy(doc: &Document, path: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    for chunk in doc.chunks(0..doc.byte_len()) {
        f.write_all(chunk)?;
    }
    f.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_round_trip_with_astral_and_crlf() {
        let doc = Document::from_text("ab\r\nñ😀x\nlast");
        assert_eq!(line_count(&doc), 3);
        assert_eq!(pos_of_offset(&doc, 0), (0, 0));
        assert_eq!(pos_of_offset(&doc, 4), (1, 0));
        // "ñ" 2 bytes -> 1 unit; "😀" 4 bytes -> 2 units.
        assert_eq!(pos_of_offset(&doc, 6), (1, 1));
        assert_eq!(pos_of_offset(&doc, 10), (1, 3));
        assert_eq!(offset_of_pos(&doc, 1, 3), 10);
        assert_eq!(offset_of_pos(&doc, 1, 2), 6); // inside the pair
        assert_eq!(offset_of_pos(&doc, 1, 99), 11);
        assert_eq!(offset_of_pos(&doc, 9, 0), doc.byte_len());
        let (t, k) = line_text16(&doc, 0, true).unwrap();
        assert_eq!(String::from_utf16(&t).unwrap(), "ab\r\n");
        assert_eq!(k, CRLF_CR_AND_LF);
        let (t, k) = line_text16(&doc, 1, false).unwrap();
        assert_eq!(String::from_utf16(&t).unwrap(), "ñ😀x");
        assert_eq!(k, CRLF_LF_ONLY);
        assert_eq!(line_text16(&doc, 2, true).unwrap().1, CRLF_END_OF_FILE);
    }

    #[test]
    fn regex_over_utf16_reports_unit_offsets() {
        let units: Vec<u16> = "x😀 foo42 bar".encode_utf16().collect();
        let t = Text16::new(&units);
        let re = compile_regex(r"(\w+?)(\d+)", 0).unwrap();
        let m = find16(&re, &t, 0, Some(r"\2-\1")).unwrap().unwrap();
        assert_eq!((m.start, m.end), (4, 9));
        assert_eq!(m.groups[1], Some((4, 7)));
        assert_eq!(String::from_utf16(&m.replaced.unwrap()).unwrap(), "42-foo");
        assert!(find16(&re, &t, 9, None).unwrap().is_none());
        let ci = compile_regex("FOO", 0).unwrap();
        assert!(find16(&ci, &t, 0, None).unwrap().is_some());
        let cs = compile_regex("FOO", u64::from(FLAG_FIND_CASE)).unwrap();
        assert!(find16(&cs, &t, 0, None).unwrap().is_none());
        assert!(compile_regex("(", 0).is_err());
    }

    #[test]
    fn widths() {
        assert_eq!(char_width('a'), 1);
        assert_eq!(char_width('日'), 2);
        assert_eq!(unit_width(0xD83D), 2);
        assert_eq!(str_width(&"a日".encode_utf16().collect::<Vec<_>>()), 3);
    }

    #[test]
    fn replacement_syntax() {
        assert_eq!(convert_replacement(r"\1-$2\n$$x"), "${1}-${2}\n$$$$x");
        let line: Vec<u16> = "a\tb日c".encode_utf16().collect();
        assert_eq!(cells_of_col(&line, 0, 4), 0);
        assert_eq!(cells_of_col(&line, 2, 4), 4);
        assert_eq!(cells_of_col(&line, 4, 4), 7);
        assert_eq!(col_of_cells(&line, 4, 4), 2);
        assert_eq!(col_of_cells(&line, 7, 4), 4);
        let doc = Document::from_text("hola mundo_x y");
        assert_eq!(
            String::from_utf16(&word_at(&doc, 7).unwrap()).unwrap(),
            "mundo_x"
        );
        assert_eq!(unescape(r"a\tb\\"), "a\tb\\");
    }

    /// A one-document editor narrowed to `narrow` (plug-in edit tests).
    struct Narrowed {
        doc: Document,
        sels: Vec<(u64, u64)>,
        narrow: Option<Range<u64>>,
    }

    impl EditorHost for Narrowed {
        fn doc_ids(&self) -> Vec<DocId> {
            vec![1]
        }
        fn active_doc(&self) -> DocId {
            1
        }
        fn activate_doc(&mut self, _id: DocId) -> bool {
            true
        }
        fn document(&self, _id: DocId) -> Option<&Document> {
            Some(&self.doc)
        }
        fn document_mut(&mut self, _id: DocId) -> Option<&mut Document> {
            Some(&mut self.doc)
        }
        fn selection(&self, _id: DocId) -> Option<(u64, u64)> {
            self.sels.first().copied()
        }
        fn set_selection(&mut self, _id: DocId, anchor: u64, caret: u64) -> bool {
            self.sels = vec![(anchor, caret)];
            true
        }
        fn selections(&self, _id: DocId) -> Option<(Vec<(u64, u64)>, usize)> {
            Some((self.sels.clone(), 0))
        }
        fn set_selections(&mut self, _id: DocId, list: &[(u64, u64)], _p: usize) -> bool {
            self.sels = list.to_vec();
            true
        }
        fn title(&self, _id: DocId) -> String {
            String::new()
        }
        fn read_only(&self, _id: DocId) -> bool {
            false
        }
        fn editable_range(&self, _id: DocId) -> Option<Range<u64>> {
            self.narrow.clone()
        }
        fn open_file(&mut self, _path: &std::path::Path) -> Option<DocId> {
            None
        }
        fn close_doc(&mut self, _id: DocId) -> bool {
            false
        }
        fn save_doc(&mut self, _id: DocId) -> bool {
            false
        }
        fn exec(&mut self, _cmd: crate::editor::HostCommand) -> bool {
            false
        }
        fn command_status(&self, _cmd: crate::editor::HostCommand) -> (bool, bool) {
            (false, false)
        }
        fn set_status(&mut self, _text: &str, _kind: crate::editor::StatusKind) {}
        fn open_url(&mut self, _url: &str) {}
    }

    fn text(h: &Narrowed) -> String {
        h.doc.text(0..h.doc.byte_len()).into_owned()
    }

    /// Plug-in edits never reach hidden text of a narrowed document
    /// (finding H2: `EE_INSERT_STRINGW` / `EE_REPLACEW` edited it).
    #[test]
    fn plugin_edits_stay_inside_narrowing() {
        // "uno\ndos\ntres\n" narrowed to "dos" (4..7).
        let mut h = Narrowed {
            doc: Document::from_text("uno\ndos\ntres\n"),
            sels: vec![(0, 2)],
            narrow: Some(4..7),
        };
        assert!(!insert_text(&mut h, 1, "X", false, false), "outside");
        h.sels = vec![(5, 5), (2, 2)];
        assert!(
            !insert_text(&mut h, 1, "X", false, false),
            "one caret outside"
        );
        assert_eq!(text(&h), "uno\ndos\ntres\n");
        // Overwrite at the end of the narrowed line stops at its edge.
        h.sels = vec![(6, 6)];
        assert!(insert_text(&mut h, 1, "XYZ", false, true));
        assert_eq!(text(&h), "uno\ndoXYZ\ntres\n");
        h.narrow = Some(4..9);
        // Replace all: only inside.
        let n = replace_in_doc(&mut h, 1, "o", "0", FLAG_REPLACE_ALL);
        assert_eq!(n, 1);
        assert_eq!(text(&h), "uno\nd0XYZ\ntres\n");
        let n = replace_in_doc(
            &mut h,
            1,
            "(n|Y)",
            "<\\1>",
            FLAG_REPLACE_ALL | FLAG_FIND_REG_EXP,
        );
        assert_eq!(n, 1);
        assert_eq!(text(&h), "uno\nd0X<Y>Z\ntres\n");
        // Replacing a selected match outside is refused.
        h.sels = vec![(0, 1)];
        assert_eq!(replace_in_doc(&mut h, 1, "u", "U", 0), 0);
        assert_eq!(text(&h), "uno\nd0X<Y>Z\ntres\n");
        // Not narrowed: as before.
        h.narrow = None;
        assert_eq!(replace_in_doc(&mut h, 1, "n", "N", FLAG_REPLACE_ALL), 1);
        assert_eq!(text(&h), "uNo\nd0X<Y>Z\ntres\n");
    }

    /// `EE_INSERT_FILEW` reads the file directly, capped, with no busy
    /// wait on a document load (finding M1); a missing file fails.
    #[test]
    fn insert_file_reads_directly_with_a_cap() {
        let dir = std::env::temp_dir().join(format!("myedit-ops-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ansi = |b: &[u8]| b.iter().map(|&c| char::from(c)).collect::<String>();
        let f = dir.join("utf8.txt");
        std::fs::write(&f, "añb€c").unwrap();
        assert_eq!(read_text_file(&f, 100, &ansi).unwrap(), "añb€c");
        // The cap cuts inside "€" (bytes 4..7): the partial char is dropped.
        assert_eq!(read_text_file(&f, 5, &ansi).unwrap(), "añb");
        let f16 = dir.join("utf16.txt");
        let mut b = vec![0xFF, 0xFE];
        b.extend("hola".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&f16, b).unwrap();
        assert_eq!(read_text_file(&f16, 100, &ansi).unwrap(), "hola");
        let fa = dir.join("ansi.txt");
        std::fs::write(&fa, [b'a', 0xF1, b'b']).unwrap();
        assert_eq!(read_text_file(&fa, 100, &ansi).unwrap(), "a\u{f1}b");
        assert!(read_text_file(&dir.join("missing.txt"), 100, &ansi).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
