//! Diff of two sequences of line hashes held in memory (one window of the
//! streaming comparison, or a small region being re-compared).
//!
//! 1. Common prefix and suffix are trimmed.
//! 2. Patience anchoring: lines that occur exactly once on each side are
//!    matched, the longest increasing subsequence of those pairs is kept as
//!    anchors, and the gaps between anchors are solved recursively.
//! 3. A gap without unique lines goes to Myers' O(ND) algorithm with a
//!    bounded edit distance; past the bound the gap is reported as one
//!    replaced block (the coarse fallback for pathological inputs).
//!
//! Memory is O(n + m) plus Myers' trace, which the bound keeps small.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;

/// Largest edit distance Myers' algorithm explores in one gap.
pub const MAX_D: usize = 2000;

/// A changed block of a window diff, in positions of the two sequences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelHunk {
    pub a: Range<usize>,
    pub b: Range<usize>,
}

/// The keys are already hashes.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ b as u64;
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

type IdMap<V> = HashMap<u64, V, BuildHasherDefault<IdHasher>>;

/// Changed blocks turning `a` into `b`, sorted, separated by at least one
/// equal element.
pub fn diff_seq<T: Eq + Copy + Into<u64>>(a: &[T], b: &[T]) -> Vec<RelHunk> {
    let mut out = Vec::new();
    let mut work = vec![(0usize, a.len(), 0usize, b.len())];
    while let Some((mut a0, mut a1, mut b0, mut b1)) = work.pop() {
        while a0 < a1 && b0 < b1 && a[a0] == b[b0] {
            a0 += 1;
            b0 += 1;
        }
        while a0 < a1 && b0 < b1 && a[a1 - 1] == b[b1 - 1] {
            a1 -= 1;
            b1 -= 1;
        }
        if a0 == a1 && b0 == b1 {
            continue;
        }
        if a0 == a1 || b0 == b1 {
            out.push(RelHunk {
                a: a0..a1,
                b: b0..b1,
            });
            continue;
        }
        let anchors = if (a1 - a0) + (b1 - b0) > 8 {
            patience_anchors(&a[a0..a1], &b[b0..b1])
        } else {
            Vec::new()
        };
        if anchors.is_empty() {
            match myers(&a[a0..a1], &b[b0..b1], MAX_D) {
                Some(hs) => out.extend(hs.into_iter().map(|h| RelHunk {
                    a: h.a.start + a0..h.a.end + a0,
                    b: h.b.start + b0..h.b.end + b0,
                })),
                None => out.push(RelHunk {
                    a: a0..a1,
                    b: b0..b1,
                }),
            }
            continue;
        }
        let (mut pa, mut pb) = (a0, b0);
        for (x, y) in anchors {
            work.push((pa, a0 + x, pb, b0 + y));
            pa = a0 + x + 1;
            pb = b0 + y + 1;
        }
        work.push((pa, a1, pb, b1));
    }
    out.sort_by_key(|h| (h.a.start, h.b.start));
    let mut merged: Vec<RelHunk> = Vec::with_capacity(out.len());
    for h in out {
        if let Some(l) = merged.last_mut() {
            if l.a.end >= h.a.start && l.b.end >= h.b.start {
                l.a.end = l.a.end.max(h.a.end);
                l.b.end = l.b.end.max(h.b.end);
                continue;
            }
        }
        merged.push(h);
    }
    merged
}

