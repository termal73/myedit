//! Lexers for markup and data formats that do not fit [`super::code`]:
//! XML/HTML, Markdown, YAML, CSV/TSV (one colour per column) and logs.

use super::{push, Kind, LexState, Tok};

fn find(s: &[u8], from: usize, pat: &[u8]) -> Option<usize> {
    if from >= s.len() {
        return None;
    }
    s[from..]
        .windows(pat.len())
        .position(|w| w == pat)
        .map(|p| from + p)
}

// ----------------------------------------------------------------------
// XML / HTML
// ----------------------------------------------------------------------

const M_TAG: u8 = 1;
const M_COMMENT: u8 = 2;
const M_CDATA: u8 = 3;
const M_VALUE: u8 = 4;
const M_DECL: u8 = 5;

fn is_name(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':' | b'.') || c >= 0x80
}

pub fn markup(s: &[u8], st: &mut LexState, out: &mut Vec<Tok>) {
    let n = s.len();
    let mut i = 0;
    while i < n {
        match st.mode {
            M_COMMENT | M_CDATA | M_DECL => {
                let (close, kind): (&[u8], Kind) = match st.mode {
                    M_COMMENT => (b"-->", Kind::Comment),
                    M_CDATA => (b"]]>", Kind::String),
                    _ if st.a == b'?' => (b"?>", Kind::Preproc),
                    _ => (b">", Kind::Preproc),
                };
                match find(s, i, close) {
                    Some(p) => {
                        push(out, i, p + close.len(), kind);
                        i = p + close.len();
                        *st = LexState::default();
                    }
                    None => {
                        push(out, i, n, kind);
                        return;
                    }
                }
            }
            M_VALUE => {
                let q = st.a;
                match s[i..].iter().position(|&c| c == q) {
                    Some(p) => {
                        push(out, i, i + p + 1, Kind::String);
                        i += p + 1;
                        st.mode = M_TAG;
                    }
                    None => {
                        push(out, i, n, Kind::String);
                        return;
                    }
                }
            }
            M_TAG => {
                let c = s[i];
                if c == b'>' {
                    push(out, i, i + 1, Kind::Tag);
                    i += 1;
                    *st = LexState::default();
                } else if c == b'/' && s.get(i + 1) == Some(&b'>') {
                    push(out, i, i + 2, Kind::Tag);
                    i += 2;
                    *st = LexState::default();
                } else if c == b'"' || c == b'\'' {
                    push(out, i, i + 1, Kind::String);
                    *st = LexState {
                        mode: M_VALUE,
                        a: c,
                        b: 0,
                    };
                    i += 1;
                } else if is_name(c) {
                    let mut e = i;
                    while e < n && is_name(s[e]) {
                        e += 1;
                    }
                    push(out, i, e, Kind::Attr);
                    i = e;
                } else {
                    i += 1;
                }
            }
            _ => {
                let c = s[i];
                if c == b'<' {
                    let rest = &s[i..];
                    if rest.starts_with(b"<!--") {
                        st.mode = M_COMMENT;
                        push(out, i, i + 4, Kind::Comment);
                        i += 4;
                    } else if rest.starts_with(b"<![CDATA[") {
                        st.mode = M_CDATA;
                        push(out, i, i + 9, Kind::String);
                        i += 9;
                    } else if rest.starts_with(b"<?") || rest.starts_with(b"<!") {
                        *st = LexState {
                            mode: M_DECL,
                            a: rest[1],
                            b: 0,
                        };
                        push(out, i, i + 2, Kind::Preproc);
                        i += 2;
                    } else {
                        let mut e = i + 1;
                        if s.get(e) == Some(&b'/') {
                            e += 1;
                        }
                        let name = e;
                        while e < n && is_name(s[e]) {
                            e += 1;
                        }
                        if e > name {
                            push(out, i, e, Kind::Tag);
                            st.mode = M_TAG;
                            i = e;
                        } else {
                            i += 1;
                        }
                    }
                } else if c == b'&' {
                    let e = s[i..]
                        .iter()
                        .take(12)
                        .position(|&b| b == b';')
                        .map(|p| i + p + 1);
                    match e {
                        Some(e)
                            if s[i + 1..e - 1]
                                .iter()
                                .all(|b| b.is_ascii_alphanumeric() || *b == b'#')
                                && e > i + 2 =>
                        {
                            push(out, i, e, Kind::Constant);
                            i = e;
                        }
                        _ => i += 1,
                    }
                } else {
                    i += 1;
                }
            }
        }
    }
}

