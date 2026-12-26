//! Low-level scanning primitives used by search: a SIMD ASCII
//! case-insensitive substring finder, a fast line-terminator counter and
//! whole-word boundary checks.

use memchr::memchr2;

/// Rough frequency rank of a (lowercased) byte in typical text; lower is
/// rarer. Used to pick the two needle bytes the SIMD prefilter looks for.
fn rank(b: u8) -> u8 {
    const LETTERS: &[u8] = b"etaoinsrhldcumfpgwybvkxjqz";
    match b {
        b' ' => 255,
        b'a'..=b'z' => 250 - 8 * LETTERS.iter().position(|&c| c == b).unwrap_or(25) as u8,
        b'0'..=b'9' => 120,
        b'\t' | b'\n' | b'\r' | b',' | b'.' => 100,
        _ => 40,
    }
}

/// ASCII case-insensitive finder for an ASCII needle. Candidates are found
/// with SIMD (AVX2 or SSE2) by comparing two rare needle bytes at once
/// (letters folded with `| 0x20`), then verified with a full comparison.
#[derive(Clone, Debug)]
pub(crate) struct AsciiCi {
    needle: Box<[u8]>,
    i1: usize,
    i2: usize,
    b1: u8,
    b2: u8,
    f1: u8,
    f2: u8,
}

