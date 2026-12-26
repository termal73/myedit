//! Configurable lexer for programming and configuration languages (C-like
//! syntax, scripts, SQL, JSON, CSS, INI/TOML): one [`CodeDef`] per language,
//! a line at a time, with the state that crosses lines (block comments,
//! multi-line strings) kept in [`LexState`].

use super::{push, Kind, LexState, Tok};

/// A string literal: `open` ... `close`.
#[derive(Clone, Copy, Debug)]
pub struct StrDef {
    pub open: &'static str,
    pub close: &'static str,
    /// Escape character inside the literal (`\` in most languages, `` ` ``
    /// in PowerShell).
    pub escape: Option<u8>,
    /// The literal may continue on the next line.
    pub multiline: bool,
}

pub const fn s(open: &'static str, close: &'static str, escape: Option<u8>, ml: bool) -> StrDef {
    StrDef {
        open,
        close,
        escape,
        multiline: ml,
    }
}

/// Lexical rules of one language.
#[derive(Clone, Copy, Debug)]
pub struct CodeDef {
    pub line_comments: &'static [&'static str],
    /// Comments recognised only as the first token of a line (`REM`, `;`).
    pub start_comments: &'static [&'static str],
    pub block_comments: &'static [(&'static str, &'static str)],
    pub nested_comments: bool,
    /// Line comments need whitespace (or the line start) before them
    /// (`#` in shells: `$#` and `a#b` are not comments).
    pub comment_needs_space: bool,
    pub strings: &'static [StrDef],
    /// Identifiers that prefix a string literal (`r`, `b`, `f` in Python).
    pub string_prefixes: &'static [&'static str],
    pub keywords: &'static [&'static str],
    pub types: &'static [&'static str],
    pub constants: &'static [&'static str],
    pub case_insensitive: bool,
    /// Bytes allowed inside identifiers besides ASCII alphanumerics, `_`
    /// and non-ASCII characters.
    pub ident_extra: &'static [u8],
    /// `$name`, `${name}`: variables.
    pub var_prefix: &'static [u8],
    /// `@name` / `#[...]`-like annotations, decorators and at-rules.
    pub attr_prefix: &'static [u8],
    /// `#` as the first token: the whole line is a preprocessor directive.
    pub preproc_hash: bool,
    /// `[section]` as the first token of a line.
    pub sections: bool,
    /// An identifier or string followed by one of these is a key
    /// (`"a":` in JSON, `a =` in TOML/INI).
    pub key_sep: &'static [u8],
    /// `name(`: function call or definition.
    pub calls: bool,
    /// `%var%` (batch files).
    pub percent_vars: bool,
    /// `:label` as the first token (batch files).
    pub labels: bool,
    /// `-Operator` / `-Parameter` (PowerShell).
    pub dash_words: bool,
    /// Literal markers coloured as preprocessor (`<?php`, `?>`).
    pub markers: &'static [&'static str],
    /// Rust: raw strings `r#"…"#`, char literals vs lifetimes, `#[attr]`,
    /// `name!` macros.
    pub rust: bool,
}

impl CodeDef {
    pub const EMPTY: CodeDef = CodeDef {
        line_comments: &[],
        start_comments: &[],
        block_comments: &[],
        nested_comments: false,
        comment_needs_space: false,
        strings: &[],
        string_prefixes: &[],
        keywords: &[],
        types: &[],
        constants: &[],
        case_insensitive: false,
        ident_extra: &[],
        var_prefix: &[],
        attr_prefix: &[],
        preproc_hash: false,
        sections: false,
        key_sep: &[],
        calls: false,
        percent_vars: false,
        labels: false,
        dash_words: false,
        markers: &[],
        rust: false,
    };
}

// Modes of `LexState` for code.
const NORMAL: u8 = 0;
/// Inside block comment `a`, nesting depth `b`.
const BLOCK: u8 = 1;
/// Inside multi-line string `a`.
const STRING: u8 = 2;
/// Inside a Rust raw string with `b` hashes.
const RAW: u8 = 3;