// ----------------------------------------------------------------------
// Markdown
// ----------------------------------------------------------------------

const MD_FENCE: u8 = 1;

pub fn markdown(s: &[u8], st: &mut LexState, out: &mut Vec<Tok>) {
    let n = s.len();
    let ind = s.iter().take_while(|&&c| c == b' ').count();
    let t = &s[ind..];
    let fence_len = |ch: u8| t.iter().take_while(|&&c| c == ch).count();
    if st.mode == MD_FENCE {
        push(out, 0, n, Kind::Code);
        if fence_len(st.a) >= st.b as usize
            && t[fence_len(st.a)..].iter().all(|c| c.is_ascii_whitespace())
        {
            *st = LexState::default();
        }
        return;
    }
    if ind < 4 {
        for ch in *b"`~" {
            let l = fence_len(ch);
            if l >= 3 {
                push(out, 0, n, Kind::Code);
                *st = LexState {
                    mode: MD_FENCE,
                    a: ch,
                    b: l as u32,
                };
                return;
            }
        }
        let hashes = fence_len(b'#');
        if (1..=6).contains(&hashes) && t.get(hashes).is_none_or(|c| *c == b' ') {
            push(out, 0, n, Kind::Heading);
            return;
        }
        if !t.is_empty()
            && t.len() >= 3
            && (t.iter().all(|&c| c == b'=' || c == b' ') && t[0] == b'=')
        {
            push(out, 0, n, Kind::Heading);
            return;
        }
        if t.len() >= 3
            && matches!(t[0], b'-' | b'*' | b'_')
            && t.iter().all(|&c| c == t[0] || c == b' ')
            && t.iter().filter(|&&c| c == t[0]).count() >= 3
        {
            push(out, 0, n, Kind::Comment);
            return;
        }
    }
    // Block markers: quotes and list items.
    let mut i = ind;
    while i < n && s[i] == b'>' {
        push(out, i, i + 1, Kind::Comment);
        i += 1;
        while i < n && s[i] == b' ' {
            i += 1;
        }
    }
    if i < n && matches!(s[i], b'-' | b'*' | b'+') && s.get(i + 1).is_none_or(|c| *c == b' ') {
        push(out, i, i + 1, Kind::Keyword);
        i += 1;
    } else {
        let d = s[i..].iter().take_while(|c| c.is_ascii_digit()).count();
        if d > 0
            && d < 10
            && matches!(s.get(i + d), Some(b'.' | b')'))
            && s.get(i + d + 1).is_none_or(|c| *c == b' ')
        {
            push(out, i, i + d + 1, Kind::Keyword);
            i += d + 1;
        }
    }
    md_inline(s, i, out);
}

