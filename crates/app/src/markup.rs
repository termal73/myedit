//! Markdown and HTML text helpers, without any UI: the Markdown editing
//! commands of Editar › Markdown / HTML (bold, headings, lists, links,
//! tables, table formatter, table of contents) and the conversions of
//! Convertir › Markdown y HTML (Markdown → HTML / texto, HTML → Markdown /
//! texto).
//!
//! Markdown → HTML uses `pulldown-cmark`; HTML is read by a small tolerant
//! parser of our own (no browser engine): tags, attributes, entities,
//! comments, `script`/`style` skipped, unclosed and stray tags forgiven.
//! The result is an approximation meant for prose (headings, paragraphs,
//! emphasis, links, images, lists, quotes, code, tables).

use std::collections::HashMap;
use std::fmt::Write as _;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// Deepest HTML nesting rendered as structure (deeper content is kept as
/// plain text, so hostile input cannot exhaust the stack).
const MAX_DEPTH: usize = 200;

// ----------------------------------------------------------------------
// Inline styles
// ----------------------------------------------------------------------

/// An inline Markdown style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inline {
    Bold,
    Italic,
    Code,
    Strike,
}

impl Inline {
    fn marker(self) -> &'static str {
        match self {
            Inline::Bold => "**",
            Inline::Italic => "*",
            Inline::Code => "`",
            Inline::Strike => "~~",
        }
    }
}

/// Toggles `style` on `sel`: removes the markers when `sel` is already
/// wrapped in them, otherwise wraps it. Returns the new text and, for an
/// empty selection, where the caret goes (between the markers).
pub fn toggle_inline(sel: &str, style: Inline) -> (String, Option<usize>) {
    let m = style.marker();
    if sel.is_empty() {
        return (format!("{m}{m}"), Some(m.len()));
    }
    let wrapped = sel.len() >= 2 * m.len() && sel.starts_with(m) && sel.ends_with(m);
    // "**x**" is bold, not italic inside italic.
    let italic_of_bold =
        style == Inline::Italic && sel.starts_with("**") && !sel.starts_with("***");
    if wrapped && !italic_of_bold {
        (sel[m.len()..sel.len() - m.len()].to_string(), None)
    } else {
        (format!("{m}{sel}{m}"), None)
    }
}

/// Removes inline formatting (bold, italic, strike, code) from `text`.
pub fn clear_formatting(text: &str) -> String {
    let mut s = text.to_string();
    for (re, rep) in [
        (r"\*\*\*(.+?)\*\*\*", "$1"),
        (r"\*\*(.+?)\*\*", "$1"),
        (r"__(.+?)__", "$1"),
        (r"~~(.+?)~~", "$1"),
        (r"`([^`]+)`", "$1"),
        (r"\*([^*\s][^*]*?)\*", "$1"),
        (r"(^|[^\w])_([^_\s][^_]*?)_([^\w]|$)", "$1$2$3"),
    ] {
        let re = regex::Regex::new(re).expect("valid regex");
        s = re.replace_all(&s, rep).into_owned();
    }
    s
}

