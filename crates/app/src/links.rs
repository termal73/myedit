//! Links in the text: web and mail addresses, and Tag Links (references to
//! a place in a file, `archivo:línea[:columna]`, `archivo(línea)`, compiler
//! and grep output...). Ctrl+click on one opens it (editor.rs), and
//! "Abrir el enlace" opens the one under the caret.
//!
//! Only a window of the line around the position is read, so very long
//! lines cost the same as short ones.

use std::ops::Range;
use std::sync::OnceLock;

use myedit_core::Document;
use regex::Regex;

/// Bytes of the line read on each side of the position.
const WINDOW: u64 = 2048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// A web or mail address (`www.` addresses get `http://`).
    Url(String),
    /// A file reference at this byte offset (opened like Tag Jump).
    Tag(u64),
}

fn url_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?i)\b(?:https?://|mailto:|www\.)[^\s<>"'`]+"#).expect("valid URL pattern")
    })
}

/// The address in `m` without the punctuation that usually follows a link
/// in prose (an unbalanced closing bracket included).
fn trim_url(m: &str) -> &str {
    let mut s = m;
    loop {
        let Some(c) = s.chars().last() else {
            return s;
        };
        let unbalanced = |open: char, close: char| {
            c == close && s.matches(close).count() > s.matches(open).count()
        };
        if matches!(c, '.' | ',' | ';' | ':' | '!' | '?')
            || unbalanced('(', ')')
            || unbalanced('[', ']')
            || unbalanced('{', '}')
        {
            s = &s[..s.len() - c.len_utf8()];
        } else {
            return s;
        }
    }
}

/// The address at byte `at` of `line`, and its range.
pub fn url_in(line: &str, at: usize) -> Option<(Range<usize>, String)> {
    for m in url_re().find_iter(line) {
        if m.start() > at {
            break;
        }
        let t = trim_url(m.as_str());
        // Only the scheme (or "www."), or less once the trailing
        // punctuation is gone: not an address.
        let www = t.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("www."));
        let scheme = if www {
            4
        } else {
            t.find(':').map_or(t.len(), |i| {
                i + 1 + t[i + 1..].bytes().take_while(|b| *b == b'/').count()
            })
        };
        if t.len() <= scheme {
            continue;
        }
        let r = m.start()..m.start() + t.len();
        if r.contains(&at) {
            let url = if www {
                format!("http://{t}")
            } else {
                t.to_string()
            };
            return Some((r, url));
        }
    }
    None
}

/// A file reference (Tag Link) covering byte `at` of `line`: only paths
/// that look like a file (with an extension or a folder), so `nota:3` in
/// prose stays text.
pub fn tag_in(line: &str, at: usize) -> Option<Range<usize>> {
    let r = myedit_lsp::tagjump::find_refs(line, at)
        .into_iter()
        .next()?;
    let looks_like_file = r.path.contains(['.', '/', '\\']);
    (looks_like_file && r.span.contains(&at)).then_some(r.span)
}

