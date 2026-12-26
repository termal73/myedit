//! Line diff (Myers' O(ND) algorithm with a cap on D) used for the gutter
//! markers and for "Ver cambios del archivo".
//!
//! Lines are compared without their line ending (`\n`, `\r\n` or `\r`), so a
//! working copy checked out with CRLF compares equal to a LF blob in HEAD.

use std::collections::HashMap;
use std::ops::Range;

/// Above this edit distance the changed middle part is reported as one
/// modified block instead of being diffed exactly (keeps time and memory
/// bounded on files that changed completely).
pub const MAX_EDIT_DISTANCE: usize = 4000;

/// One changed region: `old` lines were replaced by `new` lines (0-based
/// line indices; either range may be empty).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub old: Range<usize>,
    pub new: Range<usize>,
}

/// Kind of a gutter marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkKind {
    Added,
    Modified,
    /// Lines were removed just above `lines.start` (`lines` is empty).
    Deleted,
}

/// A gutter marker over lines of the new text (0-based).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub lines: Range<u64>,
    pub kind: MarkKind,
}

/// Splits `text` into lines without their terminators. A final line ending
/// does not start an extra empty line (like git).
pub fn split_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\n' => {
                out.push(&text[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                out.push(&text[start..i]);
                i += if b.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < b.len() {
        out.push(&text[start..]);
    }
    out
}

/// Differences between `old` and `new`, line by line.
pub fn diff_lines(old: &str, new: &str) -> Vec<Hunk> {
    let a = split_lines(old);
    let b = split_lines(new);
    diff_slices(&a, &b)
}

/// Differences between two line lists.
pub fn diff_slices<'s>(a: &[&'s str], b: &[&'s str]) -> Vec<Hunk> {
    // Common prefix and suffix are never part of a hunk.
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..]
        .iter()
        .rev()
        .zip(b[pre..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a_mid, b_mid) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    if a_mid.is_empty() && b_mid.is_empty() {
        return Vec::new();
    }
    // Intern the lines so the inner loop compares integers.
    let mut ids: HashMap<&'s str, u32> = HashMap::new();
    let mut intern = |s: &'s str| -> u32 {
        let n = ids.len() as u32;
        *ids.entry(s).or_insert(n)
    };
    let ai: Vec<u32> = a_mid.iter().map(|s| intern(s)).collect();
    let bi: Vec<u32> = b_mid.iter().map(|s| intern(s)).collect();
    let hunks = match myers(&ai, &bi, MAX_EDIT_DISTANCE) {
        Some(h) => h,
        None => vec![Hunk {
            old: 0..ai.len(),
            new: 0..bi.len(),
        }],
    };
    hunks
        .into_iter()
        .map(|h| Hunk {
            old: h.old.start + pre..h.old.end + pre,
            new: h.new.start + pre..h.new.end + pre,
        })
        .collect()
}

/// Myers' greedy algorithm; `None` when the edit distance exceeds `max_d`.
fn myers(a: &[u32], b: &[u32], max_d: usize) -> Option<Vec<Hunk>> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let max = ((n + m) as usize).min(max_d) as isize;
    let off = max + 1;
    let mut v = vec![0isize; (2 * max + 3) as usize];
    // trace[d] = v[off-d-1 ..= off+d+1] before step d.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'outer: for d in 0..=max {
        let lo = (off - d - 1) as usize;
        let hi = (off + d + 1) as usize;
        trace.push(v[lo..=hi].to_vec());
        let mut k = -d;
        while k <= d {
            let idx = (off + k) as usize;
            let mut x = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }
    let dmax = found?;
    // Backtrack: collect the edit moves from the end.
    let mut x = n;
    let mut y = m;
    // (old index, new index, is_delete) of every single-line edit, reversed.
    let mut edits: Vec<(isize, isize, bool)> = Vec::new();
    for d in (1..=dmax).rev() {
        let snap = &trace[d as usize];
        let get = |k: isize| snap[(k + d + 1) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && get(k - 1) < get(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = get(prev_k);
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
        }
        if x == prev_x {
            // Insertion of b[prev_y].
            edits.push((prev_x, prev_y, false));
        } else {
            // Deletion of a[prev_x].
            edits.push((prev_x, prev_y, true));
        }
        x = prev_x;
        y = prev_y;
    }
    edits.reverse();
    // Group consecutive edits into hunks.
    let mut hunks: Vec<Hunk> = Vec::new();
    for (ox, oy, del) in edits {
        let (ox, oy) = (ox as usize, oy as usize);
        let (old, new) = if del {
            (ox..ox + 1, oy..oy)
        } else {
            (ox..ox, oy..oy + 1)
        };
        match hunks.last_mut() {
            Some(h) if h.old.end == old.start && h.new.end == new.start => {
                h.old.end = old.end;
                h.new.end = new.end;
            }
            _ => hunks.push(Hunk { old, new }),
        }
    }
    Some(hunks)
}

/// Gutter markers for `hunks` (lines of the new text).
pub fn marks(hunks: &[Hunk]) -> Vec<Mark> {
    hunks
        .iter()
        .map(|h| {
            let lines = h.new.start as u64..h.new.end as u64;
            let kind = if h.old.is_empty() {
                MarkKind::Added
            } else if h.new.is_empty() {
                MarkKind::Deleted
            } else {
                MarkKind::Modified
            };
            Mark { lines, kind }
        })
        .collect()
}

