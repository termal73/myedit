//! XML/HTML tag pairing: the element whose start or end tag holds the
//! caret, found by scanning at most [`MAX_TAG_SCAN`] bytes each way (never
//! the whole document). Comments, CDATA, processing instructions and
//! self-closing tags (and HTML void elements) do not count.

use std::ops::Range;

use myedit_core::Document;

/// Bytes scanned from a tag to find its pair.
pub const MAX_TAG_SCAN: u64 = 1 << 20;
/// Bytes looked at around the caret to find the tag it is in.
const AROUND: u64 = 4096;

/// HTML elements that never have an end tag.
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// A start/end tag pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagPair {
    /// Name of the start tag (`div` in `<div class="x">`).
    pub open_name: Range<u64>,
    /// Name of the end tag (`div` in `</div>`).
    pub close_name: Range<u64>,
    /// From the `<` of the start tag to after the `>` of the end tag.
    pub outer: Range<u64>,
}

/// A tag parsed from a byte buffer (offsets relative to it).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Tag {
    start: usize,
    end: usize,
    name: Range<usize>,
    close: bool,
    /// `<x/>`, or an HTML void element: no pair.
    single: bool,
}

fn is_name(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':' | b'.') || c >= 0x80
}

/// What starts at `i` (a `<`): a tag, or markup to skip up to the returned
/// end (comment, CDATA, declaration, processing instruction). `None` when
/// the buffer ends first.
enum Item {
    Tag(Tag),
    Skip(usize),
}

fn find(s: &[u8], from: usize, pat: &[u8]) -> Option<usize> {
    s.get(from..)?
        .windows(pat.len())
        .position(|w| w == pat)
        .map(|p| from + p)
}

fn parse_at(s: &[u8], i: usize, html: bool) -> Option<Item> {
    let rest = &s[i..];
    for (open, close) in [
        (&b"<!--"[..], &b"-->"[..]),
        (b"<![CDATA[", b"]]>"),
        (b"<?", b"?>"),
        (b"<!", b">"),
    ] {
        if rest.starts_with(open) {
            return find(s, i + open.len(), close).map(|p| Item::Skip(p + close.len()));
        }
    }
    let mut j = i + 1;
    let close = s.get(j) == Some(&b'/');
    if close {
        j += 1;
    }
    let name_start = j;
    while j < s.len() && is_name(s[j]) {
        j += 1;
    }
    if j == name_start {
        return Some(Item::Skip(i + 1));
    }
    let name = name_start..j;
    // Attributes up to `>` (quoted values may hold `>`).
    let mut q = None;
    while j < s.len() {
        let c = s[j];
        match q {
            Some(qc) if c == qc => q = None,
            Some(_) => {}
            None if c == b'"' || c == b'\'' => q = Some(c),
            None if c == b'>' => {
                let lower = String::from_utf8_lossy(&s[name.clone()]).to_ascii_lowercase();
                let single = s[j - 1] == b'/' || (html && !close && VOID.contains(&lower.as_str()));
                return Some(Item::Tag(Tag {
                    start: i,
                    end: j + 1,
                    name,
                    close,
                    single,
                }));
            }
            None if c == b'<' => return Some(Item::Skip(i + 1)),
            None => {}
        }
        j += 1;
    }
    None
}

/// All tags of a buffer, in order.
fn tags_in(s: &[u8], html: bool) -> Vec<Tag> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(p) = s[i..].iter().position(|&c| c == b'<') {
        let at = i + p;
        match parse_at(s, at, html) {
            Some(Item::Tag(t)) => {
                i = t.end;
                out.push(t);
            }
            Some(Item::Skip(e)) => i = e.max(at + 1),
            None => break,
        }
    }
    out
}