/// Pairs `(i, j)` of elements unique on both sides, longest chain
/// increasing in both.
fn patience_anchors<T: Eq + Copy + Into<u64>>(a: &[T], b: &[T]) -> Vec<(usize, usize)> {
    // (count in a, count in b, position in a, position in b)
    let mut m: IdMap<(u8, u8, u32, u32)> = IdMap::default();
    m.reserve(a.len().min(1 << 20));
    for (i, &x) in a.iter().enumerate() {
        let e = m.entry(x.into()).or_insert((0, 0, 0, 0));
        e.0 = e.0.saturating_add(1);
        e.2 = i as u32;
    }
    for (j, &y) in b.iter().enumerate() {
        if let Some(e) = m.get_mut(&y.into()) {
            e.1 = e.1.saturating_add(1);
            e.3 = j as u32;
        }
    }
    let mut pairs: Vec<(u32, u32)> = a
        .iter()
        .filter_map(|&x| {
            let e = m.get(&x.into())?;
            (e.0 == 1 && e.1 == 1).then_some((e.2, e.3))
        })
        .collect();
    drop(m);
    pairs.sort_unstable();
    lis(&pairs)
        .into_iter()
        .map(|(i, j)| (i as usize, j as usize))
        .collect()
}

/// Longest subsequence of `pairs` (sorted by first) increasing in second.
fn lis(pairs: &[(u32, u32)]) -> Vec<(u32, u32)> {
    if pairs.is_empty() {
        return Vec::new();
    }
    let mut tails: Vec<usize> = Vec::new();
    let mut prev = vec![usize::MAX; pairs.len()];
    for (k, &(_, y)) in pairs.iter().enumerate() {
        let pos = tails.partition_point(|&t| pairs[t].1 < y);
        if pos > 0 {
            prev[k] = tails[pos - 1];
        }
        if pos == tails.len() {
            tails.push(k);
        } else {
            tails[pos] = k;
        }
    }
    let mut out = Vec::with_capacity(tails.len());
    let mut k = *tails.last().unwrap();
    loop {
        out.push(pairs[k]);
        if prev[k] == usize::MAX {
            break;
        }
        k = prev[k];
    }
    out.reverse();
    out
}