fn md_inline(s: &[u8], mut i: usize, out: &mut Vec<Tok>) {
    let n = s.len();
    // Where the next `]` is, so that a line of `[` is not scanned again for
    // each one; and the marks already known to have no closing one ahead.
    let mut next_close: Option<usize> = None;
    let mut no_tick = [false; 8];
    let mut no_mark = [[false; 4]; 2];
    while i < n {
        let c = s[i];
        match c {
            b'\\' => i += 2,
            b'`' => {
                let l = s[i..].iter().take_while(|&&b| b == b'`').count();
                let tick = vec![b'`'; l];
                let seen = l < no_tick.len() && no_tick[l];
                let end = if seen { None } else { find(s, i + l, &tick) };
                if end.is_none() && l < no_tick.len() {
                    no_tick[l] = true;
                }
                match end {
                    Some(p) => {
                        push(out, i, p + l, Kind::Code);
                        i = p + l;
                    }
                    None => i += l,
                }
            }
            b'*' | b'_' => {
                let l = s[i..].iter().take_while(|&&b| b == c).count().min(3);
                let open_ok = s.get(i + l).is_some_and(|b| !b.is_ascii_whitespace())
                    && (c == b'*' || i == 0 || !s[i - 1].is_ascii_alphanumeric());
                let close = vec![c; l];
                let absent = &mut no_mark[usize::from(c == b'_')][l];
                let end = if open_ok && !*absent {
                    let e = find(s, i + l + 1, &close);
                    *absent = e.is_none();
                    e
                } else {
                    None
                };
                match end {
                    Some(p) if !s[p - 1].is_ascii_whitespace() => {
                        let kind = if l >= 2 { Kind::Strong } else { Kind::Emphasis };
                        push(out, i, p + l, kind);
                        i = p + l;
                    }
                    _ => i += l,
                }
            }
            b'!' if s.get(i + 1) == Some(&b'[') => i += 1,
            b'[' => {
                let close = match next_close {
                    Some(p) if p >= i => Some(p),
                    _ => Some(memchr::memchr(b']', &s[i..]).map_or(n, |p| i + p)),
                };
                next_close = close;
                let close = close.filter(|&p| p < n);
                match close {
                    Some(cb) if matches!(s.get(cb + 1), Some(b'(' | b'[')) => {
                        let end_ch = if s[cb + 1] == b'(' { b')' } else { b']' };
                        let e = s[cb + 1..]
                            .iter()
                            .position(|&b| b == end_ch)
                            .map_or(n, |p| cb + 1 + p + 1);
                        push(out, i, cb + 1, Kind::Link);
                        push(out, cb + 1, e, Kind::String);
                        i = e;
                    }
                    _ => i += 1,
                }
            }
            b'<' if s[i..].starts_with(b"<http") => {
                let e = memchr::memchr(b'>', &s[i..]).map_or(n, |p| i + p + 1);
                push(out, i, e, Kind::Link);
                i = e;
            }
            _ => i += 1,
        }
    }
}

// ----------------------------------------------------------------------
// YAML
// ----------------------------------------------------------------------

const Y_BLOCK: u8 = 1;

