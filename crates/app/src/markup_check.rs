//! HTML and CSS checker of "Comprobación de caracteres" (0.8.0, EmEditor's
//! HTML/CSS syntax check): our own small checker, no browser engine. It
//! finds what breaks a page in practice:
//!
//! * HTML: tags closed in the wrong order or never closed, closing tags
//!   without an opening one, unterminated tags, comments and attribute
//!   values, repeated attributes and repeated `id` values; the contents
//!   of `<style>` blocks are checked as CSS. Void elements (`<br>`...),
//!   `/>` and the elements whose end tag is optional (`<p>`, `<li>`,
//!   `<td>`...) are accepted as HTML allows them.
//! * CSS: unbalanced braces, unterminated comments and strings, and
//!   declarations without `:` or without a value.
//!
//! The text is checked whole, so the caller limits the size
//! ([`MAX_BYTES`]).

use std::collections::HashMap;
use std::ops::Range;

/// Largest document checked (the text is read whole for this check).
pub const MAX_BYTES: u64 = 32 << 20;
/// Most problems reported.
pub const MAX_ISSUES: usize = 500;

/// One problem found: where and what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub range: Range<u64>,
    pub message: String,
}

/// Which checker suits a document, by language id or file extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Html,
    Css,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Html => "HTML",
            Kind::Css => "CSS",
        }
    }

    /// From a highlighting language id or an extension (`html`, `htm`,
    /// `xhtml`, `css`...).
    pub fn of(name: &str) -> Option<Kind> {
        match name.to_ascii_lowercase().as_str() {
            "html" | "htm" | "xhtml" | "shtml" | "php" => Some(Kind::Html),
            "css" => Some(Kind::Css),
            _ => None,
        }
    }
}

pub fn check(kind: Kind, text: &str) -> Vec<Issue> {
    let mut out = match kind {
        Kind::Html => check_html(text),
        Kind::Css => {
            let mut v = Vec::new();
            check_css(text, 0, &mut v);
            v
        }
    };
    out.sort_by_key(|i| i.range.start);
    out.truncate(MAX_ISSUES);
    out
}

const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr", "keygen", "!doctype",
];
/// Elements whose end tag may be left out.
const OPTIONAL_END: &[&str] = &[
    "p", "li", "dt", "dd", "tr", "td", "th", "option", "optgroup", "thead", "tbody", "tfoot",
    "colgroup", "html", "head", "body", "rb", "rt", "rp", "rtc", "caption",
];
/// Elements whose contents are not markup.
const RAW: &[&str] = &["script", "style", "textarea", "title"];

fn issue(v: &mut Vec<Issue>, range: Range<usize>, message: String) {
    if v.len() < MAX_ISSUES {
        v.push(Issue {
            range: range.start as u64..range.end as u64,
            message,
        });
    }
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.' | b'!')
}

pub fn check_html(text: &str) -> Vec<Issue> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    // Open elements: (name, start of the tag).
    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut ids: HashMap<String, usize> = HashMap::new();
    let mut i = 0;
    while let Some(k) = memchr(b'<', &b[i..]) {
        let at = i + k;
        let rest = &b[at..];
        if rest.starts_with(b"<!--") {
            match find(&b[at + 4..], b"-->") {
                Some(e) => i = at + 4 + e + 3,
                None => {
                    issue(&mut out, at..at + 4, "Comentario sin cerrar («-->»)".into());
                    break;
                }
            }
            continue;
        }
        if rest.starts_with(b"<![CDATA[") {
            i = find(&b[at..], b"]]>").map_or(b.len(), |e| at + e + 3);
            continue;
        }
        let closing = rest.get(1) == Some(&b'/');
        let name_start = at + 1 + closing as usize;
        let name_len = b[name_start..]
            .iter()
            .take_while(|&&c| is_name_byte(c))
            .count();
        if name_len == 0 {
            // A lone "<" (text): not a tag.
            i = at + 1;
            continue;
        }
        let name = text[name_start..name_start + name_len].to_ascii_lowercase();
        // The end of the tag, skipping quoted attribute values.
        let Some(end) = tag_end(b, name_start + name_len, &mut out) else {
            issue(
                &mut out,
                at..name_start + name_len,
                format!("Etiqueta <{name}> sin cerrar («>»)"),
            );
            break;
        };
        i = end + 1;
        if name.starts_with('!') || name.starts_with('?') {
            continue;
        }
        if closing {
            close_tag(&mut stack, &name, at..end + 1, &mut out);
            continue;
        }
        attributes(text, name_start + name_len, end, &mut ids, &mut out);
        let self_closing = b[..end].ends_with(b"/");
        if VOID.contains(&name.as_str()) || self_closing {
            continue;
        }
        if RAW.contains(&name.as_str()) {
            let close = format!("</{name}");
            let body_end = find_ci(&b[i..], close.as_bytes()).map(|e| i + e);
            match body_end {
                Some(e) => {
                    if name == "style" {
                        check_css(&text[i..e], i, &mut out);
                    }
                    i = e;
                    stack.push((name, at));
                }
                None => {
                    issue(&mut out, at..end + 1, format!("<{name}> sin cerrar"));
                    break;
                }
            }
            continue;
        }
        stack.push((name, at));
    }
    for (name, at) in stack {
        if !OPTIONAL_END.contains(&name.as_str()) {
            issue(
                &mut out,
                at..at + 1 + name.len(),
                format!("<{name}> sin cerrar"),
            );
        }
    }
    out
}