fn is_ident_byte(def: &CodeDef, c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 || def.ident_extra.contains(&c)
}

fn is_ident_start(def: &CodeDef, c: u8) -> bool {
    (c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 || def.ident_extra.contains(&c)) && c != b'-'
}

fn starts_with_ci(s: &[u8], p: &[u8], ci: bool) -> bool {
    s.len() >= p.len()
        && if ci {
            s[..p.len()].eq_ignore_ascii_case(p)
        } else {
            &s[..p.len()] == p
        }
}

/// Length in bytes of the UTF-8 sequence starting with `c`.
fn utf8_len(c: u8) -> usize {
    match c {
        0xF0.. => 4,
        0xE0.. => 3,
        0xC0.. => 2,
        _ => 1,
    }
}

/// Scans a string body from `i` to its `close`; pushes the string (and
/// escape) tokens from `start`. Returns the end offset, or `None` if the
/// line ends first.
fn scan_string(
    s: &[u8],
    start: usize,
    mut i: usize,
    sd: &StrDef,
    out: &mut Vec<Tok>,
) -> Option<usize> {
    let close = sd.close.as_bytes();
    let mut seg = start;
    while i < s.len() {
        if Some(s[i]) == sd.escape && i + 1 < s.len() {
            push(out, seg, i, Kind::String);
            let e = i + 1 + utf8_len(s[i + 1]);
            push(out, i, e.min(s.len()), Kind::Escape);
            i = e;
            seg = i;
            continue;
        }
        if s[i..].starts_with(close) {
            let end = i + close.len();
            push(out, seg, end, Kind::String);
            return Some(end);
        }
        i += 1;
    }
    push(out, seg, s.len(), Kind::String);
    None
}

/// End of a block comment opened before `i` (nesting depth `depth`).
/// Returns `(end, 0)` when closed, `(len, depth)` when the line ends inside.
fn scan_block(
    s: &[u8],
    mut i: usize,
    open: &[u8],
    close: &[u8],
    nested: bool,
    mut depth: u32,
) -> (usize, u32) {
    while i < s.len() {
        if s[i..].starts_with(close) {
            i += close.len();
            depth -= 1;
            if depth == 0 {
                return (i, 0);
            }
            continue;
        }
        if nested && s[i..].starts_with(open) {
            depth += 1;
            i += open.len();
            continue;
        }
        i += 1;
    }
    (s.len(), depth)
}