fn yaml_scalar_kind(v: &[u8]) -> Kind {
    let lower = v.to_ascii_lowercase();
    if matches!(
        lower.as_slice(),
        b"true" | b"false" | b"null" | b"~" | b"yes" | b"no" | b"on" | b"off" | b".inf" | b".nan"
    ) {
        Kind::Constant
    } else if v
        .first()
        .is_some_and(|c| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.'))
        && v.iter()
            .all(|c| c.is_ascii_alphanumeric() || b"+-._:".contains(c))
        && v.iter().any(u8::is_ascii_digit)
    {
        Kind::Number
    } else {
        Kind::String
    }
}

pub fn yaml(s: &[u8], st: &mut LexState, out: &mut Vec<Tok>) {
    let n = s.len();
    let ind = s.iter().take_while(|&&c| c == b' ').count();
    if st.mode == Y_BLOCK {
        if ind == n || s[ind..].iter().all(|c| c.is_ascii_whitespace()) {
            return;
        }
        if ind as u32 > st.b {
            push(out, ind, n, Kind::String);
            return;
        }
        *st = LexState::default();
    }
    let mut i = ind;
    if ind == 0 && (s.starts_with(b"---") || s.starts_with(b"...")) {
        push(out, 0, 3, Kind::Keyword);
        i = 3;
    }
    let comment = |i: usize| s[i] == b'#' && (i == 0 || s[i - 1].is_ascii_whitespace());
    // List markers.
    while i < n && s[i] == b'-' && s.get(i + 1).is_none_or(|c| *c == b' ') {
        push(out, i, i + 1, Kind::Keyword);
        i += 1;
        while i < n && s[i] == b' ' {
            i += 1;
        }
    }
    if i < n && comment(i) {
        push(out, i, n, Kind::Comment);
        return;
    }
    // Key: plain or quoted text up to ": " / ":" at the end.
    let key_end = {
        let mut j = i;
        let mut q = None;
        let mut found = None;
        while j < n {
            let c = s[j];
            match q {
                Some(qc) if c == qc => q = None,
                Some(_) => {}
                None if (c == b'"' || c == b'\'') && j == i => q = Some(c),
                None if c == b'#' && j > i && s[j - 1] == b' ' => break,
                None if c == b':' && s.get(j + 1).is_none_or(|b| *b == b' ' || *b == b'\t') => {
                    found = Some(j);
                    break;
                }
                None if matches!(c, b'[' | b'{') && j == i => break,
                None => {}
            }
            j += 1;
        }
        found
    };
    if let Some(k) = key_end {
        push(out, i, k, Kind::Key);
        i = k + 1;
    }
    // Value.
    while i < n && (s[i] == b' ' || s[i] == b'\t') {
        i += 1;
    }
    while i < n {
        let c = s[i];
        if comment(i) {
            push(out, i, n, Kind::Comment);
            return;
        }
        match c {
            b' ' | b'\t' | b',' | b'[' | b']' | b'{' | b'}' => i += 1,
            b'&' | b'*' => {
                let e = s[i..]
                    .iter()
                    .position(|b| b.is_ascii_whitespace() || b",]}".contains(b))
                    .map_or(n, |p| i + p);
                push(out, i, e, Kind::Variable);
                i = e;
            }
            b'!' => {
                let e = s[i..]
                    .iter()
                    .position(|b| b.is_ascii_whitespace())
                    .map_or(n, |p| i + p);
                push(out, i, e, Kind::Type);
                i = e;
            }
            b'|' | b'>' if s[i + 1..].iter().all(|b| b"+-0123456789 \t".contains(b)) => {
                push(out, i, n, Kind::Keyword);
                *st = LexState {
                    mode: Y_BLOCK,
                    a: 0,
                    b: ind as u32,
                };
                return;
            }
            b'"' | b'\'' => {
                let mut e = i + 1;
                while e < n && s[e] != c {
                    if c == b'"' && s[e] == b'\\' {
                        e += 1;
                    }
                    e += 1;
                }
                let e = (e + 1).min(n);
                push(out, i, e, Kind::String);
                i = e;
            }
            _ => {
                // Plain scalar: up to " #", or a flow separator inside [..]/{..}.
                let flow = s[..i].iter().any(|b| *b == b'[' || *b == b'{');
                let mut e = i;
                while e < n
                    && !(s[e] == b'#' && s[e - 1] == b' ')
                    && !(flow && b",]}".contains(&s[e]))
                {
                    e += 1;
                }
                let mut t = e;
                while t > i && s[t - 1].is_ascii_whitespace() {
                    t -= 1;
                }
                push(out, i, t, yaml_scalar_kind(&s[i..t]));
                i = e;
            }
        }
    }
}

// ----------------------------------------------------------------------
// CSV / TSV
// ----------------------------------------------------------------------

/// Colours available for columns (they repeat after that).
pub const COLUMN_COLOURS: u8 = 8;
const C_QUOTED: u8 = 1;

pub fn csv(s: &[u8], delim: u8, st: &mut LexState, out: &mut Vec<Tok>) {
    let n = s.len();
    let mut col = if st.mode == C_QUOTED { st.b } else { 0 };
    let mut i = 0;
    let mut in_quote = st.mode == C_QUOTED;
    let mut start = 0;
    while i < n {
        let c = s[i];
        if in_quote {
            if c == b'"' {
                if s.get(i + 1) == Some(&b'"') {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_quote = true;
        } else if c == delim {
            push(
                out,
                start,
                i,
                Kind::Column((col % COLUMN_COLOURS as u32) as u8),
            );
            col += 1;
            start = i + 1;
        }
        i += 1;
    }
    push(
        out,
        start,
        n,
        Kind::Column((col % COLUMN_COLOURS as u32) as u8),
    );
    *st = if in_quote {
        LexState {
            mode: C_QUOTED,
            a: 0,
            b: col,
        }
    } else {
        LexState::default()
    };
}

/// Most frequent delimiter of a CSV header line (`,` by default).
pub fn sniff_delimiter(line: &[u8]) -> u8 {
    b",;\t|"
        .iter()
        .copied()
        .max_by_key(|d| (line.iter().filter(|c| *c == d).count(), *d == b','))
        .filter(|d| line.contains(d))
        .unwrap_or(b',')
}

// ----------------------------------------------------------------------
// Logs
// ----------------------------------------------------------------------

fn level_kind(w: &[u8]) -> Option<Kind> {
    // ERROR, Error and error-like words are levels; "error" in the middle
    // of prose too, as in most log viewers.
    let up = w.to_ascii_uppercase();
    let capitalised = w[0].is_ascii_uppercase();
    let all_upper = w.iter().all(|c| !c.is_ascii_lowercase());
    let k = match up.as_slice() {
        b"ERROR" | b"ERR" | b"FATAL" | b"CRITICAL" | b"CRIT" | b"SEVERE" | b"PANIC" | b"EMERG"
        | b"ALERT" | b"FAIL" | b"FAILED" | b"FAILURE" | b"EXCEPTION" => Kind::LogError,
        b"WARN" | b"WARNING" => Kind::LogWarn,
        b"INFO" | b"NOTICE" => Kind::LogInfo,
        b"DEBUG" | b"TRACE" | b"VERBOSE" | b"FINE" | b"FINER" | b"FINEST" => Kind::LogDebug,
        _ => return None,
    };
    (capitalised || all_upper || w.len() >= 5).then_some(k)
}

fn digits(s: &[u8], i: usize, n: usize) -> bool {
    s.len() >= i + n && s[i..i + n].iter().all(u8::is_ascii_digit)
}

/// Date/time at `i`: `2024-01-31`, `2024/01/31`, `12:34:56(.789)`, with a
/// following time and zone. Returns its end.
fn date_at(s: &[u8], i: usize) -> Option<usize> {
    let mut e;
    if digits(s, i, 4)
        && matches!(s.get(i + 4), Some(b'-' | b'/'))
        && digits(s, i + 5, 2)
        && s.get(i + 7) == s.get(i + 4)
        && digits(s, i + 8, 2)
    {
        e = i + 10;
        if matches!(s.get(e), Some(b'T' | b' ')) && time_at(s, e + 1).is_some() {
            e = time_at(s, e + 1)?;
        }
    } else {
        e = time_at(s, i)?;
    }
    if s.get(e) == Some(&b'Z') {
        e += 1;
    } else if matches!(s.get(e), Some(b'+' | b'-')) && digits(s, e + 1, 2) {
        e += 3;
        if s.get(e) == Some(&b':') && digits(s, e + 1, 2) {
            e += 3;
        } else if digits(s, e, 2) {
            e += 2;
        }
    }
    Some(e)
}

fn time_at(s: &[u8], i: usize) -> Option<usize> {
    if !(digits(s, i, 2) && s.get(i + 2) == Some(&b':') && digits(s, i + 3, 2)) {
        return None;
    }
    let mut e = i + 5;
    if s.get(e) == Some(&b':') && digits(s, e + 1, 2) {
        e += 3;
        if matches!(s.get(e), Some(b'.' | b',')) && s.get(e + 1).is_some_and(u8::is_ascii_digit) {
            e += 1;
            while e < s.len() && s[e].is_ascii_digit() {
                e += 1;
            }
        }
    }
    Some(e)
}

pub fn log(s: &[u8], out: &mut Vec<Tok>) {
    let n = s.len();
    let mut i = 0;
    while i < n {
        let c = s[i];
        let boundary = i == 0 || !s[i - 1].is_ascii_alphanumeric();
        if c.is_ascii_digit() && boundary {
            if let Some(e) = date_at(s, i) {
                push(out, i, e, Kind::Date);
                i = e;
                continue;
            }
            let mut e = i;
            while e < n
                && (s[e].is_ascii_alphanumeric()
                    || (s[e] == b'.' && s.get(e + 1).is_some_and(u8::is_ascii_digit)))
            {
                e += 1;
            }
            push(out, i, e, Kind::Number);
            i = e;
        } else if c.is_ascii_alphabetic() && boundary {
            let mut e = i;
            while e < n && (s[e].is_ascii_alphanumeric() || s[e] == b'_') {
                e += 1;
            }
            if s[e..].starts_with(b"://") {
                let end = s[e..]
                    .iter()
                    .position(|b| b.is_ascii_whitespace() || b"\"'<>".contains(b))
                    .map_or(n, |p| e + p);
                push(out, i, end, Kind::Link);
                i = end;
                continue;
            }
            if let Some(k) = level_kind(&s[i..e]) {
                push(out, i, e, k);
            }
            i = e;
        } else if c == b'"' {
            let e = s[i + 1..]
                .iter()
                .position(|&b| b == b'"')
                .map_or(n, |p| i + p + 2);
            push(out, i, e, Kind::String);
            i = e;
        } else {
            i += 1;
        }
    }
}