fn same_name(a: &[u8], b: &[u8], html: bool) -> bool {
    if html {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// The tag pair whose start or end tag contains `caret` (or ends just
/// before it). `html`: names are case-insensitive and void elements have
/// no end tag.
pub fn match_tag(doc: &Document, caret: u64, html: bool) -> Option<TagPair> {
    let len = doc.byte_len();
    // The tag around the caret.
    let a = caret.saturating_sub(AROUND);
    let b = (caret + AROUND).min(len);
    let buf = doc.bytes(a..b);
    let c = (caret - a) as usize;
    let mut p = c.min(buf.len());
    if p > 0 && buf[p - 1] == b'>' {
        p -= 1;
    }
    let lt = buf[..p.min(buf.len())]
        .iter()
        .rposition(|&x| x == b'<' || x == b'>')
        .filter(|&i| buf[i] == b'<')
        .or_else(|| (buf.get(p) == Some(&b'<')).then_some(p))?;
    let Item::Tag(tag) = parse_at(&buf, lt, html)? else {
        return None;
    };
    if tag.single || c > tag.end || c < tag.start {
        return None;
    }
    let name = buf[tag.name.clone()].to_vec();
    let abs = |r: Range<usize>, base: u64| base + r.start as u64..base + r.end as u64;
    let tag_name = abs(tag.name.clone(), a);
    let tag_span = abs(tag.start..tag.end, a);
    if !tag.close {
        // Forward to the matching end tag.
        let from = tag_span.end;
        let to = (from + MAX_TAG_SCAN).min(len);
        let fwd = doc.bytes(from..to);
        let mut depth = 1i64;
        for t in tags_in(&fwd, html) {
            if t.single || !same_name(&fwd[t.name.clone()], &name, html) {
                continue;
            }
            depth += if t.close { -1 } else { 1 };
            if depth == 0 {
                return Some(TagPair {
                    open_name: tag_name,
                    close_name: abs(t.name, from),
                    outer: tag_span.start..from + t.end as u64,
                });
            }
        }
        None
    } else {
        // Backward to the matching start tag.
        let to = tag_span.start;
        let from = to.saturating_sub(MAX_TAG_SCAN);
        let back = doc.bytes(from..to);
        let mut depth = 1i64;
        for t in tags_in(&back, html).into_iter().rev() {
            if t.single || !same_name(&back[t.name.clone()], &name, html) {
                continue;
            }
            depth += if t.close { 1 } else { -1 };
            if depth == 0 {
                return Some(TagPair {
                    open_name: abs(t.name, from),
                    close_name: tag_name,
                    outer: from + t.start as u64..tag_span.end,
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str, needle: &str, plus: usize) -> u64 {
        (text.find(needle).unwrap() + plus) as u64
    }

    #[test]
    fn pairs_nested_tags_both_ways() {
        let t = "<a x=\"1>2\"><b/><a>in</a><!-- </a> --><br></a>";
        let doc = Document::from_text(t);
        let p = match_tag(&doc, 2, false).unwrap();
        assert_eq!(
            &t[p.open_name.start as usize..p.open_name.end as usize],
            "a"
        );
        let close = t.rfind("</a>").unwrap() as u64;
        assert_eq!(p.close_name, close + 2..close + 3);
        assert_eq!(p.outer, 0..t.len() as u64);
        // From the end tag (caret just after its `>`).
        let q = match_tag(&doc, t.len() as u64, false).unwrap();
        assert_eq!(q, p);
        // The inner pair.
        let inner = at(t, "<a>", 1);
        let r = match_tag(&doc, inner, false).unwrap();
        assert_eq!(r.close_name.start, at(t, "</a><!--", 2));
        // Self-closing tags and text have no pair.
        assert!(match_tag(&doc, at(t, "<b/>", 1), false).is_none());
        assert!(match_tag(&doc, at(t, "in<", 1), false).is_none());
    }

    #[test]
    fn html_is_case_insensitive_with_void_elements() {
        let t = "<DIV><p>x<br>y</P></div>";
        let doc = Document::from_text(t);
        let p = match_tag(&doc, 1, true).unwrap();
        assert_eq!(p.close_name.start, at(t, "</div>", 2));
        let q = match_tag(&doc, at(t, "<p>", 1), true).unwrap();
        assert_eq!(q.close_name.start, at(t, "</P>", 2));
        assert!(match_tag(&doc, at(t, "<br>", 1), true).is_none());
        assert!(match_tag(&doc, 1, false).is_none(), "XML: DIV != div");
    }

    #[test]
    fn unbalanced_documents_give_no_pair() {
        let doc = Document::from_text("<a><b></a>");
        assert!(match_tag(&doc, 4, false).is_none());
    }
}