/// Index of the `>` ending a tag whose name ends at `from`.
fn tag_end(b: &[u8], from: usize, out: &mut Vec<Issue>) -> Option<usize> {
    let mut i = from;
    while i < b.len() {
        match b[i] {
            b'>' => return Some(i),
            q @ (b'"' | b'\'') => match memchr(q, &b[i + 1..]) {
                Some(e) => i += e + 2,
                None => {
                    issue(
                        out,
                        i..i + 1,
                        "Valor de atributo sin comilla de cierre".into(),
                    );
                    return None;
                }
            },
            b'<' => return None,
            _ => i += 1,
        }
    }
    None
}

/// Repeated attributes in one tag; repeated `id` values in the document.
fn attributes(
    text: &str,
    from: usize,
    end: usize,
    ids: &mut HashMap<String, usize>,
    out: &mut Vec<Issue>,
) {
    let b = text.as_bytes();
    let mut seen: Vec<String> = Vec::new();
    let mut i = from;
    while i < end {
        if !is_name_byte(b[i]) {
            i += 1;
            continue;
        }
        let s = i;
        while i < end && is_name_byte(b[i]) {
            i += 1;
        }
        let name = text[s..i].to_ascii_lowercase();
        // Value.
        let mut j = i;
        while j < end && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let mut value = None;
        if j < end && b[j] == b'=' {
            j += 1;
            while j < end && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < end && (b[j] == b'"' || b[j] == b'\'') {
                let q = b[j];
                let e = memchr(q, &b[j + 1..end]).map_or(end, |e| j + 1 + e);
                value = Some(&text[j + 1..e]);
                j = e + 1;
            } else {
                let e = j + b[j..end]
                    .iter()
                    .take_while(|c| !c.is_ascii_whitespace() && **c != b'/')
                    .count();
                value = Some(&text[j..e]);
                j = e;
            }
        }
        if seen.contains(&name) {
            issue(out, s..i, format!("Atributo «{name}» repetido"));
        } else {
            seen.push(name.clone());
        }
        if name == "id" {
            if let Some(v) = value.filter(|v| !v.is_empty()) {
                if ids.insert(v.to_string(), s).is_some() {
                    issue(
                        out,
                        s..j.min(end),
                        format!("id «{v}» repetido en el documento"),
                    );
                }
            }
        }
        i = j.max(i);
    }
}

fn close_tag(stack: &mut Vec<(String, usize)>, name: &str, at: Range<usize>, out: &mut Vec<Issue>) {
    // Only the innermost elements: a deep document with many stray end tags
    // would search the whole stack for each one.
    let from = stack.len().saturating_sub(512);
    let Some(k) = stack[from..]
        .iter()
        .rposition(|(n, _)| n == name)
        .map(|k| from + k)
    else {
        issue(out, at, format!("</{name}> sin etiqueta de apertura"));
        return;
    };
    // Elements left open inside it: fine when their end tag is optional.
    for (inner, pos) in stack.drain(k + 1..).rev() {
        if !OPTIONAL_END.contains(&inner.as_str()) {
            issue(
                out,
                pos..pos + 1 + inner.len(),
                format!("<{inner}> sin cerrar antes de </{name}>"),
            );
        }
    }
    stack.pop();
}