/// A unified diff (`diff -u` format) between `old` and `new`, with
/// `context` lines around each change. Empty when they are equal.
pub fn unified(old_name: &str, new_name: &str, old: &str, new: &str, context: usize) -> String {
    let a = split_lines(old);
    let b = split_lines(new);
    let hunks = diff_slices(&a, &b);
    if hunks.is_empty() {
        return String::new();
    }
    let mut out = format!("--- {old_name}\n+++ {new_name}\n");
    // Merge hunks whose context overlaps.
    let mut groups: Vec<Vec<&Hunk>> = Vec::new();
    for h in &hunks {
        match groups.last_mut() {
            Some(g) if h.old.start <= g.last().unwrap().old.end + 2 * context => g.push(h),
            _ => groups.push(vec![h]),
        }
    }
    for g in groups {
        let first = g[0];
        let last = g[g.len() - 1];
        let os = first.old.start.saturating_sub(context);
        let ns = first.new.start.saturating_sub(context);
        let oe = (last.old.end + context).min(a.len());
        let ne = (last.new.end + context).min(b.len());
        let range = |s: usize, e: usize| {
            let len = e - s;
            let start = if len == 0 { s } else { s + 1 };
            if len == 1 {
                format!("{start}")
            } else {
                format!("{start},{len}")
            }
        };
        out += &format!("@@ -{} +{} @@\n", range(os, oe), range(ns, ne));
        let mut o = os;
        for h in g {
            for line in &a[o..h.old.start] {
                out += &format!(" {line}\n");
            }
            for line in &a[h.old.clone()] {
                out += &format!("-{line}\n");
            }
            for line in &b[h.new.clone()] {
                out += &format!("+{line}\n");
            }
            o = h.old.end;
        }
        for line in &a[o..oe] {
            out += &format!(" {line}\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Applies hunks to `a` and checks the result is `b`.
    fn check(a: &str, b: &str) -> Vec<Hunk> {
        let al = split_lines(a);
        let bl = split_lines(b);
        let hunks = diff_slices(&al, &bl);
        let mut out: Vec<&str> = Vec::new();
        let mut o = 0;
        for h in &hunks {
            assert!(h.old.start >= o, "{hunks:?}");
            out.extend(&al[o..h.old.start]);
            out.extend(&bl[h.new.clone()]);
            o = h.old.end;
        }
        out.extend(&al[o..]);
        assert_eq!(out, bl, "{hunks:?}");
        hunks
    }

    #[test]
    fn lines_split_like_git() {
        assert_eq!(split_lines("a\nb\n"), ["a", "b"]);
        assert_eq!(split_lines("a\r\nb"), ["a", "b"]);
        assert_eq!(split_lines("a\rb\r\n\n"), ["a", "b", ""]);
        assert!(split_lines("").is_empty());
    }

    #[test]
    fn simple_changes() {
        assert!(check("a\nb\nc\n", "a\nb\nc\n").is_empty());
        let h = check("a\nb\nc\n", "a\nX\nc\n");
        assert_eq!(marks(&h)[0].kind, MarkKind::Modified);
        assert_eq!(marks(&h)[0].lines, 1..2);
        let h = check("a\nc\n", "a\nb\nc\n");
        assert_eq!(
            marks(&h),
            [Mark {
                lines: 1..2,
                kind: MarkKind::Added
            }]
        );
        let h = check("a\nb\nc\n", "a\nc\n");
        assert_eq!(
            marks(&h),
            [Mark {
                lines: 1..1,
                kind: MarkKind::Deleted
            }]
        );
        check("", "x\ny\n");
        check("x\ny\n", "");
    }

    #[test]
    fn crlf_equals_lf() {
        assert!(diff_lines("a\nb\n", "a\r\nb\r\n").is_empty());
    }

    #[test]
    fn random_edits_round_trip() {
        // Deterministic pseudo-random edits.
        let mut seed = 0x1234_5678_u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..200 {
            let a: Vec<String> = (0..rnd(40)).map(|_| format!("l{}", rnd(8))).collect();
            let mut b = a.clone();
            for _ in 0..rnd(6) {
                match rnd(3) {
                    0 if !b.is_empty() => {
                        let i = rnd(b.len() as u64) as usize;
                        b.remove(i);
                    }
                    1 => {
                        let i = rnd(b.len() as u64 + 1) as usize;
                        b.insert(i, format!("n{}", rnd(8)));
                    }
                    _ if !b.is_empty() => {
                        let i = rnd(b.len() as u64) as usize;
                        b[i] = format!("m{}", rnd(8));
                    }
                    _ => {}
                }
            }
            check(&a.join("\n"), &b.join("\n"));
        }
    }

    #[test]
    fn too_many_changes_give_one_block() {
        let a: String = (0..10_000).map(|i| format!("a{i}\n")).collect();
        let b: String = (0..10_000).map(|i| format!("b{i}\n")).collect();
        let h = diff_lines(&a, &b);
        assert_eq!(
            h,
            [Hunk {
                old: 0..10_000,
                new: 0..10_000
            }]
        );
    }

    #[test]
    fn unified_format() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let new = "1\n2\n3\nX\n5\n6\n7\n8\n9\n10\n11\n";
        let u = unified("a/f", "b/f", old, new, 2);
        assert_eq!(
            u,
            "--- a/f\n+++ b/f\n@@ -2,5 +2,5 @@\n 2\n 3\n-4\n+X\n 5\n 6\n@@ -9,2 +9,3 @@\n 9\n 10\n+11\n"
        );
        assert_eq!(unified("a", "b", "x\n", "x\n", 3), "");
        assert_eq!(
            unified("a", "b", "", "x\n", 3),
            "--- a\n+++ b\n@@ -0,0 +1 @@\n+x\n"
        );
    }
}
