//! Extra search engines of [`crate::Matcher`]: the backtracking regex
//! ("Regex avanzada", lookaround and backreferences), numeric ranges and
//! approximate (fuzzy) text. Each one finds the first match at or after a
//! byte offset of a window, like the other engines, so find next /
//! previous, find all, count and replace all work with all of them.

use std::sync::{Arc, Mutex};

use crate::transform::sort::Myers;

// ----------------------------------------------------------------------
// Advanced regex (fancy-regex)
// ----------------------------------------------------------------------

/// Backtracking steps allowed per match attempt; a pattern that needs more
/// is reported as too costly instead of hanging the search.
pub const BACKTRACK_LIMIT: usize = 1_000_000;
/// Bytes before the search position given to look-behind.
pub const FANCY_CONTEXT: usize = 4096;
/// First slice of the window validated and searched at once (doubled
/// until a match is surely complete).
const FANCY_CHUNK: usize = 16 << 10;
/// A match must end this far before the end of the searched slice to be
/// accepted (room for look-ahead), unless the slice reaches the end of
/// the window.
const FANCY_MARGIN: usize = 4096;

/// A compiled advanced regex and the first runtime error it hit.
#[derive(Clone, Debug)]
pub struct Fancy {
    re: fancy_regex::Regex,
    error: Arc<Mutex<Option<String>>>,
}

fn is_cont(b: u8) -> bool {
    b & 0xC0 == 0x80
}

impl Fancy {
    /// `pattern` with the editor's conventions: multi-line (`^`/`$` at
    /// line boundaries), `.` without `\n` unless `dot_all`.
    pub fn new(
        pattern: &str,
        case_sensitive: bool,
        whole_word: bool,
        dot_all: bool,
    ) -> Result<Fancy, String> {
        // Inline flags: the builder's case option does not reach every
        // part of a pattern with look-around.
        let flags = format!(
            "(?m{}{})",
            if dot_all { "s" } else { "" },
            if case_sensitive { "" } else { "i" }
        );
        let body = if whole_word {
            let w = r"[\p{Alphabetic}\p{N}_]";
            format!("(?<!{w})(?:{pattern})(?!{w})")
        } else {
            pattern.to_string()
        };
        // Validate the user's pattern alone first so errors point at it.
        fancy_regex::RegexBuilder::new(pattern)
            .build()
            .map_err(|e| e.to_string())?;
        let re = fancy_regex::RegexBuilder::new(&format!("{flags}{body}"))
            .backtrack_limit(BACKTRACK_LIMIT)
            .delegate_size_limit(64 << 20)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Fancy {
            re,
            error: Arc::new(Mutex::new(None)),
        })
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn fail(&self, e: fancy_regex::Error) {
        let mut g = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            *g = Some(match e {
                fancy_regex::Error::RuntimeError(
                    fancy_regex::RuntimeError::BacktrackLimitExceeded,
                ) => {
                    format!(
                        "La expresión avanzada es demasiado costosa (más de {} pasos de retroceso en una posición): simplifíquela, por ejemplo evitando cuantificadores anidados como (a+)+",
                        BACKTRACK_LIMIT
                    )
                }
                other => format!("Error de la expresión avanzada: {other}"),
            });
        }
    }

    /// Start of the look-behind context for a search at `at`: a char
    /// boundary at most [`FANCY_CONTEXT`] bytes before it.
    fn context_start(hay: &[u8], at: usize) -> usize {
        let mut lo = at.saturating_sub(FANCY_CONTEXT);
        while lo < at && is_cont(hay[lo]) {
            lo += 1;
        }
        lo
    }

    /// First match starting at or after `at` (bytes that are not UTF-8
    /// are never part of a match).
    pub fn find(&self, hay: &[u8], at: usize) -> Option<(usize, usize)> {
        if self.error().is_some() || at > hay.len() {
            return None;
        }
        // A search never starts in the middle of a character.
        let mut at = at;
        while at < hay.len() && is_cont(hay[at]) {
            at += 1;
        }
        let mut lo = Self::context_start(hay, at);
        let mut chunk = FANCY_CHUNK;
        loop {
            let mut end = at.saturating_add(chunk).min(hay.len());
            while end > at && end < hay.len() && is_cont(hay[end]) {
                end -= 1;
            }
            let (valid_end, bad) = match std::str::from_utf8(&hay[lo..end]) {
                Ok(_) => (end, None),
                Err(e) => (lo + e.valid_up_to(), Some(e.error_len().unwrap_or(1))),
            };
            if valid_end < at {
                // Invalid bytes in the look-behind context: start after them.
                lo = valid_end + bad.unwrap_or(1);
                if lo > at {
                    at = lo;
                }
                continue;
            }
            // Checked again: another program may be writing to the mapped file.
            let seg = std::str::from_utf8(&hay[lo..valid_end]).ok()?;
            let whole = valid_end == hay.len() || bad.is_some();
            match self.re.find_from_pos(seg, at - lo) {
                Ok(Some(m)) => {
                    if whole || m.end() + FANCY_MARGIN <= seg.len() {
                        return Some((lo + m.start(), lo + m.end()));
                    }
                }
                Ok(None) => {
                    if valid_end == hay.len() {
                        return None;
                    }
                    if let Some(n) = bad {
                        at = valid_end + n;
                        lo = at;
                        chunk = FANCY_CHUNK;
                        if at >= hay.len() {
                            return None;
                        }
                        continue;
                    }
                }
                Err(e) => {
                    self.fail(e);
                    return None;
                }
            }
            chunk = chunk.saturating_mul(2);
        }
    }

    /// Appends `replacement` with `$n` / `${name}` expanded for the match
    /// `s..e` of `hay`.
    pub fn expand_into(
        &self,
        hay: &[u8],
        s: usize,
        e: usize,
        replacement: &[u8],
        dst: &mut Vec<u8>,
    ) {
        let lo = Self::context_start(hay, s);
        let mut end = e.saturating_add(FANCY_MARGIN).min(hay.len());
        while end > e && end < hay.len() && is_cont(hay[end]) {
            end -= 1;
        }
        let valid = match std::str::from_utf8(&hay[lo..end]) {
            Ok(_) => end,
            Err(x) => lo + x.valid_up_to(),
        };
        let Ok(seg) = std::str::from_utf8(&hay[lo..valid.max(lo)]) else {
            return;
        };
        let rep = String::from_utf8_lossy(replacement);
        match self.re.captures_from_pos(seg, s.saturating_sub(lo)) {
            Ok(Some(c)) => {
                let mut out = String::new();
                c.expand(&rep, &mut out);
                dst.extend_from_slice(out.as_bytes());
            }
            Ok(None) => dst.extend_from_slice(rep.as_bytes()),
            Err(x) => self.fail(x),
        }
    }
}

