//! Snippets in the VS Code / TextMate syntax (also what LSP completion
//! items with `insertTextFormat: 2` use):
//!
//! * tab stops `$1`, `${1}`; `$0` is the final caret position;
//! * placeholders `${1:default}` (nested: `${1:a ${2:b}}`);
//! * mirrors: the same index used again (`${1:x} = $1`) gets the same text
//!   and is edited together (all its ranges are selected at once);
//! * choices `${1|uno,dos|}` (the first option is inserted);
//! * variables `$TM_FILENAME`, `${CURRENT_YEAR}`, `${TM_SELECTED_TEXT:def}`
//!   and transforms `${VAR/regex/format/flags}` (format with `$1`,
//!   `${1:/upcase}`, `/downcase`, `/capitalize`, `/camelcase`,
//!   `/pascalcase`, `${1:+si}`, `${1:-no}`, `${1:?si:no}`); a transform on a
//!   tab stop is ignored;
//! * escapes `\$`, `\}`, `\\` (and `\,` `\|` inside choices).
//!
//! [`expand`] turns a parsed snippet into the text to insert plus the byte
//! ranges of every tab stop, indenting continuation lines like the line the
//! snippet is inserted on.

use std::collections::HashMap;
use std::ops::Range;

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Text(String),
    /// `$n`, `${n}`, `${n:children}`.
    Stop {
        index: u32,
        children: Vec<Node>,
    },
    Choice {
        index: u32,
        options: Vec<String>,
    },
    Var {
        name: String,
        default: Option<Vec<Node>>,
        transform: Option<Transform>,
    },
}

/// `/regex/format/flags` of a variable.
#[derive(Clone, Debug)]
pub struct Transform {
    pub regex: regex::Regex,
    pub format: Vec<FormatPart>,
    pub global: bool,
}

