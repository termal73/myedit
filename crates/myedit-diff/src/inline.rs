//! Word and character differences inside a pair of changed lines.
//!
//! Lines are split into tokens (runs of letters/digits/`_`, runs of
//! whitespace, single other characters) and the token sequences are
//! diffed; a replaced run of a few tokens is then refined character by
//! character when that finds a substantial common part (`colour` /
//! `color` highlights only the `u`). The comparison options apply:
//! ignored case, whitespace rules.

use std::ops::Range;

use crate::algo::{diff_seq, myers};
use crate::hash::{hash_line, is_ws};
use crate::{DiffOptions, Whitespace};

/// Lines longer than this are marked changed as a whole.
pub const MAX_INLINE: usize = 64 << 10;

#[derive(Clone, Copy)]
struct Tok {
    start: usize,
    end: usize,
    key: u64,
}

fn tokens(s: &str, o: &DiffOptions) -> Vec<Tok> {
    let b = s.as_bytes();
    let mut raw = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = s[i..].chars().next().unwrap();
        let start = i;
        if c.is_alphanumeric() || c == '_' {
            let mut j = i;
            for c in s[i..].chars() {
                if !(c.is_alphanumeric() || c == '_') {
                    break;
                }
                j += c.len_utf8();
            }
            i = j;
        } else if is_ws(b[i]) {
            while i < b.len() && is_ws(b[i]) {
                i += 1;
            }
        } else {
            i += c.len_utf8();
        }
        raw.push(start..i);
    }
    let n = raw.len();
    let mut out = Vec::with_capacity(n);
    for (k, r) in raw.into_iter().enumerate() {
        let ws = is_ws(b[r.start]);
        if ws {
            match o.whitespace {
                Whitespace::All => continue,
                Whitespace::LeadingTrailing if k == 0 || k + 1 == n => continue,
                _ => {}
            }
        }
        let key = if ws && o.whitespace == Whitespace::Amount {
            1
        } else {
            let opts = DiffOptions {
                ignore_case: o.ignore_case,
                ..DiffOptions::default()
            };
            hash_line(&opts, &b[r.clone()], b"").0
        };
        out.push(Tok {
            start: r.start,
            end: r.end,
            key,
        });
    }
    out
}

fn push_range(v: &mut Vec<Range<usize>>, r: Range<usize>) {
    if r.is_empty() {
        return;
    }
    if let Some(l) = v.last_mut() {
        if l.end >= r.start {
            l.end = l.end.max(r.end);
            return;
        }
    }
    v.push(r);
}

/// Changed byte ranges of `a` and of `b` (content without terminators).
pub fn inline_diff(a: &str, b: &str, o: &DiffOptions) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    if a.len() > MAX_INLINE || b.len() > MAX_INLINE {
        return (
            std::iter::once(0..a.len()).collect(),
            std::iter::once(0..b.len()).collect(),
        );
    }
    let ta = tokens(a, o);
    let tb = tokens(b, o);
    let ka: Vec<u64> = ta.iter().map(|t| t.key).collect();
    let kb: Vec<u64> = tb.iter().map(|t| t.key).collect();
    let mut ra = Vec::new();
    let mut rb = Vec::new();
    for h in diff_seq(&ka, &kb) {
        let sa = span(&ta, &h.a);
        let sb = span(&tb, &h.b);
        if !h.a.is_empty() && !h.b.is_empty() && h.a.len() <= 4 && h.b.len() <= 4 {
            if let Some((ca, cb)) = refine(&a[sa.clone()], &b[sb.clone()], o) {
                for r in ca {
                    push_range(&mut ra, r.start + sa.start..r.end + sa.start);
                }
                for r in cb {
                    push_range(&mut rb, r.start + sb.start..r.end + sb.start);
                }
                continue;
            }
        }
        push_range(&mut ra, sa);
        push_range(&mut rb, sb);
    }
    (ra, rb)
}

fn span(t: &[Tok], r: &Range<usize>) -> Range<usize> {
    if r.is_empty() {
        let p = t
            .get(r.start)
            .map_or_else(|| t.last().map_or(0, |x| x.end), |x| x.start);
        p..p
    } else {
        t[r.start].start..t[r.end - 1].end
    }
}

/// Character-level diff of two short spans when they share most of their
/// characters.
type Ranges = Vec<Range<usize>>;

fn refine(a: &str, b: &str, o: &DiffOptions) -> Option<(Ranges, Ranges)> {
    let fold = |c: char| {
        if o.ignore_case {
            c.to_lowercase().next().unwrap_or(c)
        } else {
            c
        }
    };
    let ca: Vec<(usize, char)> = a.char_indices().map(|(i, c)| (i, fold(c))).collect();
    let cb: Vec<(usize, char)> = b.char_indices().map(|(i, c)| (i, fold(c))).collect();
    if ca.len() > 200 || cb.len() > 200 {
        return None;
    }
    let xa: Vec<char> = ca.iter().map(|x| x.1).collect();
    let xb: Vec<char> = cb.iter().map(|x| x.1).collect();
    let hs = myers(&xa, &xb, 100)?;
    let common = xa.len() - hs.iter().map(|h| h.a.len()).sum::<usize>();
    if common * 3 < 2 * xa.len().max(xb.len()) {
        return None;
    }
    let off = |v: &[(usize, char)], s: &str, k: usize| v.get(k).map_or(s.len(), |x| x.0);
    let ra = hs
        .iter()
        .map(|h| off(&ca, a, h.a.start)..off(&ca, a, h.a.end))
        .collect();
    let rb = hs
        .iter()
        .map(|h| off(&cb, b, h.b.start)..off(&cb, b, h.b.end))
        .collect();
    Some((ra, rb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_characters() {
        let o = DiffOptions::default();
        let (a, b) = inline_diff("let colour = 1;", "let color = 2;", &o);
        assert_eq!(a, vec![8..9, 13..14]);
        assert_eq!(b, vec![12..13]);
        let (a, b) = inline_diff("alpha beta gamma", "alpha delta gamma", &o);
        assert_eq!((a, b), (vec![6..10], vec![6..11]));
        let (a, b) = inline_diff("x", "x y", &o);
        assert!(a.is_empty());
        assert_eq!(b, vec![1..3]);
    }

    #[test]
    fn options_hide_ignored_differences() {
        let o = DiffOptions {
            ignore_case: true,
            whitespace: Whitespace::All,
            ..Default::default()
        };
        let (a, b) = inline_diff("Foo  Bar", "foo bar", &o);
        assert!(a.is_empty() && b.is_empty(), "{a:?} {b:?}");
        let o = DiffOptions {
            whitespace: Whitespace::Amount,
            ..Default::default()
        };
        let (a, b) = inline_diff("a  b", "a b", &o);
        assert!(a.is_empty() && b.is_empty());
        let (a, _) = inline_diff("é ñ", "é x", &DiffOptions::default());
        assert_eq!(a, vec![3..5]);
    }
}