// ----------------------------------------------------------------------
// Numeric range
// ----------------------------------------------------------------------

/// "Rango numérico": numbers in the text whose value lies in `lo..=hi`.
///
/// A number is an optional sign (only when not glued to a word, so in
/// `10-20` both are positive), digits and an optional `.` decimal part. It
/// is not counted when it is glued after a letter or `_` (`x86`, `v2`), or
/// when it is part of a dotted sequence (`1.2.3`, IP addresses). Units
/// after it are fine (`10px`).
#[derive(Clone, Debug, PartialEq)]
pub struct NumRange {
    pub lo: f64,
    pub hi: f64,
}

/// Longest number token considered (longer runs of digits are skipped).
const MAX_NUMBER: usize = 64;

fn parse_num(s: &str) -> Result<f64, String> {
    let t = s.trim().replace(',', ".");
    t.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| format!("«{}» no es un número", s.trim()))
}

impl NumRange {
    /// `a..b`, `a .. b`, `..b`, `a..`, `a - b` (with spaces) or a single
    /// number. Decimal separator `.` (a `,` is read as `.` too). The ends
    /// are included and may come in any order.
    pub fn parse(p: &str) -> Result<NumRange, String> {
        let p = p.trim();
        if p.is_empty() {
            return Err("Escribe un rango como 100..250".into());
        }
        let (a, b) = if let Some((a, b)) = p.split_once("..") {
            (a, b)
        } else if let Some((a, b)) = p.split_once(" - ") {
            (a, b)
        } else {
            (p, p)
        };
        let lo = if a.trim().is_empty() {
            f64::NEG_INFINITY
        } else {
            parse_num(a)?
        };
        let hi = if b.trim().is_empty() {
            f64::INFINITY
        } else {
            parse_num(b)?
        };
        if lo.is_infinite() && hi.is_infinite() {
            return Err("Indica al menos un extremo del rango".into());
        }
        Ok(NumRange {
            lo: lo.min(hi),
            hi: lo.max(hi),
        })
    }