/// CSS checks of `css`, whose first byte is at `base` in the document.
pub fn check_css(css: &str, base: usize, out: &mut Vec<Issue>) {
    let b = css.as_bytes();
    let mut opens: Vec<usize> = Vec::new();
    let mut decl_start: Option<usize> = None;
    let mut i = 0;
    let at = |out: &mut Vec<Issue>, r: Range<usize>, m: &str| {
        issue(out, base + r.start..base + r.end, m.to_string());
    };
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'*') => match find(&b[i + 2..], b"*/") {
                Some(e) => i += e + 4,
                None => {
                    at(out, i..i + 2, "Comentario CSS sin cerrar («*/»)");
                    break;
                }
            },
            q @ (b'"' | b'\'') => {
                let e = b[i + 1..]
                    .iter()
                    .position(|&c| c == q || c == b'\n')
                    .map(|e| i + 1 + e);
                match e {
                    Some(e) if b[e] == q => i = e + 1,
                    _ => {
                        at(out, i..i + 1, "Cadena CSS sin cerrar");
                        i = e.unwrap_or(b.len());
                    }
                }
            }
            b'{' => {
                opens.push(i);
                decl_start = Some(i + 1);
                i += 1;
            }
            b'}' => {
                if let Some(s) = decl_start.take() {
                    declaration(css, s, i, base, out);
                }
                if opens.pop().is_none() {
                    at(out, i..i + 1, "«}» sin «{» de apertura");
                }
                decl_start = (!opens.is_empty()).then_some(i + 1);
                i += 1;
            }
            b';' => {
                if let Some(s) = decl_start {
                    declaration(css, s, i, base, out);
                    decl_start = Some(i + 1);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    for o in opens {
        at(out, o..o + 1, "«{» sin «}» de cierre");
    }
}

/// One declaration `name: value` between `s` and `e` (a nested rule
/// such as `@media` blocks contains selectors, which have no `:` but are
/// followed by `{`: those never reach here).
fn declaration(css: &str, s: usize, e: usize, base: usize, out: &mut Vec<Issue>) {
    let d = strip_comments(&css[s..e]);
    let t = d.trim();
    if t.is_empty() || t.starts_with('@') {
        return;
    }
    let lead = css[s..e].len() - css[s..e].trim_start().len();
    let r = base + s + lead..base + e;
    match t.split_once(':') {
        None => issue(out, r, format!("Declaración CSS sin «:»: «{}»", short(t))),
        Some((name, value)) if value.trim().is_empty() => issue(
            out,
            r,
            format!("Declaración CSS sin valor: «{}»", short(name.trim())),
        ),
        Some(_) => {}
    }
}

fn strip_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("/*") {
        out.push_str(&rest[..i]);
        rest = rest[i + 2..].split_once("*/").map_or("", |x| x.1);
    }
    out.push_str(rest);
    out
}

fn short(s: &str) -> String {
    let mut t: String = s.chars().take(40).collect();
    if t.len() < s.len() {
        t.push('…');
    }
    t
}

fn memchr(c: u8, b: &[u8]) -> Option<usize> {
    b.iter().position(|&x| x == c)
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

fn find_ci(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msgs(kind: Kind, t: &str) -> Vec<String> {
        check(kind, t).into_iter().map(|i| i.message).collect()
    }

    #[test]
    fn valid_html_has_no_issues() {
        let t = "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>a < b</title>\n\
                 <style>p { color: red; margin: 0 } @media (x) { a { b: c } }</style></head>\n\
                 <body><!-- <div> --><p>uno<p>dos<br><img src='x' alt=\"a>b\"/>\n\
                 <ul><li>a<li>b</ul><script>if (a < b && c > d) {}</script>\n\
                 <table><tr><td>1<td>2</table></body></html>\n";
        assert_eq!(msgs(Kind::Html, t), Vec::<String>::new());
    }

    #[test]
    fn html_problems() {
        let t = "<div id=a><span>x</div>\n</em>\n<b class=x class=y id=a>t</b>\n<section>";
        let m = msgs(Kind::Html, t);
        assert_eq!(
            m,
            [
                "<span> sin cerrar antes de </div>",
                "</em> sin etiqueta de apertura",
                "Atributo «class» repetido",
                "id «a» repetido en el documento",
                "<section> sin cerrar",
            ],
            "{m:?}"
        );
        let i = &check(Kind::Html, t)[0];
        assert_eq!(&t[i.range.start as usize..i.range.end as usize], "<span");
        assert_eq!(
            msgs(Kind::Html, "a <!-- b"),
            ["Comentario sin cerrar («-->»)"]
        );
        assert_eq!(
            msgs(Kind::Html, "<a href=\"x>t</a>"),
            [
                "Etiqueta <a> sin cerrar («>»)",
                "Valor de atributo sin comilla de cierre"
            ]
        );
        assert_eq!(
            msgs(Kind::Html, "<style>p { color red }</style>"),
            ["Declaración CSS sin «:»: «color red»"]
        );
    }

    #[test]
    fn css_problems() {
        assert_eq!(
            msgs(Kind::Css, "a { color: red; b: 1 }\n/* c */ d{}"),
            Vec::<String>::new()
        );
        assert_eq!(
            msgs(Kind::Css, "a { color: ; }\nb { x: 1 \n} }\nc { /* d"),
            [
                "Declaración CSS sin valor: «color»",
                "«}» sin «{» de apertura",
                "«{» sin «}» de cierre",
                "Comentario CSS sin cerrar («*/»)",
            ]
        );
        assert_eq!(
            msgs(Kind::Css, "a { content: \"x }"),
            ["«{» sin «}» de cierre", "Cadena CSS sin cerrar"]
        );
        assert_eq!(Kind::of("HTM"), Some(Kind::Html));
        assert_eq!(Kind::of("css"), Some(Kind::Css));
        assert_eq!(Kind::of("txt"), None);
    }
}