/// The link at byte `off` of `doc`, if any.
pub fn link_at(doc: &Document, off: u64) -> Option<Link> {
    let line = doc.line_of_offset(off)?;
    let r = doc.line_range(line)?;
    if off >= r.end {
        return None;
    }
    let start = doc.floor_char_boundary(r.start.max(off.saturating_sub(WINDOW)));
    let end = doc.floor_char_boundary(r.end.min(off + WINDOW));
    let text = doc.text(start..end);
    let at = (off - start) as usize;
    if let Some((_, url)) = url_in(&text, at) {
        return Some(Link::Url(url));
    }
    tag_in(&text, at).map(|_| Link::Tag(off))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_in_prose() {
        let l = "ver https://example.com/a_(b). o (www.ejemplo.es), y mailto:x@y.es!";
        let (r, u) = url_in(l, 6).unwrap();
        assert_eq!(u, "https://example.com/a_(b)");
        assert_eq!(&l[r], "https://example.com/a_(b)");
        assert_eq!(url_in(l, 36).unwrap().1, "http://www.ejemplo.es");
        assert_eq!(url_in(l, 60).unwrap().1, "mailto:x@y.es");
        assert!(url_in(l, 1).is_none());
        assert!(url_in("http", 1).is_none());
    }

    /// Addresses cut down to their scheme by the trailing punctuation
    /// (they used to panic on `t[..4]`), next to multibyte text.
    #[test]
    fn bare_schemes_are_not_links_and_never_panic() {
        for l in [
            "www..",
            "www...",
            "www",
            "www.",
            "ver www... y",
            "http://",
            "http://.",
            "https://",
            "mailto:",
            "mailto:.",
            "ñwww..ñ",
            "€www.€",
            "日本www...日本",
            "(http://)",
            "«mailto:»",
            "WWW..",
            "http:///",
            "www.á",
            "www.ñ.",
        ] {
            for at in 0..=l.len() {
                if let Some((r, u)) = url_in(l, at) {
                    assert!(r.contains(&at), "{l:?} {at}");
                    assert!(
                        l.get(r.clone()).is_some(),
                        "{l:?}: {r:?} on a char boundary"
                    );
                    assert!(u.len() > 7, "{l:?}: {u:?}");
                }
            }
        }
        assert!(url_in("www..", 1).is_none());
        assert!(url_in("http://", 2).is_none());
        assert!(url_in("mailto:", 2).is_none());
        assert_eq!(url_in("www.ñ.", 2).unwrap().1, "http://www.ñ");
        assert_eq!(url_in("ñ http://á.es ñ", 4).unwrap().1, "http://á.es");
    }

    /// Every short string over an alphabet of link pieces and multibyte
    /// characters, at every position: no panic, ranges on char boundaries.
    #[test]
    fn link_helpers_survive_every_short_string() {
        let pieces = [
            "w", "ww", "www", ".", ":", "/", "h", "http", "s", "mailto", "(", ")", "ñ", "€", "日",
            " ", "1", "a", "\\", ",",
        ];
        let mut count = 0;
        for a in pieces {
            for b in pieces {
                for c in pieces {
                    for d in ["", ".", ":5", "ñ", "www.", "://", ")"] {
                        let l = format!("{a}{b}{c}{d}");
                        for at in 0..=l.len() + 1 {
                            if let Some((r, _)) = url_in(&l, at) {
                                assert!(l.get(r).is_some(), "{l:?}");
                            }
                            if let Some(r) = tag_in(&l, at) {
                                assert!(l.get(r).is_some(), "{l:?}");
                            }
                            count += 1;
                        }
                    }
                }
            }
        }
        assert!(count > 100_000);
        // Through a document, at every offset, including invalid UTF-8.
        let mut d = Document::from_text("x www.. ");
        let bytes: &[u8] = b"\xFF\xFE https://\xC3 ver a.rs:3 \xE2\x82";
        d.replace_bytes(d.byte_len()..d.byte_len(), bytes).unwrap();
        for off in 0..=d.byte_len() + 2 {
            let _ = link_at(&d, off);
        }
        d.insert(0, "ñ").unwrap();
        for off in 0..=d.byte_len() {
            let _ = link_at(&d, off);
        }
    }

    #[test]
    fn tag_links_need_a_file_like_path() {
        assert!(tag_in("error en src/main.rs:12:5 aquí", 12).is_some());
        assert!(tag_in("main.cpp(9,17): error", 2).is_some());
        assert!(tag_in("nota:3 sin archivo", 1).is_none());
        assert!(tag_in("src/main.rs:12 y más", 17).is_none(), "outside");
    }

    #[test]
    fn links_in_a_document() {
        let mut d = Document::from_text("uno\nweb https://a.es/x y b.txt:4\n");
        let line = d.offset_of_line(1).unwrap();
        assert_eq!(
            link_at(&d, line + 6),
            Some(Link::Url("https://a.es/x".into()))
        );
        assert_eq!(link_at(&d, line + 23), Some(Link::Tag(line + 23)));
        assert_eq!(link_at(&d, 1), None);
        assert_eq!(link_at(&d, line + 19), None, "plain word");
        d.insert(0, "x").unwrap();
        assert_eq!(link_at(&d, d.byte_len()), None);
    }
}