/// Number literal starting at `i`: digits, letters (hex, suffixes,
/// exponents), `_`, a `.` followed by a digit, and a sign after `e`/`p`.
fn scan_number(s: &[u8], mut i: usize) -> usize {
    let hex = s.get(i) == Some(&b'0') && matches!(s.get(i + 1), Some(b'x' | b'X'));
    while i < s.len() {
        let c = s[i];
        if c.is_ascii_alphanumeric() || c == b'_' {
            i += 1;
            if !hex && matches!(c, b'e' | b'E') && matches!(s.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
        } else if c == b'.' && s.get(i + 1).is_some_and(u8::is_ascii_digit) {
            i += 1;
        } else {
            break;
        }
    }
    i
}

/// Lexes one line of code. `kw` looks up identifiers (already lowercased
/// for case-insensitive languages).
pub fn lex(
    def: &CodeDef,
    kw: &dyn Fn(&[u8]) -> Option<Kind>,
    s: &[u8],
    st: &mut LexState,
    out: &mut Vec<Tok>,
) {
    let n = s.len();
    let mut i = 0;
    // Constructs continued from the previous line.
    match st.mode {
        BLOCK => {
            let (o, c) = def.block_comments[st.a as usize];
            let (end, depth) =
                scan_block(s, 0, o.as_bytes(), c.as_bytes(), def.nested_comments, st.b);
            push(out, 0, end, Kind::Comment);
            if depth > 0 {
                st.b = depth;
                return;
            }
            *st = LexState::default();
            i = end;
        }
        STRING => {
            let sd = &def.strings[st.a as usize];
            match scan_string(s, 0, 0, sd, out) {
                Some(end) => {
                    *st = LexState::default();
                    i = end;
                }
                None => return,
            }
        }
        RAW => {
            let close: Vec<u8> = std::iter::once(b'"')
                .chain(std::iter::repeat_n(b'#', st.b as usize))
                .collect();
            match s.windows(close.len()).position(|w| w == close.as_slice()) {
                Some(p) => {
                    push(out, 0, p + close.len(), Kind::String);
                    *st = LexState::default();
                    i = p + close.len();
                }
                None => {
                    push(out, 0, n, Kind::String);
                    return;
                }
            }
        }
        _ => *st = LexState::default(),
    }
    let first_nb = s.iter().position(|c| !c.is_ascii_whitespace()).unwrap_or(n);
    let ci = def.case_insensitive;
    let mut lower = Vec::new();
    'outer: while i < n {
        let c = s[i];
        if c == b' ' || c == b'\t' || c == b'\r' || c == b'\n' {
            i += 1;
            continue;
        }
        let rest = &s[i..];
        if i == first_nb {
            for p in def.start_comments {
                let p = p.as_bytes();
                let boundary = p.last().is_some_and(|l| !l.is_ascii_alphanumeric())
                    || rest.get(p.len()).is_none_or(|b| !b.is_ascii_alphanumeric());
                if starts_with_ci(rest, p, true) && boundary {
                    push(out, i, n, Kind::Comment);
                    return;
                }
            }
            if def.preproc_hash && c == b'#' {
                push(out, i, n, Kind::Preproc);
                return;
            }
            if def.sections && c == b'[' {
                let end = rest
                    .iter()
                    .position(|&b| b == b']')
                    .map_or(n, |p| i + p + 1);
                push(out, i, end, Kind::Section);
                i = end;
                continue;
            }
            if def.labels && c == b':' && rest.get(1).is_some_and(|b| is_ident_start(def, *b)) {
                let mut e = i + 1;
                while e < n && is_ident_byte(def, s[e]) {
                    e += 1;
                }
                push(out, i, e, Kind::Function);
                i = e;
                continue;
            }
        }
        for m in def.markers {
            if starts_with_ci(rest, m.as_bytes(), true) {
                push(out, i, i + m.len(), Kind::Preproc);
                i += m.len();
                continue 'outer;
            }
        }
        for (k, (o, cl)) in def.block_comments.iter().enumerate() {
            if rest.starts_with(o.as_bytes()) {
                let (end, depth) = scan_block(
                    s,
                    i + o.len(),
                    o.as_bytes(),
                    cl.as_bytes(),
                    def.nested_comments,
                    1,
                );
                push(out, i, end, Kind::Comment);
                if depth > 0 {
                    *st = LexState {
                        mode: BLOCK,
                        a: k as u8,
                        b: depth,
                    };
                    return;
                }
                i = end;
                continue 'outer;
            }
        }
        for p in def.line_comments {
            if rest.starts_with(p.as_bytes())
                && (!def.comment_needs_space || i == 0 || s[i - 1].is_ascii_whitespace())
            {
                push(out, i, n, Kind::Comment);
                return;
            }
        }
        if def.rust && c == b'\'' {
            // Char literal or lifetime.
            let end = if rest.get(1) == Some(&b'\\') {
                rest[2..]
                    .iter()
                    .position(|&b| b == b'\'')
                    .map(|p| i + 2 + p + 1)
            } else {
                rest.get(1)
                    .map(|&b| 1 + utf8_len(b))
                    .filter(|&l| rest.get(l) == Some(&b'\''))
                    .map(|l| i + l + 1)
            };
            match end {
                Some(e) => {
                    push(out, i, e, Kind::String);
                    i = e;
                }
                None => {
                    let mut e = i + 1;
                    while e < n && is_ident_byte(def, s[e]) {
                        e += 1;
                    }
                    push(out, i, e, Kind::Type);
                    i = e.max(i + 1);
                }
            }
            continue;
        }
        if let Some(end) = string_at(def, s, i, i, st, out) {
            i = end;
            if st.mode != NORMAL {
                return;
            }
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && rest.get(1).is_some_and(u8::is_ascii_digit)) {
            let e = scan_number(s, i);
            push(out, i, e, Kind::Number);
            i = e;
            continue;
        }
        if def.var_prefix.contains(&c) && i + 1 < n {
            let d = s[i + 1];
            let e = if d == b'{' {
                rest.iter()
                    .position(|&b| b == b'}')
                    .map_or(n, |p| i + p + 1)
            } else if d.is_ascii_alphabetic() || d == b'_' || d >= 0x80 {
                let mut e = i + 1;
                while e < n && (s[e].is_ascii_alphanumeric() || s[e] == b'_' || s[e] >= 0x80) {
                    e += 1;
                }
                e
            } else if b"@*#?$!-0123456789".contains(&d) {
                i + 2
            } else {
                i
            };
            if e > i {
                lower.clear();
                lower.extend(s[i..e].iter().map(u8::to_ascii_lowercase));
                let k = kw(&lower).filter(|k| *k == Kind::Constant);
                push(out, i, e, k.unwrap_or(Kind::Variable));
                i = e;
                continue;
            }
        }
        if def.percent_vars && c == b'%' {
            let e = match rest.get(1) {
                Some(b'%') => i + 2,
                Some(b'~') | Some(b'0'..=b'9') => {
                    let mut e = i + 1;
                    while e < n && (s[e].is_ascii_alphanumeric() || s[e] == b'~') {
                        e += 1;
                    }
                    e
                }
                Some(_) => rest[1..]
                    .iter()
                    .position(|&b| b == b'%' || b == b' ')
                    .filter(|&p| rest[1 + p] == b'%' && p > 0)
                    .map_or(i, |p| i + p + 2),
                None => i,
            };
            if e > i {
                push(out, i, e, Kind::Variable);
                i = e;
                continue;
            }
        }
        if def.attr_prefix.contains(&c) && rest.get(1).is_some_and(|b| is_ident_start(def, *b)) {
            let mut e = i + 1;
            while e < n && (is_ident_byte(def, s[e]) || s[e] == b'.') {
                e += 1;
            }
            push(out, i, e, Kind::Preproc);
            i = e;
            continue;
        }
        if def.rust && c == b'#' && matches!(rest.get(1), Some(b'[' | b'!')) {
            let mut depth = 0i32;
            let mut e = i + 1;
            while e < n {
                match s[e] {
                    b'[' => depth += 1,
                    b']' => {
                        depth -= 1;
                        if depth <= 0 {
                            e += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                e += 1;
            }
            push(out, i, e, Kind::Preproc);
            i = e;
            continue;
        }
        if def.dash_words && c == b'-' && rest.get(1).is_some_and(u8::is_ascii_alphabetic) {
            let mut e = i + 1;
            while e < n && s[e].is_ascii_alphanumeric() {
                e += 1;
            }
            lower.clear();
            lower.extend(s[i..e].iter().map(u8::to_ascii_lowercase));
            push(out, i, e, kw(&lower).unwrap_or(Kind::Preproc));
            i = e;
            continue;
        }
        if is_ident_start(def, c) {
            let mut e = i + 1;
            while e < n && is_ident_byte(def, s[e]) {
                e += 1;
            }
            let word = &s[i..e];
            // String prefix (`r"…"`, `b'…'`, `f"…"`) or Rust raw string.
            if def.rust
                && matches!(word, b"r" | b"br" | b"cr")
                && matches!(s.get(e), Some(b'"' | b'#'))
            {
                let hashes = s[e..].iter().take_while(|&&b| b == b'#').count();
                if s.get(e + hashes) == Some(&b'"') {
                    let close: Vec<u8> = std::iter::once(b'"')
                        .chain(std::iter::repeat_n(b'#', hashes))
                        .collect();
                    let body = e + hashes + 1;
                    match s[body..]
                        .windows(close.len())
                        .position(|w| w == close.as_slice())
                    {
                        Some(p) => {
                            let end = body + p + close.len();
                            push(out, i, end, Kind::String);
                            i = end;
                        }
                        None => {
                            push(out, i, n, Kind::String);
                            *st = LexState {
                                mode: RAW,
                                a: 0,
                                b: hashes as u32,
                            };
                            return;
                        }
                    }
                    continue;
                }
            }
            let prefixed = def.string_prefixes.iter().any(|p| p.as_bytes() == word)
                || (def.rust && matches!(word, b"b" | b"c"));
            if prefixed {
                if let Some(end) = string_at(def, s, e, i, st, out) {
                    i = end;
                    if st.mode != NORMAL {
                        return;
                    }
                    continue;
                }
            }
            let kind = if ci {
                lower.clear();
                lower.extend(word.iter().map(u8::to_ascii_lowercase));
                kw(&lower)
            } else {
                kw(word)
            };
            let next = s.get(e).copied();
            let kind = kind.or_else(|| {
                if is_key(def, s, e) {
                    Some(Kind::Key)
                } else if (def.calls && next == Some(b'('))
                    || (def.rust && next == Some(b'!') && s.get(e + 1) != Some(&b'='))
                    || (def.dash_words && word.contains(&b'-'))
                {
                    // Calls, Rust macros, PowerShell cmdlets (Verb-Noun).
                    Some(Kind::Function)
                } else {
                    None
                }
            });
            if let Some(k) = kind {
                push(out, i, e, k);
            }
            i = e;
            continue;
        }
        i += utf8_len(c);
    }
}

/// Whether the token ending at `e` is followed by a key separator.
fn is_key(def: &CodeDef, s: &[u8], e: usize) -> bool {
    if def.key_sep.is_empty() {
        return false;
    }
    let mut j = e;
    while j < s.len() && (s[j] == b' ' || s[j] == b'\t') {
        j += 1;
    }
    match s.get(j) {
        Some(&c) if def.key_sep.contains(&c) => {
            // `::` (C++, Rust paths), `==` and `:=` are not key separators.
            !matches!(s.get(j + 1), Some(b':' | b'='))
                && !(c == b':'
                    && def.ident_extra.contains(&b'-')
                    && s.get(j + 1).is_some_and(u8::is_ascii_alphabetic))
        }
        _ => false,
    }
}

/// A string literal opening at `at` (the token starts at `start`, before
/// any prefix). Pushes its tokens and returns its end, setting the
/// multi-line state when the line ends inside it.
fn string_at(
    def: &CodeDef,
    s: &[u8],
    at: usize,
    start: usize,
    st: &mut LexState,
    out: &mut Vec<Tok>,
) -> Option<usize> {
    let rest = &s[at..];
    let (k, sd) = def
        .strings
        .iter()
        .enumerate()
        .find(|(_, sd)| rest.starts_with(sd.open.as_bytes()))?;
    let mark = out.len();
    let prev = out.last().copied();
    match scan_string(s, start, at + sd.open.len(), sd, out) {
        Some(end) => {
            if is_key(def, s, end) {
                // Undo the string tokens (the first may have been merged
                // into the previous token).
                out.truncate(mark);
                if let (Some(p), Some(last)) = (prev, out.last_mut()) {
                    *last = p;
                }
                push(out, start, end, Kind::Key);
            }
            Some(end)
        }
        None => {
            if sd.multiline {
                *st = LexState {
                    mode: STRING,
                    a: k as u8,
                    b: 0,
                };
            }
            Some(s.len())
        }
    }
}