    pub fn find(&self, hay: &[u8], at: usize) -> Option<(usize, usize)> {
        let n = hay.len();
        let digit = |i: usize| i < n && hay[i].is_ascii_digit();
        let wordy = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
        let mut i = at;
        // A token that started before `at` belongs to an earlier search.
        if i > 0 && i < n && digit(i) {
            let p = hay[i - 1];
            let cont = p.is_ascii_digit()
                || (p == b'.' && i >= 2 && hay[i - 2].is_ascii_digit())
                || ((p == b'-' || p == b'+') && (i < 2 || !wordy(hay[i - 2])));
            if cont {
                while i < n && (digit(i) || (hay[i] == b'.' && digit(i + 1))) {
                    i += 1;
                }
            }
        }
        while i < n {
            let b = hay[i];
            let start = i;
            let signed = (b == b'-' || b == b'+') && digit(i + 1);
            if !(b.is_ascii_digit() || signed) {
                i += 1;
                continue;
            }
            let prev = if start > 0 {
                Some(hay[start - 1])
            } else {
                None
            };
            if signed && prev.is_some_and(|p| wordy(p) || p == b'.') {
                // `10-20`: the `-` is a separator.
                i += 1;
                continue;
            }
            let glued = prev.is_some_and(|p| {
                wordy(p) || (p == b'.' && start >= 2 && hay[start - 2].is_ascii_digit())
            });
            let mut j = if signed { i + 1 } else { i };
            while digit(j) {
                j += 1;
            }
            if j < n && hay[j] == b'.' && digit(j + 1) {
                j += 1;
                while digit(j) {
                    j += 1;
                }
            }
            let dotted = j < n && hay[j] == b'.' && digit(j + 1);
            if glued || dotted || j - start > MAX_NUMBER {
                // Skip the whole run of digits and dots.
                while j < n && (digit(j) || (hay[j] == b'.' && digit(j + 1))) {
                    j += 1;
                }
                i = j;
                continue;
            }
            let txt = std::str::from_utf8(&hay[start..j]).ok()?;
            if let Ok(v) = txt.parse::<f64>() {
                if v >= self.lo && v <= self.hi {
                    return Some((start, j));
                }
            }
            i = j;
        }
        None
    }

    /// Bytes of overlap needed between windows.
    pub fn overlap(&self) -> u64 {
        MAX_NUMBER as u64 + 8
    }
}

// ----------------------------------------------------------------------
// Fuzzy
// ----------------------------------------------------------------------

/// Longest pattern of the approximate search (characters).
pub const FUZZY_MAX_CHARS: usize = 64;
/// Most edits tolerated.
pub const FUZZY_MAX_EDITS: u32 = 8;

/// Approximate text: substrings within `k` edits (insertions, deletions,
/// substitutions of characters) of the pattern. The cost is linear in the
/// text (Myers' bit-parallel algorithm, pattern of up to 64 characters);
/// the start of each match is the one with fewest edits (then the
/// shortest), at most `pattern + k` characters before its end.
#[derive(Clone, Debug)]
pub struct Fuzzy {
    fwd: Myers,
    rev: Myers,
    m: usize,
    k: usize,
    fold: bool,
}

/// Decodes `hay[i..]` one character at a time: `(char, byte length)`;
/// an invalid byte is U+FFFD of length 1.
fn decode_at(hay: &[u8], i: usize) -> (char, usize) {
    let end = (i + 4).min(hay.len());
    match std::str::from_utf8(&hay[i..end]) {
        Ok(s) => s
            .chars()
            .next()
            .map_or(('\u{FFFD}', 1), |c| (c, c.len_utf8())),
        Err(e) if e.valid_up_to() > 0 => {
            let s = std::str::from_utf8(&hay[i..i + e.valid_up_to()]).unwrap_or_default();
            let c = s.chars().next().expect("non-empty");
            (c, c.len_utf8())
        }
        Err(_) => ('\u{FFFD}', 1),
    }
}

/// The character ending at byte `i` (exclusive) and its length.
fn decode_before(hay: &[u8], i: usize) -> (char, usize) {
    for n in 1..=4.min(i) {
        if let Ok(s) = std::str::from_utf8(&hay[i - n..i]) {
            if let Some(c) = s.chars().next() {
                return (c, n);
            }
        }
    }
    ('\u{FFFD}', 1)
}