/// Myers' greedy diff; `None` when the edit distance exceeds `max_d`.
pub fn myers<T: Eq>(a: &[T], b: &[T], max_d: usize) -> Option<Vec<RelHunk>> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let max_d = max_d.min((n + m) as usize);
    let off = max_d as isize + 1;
    let mut v = vec![0isize; 2 * max_d + 3];
    // trace[d]: v[-d..=d] after step d.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut end_d = None;
    'outer: for d in 0..=max_d as isize {
        let mut k = -d;
        while k <= d {
            let mut x =
                if k == -d || (k != d && v[(off + k - 1) as usize] < v[(off + k + 1) as usize]) {
                    v[(off + k + 1) as usize]
                } else {
                    v[(off + k - 1) as usize] + 1
                };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[(off + k) as usize] = x;
            if x >= n && y >= m {
                trace.push(v[(off - d) as usize..=(off + d) as usize].to_vec());
                end_d = Some(d);
                break 'outer;
            }
            k += 2;
        }
        trace.push(v[(off - d) as usize..=(off + d) as usize].to_vec());
    }
    let d_end = end_d?;
    // Walk back collecting equal diagonals.
    let mut equal: Vec<(isize, isize, isize)> = Vec::new(); // (x, y, len) runs
    let (mut x, mut y) = (n, m);
    let mut d = d_end;
    while d > 0 {
        let k = x - y;
        let pv = &trace[(d - 1) as usize];
        let get = |kk: isize| pv[(kk + d - 1) as usize];
        let prev_k = if k == -d || (k != d && get(k - 1) < get(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let px = get(prev_k);
        let py = px - prev_k;
        let (mx, my) = if prev_k == k + 1 {
            (px, px - k)
        } else {
            (px + 1, px + 1 - k)
        };
        if x > mx {
            equal.push((mx, my, x - mx));
        }
        let _ = py;
        x = px;
        y = py;
        d -= 1;
    }
    if x > 0 {
        equal.push((0, 0, x));
    }
    let _ = y;
    equal.reverse();
    let mut out = Vec::new();
    let (mut pa, mut pb) = (0isize, 0isize);
    for (ex, ey, len) in equal {
        if ex > pa || ey > pb {
            out.push(RelHunk {
                a: pa as usize..ex as usize,
                b: pb as usize..ey as usize,
            });
        }
        pa = ex + len;
        pb = ey + len;
    }
    if pa < n || pb < m {
        out.push(RelHunk {
            a: pa as usize..n as usize,
            b: pb as usize..m as usize,
        });
    }
    Some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Applies hunks of `a -> b`: must give `b` back.
    pub fn apply<T: Copy>(a: &[T], b: &[T], hs: &[RelHunk]) -> Vec<T> {
        let mut out = Vec::new();
        let mut pa = 0;
        for h in hs {
            out.extend_from_slice(&a[pa..h.a.start]);
            out.extend_from_slice(&b[h.b.clone()]);
            pa = h.a.end;
        }
        out.extend_from_slice(&a[pa..]);
        out
    }

    pub struct Rng(pub u64);
    impl Rng {
        pub fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        pub fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    fn check(a: &[u64], b: &[u64]) -> Vec<RelHunk> {
        let hs = diff_seq(a, b);
        assert_eq!(apply(a, b, &hs), b, "a={a:?} b={b:?} hs={hs:?}");
        // Equal parts really are equal, hunks are sorted and separated.
        let mut pa = 0;
        let mut pb = 0;
        for h in &hs {
            assert!(h.a.start >= pa && h.b.start >= pb);
            assert_eq!(h.a.start - pa, h.b.start - pb);
            assert_eq!(a[pa..h.a.start], b[pb..h.b.start]);
            if pa > 0 || pb > 0 {
                assert!(h.a.start > pa, "hunks not separated");
            }
            pa = h.a.end;
            pb = h.b.end;
        }
        assert_eq!(a[pa..], b[pb..]);
        hs
    }

    #[test]
    fn small_cases() {
        assert!(check(&[], &[]).is_empty());
        assert_eq!(
            check(&[1, 2, 3], &[1, 3]),
            vec![RelHunk { a: 1..2, b: 1..1 }]
        );
        assert_eq!(
            check(&[1, 3], &[1, 2, 3]),
            vec![RelHunk { a: 1..1, b: 1..2 }]
        );
        check(&[1, 2, 3, 4, 5], &[5, 4, 3, 2, 1]);
        check(&[1, 1, 1, 2], &[2, 1, 1, 1]);
        let m = myers(&[1, 2, 3], &[1, 9, 3], 10).unwrap();
        assert_eq!(m, vec![RelHunk { a: 1..2, b: 1..2 }]);
    }

    #[test]
    fn minimal_for_myers_sized_inputs() {
        // A single change in repeated lines is found exactly.
        let a: Vec<u64> = (0..200).map(|i| i % 3).collect();
        let mut b = a.clone();
        b[100] = 7;
        let hs = check(&a, &b);
        assert_eq!(
            hs,
            vec![RelHunk {
                a: 100..101,
                b: 100..101
            }]
        );
    }

    #[test]
    fn random_property_apply_reproduces_b() {
        let mut r = Rng(0x1234_5678_9abc_def1);
        for _ in 0..400 {
            let alpha = 1 + r.below(30);
            let n = r.below(80) as usize;
            let a: Vec<u64> = (0..n).map(|_| r.below(alpha)).collect();
            let mut b = a.clone();
            for _ in 0..r.below(8) {
                let p = r.below(b.len() as u64 + 1) as usize;
                match r.below(3) {
                    0 => b.insert(p, r.below(alpha)),
                    1 if p < b.len() => {
                        b.remove(p);
                    }
                    _ if p < b.len() => b[p] = r.below(alpha),
                    _ => {}
                }
            }
            check(&a, &b);
            let c: Vec<u64> = (0..r.below(60)).map(|_| r.below(alpha)).collect();
            check(&a, &c);
        }
    }

    #[test]
    fn coarse_fallback_past_the_bound() {
        let a: Vec<u64> = (0..50).map(|i| i % 2).collect();
        let b: Vec<u64> = (0..50).map(|i| (i % 2) + 2).collect();
        assert!(myers(&a, &b, 10).is_none());
        let hs = check(&a, &b);
        assert_eq!(hs.len(), 1);
    }
}