/// `[text](url)` → `text` (images `![alt](src)` are kept).
pub fn remove_links(text: &str) -> String {
    let re = regex::Regex::new(r#"\[([^\]]*)\]\(([^)\s]*)(?:\s+"[^"]*")?\)"#).expect("valid regex");
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for c in re.captures_iter(text) {
        let m = c.get(0).expect("whole match");
        if text[..m.start()].ends_with('!') {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        out.push_str(c.get(1).map_or("", |t| t.as_str()));
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

/// A link around `sel`: `[sel](url)`; the caret goes to the URL part
/// (`url` empty) or after the link.
pub fn link(sel: &str, url: &str, image: bool) -> (String, usize) {
    let bang = if image { "!" } else { "" };
    let label = if sel.is_empty() {
        if image {
            "imagen"
        } else {
            "texto"
        }
    } else {
        sel
    };
    let s = format!("{bang}[{label}]({url})");
    let caret = if url.is_empty() { s.len() - 1 } else { s.len() };
    (s, caret)
}

// ----------------------------------------------------------------------
// Line (block) styles
// ----------------------------------------------------------------------

/// Splits `block` into lines keeping each line's ending.
fn split_keep(block: &str) -> Vec<(&str, &str)> {
    let mut v = Vec::new();
    let mut rest = block;
    while !rest.is_empty() {
        match rest.find('\n') {
            Some(i) => {
                let (line, nl) = if i > 0 && rest.as_bytes()[i - 1] == b'\r' {
                    (&rest[..i - 1], &rest[i - 1..=i])
                } else {
                    (&rest[..i], &rest[i..=i])
                };
                v.push((line, nl));
                rest = &rest[i + 1..];
            }
            None => {
                v.push((rest, ""));
                rest = "";
            }
        }
    }
    if v.is_empty() {
        v.push(("", ""));
    }
    v
}

fn map_lines(block: &str, mut f: impl FnMut(usize, &str) -> String) -> String {
    let mut out = String::with_capacity(block.len() + 16);
    for (i, (line, nl)) in split_keep(block).into_iter().enumerate() {
        out.push_str(&f(i, line));
        out.push_str(nl);
    }
    out
}

/// Leading indentation and the rest of `line`.
fn indent_of(line: &str) -> (&str, &str) {
    let n = line.len() - line.trim_start_matches([' ', '\t']).len();
    line.split_at(n)
}

fn strip_heading(line: &str) -> &str {
    let t = line.trim_start_matches(' ');
    let hashes = t.len() - t.trim_start_matches('#').len();
    if (1..=6).contains(&hashes) {
        let rest = &t[hashes..];
        if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
            return rest.trim_start();
        }
    }
    line
}

/// Sets the lines of `block` as heading `level` (0: plain paragraph).
pub fn set_heading(block: &str, level: u8) -> String {
    map_lines(block, |_, line| {
        let text = strip_heading(line);
        if level == 0 || text.trim().is_empty() {
            text.to_string()
        } else {
            format!("{} {}", "#".repeat(level.min(6) as usize), text)
        }
    })
}

/// Bullet marker of `rest` (`- `, `* `, `+ `), if any.
fn bullet_len(rest: &str) -> Option<usize> {
    let b = rest.as_bytes();
    (b.len() >= 2 && matches!(b[0], b'-' | b'*' | b'+') && b[1] == b' ').then_some(2)
}

/// Number marker of `rest` (`12. `, `3) `), if any.
fn number_len(rest: &str) -> Option<usize> {
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let b = rest.as_bytes();
    (digits > 0
        && digits < 10
        && b.len() > digits + 1
        && matches!(b[digits], b'.' | b')')
        && b[digits + 1] == b' ')
        .then_some(digits + 2)
}

/// Adds `prefix` to every non-empty line of `block`, or removes it when
/// all of them already have it (block quotes).
pub fn toggle_quote(block: &str) -> String {
    let lines = split_keep(block);
    let all = lines
        .iter()
        .filter(|(l, _)| !l.trim().is_empty())
        .all(|(l, _)| l.trim_start().starts_with('>'));
    map_lines(block, |_, line| {
        if line.trim().is_empty() {
            line.to_string()
        } else if all {
            let (ind, rest) = indent_of(line);
            let r = rest.strip_prefix('>').unwrap_or(rest);
            format!("{ind}{}", r.strip_prefix(' ').unwrap_or(r))
        } else {
            format!("> {line}")
        }
    })
}

/// Bulleted list on / off for the lines of `block` (numbered lines become
/// bullets).
pub fn toggle_bullets(block: &str) -> String {
    let lines = split_keep(block);
    let all = lines
        .iter()
        .filter(|(l, _)| !l.trim().is_empty())
        .all(|(l, _)| bullet_len(indent_of(l).1).is_some());
    map_lines(block, |_, line| {
        if line.trim().is_empty() {
            return line.to_string();
        }
        let (ind, rest) = indent_of(line);
        if all {
            format!("{ind}{}", &rest[bullet_len(rest).unwrap_or(0)..])
        } else {
            let rest = &rest[number_len(rest).unwrap_or(0)..];
            format!("{ind}- {rest}")
        }
    })
}

/// Numbered list on / off for the lines of `block` (bullets become
/// numbers, 1, 2, 3...).
pub fn toggle_numbering(block: &str) -> String {
    let lines = split_keep(block);
    let all = lines
        .iter()
        .filter(|(l, _)| !l.trim().is_empty())
        .all(|(l, _)| number_len(indent_of(l).1).is_some());
    let mut n = 0;
    map_lines(block, |_, line| {
        if line.trim().is_empty() {
            return line.to_string();
        }
        let (ind, rest) = indent_of(line);
        if all {
            format!("{ind}{}", &rest[number_len(rest).unwrap_or(0)..])
        } else {
            n += 1;
            let rest = &rest[bullet_len(rest).unwrap_or(0)..];
            format!("{ind}{n}. {rest}")
        }
    })
}

/// Wraps `block` in a fenced code block, or unwraps it when it already is
/// one. `nl`: the document's line break.
pub fn toggle_code_block(block: &str, nl: &str) -> String {
    let lines = split_keep(block);
    let fence = |l: &str| l.trim_start().starts_with("```") || l.trim_start().starts_with("~~~");
    if lines.len() >= 2 && fence(lines[0].0) && fence(lines[lines.len() - 1].0) {
        let mut out = String::new();
        for (l, e) in &lines[1..lines.len() - 1] {
            out.push_str(l);
            out.push_str(e);
        }
        // Keep the block's own final line break.
        let last_nl = lines[lines.len() - 1].1;
        if !last_nl.is_empty() && !out.ends_with('\n') {
            out.push_str(last_nl);
        } else if last_nl.is_empty() {
            while out.ends_with('\n') || out.ends_with('\r') {
                out.pop();
            }
        }
        out
    } else {
        let trailing = if block.ends_with('\n') { nl } else { "" };
        let body = block.strip_suffix('\n').unwrap_or(block);
        let body = body.strip_suffix('\r').unwrap_or(body);
        format!("```{nl}{body}{nl}```{trailing}")
    }
}

/// An empty table of `rows` body rows and `cols` columns.
pub fn table(rows: usize, cols: usize, nl: &str) -> String {
    let cols = cols.clamp(1, 64);
    let rows = rows.clamp(1, 1000);
    let mut s = String::new();
    let head: Vec<String> = (1..=cols).map(|c| format!("Columna {c}")).collect();
    s += &format!("| {} |{nl}", head.join(" | "));
    s += &format!(
        "| {} |{nl}",
        head.iter()
            .map(|h| "-".repeat(h.chars().count()))
            .collect::<Vec<_>>()
            .join(" | ")
    );
    for _ in 0..rows {
        s += &format!(
            "| {} |{nl}",
            head.iter()
                .map(|h| " ".repeat(h.chars().count()))
                .collect::<Vec<_>>()
                .join(" | ")
        );
    }
    s
}

/// Splits a table row into cells (`\|` stays in the cell).
fn table_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = if t.ends_with('|') && !t.ends_with("\\|") {
        &t[..t.len() - 1]
    } else {
        t
    };
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut esc = false;
    for c in t.chars() {
        if esc {
            cur.push(c);
            esc = false;
        } else if c == '\\' {
            cur.push(c);
            esc = true;
        } else if c == '|' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Align {
    None,
    Left,
    Center,
    Right,
}

fn parse_align(cell: &str) -> Option<Align> {
    let c = cell.trim();
    if c.is_empty() || !c.chars().all(|ch| matches!(ch, '-' | ':')) || !c.contains('-') {
        return None;
    }
    Some(match (c.starts_with(':'), c.ends_with(':')) {
        (true, true) => Align::Center,
        (true, false) => Align::Left,
        (false, true) => Align::Right,
        _ => Align::None,
    })
}

fn width(s: &str) -> usize {
    s.chars().count()
}

/// Aligns the pipes of a Markdown table (the lines of `block`). `None` if
/// `block` is not a table (fewer than two `|` rows or no separator row).
pub fn format_table(block: &str) -> Option<String> {
    let lines = split_keep(block);
    let nl = lines
        .iter()
        .map(|l| l.1)
        .find(|e| !e.is_empty())
        .unwrap_or("\n");
    let rows: Vec<&str> = lines
        .iter()
        .map(|l| l.0)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if rows.len() < 2 || !rows.iter().all(|r| r.contains('|')) {
        return None;
    }
    let mut cells: Vec<Vec<String>> = rows.iter().map(|r| table_cells(r)).collect();
    let aligns: Vec<Align> = {
        let sep = &cells[1];
        let a: Option<Vec<Align>> = sep.iter().map(|c| parse_align(c)).collect();
        a?
    };
    let ncols = cells
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .max(aligns.len());
    for r in &mut cells {
        r.resize(ncols, String::new());
    }
    let mut widths = vec![3usize; ncols];
    for (i, r) in cells.iter().enumerate() {
        if i == 1 {
            continue;
        }
        for (c, cell) in r.iter().enumerate() {
            widths[c] = widths[c].max(width(cell));
        }
    }
    let mut out = String::new();
    for (i, r) in cells.iter().enumerate() {
        out.push('|');
        for (c, cell) in r.iter().enumerate() {
            let w = widths[c];
            let al = aligns.get(c).copied().unwrap_or(Align::None);
            if i == 1 {
                let dashes = match al {
                    Align::None => "-".repeat(w),
                    Align::Left => format!(":{}", "-".repeat(w - 1)),
                    Align::Right => format!("{}:", "-".repeat(w - 1)),
                    Align::Center => format!(":{}:", "-".repeat(w - 2)),
                };
                let _ = write!(out, " {dashes} |");
            } else {
                let pad = w - width(cell);
                let (l, r) = match al {
                    Align::Right => (pad, 0),
                    Align::Center => (pad / 2, pad - pad / 2),
                    _ => (0, pad),
                };
                let _ = write!(out, " {}{cell}{} |", " ".repeat(l), " ".repeat(r));
            }
        }
        if i + 1 < cells.len() || block.ends_with('\n') {
            out.push_str(nl);
        }
    }
    Some(out)
}

/// GitHub-style anchor of a heading.
pub fn slug(title: &str) -> String {
    let mut s = String::new();
    for c in title.trim().chars() {
        if c.is_alphanumeric() || c == '_' || c == '-' {
            s.extend(c.to_lowercase());
        } else if c == ' ' {
            s.push('-');
        }
    }
    s
}

/// ATX headings of `md` (outside code fences): (level, title, line).
pub fn headings(md: &str) -> Vec<(u8, String, usize)> {
    let mut out = Vec::new();
    let mut fence: Option<&str> = None;
    for (n, line) in md.lines().enumerate() {
        let t = line.trim_start();
        if let Some(f) = fence {
            if t.starts_with(f) {
                fence = None;
            }
            continue;
        }
        if t.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if t.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        if line.len() - t.len() > 3 {
            continue; // indented code
        }
        let hashes = t.len() - t.trim_start_matches('#').len();
        if (1..=6).contains(&hashes) {
            let rest = &t[hashes..];
            if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                let title = rest.trim().trim_end_matches('#').trim_end();
                if !title.is_empty() {
                    out.push((hashes as u8, title.to_string(), n));
                }
            }
        }
    }
    out
}

/// A table of contents of the headings of `md` (links to their anchors),
/// indented from the shallowest level present.
pub fn toc(md: &str, nl: &str) -> String {
    let hs = headings(md);
    let Some(min) = hs.iter().map(|h| h.0).min() else {
        return String::new();
    };
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut s = String::new();
    for (level, title, _) in hs {
        let base = slug(&clear_formatting(&title));
        let n = seen.entry(base.clone()).or_insert(0);
        let anchor = if *n == 0 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };
        *n += 1;
        let indent = "  ".repeat((level - min) as usize);
        let label = clear_formatting(&remove_links(&title));
        let _ = write!(s, "{indent}- [{label}](#{anchor}){nl}");
    }
    s
}

// ----------------------------------------------------------------------
// Markdown → HTML / text
// ----------------------------------------------------------------------

fn md_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
}

/// The HTML of Markdown `md` (a fragment).
pub fn md_to_html(md: &str) -> String {
    let mut out = String::with_capacity(md.len() * 3 / 2);
    pulldown_cmark::html::push_html(&mut out, Parser::new_ext(md, md_options()));
    out
}

/// A whole HTML page with the HTML of `md` (UTF-8, readable styles).
pub fn md_to_html_page(md: &str, title: &str) -> String {
    let body = md_to_html(md);
    format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n\
<style>body{{font-family:sans-serif;max-width:52em;margin:2em auto;padding:0 1em;line-height:1.5}}\
pre,code{{background:#f4f4f4}}pre{{padding:.6em;overflow:auto}}\
table{{border-collapse:collapse}}td,th{{border:1px solid #ccc;padding:.2em .5em}}</style>\n\
</head>\n<body>\n{body}</body>\n</html>\n",
        escape_html(title)
    )
}

/// `&`, `<`, `>` and `"` as entities.
pub fn escape_html(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            c => o.push(c),
        }
    }
    o
}

/// The text of Markdown `md` without its markup (headings, emphasis,
/// links, code fences...); lists keep a bullet, tables become tab
/// separated rows.
pub fn md_to_text(md: &str) -> String {
    let mut out = String::with_capacity(md.len());
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut cell = 0usize;
    let block_break = |out: &mut String| {
        if !out.is_empty() && !out.ends_with("\n\n") {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
    };
    for ev in Parser::new_ext(md, md_options()) {
        match ev {
            Event::Start(Tag::Paragraph | Tag::Heading { .. } | Tag::CodeBlock(_)) => {
                if lists.is_empty() {
                    block_break(&mut out);
                }
            }
            Event::Start(Tag::List(first)) => {
                if lists.is_empty() {
                    block_break(&mut out);
                }
                lists.push(first);
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
            }
            Event::Start(Tag::Item) => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&"  ".repeat(lists.len().saturating_sub(1)));
                match lists.last_mut() {
                    Some(Some(n)) => {
                        let _ = write!(out, "{n}. ");
                        *n += 1;
                    }
                    _ => out.push_str("• "),
                }
            }
            Event::Start(Tag::TableRow | Tag::TableHead) => {
                cell = 0;
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Event::Start(Tag::TableCell) => {
                if cell > 0 {
                    out.push('\t');
                }
                cell += 1;
            }
            Event::Start(Tag::Table(_)) => block_break(&mut out),
            Event::Text(t) | Event::Code(t) => out.push_str(&t),
            Event::Html(_) | Event::InlineHtml(_) => {}
            Event::SoftBreak | Event::HardBreak => out.push('\n'),
            Event::Rule => {
                block_break(&mut out);
                out.push_str("――――――――\n");
            }
            Event::TaskListMarker(done) => out.push_str(if done { "[x] " } else { "[ ] " }),
            Event::FootnoteReference(r) => {
                let _ = write!(out, "[{r}]");
            }
            _ => {}
        }
    }
    let t = out.trim_end().to_string();
    if t.is_empty() {
        t
    } else {
        t + "\n"
    }
}

// ----------------------------------------------------------------------
// HTML → Markdown / text
// ----------------------------------------------------------------------

/// A parsed HTML node.
#[derive(Debug)]
enum Node {
    Text(String),
    Elem {
        tag: String,
        attrs: Vec<(String, String)>,
        kids: Vec<Node>,
    },
}

const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];
const RAW: &[&str] = &["script", "style", "textarea", "title"];

/// Decodes HTML character references.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[1..]
            .find(|c: char| c == ';' || c == '&' || c.is_whitespace())
            .map(|e| e + 1);
        let decoded = end
            .filter(|&e| rest.as_bytes().get(e) == Some(&b';') && e <= 32)
            .and_then(|e| {
                let name = &rest[1..e];
                let ch = if let Some(num) = name.strip_prefix('#') {
                    let v = if let Some(h) = num.strip_prefix(['x', 'X']) {
                        u32::from_str_radix(h, 16).ok()
                    } else {
                        num.parse().ok()
                    };
                    v.and_then(char::from_u32).map(String::from)
                } else {
                    named_entity(name).map(String::from)
                };
                ch.map(|c| (c, e + 1))
            });
        match decoded {
            Some((c, len)) => {
                out.push_str(&c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn named_entity(n: &str) -> Option<&'static str> {
    Some(match n {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "hellip" => "…",
        "mdash" => "—",
        "ndash" => "–",
        "laquo" => "«",
        "raquo" => "»",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "euro" => "€",
        "middot" => "·",
        "deg" => "°",
        "times" => "×",
        "aacute" => "á",
        "eacute" => "é",
        "iacute" => "í",
        "oacute" => "ó",
        "uacute" => "ú",
        "ntilde" => "ñ",
        "Aacute" => "Á",
        "Eacute" => "É",
        "Iacute" => "Í",
        "Oacute" => "Ó",
        "Uacute" => "Ú",
        "Ntilde" => "Ñ",
        "uuml" => "ü",
        "ccedil" => "ç",
        "iexcl" => "¡",
        "iquest" => "¿",
        _ => return None,
    })
}

fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let mut v = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        if start == i {
            i += 1;
            continue;
        }
        let name = s[start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let vs = i + 1;
                i = vs;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                value = decode_entities(&s[vs..i.min(b.len())]);
                i += 1;
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = decode_entities(&s[vs..i]);
            }
        }
        v.push((name, value));
    }
    v
}