impl Fuzzy {
    pub fn new(pattern: &str, k: u32, case_sensitive: bool) -> Result<Fuzzy, String> {
        let fold = !case_sensitive;
        let p: Vec<char> = pattern.chars().map(|c| fold_char(c, fold)).collect();
        if p.is_empty() {
            return Err("Escribe el texto a buscar".into());
        }
        if p.len() > FUZZY_MAX_CHARS {
            return Err(format!(
                "La búsqueda aproximada admite textos de hasta {FUZZY_MAX_CHARS} caracteres"
            ));
        }
        if k == 0 || k > FUZZY_MAX_EDITS {
            return Err(format!(
                "El número de diferencias debe estar entre 1 y {FUZZY_MAX_EDITS}"
            ));
        }
        if k as usize >= p.len() {
            return Err("Con tantas diferencias cualquier texto coincidiría: use un texto más largo o menos diferencias".into());
        }
        let r: Vec<char> = p.iter().rev().copied().collect();
        Ok(Fuzzy {
            fwd: Myers::new(&p),
            rev: Myers::new(&r),
            m: p.len(),
            k: k as usize,
            fold,
        })
    }

    pub fn overlap(&self) -> u64 {
        ((self.m + self.k) * 4 + 8) as u64
    }

    pub fn find(&self, hay: &[u8], at: usize) -> Option<(usize, usize)> {
        if at >= hay.len() {
            return None;
        }
        let mut pos = at;
        let mut found: Option<(usize, usize)> = None; // (chars consumed, distance)
        let fold = self.fold;
        let chars = std::iter::from_fn(|| {
            if pos >= hay.len() {
                return None;
            }
            let (c, n) = decode_at(hay, pos);
            pos += n;
            Some(fold_char(c, fold))
        });
        let k = self.k;
        self.fwd.scan(chars, |i, d| {
            match found {
                None if d <= k => {
                    found = Some((i, d));
                    d > 0
                }
                // Keep going while the distance improves or stays the
                // same (a better end right after the first acceptable one;
                // on a tie the longer match wins).
                Some((_, best)) if d <= best => {
                    found = Some((i, d));
                    d > 0
                }
                Some(_) => false,
                None => true,
            }
        });
        let (end_chars, _) = found?;
        // Byte offset of the end (decoded again: no per-character table
        // is kept while scanning).
        let mut e = at;
        for _ in 0..end_chars {
            e += decode_at(hay, e).1;
        }
        // Best start: global distance of the reversed pattern to the text
        // read backwards from `e`.
        let mut best: Option<(usize, usize)> = None; // (distance, bytes back)
        let mut back = e;
        let rev = std::iter::from_fn(|| {
            if back <= at {
                return None;
            }
            let (c, n) = decode_before(hay, back);
            back -= n;
            Some((fold_char(c, fold), back))
        });
        let mut starts: Vec<usize> = Vec::new();
        let limit = self.m + self.k;
        self.rev.prefixes(
            rev.map(|(c, b)| {
                starts.push(b);
                c
            }),
            |n, d| {
                // On a tie the earlier start (longer match) wins.
                if d <= k && best.is_none_or(|(bd, _)| d <= bd) {
                    best = Some((d, n));
                }
                n < limit
            },
        );
        let (_, n) = best?;
        Some((starts[n - 1], e))
    }
}

