//! Byte-level re-formatting of JSON values: pretty-print, minify and short
//! previews. They never parse into a tree, so key order, number spelling and
//! escapes are preserved exactly.

use crate::detect::is_ws;

/// Pretty-prints `src` with two-space indentation, producing at most about
/// `max_out` bytes. Returns the text and whether it was truncated.
pub fn pretty(src: &[u8], max_out: usize) -> (String, bool) {
    let mut out: Vec<u8> = Vec::with_capacity(src.len().min(max_out) + 64);
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    let mut i = 0;
    let n = src.len();
    let newline = |out: &mut Vec<u8>, depth: usize| {
        out.push(b'\n');
        out.extend(std::iter::repeat_n(b' ', depth * 2));
    };
    while i < n {
        if out.len() >= max_out {
            return (String::from_utf8_lossy(&out).into_owned(), true);
        }
        let c = src[i];
        i += 1;
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            continue;
        }
        match c {
            b'"' => {
                in_str = true;
                out.push(c);
            }
            b'{' | b'[' => {
                out.push(c);
                let mut j = i;
                while j < n && is_ws(src[j]) {
                    j += 1;
                }
                if j < n && (src[j] == b'}' || src[j] == b']') {
                    out.push(src[j]);
                    i = j + 1;
                } else {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(c);
            }
            b',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            b':' => out.extend_from_slice(b": "),
            c if is_ws(c) => {}
            c => out.push(c),
        }
    }
    (String::from_utf8_lossy(&out).into_owned(), false)
}

/// Appends `src` to `out` without the whitespace outside strings (one line).
pub fn minify(src: &[u8], out: &mut Vec<u8>) {
    let mut in_str = false;
    let mut esc = false;
    for &c in src {
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            out.push(c);
        } else if !is_ws(c) {
            if c == b'"' {
                in_str = true;
            }
            out.push(c);
        }
    }
}

/// A one-line preview of a record: minified, at most `max_chars` characters.
pub fn preview(src: &[u8], max_chars: usize) -> String {
    let take = src.len().min(max_chars * 4 + 64);
    let mut v = Vec::with_capacity(take);
    minify(&src[..take], &mut v);
    let s = String::from_utf8_lossy(&v);
    let mut out: String = s
        .chars()
        .take(max_chars)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if s.chars().count() > max_chars || take < src.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pretty_keeps_strings_and_order() {
        let (p, cut) = pretty(
            br#"{"b":1,"a":[1, 2],"s":"x, {y}: \"z\"","e":{},"f":[ ]}"#,
            1 << 20,
        );
        assert!(!cut);
        assert_eq!(p, "{\n  \"b\": 1,\n  \"a\": [\n    1,\n    2\n  ],\n  \"s\": \"x, {y}: \\\"z\\\"\",\n  \"e\": {},\n  \"f\": []\n}");
        let (p, cut) = pretty(b"[1,2,3,4,5,6,7,8,9]", 8);
        assert!(cut);
        assert!(p.len() < 20);
    }

    #[test]
    fn minify_and_preview() {
        let mut v = Vec::new();
        minify(b"{ \"a b\" : [ 1 ,\n 2 ] }", &mut v);
        assert_eq!(v, b"{\"a b\":[1,2]}");
        assert_eq!(
            preview(b"{ \"name\" : \"Ana\" }", 100),
            "{\"name\":\"Ana\"}"
        );
        assert_eq!(preview(b"{\"name\":\"Ana\"}", 5), "{\"nam…");
    }
}