/// Parses `html` into a forest of nodes (tolerant).
fn parse_html(html: &str) -> Vec<Node> {
    // Stack of open elements: (tag, attrs, kids).
    type Open = (String, Vec<(String, String)>, Vec<Node>);
    let mut stack: Vec<Open> = vec![(String::new(), Vec::new(), Vec::new())];
    let close = |stack: &mut Vec<Open>| {
        if stack.len() > 1 {
            let (tag, attrs, kids) = stack.pop().expect("open element");
            stack
                .last_mut()
                .expect("root")
                .2
                .push(Node::Elem { tag, attrs, kids });
        }
    };
    let mut rest = html;
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            stack
                .last_mut()
                .expect("root")
                .2
                .push(Node::Text(decode_entities(rest)));
            break;
        };
        if lt > 0 {
            stack
                .last_mut()
                .expect("root")
                .2
                .push(Node::Text(decode_entities(&rest[..lt])));
        }
        rest = &rest[lt..];
        // A "<" that cannot start a tag is text ("1 < 2").
        let starts_tag = rest
            .as_bytes()
            .get(1)
            .is_some_and(|&c| c.is_ascii_alphabetic() || matches!(c, b'/' | b'!' | b'?'));
        if !starts_tag {
            stack
                .last_mut()
                .expect("root")
                .2
                .push(Node::Text("<".into()));
            rest = &rest[1..];
            continue;
        }
        if let Some(r) = rest.strip_prefix("<!--") {
            rest = r.find("-->").map_or("", |e| &r[e + 3..]);
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            rest = rest.find('>').map_or("", |e| &rest[e + 1..]);
            continue;
        }
        let Some(gt) = rest.find('>') else {
            stack
                .last_mut()
                .expect("root")
                .2
                .push(Node::Text(decode_entities(rest)));
            break;
        };
        let inner = &rest[1..gt];
        rest = &rest[gt + 1..];
        if let Some(name) = inner.strip_prefix('/') {
            let name = name.trim().to_ascii_lowercase();
            if let Some(pos) = stack.iter().rposition(|(t, _, _)| *t == name) {
                if pos > 0 {
                    while stack.len() > pos {
                        close(&mut stack);
                    }
                }
            }
            continue;
        }
        let name_end = inner
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(inner.len());
        let tag = inner[..name_end].to_ascii_lowercase();
        if tag.is_empty() || !tag.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
            stack
                .last_mut()
                .expect("root")
                .2
                .push(Node::Text(format!("<{inner}>")));
            continue;
        }
        let attrs = parse_attrs(&inner[name_end..]);
        // Implied ends: a new <li>, <p>, <tr>, <td>/<th> closes the previous one.
        let implied: &[&str] = match tag.as_str() {
            "li" => &["li"],
            "p" => &["p"],
            "tr" => &["tr", "td", "th"],
            "td" | "th" => &["td", "th"],
            "dt" | "dd" => &["dt", "dd"],
            _ => &[],
        };
        if !implied.is_empty() {
            if let Some(pos) = stack
                .iter()
                .rposition(|(t, _, _)| implied.contains(&t.as_str()))
            {
                // Only within the current list / table.
                let barrier = stack.iter().rposition(|(t, _, _)| {
                    matches!(t.as_str(), "ul" | "ol" | "table" | "dl" | "tbody" | "thead")
                });
                if pos > 0 && barrier.is_none_or(|b| pos > b) {
                    while stack.len() > pos {
                        close(&mut stack);
                    }
                }
            }
        }
        if VOID.contains(&tag.as_str()) || inner.ends_with('/') {
            stack.last_mut().expect("root").2.push(Node::Elem {
                tag,
                attrs,
                kids: Vec::new(),
            });
            continue;
        }
        if RAW.contains(&tag.as_str()) {
            let end = format!("</{tag}");
            // In place: lowering the rest for each tag is quadratic.
            let found = rest.match_indices("</").map(|(p, _)| p).find(|&p| {
                rest.as_bytes()
                    .get(p..p + end.len())
                    .is_some_and(|b| b.eq_ignore_ascii_case(end.as_bytes()))
            });
            let (body, after) = match found {
                Some(e) => {
                    let after = rest[e..].find('>').map_or("", |g| &rest[e + g + 1..]);
                    (&rest[..e], after)
                }
                None => (rest, ""),
            };
            stack.last_mut().expect("root").2.push(Node::Elem {
                tag,
                attrs,
                kids: vec![Node::Text(body.to_string())],
            });
            rest = after;
            continue;
        }
        if stack.len() > MAX_DEPTH {
            continue; // deeper tags are flattened
        }
        stack.push((tag, attrs, Vec::new()));
    }
    while stack.len() > 1 {
        close(&mut stack);
    }
    stack.pop().map(|r| r.2).unwrap_or_default()
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> &'a str {
    attrs
        .iter()
        .find(|(n, _)| n == name)
        .map_or("", |(_, v)| v.as_str())
}