impl AsciiCi {
    /// `None` unless the needle is non-empty ASCII.
    pub(crate) fn new(p: &[u8]) -> Option<AsciiCi> {
        if p.is_empty() || !p.is_ascii() {
            return None;
        }
        let needle: Box<[u8]> = p.to_ascii_lowercase().into();
        let mut idx: Vec<usize> = (0..needle.len()).collect();
        idx.sort_by_key(|&i| (rank(needle[i]), i));
        let i1 = idx[0];
        // Second byte: the rarest one at a different offset with a different
        // value if possible (more selective).
        let i2 = idx
            .iter()
            .copied()
            .find(|&i| i != i1 && needle[i] != needle[i1])
            .or_else(|| idx.get(1).copied())
            .unwrap_or(i1);
        let fold = |b: u8| if b.is_ascii_lowercase() { 0x20 } else { 0 };
        Some(AsciiCi {
            i1,
            i2,
            b1: needle[i1],
            b2: needle[i2],
            f1: fold(needle[i1]),
            f2: fold(needle[i2]),
            needle,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.needle.len()
    }

    #[inline]
    fn verify(&self, h: &[u8], p: usize) -> bool {
        h.get(p..p + self.needle.len())
            .is_some_and(|w| w.eq_ignore_ascii_case(&self.needle))
    }

    fn find_scalar(&self, h: &[u8], mut p: usize) -> Option<usize> {
        let n = self.needle.len();
        while p + n <= h.len() {
            if h[p + self.i1] | self.f1 == self.b1
                && h[p + self.i2] | self.f2 == self.b2
                && self.verify(h, p)
            {
                return Some(p);
            }
            p += 1;
        }
        None
    }

    /// Start of the first occurrence in `h`.
    pub(crate) fn find(&self, h: &[u8]) -> Option<usize> {
        if h.len() < self.needle.len() {
            return None;
        }
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 support was checked at runtime.
                return unsafe { self.find_avx2(h) };
            }
            // SAFETY: SSE2 is part of the x86_64 baseline.
            unsafe { self.find_sse2(h) }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            self.find_scalar(h, 0)
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "sse2")]
    unsafe fn find_sse2(&self, h: &[u8]) -> Option<usize> {
        use std::arch::x86_64::*;
        let n1 = _mm_set1_epi8(self.b1 as i8);
        let n2 = _mm_set1_epi8(self.b2 as i8);
        let m1 = _mm_set1_epi8(self.f1 as i8);
        let m2 = _mm_set1_epi8(self.f2 as i8);
        let imax = self.i1.max(self.i2);
        let ptr = h.as_ptr();
        let mut p = 0;
        while p + imax + 16 <= h.len() {
            // SAFETY: p + i + 16 <= len for both offsets.
            let v1 = _mm_or_si128(_mm_loadu_si128(ptr.add(p + self.i1) as *const __m128i), m1);
            let v2 = _mm_or_si128(_mm_loadu_si128(ptr.add(p + self.i2) as *const __m128i), m2);
            let eq = _mm_and_si128(_mm_cmpeq_epi8(v1, n1), _mm_cmpeq_epi8(v2, n2));
            let mut mask = _mm_movemask_epi8(eq) as u32;
            while mask != 0 {
                let k = p + mask.trailing_zeros() as usize;
                if self.verify(h, k) {
                    return Some(k);
                }
                mask &= mask - 1;
            }
            p += 16;
        }
        self.find_scalar(h, p)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn find_avx2(&self, h: &[u8]) -> Option<usize> {
        use std::arch::x86_64::*;
        let n1 = _mm256_set1_epi8(self.b1 as i8);
        let n2 = _mm256_set1_epi8(self.b2 as i8);
        let m1 = _mm256_set1_epi8(self.f1 as i8);
        let m2 = _mm256_set1_epi8(self.f2 as i8);
        let imax = self.i1.max(self.i2);
        let ptr = h.as_ptr();
        let mut p = 0;
        while p + imax + 32 <= h.len() {
            // SAFETY: p + i + 32 <= len for both offsets.
            let v1 = _mm256_or_si256(
                _mm256_loadu_si256(ptr.add(p + self.i1) as *const __m256i),
                m1,
            );
            let v2 = _mm256_or_si256(
                _mm256_loadu_si256(ptr.add(p + self.i2) as *const __m256i),
                m2,
            );
            let eq = _mm256_and_si256(_mm256_cmpeq_epi8(v1, n1), _mm256_cmpeq_epi8(v2, n2));
            let mut mask = _mm256_movemask_epi8(eq) as u32;
            while mask != 0 {
                let k = p + mask.trailing_zeros() as usize;
                if self.verify(h, k) {
                    return Some(k);
                }
                mask &= mask - 1;
            }
            p += 32;
        }
        self.find_scalar(h, p)
    }
}

/// Numbers of `\n` and `\r` bytes in `s`, in one pass (vectorised by the
/// compiler: u8 lane accumulators flushed every 255 bytes).
fn count_lf_cr(s: &[u8]) -> (u64, u64) {
    let (mut lf, mut cr) = (0u64, 0u64);
    for blk in s.chunks(255) {
        let (a, b) = blk.iter().fold((0u8, 0u8), |(a, b), &x| {
            (
                a.wrapping_add(u8::from(x == b'\n')),
                b.wrapping_add(u8::from(x == b'\r')),
            )
        });
        lf += u64::from(a);
        cr += u64::from(b);
    }
    (lf, cr)
}

/// Number of line terminators (`\n`, lone `\r`; a CRLF counts once, at its
/// `\n`) at positions `a..b` of `h`. `h[b]` is peeked to classify a trailing
/// `\r`; at the end of `h` a final `\r` counts as a terminator.
pub(crate) fn count_terms(h: &[u8], a: usize, b: usize) -> u64 {
    if a >= b {
        return 0;
    }
    let s = &h[a..b];
    let (lf, cr) = count_lf_cr(s);
    if cr == 0 {
        return lf;
    }
    // Positions a..m have a successor inside `h`.
    let m = if b < h.len() { b } else { b - 1 };
    let mut n = 0u64;
    for (cx, cy) in h[a..m].chunks(255).zip(h[a + 1..m + 1].chunks(255)) {
        let acc = cx.iter().zip(cy).fold(0u8, |acc, (&p, &q)| {
            acc.wrapping_add(u8::from((p == b'\n') | ((p == b'\r') & (q != b'\n'))))
        });
        n += u64::from(acc);
    }
    if m < b {
        n += u64::from(matches!(h[b - 1], b'\n' | b'\r'));
    }
    n
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether the character ending right before `s` is a word character.
pub(crate) fn word_before(h: &[u8], s: usize) -> bool {
    if s == 0 {
        return false;
    }
    let b = h[s - 1];
    if b.is_ascii() {
        return b.is_ascii_alphanumeric() || b == b'_';
    }
    let mut st = s - 1;
    while st > 0 && s - st < 4 && h[st] & 0xC0 == 0x80 {
        st -= 1;
    }
    std::str::from_utf8(&h[st..s])
        .ok()
        .and_then(|t| t.chars().next_back())
        .is_some_and(is_word_char)
}

/// Whether the character starting at `e` is a word character.
pub(crate) fn word_after(h: &[u8], e: usize) -> bool {
    let Some(&b) = h.get(e) else { return false };
    if b.is_ascii() {
        return b.is_ascii_alphanumeric() || b == b'_';
    }
    let w = match b {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => return false,
    };
    h.get(e..e + w)
        .and_then(|t| std::str::from_utf8(t).ok())
        .and_then(|t| t.chars().next())
        .is_some_and(is_word_char)
}

/// First `\n`/`\r` in `s`.
#[inline]
pub(crate) fn find_terminator(s: &[u8]) -> Option<usize> {
    memchr2(b'\n', b'\r', s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive_ci(h: &[u8], n: &[u8]) -> Vec<usize> {
        (0..=h.len().saturating_sub(n.len()))
            .filter(|&p| h.len() >= n.len() && h[p..p + n.len()].eq_ignore_ascii_case(n))
            .collect()
    }

    fn all(f: &AsciiCi, h: &[u8]) -> Vec<usize> {
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(p) = f.find(&h[at..]) {
            out.push(at + p);
            at += p + 1;
        }
        out
    }

    #[test]
    fn ascii_ci_matches_naive() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let alphabet = b"aAbBzZ@`[{ -_09\n\r\xc3\xb1";
        for len in [0usize, 1, 5, 31, 32, 33, 100, 1000] {
            let h: Vec<u8> = (0..len)
                .map(|_| {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    alphabet[(rng % alphabet.len() as u64) as usize]
                })
                .collect();
            for n in [
                &b"a"[..],
                b"ab",
                b"Ba",
                b"@",
                b"`",
                b"a-b",
                b"zZz",
                b"[a",
                b"0 9",
            ] {
                let f = AsciiCi::new(n).unwrap();
                assert_eq!(all(&f, &h), naive_ci(&h, n), "needle {:?} len {len}", n);
            }
        }
        assert!(AsciiCi::new("ñ".as_bytes()).is_none());
        assert!(AsciiCi::new(b"").is_none());
    }

    #[test]
    fn terminators_are_counted_like_the_index() {
        let h = b"a\nb\r\nc\rd\r";
        assert_eq!(count_terms(h, 0, h.len()), 4);
        assert_eq!(
            count_terms(h, 0, 4),
            1,
            "\\r followed by \\n is not a terminator"
        );
        assert_eq!(
            count_terms(&h[..4], 0, 4),
            2,
            "a final \\r counts at the end of the buffer"
        );
        assert_eq!(count_terms(h, 4, 5), 1);
        let big: Vec<u8> = b"xy\n".repeat(1000);
        assert_eq!(count_terms(&big, 0, big.len()), 1000);
    }

    #[test]
    fn word_boundaries() {
        let h = "año x_1 é".as_bytes();
        assert!(!word_before(h, 0));
        assert!(word_before(h, 3)); // 'ñ' (bytes 1..3)
        assert!(!word_before(h, 5)); // ' '
        assert!(word_after(h, 1)); // 'ñ'
        assert!(!word_after(h, 4)); // ' '
        assert!(word_after(h, h.len() - 2)); // 'é'
        assert!(!word_after(h, h.len()));
    }
}