impl PartialEq for Transform {
    fn eq(&self, o: &Transform) -> bool {
        self.regex.as_str() == o.regex.as_str()
            && self.format == o.format
            && self.global == o.global
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum FormatPart {
    Text(String),
    Group(usize),
    /// `${n:/upcase}` etc.
    Case(usize, String),
    /// `${n:?if:else}` (also `:+if`; `:-else` is a group plus an else).
    Cond(usize, String, String),
}

impl Transform {
    pub fn apply(&self, value: &str) -> String {
        let fmt = |c: &regex::Captures| {
            let mut out = String::new();
            for p in &self.format {
                let g = |n: &usize| c.get(*n).map_or("", |m| m.as_str());
                match p {
                    FormatPart::Text(t) => out.push_str(t),
                    FormatPart::Group(n) => out.push_str(g(n)),
                    FormatPart::Case(n, how) => out.push_str(&change_case(g(n), how)),
                    FormatPart::Cond(n, a, b) => out.push_str(if g(n).is_empty() { b } else { a }),
                }
            }
            out
        };
        if self.global {
            self.regex.replace_all(value, fmt).into_owned()
        } else {
            self.regex.replace(value, fmt).into_owned()
        }
    }
}

fn change_case(s: &str, how: &str) -> String {
    let words = || {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
    };
    let cap = |w: &str| {
        let mut c = w.chars();
        c.next()
            .map(|f| f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase())
            .unwrap_or_default()
    };
    match how {
        "upcase" => s.to_uppercase(),
        "downcase" => s.to_lowercase(),
        "capitalize" => {
            let mut c = s.chars();
            c.next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default()
        }
        "pascalcase" => words().map(cap).collect(),
        "camelcase" => words()
            .enumerate()
            .map(|(i, w)| if i == 0 { w.to_lowercase() } else { cap(w) })
            .collect(),
        _ => s.to_string(),
    }
}

/// Parses the format part of a transform.
fn parse_format(f: &str) -> Vec<FormatPart> {
    let b = f.as_bytes();
    let mut out = Vec::new();
    let mut text = String::new();
    let mut i = 0;
    let flush = |t: &mut String, out: &mut Vec<FormatPart>| {
        if !t.is_empty() {
            out.push(FormatPart::Text(std::mem::take(t)));
        }
    };
    while i < b.len() {
        let c = b[i];
        if c == b'\\' && i + 1 < b.len() && b[i + 1].is_ascii() {
            match b[i + 1] {
                b'n' => text.push('\n'),
                b't' => text.push('\t'),
                n => text.push(n as char),
            }
            i += 2;
            continue;
        }
        if c == b'$' {
            let mut j = i + 1;
            let braces = b.get(j) == Some(&b'{');
            if braces {
                j += 1;
            }
            let st = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > st {
                let n: usize = f[st..j].parse().unwrap_or(0);
                if !braces || b.get(j) == Some(&b'}') {
                    flush(&mut text, &mut out);
                    out.push(FormatPart::Group(n));
                    i = if braces { j + 1 } else { j };
                    continue;
                }
                if b.get(j) == Some(&b':') {
                    if let Some(end) = f[j..].find('}').map(|e| e + j) {
                        let spec = &f[j + 1..end];
                        flush(&mut text, &mut out);
                        if let Some(how) = spec.strip_prefix('/') {
                            out.push(FormatPart::Case(n, how.to_string()));
                        } else if let Some(a) = spec.strip_prefix('+') {
                            out.push(FormatPart::Cond(n, a.to_string(), String::new()));
                        } else if let Some(rest) = spec.strip_prefix('?') {
                            let (a, e) = rest.split_once(':').unwrap_or((rest, ""));
                            out.push(FormatPart::Cond(n, a.to_string(), e.to_string()));
                        } else {
                            // `${n:-else}` / `${n:else}`: the group, or else.
                            let e = spec.strip_prefix('-').unwrap_or(spec);
                            out.push(FormatPart::Group(n));
                            out.push(FormatPart::Cond(n, String::new(), e.to_string()));
                        }
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        // One UTF-8 character.
        let st = i;
        i += 1;
        while i < b.len() && !f.is_char_boundary(i) {
            i += 1;
        }
        text.push_str(&f[st..i]);
    }
    flush(&mut text, &mut out);
    out
}

struct Parser<'a> {
    s: &'a [u8],
    src: &'a str,
    i: usize,
    /// Nesting of `${…:` and constructs tried so far: a failed one is read
    /// again as text, which doubles the work at each level.
    depth: u32,
    tries: u32,
}

/// Deepest nesting of placeholders; deeper ones are literal text.
const MAX_DEPTH: u32 = 32;
const MAX_TRIES: u32 = 20_000;
/// Longest text a snippet expands to (mirrors can multiply it).
const MAX_OUTPUT: usize = 4 << 20;

fn is_var_start(c: u8) -> bool {
    c == b'_' || c.is_ascii_alphabetic()
}

fn is_var_char(c: u8) -> bool {
    c == b'_' || c.is_ascii_alphanumeric()
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn int(&mut self) -> Option<u32> {
        let st = self.i;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.i += 1;
        }
        if self.i == st {
            return None;
        }
        self.src[st..self.i].parse().ok()
    }

    fn var_name(&mut self) -> Option<String> {
        if !self.peek().is_some_and(is_var_start) {
            return None;
        }
        let st = self.i;
        while self.peek().is_some_and(is_var_char) {
            self.i += 1;
        }
        Some(self.src[st..self.i].to_string())
    }

    /// Nodes until `}` (when `in_braces`) or the end.
    fn nodes(&mut self, in_braces: bool) -> Vec<Node> {
        let mut out: Vec<Node> = Vec::new();
        let mut text = String::new();
        let flush = |text: &mut String, out: &mut Vec<Node>| {
            if !text.is_empty() {
                out.push(Node::Text(std::mem::take(text)));
            }
        };
        while let Some(c) = self.peek() {
            match c {
                b'\\' => {
                    let n = self.s.get(self.i + 1).copied();
                    if matches!(n, Some(b'$' | b'}' | b'\\')) {
                        text.push(n.unwrap() as char);
                        self.i += 2;
                    } else {
                        text.push('\\');
                        self.i += 1;
                    }
                }
                b'}' if in_braces => {
                    return {
                        flush(&mut text, &mut out);
                        out
                    }
                }
                b'$' => {
                    let save = self.i;
                    match self.dollar() {
                        Some(n) => {
                            flush(&mut text, &mut out);
                            out.push(n);
                        }
                        None => {
                            // Not a construct: a literal '$'.
                            self.i = save + 1;
                            text.push('$');
                        }
                    }
                }
                _ => {
                    // Copy one UTF-8 character.
                    let st = self.i;
                    self.i += 1;
                    while self.i < self.s.len() && !self.src.is_char_boundary(self.i) {
                        self.i += 1;
                    }
                    text.push_str(&self.src[st..self.i]);
                }
            }
        }
        flush(&mut text, &mut out);
        out
    }

    /// After `$`: a tab stop, placeholder, choice or variable.
    fn dollar(&mut self) -> Option<Node> {
        self.tries += 1;
        if self.depth >= MAX_DEPTH || self.tries > MAX_TRIES {
            return None;
        }
        self.depth += 1;
        let n = self.construct();
        self.depth -= 1;
        n
    }

    fn construct(&mut self) -> Option<Node> {
        self.i += 1; // '$'
        if let Some(n) = self.int() {
            return Some(Node::Stop {
                index: n,
                children: Vec::new(),
            });
        }
        if let Some(name) = self.var_name() {
            return Some(Node::Var {
                name,
                default: None,
                transform: None,
            });
        }
        if self.peek() != Some(b'{') {
            return None;
        }
        self.i += 1;
        if let Some(index) = self.int() {
            match self.peek()? {
                b'}' => {
                    self.i += 1;
                    Some(Node::Stop {
                        index,
                        children: Vec::new(),
                    })
                }
                b':' => {
                    self.i += 1;
                    let children = self.nodes(true);
                    if self.peek() != Some(b'}') {
                        return None;
                    }
                    self.i += 1;
                    Some(Node::Stop { index, children })
                }
                b'|' => {
                    self.i += 1;
                    let options = self.choice()?;
                    Some(Node::Choice { index, options })
                }
                b'/' => {
                    self.transform()?;
                    Some(Node::Stop {
                        index,
                        children: Vec::new(),
                    })
                }
                _ => None,
            }
        } else {
            let name = self.var_name()?;
            match self.peek()? {
                b'}' => {
                    self.i += 1;
                    Some(Node::Var {
                        name,
                        default: None,
                        transform: None,
                    })
                }
                b':' => {
                    self.i += 1;
                    let d = self.nodes(true);
                    if self.peek() != Some(b'}') {
                        return None;
                    }
                    self.i += 1;
                    Some(Node::Var {
                        name,
                        default: Some(d),
                        transform: None,
                    })
                }
                b'/' => {
                    let t = self.transform()?;
                    Some(Node::Var {
                        name,
                        default: None,
                        transform: t,
                    })
                }
                _ => None,
            }
        }
    }

    /// `a,b,c|}` after `${n|`.
    fn choice(&mut self) -> Option<Vec<String>> {
        let mut opts = vec![String::new()];
        loop {
            let c = self.peek()?;
            match c {
                b'\\' => {
                    let n = self.s.get(self.i + 1).copied()?;
                    if matches!(n, b',' | b'|' | b'\\' | b'$' | b'}') {
                        opts.last_mut()?.push(n as char);
                        self.i += 2;
                    } else {
                        opts.last_mut()?.push('\\');
                        self.i += 1;
                    }
                }
                b',' => {
                    opts.push(String::new());
                    self.i += 1;
                }
                b'|' if self.s.get(self.i + 1) == Some(&b'}') => {
                    self.i += 2;
                    return Some(opts);
                }
                _ => {
                    let st = self.i;
                    self.i += 1;
                    while self.i < self.s.len() && !self.src.is_char_boundary(self.i) {
                        self.i += 1;
                    }
                    opts.last_mut()?.push_str(&self.src[st..self.i]);
                }
            }
        }
    }

    /// `/regex/format/flags}`: `Some(None)` when it is well formed but the
    /// regex is invalid (the variable is then inserted as it is).
    fn transform(&mut self) -> Option<Option<Transform>> {
        let mut parts: Vec<String> = vec![String::new()];
        self.i += 1; // first '/'
        let mut depth = 0;
        while let Some(c) = self.peek() {
            match c {
                b'\\' if parts.len() < 3 => {
                    // Escapes stay for the regex / format parsers, except "\/".
                    let n = *self.s.get(self.i + 1)?;
                    let cur = parts.last_mut()?;
                    if n == b'/' {
                        cur.push('/');
                        self.i += 2;
                        continue;
                    }
                    cur.push('\\');
                    self.i += 1;
                    continue;
                }
                b'/' if depth == 0 && parts.len() < 3 => parts.push(String::new()),
                b'{' => {
                    depth += 1;
                    parts.last_mut()?.push('{');
                }
                b'}' if depth > 0 => {
                    depth -= 1;
                    parts.last_mut()?.push('}');
                }
                b'}' if parts.len() == 3 => {
                    self.i += 1;
                    let flags = &parts[2];
                    let re = regex::RegexBuilder::new(&parts[0])
                        .case_insensitive(flags.contains('i'))
                        .multi_line(flags.contains('m'))
                        .build()
                        .ok();
                    return Some(re.map(|regex| Transform {
                        regex,
                        format: parse_format(&parts[1]),
                        global: flags.contains('g'),
                    }));
                }
                b'}' => return None,
                _ => {
                    let st = self.i;
                    self.i += 1;
                    while self.i < self.s.len() && !self.src.is_char_boundary(self.i) {
                        self.i += 1;
                    }
                    parts.last_mut()?.push_str(&self.src[st..self.i]);
                    continue;
                }
            }
            self.i += 1;
        }
        None
    }
}

/// Parses a snippet body (never fails: unparsable `$` constructs are text).
pub fn parse(src: &str) -> Vec<Node> {
    let mut p = Parser {
        s: src.as_bytes(),
        src,
        i: 0,
        depth: 0,
        tries: 0,
    };
    let mut out = p.nodes(false);
    // A stray '}' at top level ends `nodes(false)`? No: only in braces.
    // Merge adjacent texts produced by literal '$' fallbacks.
    let mut merged: Vec<Node> = Vec::with_capacity(out.len());
    for n in out.drain(..) {
        match (merged.last_mut(), n) {
            (Some(Node::Text(a)), Node::Text(b)) => a.push_str(&b),
            (_, n) => merged.push(n),
        }
    }
    merged
}

/// Text and tab stops of an expanded snippet. Ranges are byte offsets in
/// `text`. `stops` is in navigation order (1, 2, ..., then 0); each entry
/// lists every range of that stop (mirrors).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Expansion {
    pub text: String,
    pub stops: Vec<(u32, Vec<Range<usize>>)>,
}

impl Expansion {
    /// Shifts every range by `by` bytes (where the text was inserted).
    pub fn shifted(&self, by: usize) -> Vec<(u32, Vec<Range<usize>>)> {
        self.stops
            .iter()
            .map(|(i, rs)| (*i, rs.iter().map(|r| r.start + by..r.end + by).collect()))
            .collect()
    }
}

struct Ctx<'a> {
    vars: &'a dyn Fn(&str) -> Option<String>,
    indent: &'a str,
    newline: &'a str,
    defaults: HashMap<u32, Vec<Node>>,
    stops: HashMap<u32, Vec<Range<usize>>>,
    /// Stops being rendered (a mirror inside its own placeholder is text).
    active: Vec<u32>,
    steps: u32,
}

fn push_text(out: &mut String, t: &str, c: &Ctx) {
    let mut first = true;
    for part in t.split('\n') {
        if !first {
            out.push_str(c.newline);
            out.push_str(c.indent);
        }
        first = false;
        out.push_str(part.strip_suffix('\r').unwrap_or(part));
    }
}

fn collect_defaults(nodes: &[Node], d: &mut HashMap<u32, Vec<Node>>) {
    for n in nodes {
        match n {
            Node::Stop { index, children } => {
                if !children.is_empty() {
                    d.entry(*index).or_insert_with(|| children.clone());
                }
                collect_defaults(children, d);
            }
            Node::Choice { index, options } => {
                d.entry(*index).or_insert_with(|| {
                    vec![Node::Text(options.first().cloned().unwrap_or_default())]
                });
            }
            Node::Var {
                default: Some(ch), ..
            } => collect_defaults(ch, d),
            _ => {}
        }
    }
}

fn render(nodes: &[Node], out: &mut String, c: &mut Ctx) {
    for n in nodes {
        c.steps += 1;
        if out.len() > MAX_OUTPUT || c.steps > MAX_TRIES * 10 {
            return;
        }
        match n {
            Node::Text(t) => push_text(out, t, c),
            Node::Stop { index, children } => {
                let start = out.len();
                if !c.active.contains(index) {
                    let body = if children.is_empty() {
                        c.defaults.get(index).cloned().unwrap_or_default()
                    } else {
                        children.clone()
                    };
                    c.active.push(*index);
                    render(&body, out, c);
                    c.active.pop();
                }
                c.stops.entry(*index).or_default().push(start..out.len());
            }
            Node::Choice { index, options } => {
                let start = out.len();
                push_text(out, options.first().map_or("", String::as_str), c);
                c.stops.entry(*index).or_default().push(start..out.len());
            }
            Node::Var {
                name,
                default,
                transform,
            } => match (c.vars)(name) {
                Some(v) => {
                    let v = match transform {
                        Some(t) => t.apply(&v),
                        None => v,
                    };
                    push_text(out, &v, c)
                }
                None => match default {
                    Some(d) => render(d, out, c),
                    None => push_text(out, name, c),
                },
            },
        }
    }
}

/// Expands `nodes`: `vars` resolves variables (unknown ones insert their
/// default or their name), every `\n` becomes `newline` + `indent`.
pub fn expand(
    nodes: &[Node],
    vars: &dyn Fn(&str) -> Option<String>,
    indent: &str,
    newline: &str,
) -> Expansion {
    let mut defaults = HashMap::new();
    collect_defaults(nodes, &mut defaults);
    let mut c = Ctx {
        vars,
        indent,
        newline,
        defaults,
        stops: HashMap::new(),
        active: Vec::new(),
        steps: 0,
    };
    let mut text = String::new();
    render(nodes, &mut text, &mut c);
    let mut stops: Vec<(u32, Vec<Range<usize>>)> = c.stops.into_iter().collect();
    for s in &mut stops {
        s.1.sort_by_key(|r| (r.start, r.end));
        s.1.dedup();
    }
    stops.sort_by_key(|s| if s.0 == 0 { u32::MAX } else { s.0 });
    if !stops.iter().any(|s| s.0 == 0) {
        let end = text.len();
        stops.push((0, std::iter::once(end..end).collect()));
    }
    Expansion { text, stops }
}

/// Text of `nodes` with no tab stops (for previews).
pub fn plain_text(body: &str) -> String {
    expand(&parse(body), &|_| None, "", "\n").text
}

// ----------------------------------------------------------------------
// Variables
// ----------------------------------------------------------------------

/// What the standard variables are computed from.
#[derive(Clone, Debug, Default)]
pub struct VarContext {
    pub file_path: Option<std::path::PathBuf>,
    pub selected_text: String,
    pub current_line: String,
    pub current_word: String,
    /// 0-based line of the caret.
    pub line_index: u64,
    pub clipboard: Option<String>,
    /// Seconds since the Unix epoch and the local UTC offset.
    pub now_unix: i64,
    pub utc_offset_secs: i64,
    pub line_comment: Option<String>,
    pub block_comment: Option<(String, String)>,
}

const MONTHS: [&str; 12] = [
    "enero",
    "febrero",
    "marzo",
    "abril",
    "mayo",
    "junio",
    "julio",
    "agosto",
    "septiembre",
    "octubre",
    "noviembre",
    "diciembre",
];
const DAYS: [&str; 7] = [
    "lunes",
    "martes",
    "miércoles",
    "jueves",
    "viernes",
    "sábado",
    "domingo",
];

/// (year, month 1-12, day 1-31) of a day count since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn pseudo_random(seed: &mut u64) -> u64 {
    // xorshift64*: only for $RANDOM / $UUID, not security.
    *seed ^= *seed >> 12;
    *seed ^= *seed << 25;
    *seed ^= *seed >> 27;
    seed.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

impl VarContext {
    /// Value of a standard variable (`None` if unknown or unavailable).
    pub fn get(&self, name: &str) -> Option<String> {
        let local = self.now_unix + self.utc_offset_secs;
        let days = local.div_euclid(86_400);
        let secs = local.rem_euclid(86_400);
        let (y, mo, d) = civil_from_days(days);
        let wd = (days + 3).rem_euclid(7) as usize; // 1970-01-01 was a Thursday
        let mut seed =
            (self.now_unix as u64) ^ 0x9E37_79B9_7F4A_7C15 ^ (std::process::id() as u64) << 17;
        let path = self.file_path.as_deref();
        Some(match name {
            "TM_FILENAME" => path?.file_name()?.to_string_lossy().into_owned(),
            "TM_FILENAME_BASE" => path?.file_stem()?.to_string_lossy().into_owned(),
            "TM_DIRECTORY" => path?.parent()?.to_string_lossy().into_owned(),
            "TM_FILEPATH" => path?.to_string_lossy().into_owned(),
            "RELATIVE_FILEPATH" => path?.file_name()?.to_string_lossy().into_owned(),
            "TM_SELECTED_TEXT" | "SELECTION" => self.selected_text.clone(),
            "TM_CURRENT_LINE" => self.current_line.clone(),
            "TM_CURRENT_WORD" => self.current_word.clone(),
            "TM_LINE_INDEX" => self.line_index.to_string(),
            "TM_LINE_NUMBER" => (self.line_index + 1).to_string(),
            "CLIPBOARD" => self.clipboard.clone()?,
            "CURRENT_YEAR" => y.to_string(),
            "CURRENT_YEAR_SHORT" => format!("{:02}", y.rem_euclid(100)),
            "CURRENT_MONTH" => format!("{mo:02}"),
            "CURRENT_MONTH_NAME" => capitalize(MONTHS[mo as usize - 1]),
            "CURRENT_MONTH_NAME_SHORT" => capitalize(&MONTHS[mo as usize - 1][..3]),
            "CURRENT_DATE" => format!("{d:02}"),
            "CURRENT_DAY_NAME" => capitalize(DAYS[wd]),
            "CURRENT_DAY_NAME_SHORT" => capitalize(&DAYS[wd].chars().take(3).collect::<String>()),
            "CURRENT_HOUR" => format!("{:02}", secs / 3600),
            "CURRENT_MINUTE" => format!("{:02}", secs / 60 % 60),
            "CURRENT_SECOND" => format!("{:02}", secs % 60),
            "CURRENT_SECONDS_UNIX" => self.now_unix.to_string(),
            "CURRENT_TIMEZONE_OFFSET" => {
                let o = self.utc_offset_secs;
                let sign = if o < 0 { '-' } else { '+' };
                format!("{sign}{:02}:{:02}", o.abs() / 3600, o.abs() / 60 % 60)
            }
            "RANDOM" => format!("{:06}", pseudo_random(&mut seed) % 1_000_000),
            "RANDOM_HEX" => format!("{:06x}", pseudo_random(&mut seed) & 0xFF_FFFF),
            "UUID" => {
                let a = pseudo_random(&mut seed);
                let b = pseudo_random(&mut seed);
                format!(
                    "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
                    a >> 32,
                    (a >> 16) & 0xFFFF,
                    a & 0xFFF,
                    0x8000 | ((b >> 48) & 0x3FFF),
                    b & 0xFFFF_FFFF_FFFF
                )
            }
            "LINE_COMMENT" => self.line_comment.clone()?,
            "BLOCK_COMMENT_START" => self.block_comment.as_ref()?.0.clone(),
            "BLOCK_COMMENT_END" => self.block_comment.as_ref()?.1.clone(),
            _ => return None,
        })
    }
}

/// Local UTC offset in seconds now (0 if unknown).
pub fn local_utc_offset() -> i64 {
    imp::offset()
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

    pub fn offset() -> i64 {
        // SAFETY: plain Win32 call filling a local struct.
        unsafe {
            let mut tz: TIME_ZONE_INFORMATION = std::mem::zeroed();
            let r = GetTimeZoneInformation(&mut tz);
            let bias = match r {
                2 => tz.Bias + tz.DaylightBias,
                1 => tz.Bias + tz.StandardBias,
                0 => tz.Bias,
                _ => return 0,
            };
            -(bias as i64) * 60
        }
    }
}

#[cfg(unix)]
mod imp {
    pub fn offset() -> i64 {
        // SAFETY: localtime_r writes into the local `tm`.
        unsafe {
            let t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&t, &mut tm).is_null() {
                return 0;
            }
            tm.tm_gmtoff as i64
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    pub fn offset() -> i64 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exp(src: &str) -> Expansion {
        expand(
            &parse(src),
            &|v| (v == "TM_FILENAME").then(|| "main.rs".to_string()),
            "    ",
            "\n",
        )
    }

    fn stop_texts(e: &Expansion) -> Vec<(u32, Vec<&str>)> {
        e.stops
            .iter()
            .map(|(i, rs)| (*i, rs.iter().map(|r| &e.text[r.clone()]).collect()))
            .collect()
    }

    /// Unclosed and deeply nested placeholders end soon and as text.
    #[test]
    fn hostile_snippets_are_bounded() {
        let t = std::time::Instant::now();
        assert_eq!(plain_text(&"${1:".repeat(35)).len(), 35 * 4);
        plain_text(&"${1:".repeat(100_000));
        let deep = format!("{}x{}", "${1:".repeat(20_000), "}".repeat(20_000));
        plain_text(&deep);
        assert!(t.elapsed().as_secs() < 10);
    }

    #[test]
    fn tab_stops_placeholders_and_final_caret() {
        let e = exp("fn ${1:nombre}(${2}) {\n\t$0\n}");
        assert_eq!(e.text, "fn nombre() {\n    \t\n    }");
        assert_eq!(
            stop_texts(&e),
            vec![(1, vec!["nombre"]), (2, vec![""]), (0, vec![""])]
        );
        assert_eq!(e.stops[2].1[0].start, "fn nombre() {\n    \t".len());
        // Without $0 the end of the snippet is the final stop.
        let e = exp("a$1b");
        assert_eq!(
            e.stops.last().unwrap(),
            &(0, std::iter::once(2..2).collect())
        );
    }

    #[test]
    fn mirrors_nested_choices_and_escapes() {
        let e = exp("${1:x} = $1 + ${2:a ${3:b}} \\$5 \\} ${4|uno,dos\\,tres|}");
        assert_eq!(e.text, "x = x + a b $5 } uno");
        assert_eq!(
            stop_texts(&e),
            vec![
                (1, vec!["x", "x"]),
                (2, vec!["a b"]),
                (3, vec!["b"]),
                (4, vec!["uno"]),
                (0, vec![""])
            ]
        );
        assert_eq!(
            parse("${1|a,b\\,c|}"),
            vec![Node::Choice {
                index: 1,
                options: vec!["a".into(), "b,c".into()]
            }]
        );
        // Mirror written before its placeholder gets its text too.
        let e = exp("$1 ${1:hola}");
        assert_eq!(e.text, "hola hola");
    }

    #[test]
    fn variables_defaults_and_transforms() {
        let e =
            exp("// $TM_FILENAME ${TM_SELECTED_TEXT:nada} ${UNKNOWN} ${TM_FILENAME/(.*)\\.rs/$1/}");
        assert_eq!(e.text, "// main.rs nada UNKNOWN main");
        let e = exp("${TM_FILENAME/(\\w+)\\.(rs)/${1:/upcase}_${2:/capitalize}${3:?si:no}/} ${TM_FILENAME/a/b/g}");
        assert_eq!(e.text, "MAIN_Rsno mbin.rs");
        let e = exp("${TM_FILENAME/[/x/}");
        assert_eq!(e.text, "main.rs", "invalid regex: untransformed");
        // Lone or invalid dollars stay literal; unicode survives.
        let e = exp("cost: $ 5 ${ ñandú 😀 ${1:é}");
        assert_eq!(e.text, "cost: $ 5 ${ ñandú 😀 é");
    }

    #[test]
    fn standard_variables() {
        let c = VarContext {
            file_path: Some(std::path::PathBuf::from("dir").join("informe.txt")),
            // 2026-11-30 13:05:09 UTC, a Monday; +01:00.
            now_unix: 1_796_043_909,
            utc_offset_secs: 3600,
            line_index: 4,
            ..Default::default()
        };
        assert_eq!(c.get("TM_FILENAME_BASE").as_deref(), Some("informe"));
        assert_eq!(c.get("TM_LINE_NUMBER").as_deref(), Some("5"));
        assert_eq!(c.get("CURRENT_YEAR").as_deref(), Some("2026"));
        assert_eq!(c.get("CURRENT_MONTH").as_deref(), Some("11"));
        assert_eq!(c.get("CURRENT_DATE").as_deref(), Some("30"));
        assert_eq!(c.get("CURRENT_HOUR").as_deref(), Some("14"));
        assert_eq!(c.get("CURRENT_MONTH_NAME").as_deref(), Some("Noviembre"));
        assert_eq!(c.get("CURRENT_DAY_NAME").as_deref(), Some("Lunes"));
        assert_eq!(c.get("CURRENT_TIMEZONE_OFFSET").as_deref(), Some("+01:00"));
        assert_eq!(c.get("UUID").unwrap().len(), 36);
        assert!(c.get("CLIPBOARD").is_none());
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    }
}