/// Collapses runs of whitespace into one space.
fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() && c != '\u{a0}' {
            space = true;
        } else {
            if space {
                out.push(' ');
                space = false;
            }
            out.push(c);
        }
    }
    if space {
        out.push(' ');
    }
    out
}

/// Escapes characters that would start Markdown syntax in text.
fn md_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '*' | '_' | '`' | '[' | ']' | '\\') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

struct MdWriter {
    /// Markdown (true) or plain text.
    md: bool,
}

impl MdWriter {
    fn text_of(&self, nodes: &[Node]) -> String {
        let mut s = String::new();
        for n in nodes {
            match n {
                Node::Text(t) => s.push_str(t),
                Node::Elem { tag, kids, .. } if !RAW.contains(&tag.as_str()) => {
                    s.push_str(&self.text_of(kids))
                }
                _ => {}
            }
        }
        s
    }

    /// Inline content of `nodes` (one paragraph).
    fn inline(&self, nodes: &[Node], pre: bool) -> String {
        let mut s = String::new();
        for n in nodes {
            match n {
                Node::Text(t) => {
                    if pre {
                        s.push_str(t)
                    } else if self.md {
                        s.push_str(&md_escape(&collapse_ws(t)))
                    } else {
                        s.push_str(&collapse_ws(t))
                    }
                }
                Node::Elem { tag, attrs, kids } => {
                    let inner = || self.inline(kids, pre);
                    let wrap = |m: &str| {
                        let i = inner();
                        let t = i.trim();
                        if t.is_empty() || !self.md {
                            i
                        } else {
                            // Markers hug the text; the spaces stay outside.
                            let lead = &i[..i.len() - i.trim_start().len()];
                            let trail = &i[i.trim_end().len()..];
                            format!("{lead}{m}{t}{m}{trail}")
                        }
                    };
                    match tag.as_str() {
                        "strong" | "b" => s.push_str(&wrap("**")),
                        "em" | "i" | "cite" => s.push_str(&wrap("*")),
                        "del" | "s" | "strike" => s.push_str(&wrap("~~")),
                        "code" | "kbd" | "samp" | "tt" => {
                            let t = self.text_of(kids);
                            if self.md && !pre {
                                let tick = if t.contains('`') { "`` " } else { "`" };
                                let end = if t.contains('`') { " ``" } else { "`" };
                                let _ = write!(s, "{tick}{t}{end}");
                            } else {
                                s.push_str(&t);
                            }
                        }
                        "a" => {
                            let href = attr(attrs, "href");
                            let i = inner();
                            if self.md && !href.is_empty() && !href.starts_with("javascript:") {
                                let _ = write!(s, "[{}]({})", i.trim(), href.replace(' ', "%20"));
                            } else {
                                s.push_str(&i);
                            }
                        }
                        "img" => {
                            let alt = attr(attrs, "alt");
                            let src = attr(attrs, "src");
                            if self.md && !src.is_empty() {
                                let _ = write!(s, "![{}]({})", alt, src.replace(' ', "%20"));
                            } else if !alt.is_empty() {
                                s.push_str(alt);
                            }
                        }
                        "br" => s.push_str(if self.md && !pre { "  \n" } else { "\n" }),
                        t if RAW.contains(&t) => {}
                        _ => s.push_str(&inner()),
                    }
                }
            }
        }
        s
    }