fn fold_char(c: char, fold: bool) -> char {
    if fold {
        c.to_lowercase().next().unwrap_or(c)
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nums(r: &str, text: &str) -> Vec<&'static str> {
        let nr = NumRange::parse(r).unwrap();
        let mut out = Vec::new();
        let mut at = 0;
        let leaked: &'static str = Box::leak(text.to_string().into_boxed_str());
        while let Some((s, e)) = nr.find(leaked.as_bytes(), at) {
            out.push(&leaked[s..e]);
            at = e;
        }
        out
    }

    /// A search that starts inside a character used to abort.
    #[test]
    fn fancy_search_may_start_inside_a_character() {
        let f = Fancy::new(r"(.)\1", true, false, false).unwrap();
        assert_eq!(f.find("ññññ".as_bytes(), 1), Some((2, 6)));
    }

    #[test]
    fn number_range_edges() {
        assert_eq!(
            nums("100..250", "99 100 250 251 180.5 1000"),
            ["100", "250", "180.5"]
        );
        assert_eq!(nums("-10..-1", "a -5 b-3 -11 -1 0"), ["-5", "-1"]);
        assert_eq!(nums("..0", "x 0 -0.5 3"), ["0", "-0.5"]);
        assert_eq!(nums("5..", "4 5 1e3 99999999999"), ["5", "99999999999"]);
        assert_eq!(
            nums("1..100", "10-20 v2 x86 1.2.3 10.0.0.1 7px 3,5"),
            ["10", "20", "7", "3", "5"]
        );
        assert_eq!(nums("2.5..2.75", "2.4 2.5 2.75 2.76 2,6"), ["2.5", "2.75"]);
        assert_eq!(nums("250 - 100", "150"), ["150"]);
        assert_eq!(nums("3,5..4", "3.6"), ["3.6"]);
        assert!(NumRange::parse("..").is_err());
        assert!(NumRange::parse("a..b").is_err());
        // A search starting inside a number does not report its tail.
        let nr = NumRange::parse("0..100").unwrap();
        assert_eq!(nr.find(b"1234 56", 2), Some((5, 7)));
        let nr = NumRange::parse("-10..100").unwrap();
        assert_eq!(nr.find(b"-1234 -5", 3), Some((6, 8)));
    }

    fn fuzzy_all(p: &str, k: u32, text: &str) -> Vec<String> {
        let f = Fuzzy::new(p, k, false).unwrap();
        let mut out = Vec::new();
        let mut at = 0;
        while let Some((s, e)) = f.find(text.as_bytes(), at) {
            out.push(text[s..e].to_string());
            at = e.max(s + 1);
        }
        out
    }

    #[test]
    fn fuzzy_bounds() {
        assert_eq!(
            fuzzy_all("hello", 1, "say helo and hallo, not hxllx"),
            ["helo", "hallo"]
        );
        // Equal distances: the longer match wins.
        assert_eq!(fuzzy_all("hello", 2, "hxllx"), ["hxllx"]);
        assert_eq!(fuzzy_all("abcd", 1, "abcx"), ["abcx"]);
        assert_eq!(fuzzy_all("Canción", 1, "la cancion de ayer"), ["cancion"]);
        assert_eq!(
            fuzzy_all("abc", 1, "xxabcxx"),
            ["abc"],
            "exact match preferred"
        );
        assert!(
            Fuzzy::new("ab", 2, true).is_err(),
            "k must be below the length"
        );
        assert!(Fuzzy::new("abc", 0, true).is_err());
        assert!(Fuzzy::new(&"a".repeat(65), 1, true).is_err());
        assert!(Fuzzy::new("abcdefghijk", FUZZY_MAX_EDITS + 1, true).is_err());
        assert!(fuzzy_all("needle", 1, "haystack only").is_empty());
        // Invalid bytes are characters of their own.
        let f = Fuzzy::new("abc", 1, true).unwrap();
        assert_eq!(f.find(b"zz a\xFFc zz", 0), Some((3, 6)));
    }

    #[test]
    fn fancy_lookaround_and_backrefs() {
        let f = Fancy::new(r"(?<=\$)\d+(?!\d*%)", true, false, false).unwrap();
        assert_eq!(f.find(b"precio $120 o 30% o $45", 0), Some((8, 11)));
        let b = Fancy::new(r"\b(\w+) \1\b", true, false, false).unwrap();
        assert_eq!(b.find(b"esto es es un test", 0), Some((5, 10)));
        let w = Fancy::new("es", false, true, false).unwrap();
        assert_eq!(w.find(b"esto ES", 0), Some((5, 7)));
        let mut dst = Vec::new();
        b.expand_into(b"esto es es un test", 5, 10, b"[$1]", &mut dst);
        assert_eq!(dst, b"[es]");
        assert!(Fancy::new("(?<=a+)b", true, false, false).is_err());
    }

    #[test]
    fn fancy_pathological_pattern_reports_error() {
        let f = Fancy::new(r"(a+)+\1b", true, false, false).unwrap();
        let hay = "a".repeat(40);
        assert_eq!(f.find(hay.as_bytes(), 0), None);
        let e = f.error().expect("error recorded");
        assert!(e.contains("demasiado costosa"), "{e}");
        // Later searches stop at once.
        assert_eq!(f.find(b"aab", 0), None);
    }

    #[test]
    fn fancy_skips_invalid_utf8() {
        let f = Fancy::new(r"(?<=x)y", true, false, false).unwrap();
        assert_eq!(f.find(b"\xFFxy \xFE xy", 0), Some((2, 3)));
        assert_eq!(f.find(b"\xFFxy \xFE xy", 3), Some((7, 8)));
    }
}