    fn is_block(tag: &str) -> bool {
        matches!(
            tag,
            "p" | "div"
                | "section"
                | "article"
                | "main"
                | "header"
                | "footer"
                | "nav"
                | "aside"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "ul"
                | "ol"
                | "li"
                | "blockquote"
                | "pre"
                | "hr"
                | "table"
                | "tr"
                | "dl"
                | "dt"
                | "dd"
                | "figure"
                | "figcaption"
                | "html"
                | "body"
                | "head"
                | "form"
                | "fieldset"
                | "address"
                | "details"
                | "summary"
        )
    }

    /// Block content of `nodes` as a list of blocks (each a Markdown /
    /// text chunk without the blank lines between blocks).
    fn blocks(&self, nodes: &[Node], out: &mut Vec<String>) {
        let mut inline_run: Vec<&Node> = Vec::new();
        let flush = |run: &mut Vec<&Node>, out: &mut Vec<String>| {
            if run.is_empty() {
                return;
            }
            let mut s = String::new();
            for n in run.iter() {
                s.push_str(&self.inline(std::slice::from_ref(*n), false));
            }
            let t = s.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
            run.clear();
        };
        for n in nodes {
            let Node::Elem { tag, attrs, kids } = n else {
                inline_run.push(n);
                continue;
            };
            if !Self::is_block(tag) {
                if tag != "head" && !RAW.contains(&tag.as_str()) {
                    inline_run.push(n);
                }
                continue;
            }
            flush(&mut inline_run, out);
            match tag.as_str() {
                "head" => {}
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    let level = tag.as_bytes()[1] - b'0';
                    let t = self.inline(kids, false);
                    let t = t.trim();
                    if !t.is_empty() {
                        if self.md {
                            out.push(format!("{} {}", "#".repeat(level as usize), t));
                        } else {
                            out.push(t.to_string());
                        }
                    }
                }
                "p" | "dt" | "dd" | "figcaption" | "summary" | "address" => {
                    let mut inner = Vec::new();
                    self.blocks(kids, &mut inner);
                    out.extend(inner);
                }
                "hr" => out.push(if self.md {
                    "---".into()
                } else {
                    "――――――――".into()
                }),
                "pre" => {
                    let code = self.inline(kids, true);
                    let code = code.trim_end_matches('\n');
                    let code = code.strip_prefix('\n').unwrap_or(code);
                    if self.md {
                        let lang = kids
                            .iter()
                            .find_map(|k| match k {
                                Node::Elem { tag, attrs, .. } if tag == "code" => {
                                    let c = attr(attrs, "class");
                                    c.split_whitespace()
                                        .find_map(|w| w.strip_prefix("language-"))
                                        .map(str::to_string)
                                }
                                _ => None,
                            })
                            .unwrap_or_default();
                        let fence = if code.contains("```") { "~~~~" } else { "```" };
                        out.push(format!("{fence}{lang}\n{code}\n{fence}"));
                    } else {
                        out.push(code.to_string());
                    }
                }
                "blockquote" => {
                    let mut inner = Vec::new();
                    self.blocks(kids, &mut inner);
                    let body = inner.join("\n\n");
                    if self.md {
                        out.push(
                            body.lines()
                                .map(|l| {
                                    if l.is_empty() {
                                        ">".to_string()
                                    } else {
                                        format!("> {l}")
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join("\n"),
                        );
                    } else {
                        out.push(body);
                    }
                }
                "ul" | "ol" => out.push(self.list(tag == "ol", attrs, kids)),
                "table" => {
                    if let Some(t) = self.table(kids) {
                        out.push(t);
                    }
                }
                _ => self.blocks(kids, out),
            }
        }
        flush(&mut inline_run, out);
    }

    fn list(&self, ordered: bool, attrs: &[(String, String)], kids: &[Node]) -> String {
        let mut n: u64 = attr(attrs, "start").parse().unwrap_or(1);
        let mut lines = Vec::new();
        for k in kids {
            let Node::Elem { tag, kids, .. } = k else {
                continue;
            };
            if tag != "li" {
                continue;
            }
            let marker = if ordered {
                let m = format!("{n}. ");
                n += 1;
                m
            } else if self.md {
                "- ".to_string()
            } else {
                "• ".to_string()
            };
            let mut inner = Vec::new();
            self.blocks(kids, &mut inner);
            let body = inner.join("\n");
            let pad = " ".repeat(marker.chars().count());
            for (i, l) in body.lines().enumerate() {
                if i == 0 {
                    lines.push(format!("{marker}{l}"));
                } else if l.is_empty() {
                    lines.push(String::new());
                } else {
                    lines.push(format!("{pad}{l}"));
                }
            }
            if body.is_empty() {
                lines.push(marker.trim_end().to_string());
            }
        }
        lines.join("\n")
    }

    fn rows<'a>(nodes: &'a [Node], out: &mut Vec<(bool, &'a [Node])>) {
        for n in nodes {
            if let Node::Elem { tag, kids, .. } = n {
                match tag.as_str() {
                    "tr" => out.push((
                        kids.iter()
                            .any(|k| matches!(k, Node::Elem { tag, .. } if tag == "th")),
                        kids,
                    )),
                    "thead" | "tbody" | "tfoot" => Self::rows(kids, out),
                    _ => {}
                }
            }
        }
    }

    fn table(&self, kids: &[Node]) -> Option<String> {
        let mut rows = Vec::new();
        Self::rows(kids, &mut rows);
        if rows.is_empty() {
            return None;
        }
        let cells: Vec<Vec<String>> = rows
            .iter()
            .map(|(_, r)| {
                r.iter()
                    .filter_map(|c| match c {
                        Node::Elem { tag, kids, .. } if tag == "td" || tag == "th" => {
                            let t = self.inline(kids, false);
                            Some(
                                t.trim()
                                    .replace("  \n", " ")
                                    .replace('\n', " ")
                                    .replace('|', "\\|"),
                            )
                        }
                        _ => None,
                    })
                    .collect()
            })
            .collect();
        let ncols = cells.iter().map(Vec::len).max().unwrap_or(0).max(1);
        if !self.md {
            return Some(
                cells
                    .iter()
                    .map(|r| r.join("\t"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        let mut s = String::new();
        let line = |r: &Vec<String>| {
            let mut r = r.clone();
            r.resize(ncols, String::new());
            format!("| {} |", r.join(" | "))
        };
        // The first row is the header (Markdown tables need one).
        s.push_str(&line(&cells[0]));
        s.push('\n');
        s.push_str(&format!("|{}", " --- |".repeat(ncols)));
        for r in &cells[1..] {
            s.push('\n');
            s.push_str(&line(r));
        }
        format_table(&s).or(Some(s))
    }

    fn render(&self, html: &str) -> String {
        let nodes = parse_html(html);
        let mut blocks = Vec::new();
        self.blocks(&nodes, &mut blocks);
        let s = blocks.join("\n\n");
        if s.is_empty() {
            s
        } else {
            s + "\n"
        }
    }
}

/// Markdown approximating `html`.
pub fn html_to_md(html: &str) -> String {
    MdWriter { md: true }.render(html)
}

/// The text of `html` (blocks separated by blank lines, lists with
/// bullets, table cells by tabs; scripts and styles dropped).
pub fn html_to_text(html: &str) -> String {
    MdWriter { md: false }.render(html)
}

/// Whether `text` looks like an HTML document or fragment (for the
/// preview of files without an extension).
pub fn looks_like_html(text: &str) -> bool {
    let t = text
        .trim_start()
        .get(..512.min(text.trim_start().len()))
        .unwrap_or("");
    let l = t.to_ascii_lowercase();
    l.starts_with("<!doctype html") || l.starts_with("<html") || l.contains("<body")
}

// ----------------------------------------------------------------------
// HTML editing (the same commands on HTML documents)
// ----------------------------------------------------------------------

impl Inline {
    fn tag(self) -> &'static str {
        match self {
            Inline::Bold => "strong",
            Inline::Italic => "em",
            Inline::Code => "code",
            Inline::Strike => "s",
        }
    }
}

/// [`toggle_inline`] for HTML: `<strong>sel</strong>` and back.
pub fn html_toggle_inline(sel: &str, style: Inline) -> (String, Option<usize>) {
    let t = style.tag();
    let (open, close) = (format!("<{t}>"), format!("</{t}>"));
    if sel.is_empty() {
        return (format!("{open}{close}"), Some(open.len()));
    }
    let low = sel.to_ascii_lowercase();
    if low.starts_with(&open) && low.ends_with(&close) && sel.len() >= open.len() + close.len() {
        (sel[open.len()..sel.len() - close.len()].to_string(), None)
    } else {
        (format!("{open}{sel}{close}"), None)
    }
}

/// Removes the inline tags (`b`, `strong`, `i`, `em`, `s`, `del`, `u`,
/// `code`, `mark`) of `text`.
pub fn html_clear_formatting(text: &str) -> String {
    let re = regex::Regex::new(r"(?i)</?(b|strong|i|em|s|del|strike|u|code|mark)(\s[^>]*)?>")
        .expect("valid regex");
    re.replace_all(text, "").into_owned()
}

/// `<a href="url">sel</a>` (or `<img>`); the caret goes inside the `href`
/// when `url` is empty.
pub fn html_link(sel: &str, url: &str, image: bool) -> (String, usize) {
    if image {
        let s = format!("<img src=\"{url}\" alt=\"{}\">", escape_html(sel));
        let caret = if url.is_empty() { 10 } else { s.len() };
        return (s, caret);
    }
    let label = if sel.is_empty() { "texto" } else { sel };
    let s = format!("<a href=\"{url}\">{label}</a>");
    let caret = if url.is_empty() { 9 } else { s.len() };
    (s, caret)
}

/// `<a ...>text</a>` → `text`.
pub fn html_remove_links(text: &str) -> String {
    let re = regex::Regex::new(r"(?is)<a(\s[^>]*)?>(.*?)</a\s*>").expect("valid regex");
    re.replace_all(text, "$2").into_owned()
}

/// The lines of `block` as `<hN>` headings (0: `<p>`), replacing a
/// heading or paragraph tag already around a line.
pub fn html_set_heading(block: &str, level: u8) -> String {
    let re = regex::Regex::new(r"(?i)^(\s*)<(h[1-6]|p)(\s[^>]*)?>(.*)</(h[1-6]|p)>\s*$")
        .expect("valid regex");
    let tag = if level == 0 {
        "p".to_string()
    } else {
        format!("h{}", level.min(6))
    };
    map_lines(block, |_, line| {
        if line.trim().is_empty() {
            return line.to_string();
        }
        let (ind, text) = match re.captures(line) {
            Some(c) => (
                c.get(1).map_or("", |m| m.as_str()).to_string(),
                c.get(4).map_or("", |m| m.as_str()).to_string(),
            ),
            None => {
                let (i, t) = indent_of(line);
                (i.to_string(), t.to_string())
            }
        };
        format!("{ind}<{tag}>{text}</{tag}>")
    })
}

/// Wraps `block` in `<tag>` (a block quote, code) or unwraps it.
fn html_wrap_block(block: &str, open: &str, close: &str, nl: &str) -> String {
    let t = block.trim_end_matches(['\r', '\n']);
    let tail = &block[t.len()..];
    let lt = t.trim().to_ascii_lowercase();
    if lt.starts_with(open) && lt.ends_with(close) {
        let inner = t.trim();
        let inner = &inner[open.len()..inner.len() - close.len()];
        let inner = inner.strip_prefix(nl).unwrap_or(inner);
        let inner = inner.strip_suffix(nl).unwrap_or(inner);
        return format!("{inner}{tail}");
    }
    format!("{open}{nl}{t}{nl}{close}{tail}")
}

pub fn html_toggle_quote(block: &str, nl: &str) -> String {
    html_wrap_block(block, "<blockquote>", "</blockquote>", nl)
}

pub fn html_toggle_code_block(block: &str, _nl: &str) -> String {
    let t = block.trim_end_matches(['\r', '\n']);
    let lt = t.trim().to_ascii_lowercase();
    if lt.starts_with("<pre><code>") && lt.ends_with("</code></pre>") {
        let inner = t.trim();
        let inner = &inner[11..inner.len() - 13];
        return format!("{}{}", decode_entities(inner), &block[t.len()..]);
    }
    format!(
        "<pre><code>{}</code></pre>{}",
        escape_html(t),
        &block[t.len()..]
    )
}

/// `<ul>` / `<ol>` list of the non-empty lines of `block`, or its items
/// back as lines when it already is one.
pub fn html_toggle_list(block: &str, ordered: bool, nl: &str) -> String {
    let tag = if ordered { "ol" } else { "ul" };
    let t = block.trim_end_matches(['\r', '\n']);
    let tail = &block[t.len()..];
    let lt = t.trim().to_ascii_lowercase();
    let li = regex::Regex::new(r"(?is)<li(\s[^>]*)?>(.*?)(</li>|$)").expect("valid regex");
    if lt.starts_with(&format!("<{tag}")) && lt.ends_with(&format!("</{tag}>")) {
        let items: Vec<String> = li
            .captures_iter(t)
            .map(|c| c.get(2).map_or("", |m| m.as_str()).trim().to_string())
            .collect();
        return format!("{}{tail}", items.join(nl));
    }
    let mut out = format!("<{tag}>{nl}");
    for (line, _) in split_keep(t) {
        if !line.trim().is_empty() {
            let (ind, text) = indent_of(line);
            let _ = write!(out, "{ind}  <li>{text}</li>{nl}");
        }
    }
    out.push_str(&format!("</{tag}>{tail}"));
    out
}

/// An empty HTML table of `rows` body rows and `cols` columns.
pub fn html_table(rows: usize, cols: usize, nl: &str) -> String {
    let (rows, cols) = (rows.max(1), cols.max(1));
    let mut s = format!("<table>{nl}  <thead>{nl}    <tr>");
    for c in 1..=cols {
        let _ = write!(s, "<th>Columna {c}</th>");
    }
    let _ = write!(s, "</tr>{nl}  </thead>{nl}  <tbody>{nl}");
    for _ in 0..rows {
        s.push_str("    <tr>");
        for _ in 0..cols {
            s.push_str("<td></td>");
        }
        let _ = write!(s, "</tr>{nl}");
    }
    let _ = write!(s, "  </tbody>{nl}</table>{nl}");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_editing() {
        assert_eq!(
            html_toggle_inline("x", Inline::Bold).0,
            "<strong>x</strong>"
        );
        assert_eq!(
            html_toggle_inline("<STRONG>x</STRONG>", Inline::Bold).0,
            "x"
        );
        assert_eq!(
            html_toggle_inline("", Inline::Italic),
            ("<em></em>".into(), Some(4))
        );
        assert_eq!(
            html_clear_formatting("<b>a</b> <em class=\"x\">b</em> <p>c</p>"),
            "a b <p>c</p>"
        );
        assert_eq!(
            html_link("web", "", false),
            ("<a href=\"\">web</a>".into(), 9)
        );
        assert_eq!(
            html_remove_links("ver <a href=\"x\">docs</a>."),
            "ver docs."
        );
        assert_eq!(html_set_heading("Título\n", 2), "<h2>Título</h2>\n");
        assert_eq!(
            html_set_heading("  <h3>Viejo</h3>\n", 1),
            "  <h1>Viejo</h1>\n"
        );
        assert_eq!(html_set_heading("<h2>a</h2>", 0), "<p>a</p>");
        let q = html_toggle_quote("uno\n", "\n");
        assert_eq!(q, "<blockquote>\nuno\n</blockquote>\n");
        assert_eq!(html_toggle_quote(&q, "\n"), "uno\n");
        let c = html_toggle_code_block("a<b\n", "\n");
        assert_eq!(c, "<pre><code>a&lt;b</code></pre>\n");
        assert_eq!(html_toggle_code_block(&c, "\n"), "a<b\n");
        let l = html_toggle_list("uno\n\ndos\n", false, "\n");
        assert_eq!(l, "<ul>\n  <li>uno</li>\n  <li>dos</li>\n</ul>\n");
        assert_eq!(html_toggle_list(&l, false, "\n"), "uno\ndos\n");
        let t = html_table(2, 2, "\n");
        assert_eq!(t.matches("<td></td>").count(), 4);
        assert!(t.contains("<th>Columna 2</th>"));
    }

    #[test]
    fn inline_styles_toggle() {
        assert_eq!(toggle_inline("hola", Inline::Bold).0, "**hola**");
        assert_eq!(toggle_inline("**hola**", Inline::Bold).0, "hola");
        assert_eq!(toggle_inline("hola", Inline::Italic).0, "*hola*");
        assert_eq!(toggle_inline("*hola*", Inline::Italic).0, "hola");
        // Italic of a bold text wraps it.
        assert_eq!(toggle_inline("**hola**", Inline::Italic).0, "***hola***");
        assert_eq!(toggle_inline("x", Inline::Code).0, "`x`");
        assert_eq!(toggle_inline("~~x~~", Inline::Strike).0, "x");
        assert_eq!(
            toggle_inline("", Inline::Bold),
            ("****".to_string(), Some(2))
        );
    }

    #[test]
    fn clear_and_links() {
        assert_eq!(
            clear_formatting("**a** *b* ~~c~~ `d` __e__ snake_case_name"),
            "a b c d e snake_case_name"
        );
        assert_eq!(
            remove_links("ver [docs](https://x.y/z \"t\") y ![img](a.png)"),
            "ver docs y ![img](a.png)"
        );
        assert_eq!(link("web", "", false), ("[web]()".to_string(), 6));
        assert_eq!(link("", "a.png", true).0, "![imagen](a.png)");
    }

    #[test]
    fn headings_and_lists() {
        assert_eq!(set_heading("Título\n", 2), "## Título\n");
        assert_eq!(set_heading("### Viejo\r\n", 1), "# Viejo\r\n");
        assert_eq!(set_heading("## Viejo", 0), "Viejo");
        assert_eq!(toggle_bullets("a\n\nb\n"), "- a\n\n- b\n");
        assert_eq!(toggle_bullets("- a\n- b"), "a\nb");
        assert_eq!(toggle_numbering("- a\n- b\nc"), "1. a\n2. b\n3. c");
        assert_eq!(toggle_numbering("1. a\n2) b"), "a\nb");
        assert_eq!(toggle_bullets("1. a\n2. b"), "- a\n- b");
        assert_eq!(toggle_quote("a\nb\n"), "> a\n> b\n");
        assert_eq!(toggle_quote("> a\n>b\n"), "a\nb\n");
        assert_eq!(toggle_code_block("x\ny\n", "\n"), "```\nx\ny\n```\n");
        assert_eq!(toggle_code_block("```\nx\ny\n```\n", "\n"), "x\ny\n");
        assert_eq!(toggle_code_block("```rust\nx\n```", "\n"), "x");
    }

    #[test]
    fn tables_are_formatted() {
        let t = "|a|bb|c|\n|:-|:-:|-:|\n|ccc|d|ee|\n";
        assert_eq!(
            format_table(t).unwrap(),
            "| a   | bb  |   c |\n| :-- | :-: | --: |\n| ccc |  d  |  ee |\n"
        );
        // Missing cells are added; escaped pipes stay in the cell.
        let t = "a | b\n--- | ---\nx\\|y\n";
        assert_eq!(
            format_table(t).unwrap(),
            "| a    | b   |\n| ---- | --- |\n| x\\|y |     |\n"
        );
        assert!(format_table("no es\nuna tabla").is_none());
        assert!(format_table("|a|\n|b|").is_none());
        let empty = table(1, 2, "\n");
        assert!(format_table(&empty).is_some());
        assert_eq!(empty.lines().count(), 3);
    }

    #[test]
    fn toc_links_unique_anchors() {
        let md = "# Intro\n\n```\n# no\n```\n## Uso **rápido**\n## Uso rápido\n### Fin #\n";
        assert_eq!(
            toc(md, "\n"),
            "- [Intro](#intro)\n  - [Uso rápido](#uso-rápido)\n  - [Uso rápido](#uso-rápido-1)\n    - [Fin](#fin)\n"
        );
        assert_eq!(toc("sin títulos", "\n"), "");
    }

    #[test]
    fn markdown_to_html_and_text() {
        let md = "# T\n\nHola **mundo** [x](http://a)\n\n- a\n- b\n\n|c|d|\n|-|-|\n|1|2|\n";
        let h = md_to_html(md);
        assert!(h.contains("<h1>T</h1>"), "{h}");
        assert!(h.contains("<strong>mundo</strong>"));
        assert!(h.contains("<table>"));
        let page = md_to_html_page(md, "a<b");
        assert!(page.starts_with("<!DOCTYPE html>") && page.contains("<title>a&lt;b</title>"));
        let t = md_to_text(md);
        assert_eq!(t, "T\n\nHola mundo x\n\n• a\n• b\n\nc\td\n1\t2\n");
    }

    #[test]
    fn html_to_markdown() {
        let html = r#"<!DOCTYPE html><html><head><title>x</title><style>p{}</style></head>
<body><h1>Título &amp; más</h1><p>Texto <b>negrita</b> e <em>cursiva</em>,
<a href="https://e.com/a b">enlace</a> y <code>x*y</code>.<br>Línea 2</p>
<ul><li>uno<li>dos<ul><li>dos.a</li></ul></li></ul>
<ol start="3"><li>tres</li></ol>
<blockquote><p>cita</p></blockquote>
<pre><code class="language-rust">fn main() {
    let a = 1 < 2;
}</code></pre>
<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>
<script>alert(1)</script><img src="i.png" alt="foto"><hr></body></html>"#;
        let md = html_to_md(html);
        let want = "# Título & más\n\n\
Texto **negrita** e *cursiva*, [enlace](https://e.com/a%20b) y `x*y`.  \nLínea 2\n\n\
- uno\n- dos\n  - dos.a\n\n\
3. tres\n\n\
> cita\n\n\
```rust\nfn main() {\n    let a = 1 < 2;\n}\n```\n\n\
| A   | B   |\n| --- | --- |\n| 1   | 2   |\n\n\
![foto](i.png)\n\n---\n";
        assert_eq!(md, want);
        // Round trip through pulldown-cmark keeps the structure.
        let back = md_to_html(&md);
        assert!(back.contains("<h1>Título &amp; más</h1>"), "{back}");
        assert!(!md.contains("alert"));
    }

    #[test]
    fn html_to_plain_text() {
        let t = html_to_text("<p>a &lt;b&gt; <i>c</i></p><ul><li>x</li><li>y</li></ul><table><tr><td>1</td><td>2</td></tr></table>");
        assert_eq!(t, "a <b> c\n\n• x\n• y\n\n1\t2\n");
    }

    #[test]
    fn tolerant_parser() {
        assert_eq!(decode_entities("&#65;&#x42;&euro;&bogus;&"), "AB€&bogus;&");
        // Stray closes, unclosed tags, deep nesting and broken tags.
        assert_eq!(html_to_text("</div>a<b>b"), "ab\n");
        let deep = "<div>".repeat(5000) + "fin" + &"</div>".repeat(5000);
        assert_eq!(html_to_text(&deep), "fin\n");
        assert_eq!(html_to_text("1 < 2 <3"), "1 < 2 <3\n");
        assert!(looks_like_html("  <!DOCTYPE html><html>"));
        assert!(!looks_like_html("# md"));
    }
}
