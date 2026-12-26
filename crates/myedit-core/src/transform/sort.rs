//! Sorting and de-duplicating lines (in memory; see [`super::extsort`] for
//! the external merge sort used on huge documents).
//!
//! # Keys
//!
//! A [`SortSpec`] has a primary key and any number of secondary keys
//! ([`KeyDef`], the "Ordenación avanzada" dialog). Each key compares one
//! [`Field`] of the line (the whole line, a delimited column, the N-th
//! word or a character range) with one [`SortKey`]:
//!
//! * comparators: code point ([`SortKey::Alpha`]), natural, leading number,
//!   length, word count, date and time ([`parse_date`]), IPv4, IPv6 and a
//!   locale-aware collation ([`collate_cmp`]); lines without a number,
//!   date or address sort first (last when descending);
//! * decorated keys, valid as the primary key only, need the whole input
//!   or a reference line: frequency of the line ([`SortKey::Frequency`]),
//!   similarity to a reference line ([`SortKey::Similarity`]) and groups
//!   of similar lines ([`SortKey::Group`]). They compute a fixed-width
//!   key per line once ([`Decorator`]); equal keys fall back to the field
//!   in code point order.
//!
//! # Similarity metric
//!
//! Normalised Levenshtein distance between the first [`SIM_CHARS`]
//! characters of both texts: `edits / max(len_a, len_b)` (0 = identical, 1
//! = nothing in common), computed with Myers' bit-parallel algorithm in
//! `O(len)` word operations per pair. "Agrupar líneas similares" assigns
//! each line, in document order, to the nearest of at most
//! [`GROUP_SEEDS`] cluster seeds if its distance is at most
//! [`GROUP_THRESHOLD`], else makes it a new seed (once the seeds are all
//! taken, to the nearest one); lines are then ordered by cluster (in order
//! of first appearance) and by distance to the seed. The cost per line is
//! bounded by `GROUP_SEEDS` distance computations of `SIM_CHARS`
//! characters, so it streams over huge files.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

use super::{Ctx, Lines};

/// What the lines are compared by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SortKey {
    /// Code point order (or case-folded when `ignore_case`).
    Alpha,
    /// Digit runs compare by value: `a2` < `a10`.
    Natural,
    /// Leading number of the (column) text; lines without one sort first.
    Numeric,
    /// Length in characters.
    Length,
    /// Number of words (runs of non-whitespace).
    Words,
    /// First date and/or time found in the text ([`parse_date`]).
    Date,
    /// First IPv4 address.
    Ipv4,
    /// First IPv6 address (IPv4 ones count as `::ffff:a.b.c.d`).
    Ipv6,
    /// Alphabetical, accent- and case-insensitive at the first level
    /// ([`collate_cmp`]).
    Locale,
    /// [`SortKey::Locale`] with the Spanish alphabet: `ñ` is a letter of
    /// its own after `n`.
    LocaleEs,
    /// How many times the line (field) occurs in the input. Primary key
    /// only.
    Frequency,
    /// Similarity to [`SortSpec::reference`], most similar first. Primary
    /// key only.
    Similarity,
    /// Groups of similar lines. Primary key only.
    Group,
}

impl SortKey {
    /// Keys computed per line by a [`Decorator`] (primary key only).
    pub fn is_decorated(self) -> bool {
        matches!(
            self,
            SortKey::Frequency | SortKey::Similarity | SortKey::Group
        )
    }

    /// Keys offered for every level of a multi-key sort, with their
    /// Spanish names.
    pub const COMPARATORS: [(SortKey, &'static str); 10] = [
        (SortKey::Alpha, "Texto (código)"),
        (SortKey::Locale, "Alfabético (regional)"),
        (SortKey::LocaleEs, "Alfabético (español)"),
        (SortKey::Natural, "Natural"),
        (SortKey::Numeric, "Numérico"),
        (SortKey::Length, "Longitud"),
        (SortKey::Words, "Número de palabras"),
        (SortKey::Date, "Fecha y hora"),
        (SortKey::Ipv4, "Dirección IPv4"),
        (SortKey::Ipv6, "Dirección IPv6"),
    ];
}

/// Compare only one delimited column of each line (kept for callers that
/// build a spec with [`SortSpec::by_column`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnSpec {
    pub delimiter: String,
    /// 1-based.
    pub index: usize,
}

/// The part of the line a key compares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Field {
    #[default]
    Whole,
    /// 1-based column split by `delimiter` (an empty delimiter means the
    /// whole line).
    Column { delimiter: String, index: usize },
    /// 1-based word (runs of non-whitespace).
    Word(usize),
    /// Characters `start..start + len` (1-based start; `len` 0: to the end).
    Chars { start: usize, len: usize },
}

impl Field {
    /// The text of this field in `line` (empty when the line is shorter).
    pub fn of<'a>(&self, line: &'a str) -> &'a str {
        match self {
            Field::Whole => line,
            Field::Column { delimiter, index } => {
                if delimiter.is_empty() {
                    line
                } else {
                    line.split(delimiter.as_str())
                        .nth(index.saturating_sub(1))
                        .unwrap_or("")
                }
            }
            Field::Word(n) => line
                .split_whitespace()
                .nth(n.saturating_sub(1))
                .unwrap_or(""),
            Field::Chars { start, len } => {
                let mut it = line.char_indices().skip(start.saturating_sub(1));
                let Some((a, _)) = it.next() else {
                    return "";
                };
                if *len == 0 {
                    return &line[a..];
                }
                let b = line[a..]
                    .char_indices()
                    .nth(*len)
                    .map_or(line.len(), |(i, _)| a + i);
                &line[a..b]
            }
        }
    }
}

/// A secondary key of a multi-key sort.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyDef {
    pub key: SortKey,
    pub field: Field,
    pub descending: bool,
    pub ignore_case: bool,
}

impl KeyDef {
    pub fn new(key: SortKey, field: Field) -> KeyDef {
        KeyDef {
            key,
            field,
            descending: false,
            ignore_case: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortSpec {
    pub key: SortKey,
    pub descending: bool,
    pub ignore_case: bool,
    /// The part of the line the primary key compares.
    pub field: Field,
    /// Drop repeated identical lines (keeping the first of each).
    pub unique: bool,
    /// Random order instead of sorting; the value is the seed (never 0 here,
    /// see [`resolve_seed`]).
    pub shuffle: Option<u64>,
    /// Secondary keys, compared in order when the primary key ties.
    pub then: Vec<KeyDef>,
    /// Reference line of [`SortKey::Similarity`].
    pub reference: String,
}

impl SortSpec {
    pub fn new(key: SortKey) -> SortSpec {
        SortSpec {
            key,
            descending: false,
            ignore_case: false,
            field: Field::Whole,
            unique: false,
            shuffle: None,
            then: Vec::new(),
            reference: String::new(),
        }
    }
    /// A multi-key sort: the first key is the primary one (an empty list
    /// sorts by code point).
    pub fn from_keys(keys: &[KeyDef]) -> SortSpec {
        let Some(first) = keys.first() else {
            return SortSpec::new(SortKey::Alpha);
        };
        SortSpec {
            key: first.key,
            descending: first.descending,
            ignore_case: first.ignore_case,
            field: first.field.clone(),
            then: keys[1..].to_vec(),
            ..SortSpec::new(first.key)
        }
    }
    pub fn descending(mut self) -> SortSpec {
        self.descending = true;
        self
    }
    pub fn ignoring_case(mut self) -> SortSpec {
        self.ignore_case = true;
        self
    }
    pub fn unique(mut self) -> SortSpec {
        self.unique = true;
        self
    }
    pub fn by_column(mut self, delimiter: &str, index: usize) -> SortSpec {
        self.field = Field::Column {
            delimiter: delimiter.to_string(),
            index: index.max(1),
        };
        self
    }
    pub fn by_field(mut self, field: Field) -> SortSpec {
        self.field = field;
        self
    }
    pub fn with_reference(mut self, reference: &str) -> SortSpec {
        self.reference = reference.to_string();
        self
    }
    pub fn shuffled(seed: u64) -> SortSpec {
        SortSpec {
            shuffle: Some(resolve_seed(seed)),
            ..SortSpec::new(SortKey::Alpha)
        }
    }
}

/// A seed of 0 means "pick one": derived from the clock.
pub fn resolve_seed(seed: u64) -> u64 {
    if seed != 0 {
        return seed;
    }
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    t | 1
}

/// xorshift64* generator (no external dependency).
pub struct Rng(pub u64);

impl Rng {
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

fn cmp_alpha(a: &str, b: &str, ignore_case: bool) -> Ordering {
    if ignore_case {
        a.chars()
            .flat_map(char::to_lowercase)
            .cmp(b.chars().flat_map(char::to_lowercase))
    } else {
        a.cmp(b)
    }
}

/// Natural order: digit runs by numeric value (then by length, so `01` after
/// `1`), everything else character by character.
pub fn natural_cmp(a: &str, b: &str, ignore_case: bool) -> Ordering {
    let (mut a, mut b) = (a, b);
    loop {
        match (a.chars().next(), b.chars().next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let da = a.len() - a.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                let db = b.len() - b.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                let (na, nb) = (&a[..da], &b[..db]);
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta
                    .len()
                    .cmp(&tb.len())
                    .then_with(|| ta.cmp(tb))
                    .then_with(|| na.len().cmp(&nb.len()));
                if o != Ordering::Equal {
                    return o;
                }
                a = &a[da..];
                b = &b[db..];
            }
            (Some(x), Some(y)) => {
                let o = if ignore_case {
                    x.to_lowercase().cmp(y.to_lowercase())
                } else {
                    x.cmp(&y)
                };
                if o != Ordering::Equal {
                    return o;
                }
                a = &a[x.len_utf8()..];
                b = &b[y.len_utf8()..];
            }
        }
    }
}

/// Leading decimal number of `s` (after whitespace), if any.
pub fn leading_number(s: &str) -> Option<f64> {
    let s = s.trim_start();
    let b = s.as_bytes();
    let mut i = 0;
    if matches!(b.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let d0 = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut digits = i - d0;
    if i < b.len() && b[i] == b'.' {
        let j = i + 1;
        let mut k = j;
        while k < b.len() && b[k].is_ascii_digit() {
            k += 1;
        }
        if k > j {
            digits += k - j;
            i = k;
        }
    }
    if digits == 0 {
        return None;
    }
    s[..i].parse::<f64>().ok()
}

/// `Option` keys: lines without a value sort first.
fn cmp_opt<T: Ord>(a: Option<T>, b: Option<T>) -> Ordering {
    a.cmp(&b)
}

/// Compares two field texts with one comparator key (decorated keys
/// compare by code point here).
fn cmp_key(key: SortKey, ignore_case: bool, a: &str, b: &str) -> Ordering {
    match key {
        SortKey::Alpha | SortKey::Frequency | SortKey::Similarity | SortKey::Group => {
            cmp_alpha(a, b, ignore_case)
        }
        SortKey::Natural => natural_cmp(a, b, ignore_case),
        SortKey::Length => a.chars().count().cmp(&b.chars().count()),
        SortKey::Words => a
            .split_whitespace()
            .count()
            .cmp(&b.split_whitespace().count()),
        SortKey::Numeric => match (leading_number(a), leading_number(b)) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
        SortKey::Date => cmp_opt(parse_date(a), parse_date(b)),
        SortKey::Ipv4 => cmp_opt(find_ipv4(a), find_ipv4(b)),
        SortKey::Ipv6 => cmp_opt(find_ipv6(a), find_ipv6(b)),
        SortKey::Locale => collate_cmp(a, b, false, ignore_case),
        SortKey::LocaleEs => collate_cmp(a, b, true, ignore_case),
    }
}

/// Compares two lines under `spec` (ignores `unique` / `shuffle`; for the
/// decorated keys only the fallback order, see [`Decorator`]).
pub fn compare(spec: &SortSpec, a: &str, b: &str) -> Ordering {
    let mut o = cmp_key(
        spec.key,
        spec.ignore_case,
        spec.field.of(a),
        spec.field.of(b),
    );
    if spec.descending && !spec.key.is_decorated() {
        o = o.reverse();
    }
    for k in &spec.then {
        if o != Ordering::Equal {
            break;
        }
        let x = cmp_key(k.key, k.ignore_case, k.field.of(a), k.field.of(b));
        o = if k.descending { x.reverse() } else { x };
    }
    if o == Ordering::Equal && spec.unique {
        // Identical lines must end up adjacent for the de-duplication.
        a.cmp(b)
    } else {
        o
    }
}

// ----------------------------------------------------------------------
// Decorated keys: frequency, similarity, groups
// ----------------------------------------------------------------------

/// Characters compared by the similarity metric (see the module docs).
pub const SIM_CHARS: usize = 64;
/// Most cluster seeds of "Agrupar líneas similares".
pub const GROUP_SEEDS: usize = 32;
/// Largest normalised distance to join a cluster.
pub const GROUP_THRESHOLD: f64 = 0.4;
/// Length in bytes of a decorated key (ASCII hex, so it sorts as text).
pub const DECOR_LEN: usize = 16;

/// Myers' bit-parallel edit distance for a pattern of at most 64
/// characters (Hyyrö's formulation).
#[derive(Clone, Debug)]
pub struct Myers {
    ascii: [u64; 128],
    other: HashMap<char, u64>,
    len: usize,
}

impl Myers {
    /// `pattern` is cut to its first 64 characters.
    pub fn new(pattern: &[char]) -> Myers {
        let pattern = &pattern[..pattern.len().min(64)];
        let mut ascii = [0u64; 128];
        let mut other = HashMap::new();
        for (i, &c) in pattern.iter().enumerate() {
            if (c as u32) < 128 {
                ascii[c as usize] |= 1 << i;
            } else {
                *other.entry(c).or_insert(0) |= 1 << i;
            }
        }
        Myers {
            ascii,
            other,
            len: pattern.len(),
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn peq(&self, c: char) -> u64 {
        if (c as u32) < 128 {
            self.ascii[c as usize]
        } else {
            self.other.get(&c).copied().unwrap_or(0)
        }
    }

    /// Levenshtein distance between the pattern and `text`.
    pub fn distance(&self, text: impl IntoIterator<Item = char>) -> usize {
        let m = self.len;
        if m == 0 {
            return text.into_iter().count();
        }
        let last = 1u64 << (m - 1);
        let (mut pv, mut mv) = (if m == 64 { u64::MAX } else { (1u64 << m) - 1 }, 0u64);
        let mut score = m;
        for c in text {
            let eq = self.peq(c);
            let xv = eq | mv;
            let xh = (((eq & pv).wrapping_add(pv)) ^ pv) | eq;
            let mut ph = mv | !(xh | pv);
            let mut mh = pv & xh;
            if ph & last != 0 {
                score += 1;
            } else if mh & last != 0 {
                score -= 1;
            }
            ph = (ph << 1) | 1;
            mh <<= 1;
            pv = mh | !(xv | ph);
            mv = ph & xv;
        }
        score
    }

    /// Approximate substring search (Sellers): calls `f(end, distance)`
    /// after each character of `text` (`end` = characters consumed) with
    /// the smallest edit distance of the pattern to a substring of `text`
    /// ending there. Stops when `f` returns false.
    pub fn scan(&self, text: impl IntoIterator<Item = char>, f: impl FnMut(usize, usize) -> bool) {
        self.run(text, false, f)
    }

    /// Calls `f(n, distance)` after each character with the distance of
    /// the pattern to the first `n` characters of `text`. Stops when `f`
    /// returns false.
    pub fn prefixes(
        &self,
        text: impl IntoIterator<Item = char>,
        f: impl FnMut(usize, usize) -> bool,
    ) {
        self.run(text, true, f)
    }

    fn run(
        &self,
        text: impl IntoIterator<Item = char>,
        global: bool,
        mut f: impl FnMut(usize, usize) -> bool,
    ) {
        let m = self.len;
        if m == 0 {
            return;
        }
        let last = 1u64 << (m - 1);
        let (mut pv, mut mv) = (if m == 64 { u64::MAX } else { (1u64 << m) - 1 }, 0u64);
        let mut score = m;
        for (i, c) in text.into_iter().enumerate() {
            let eq = self.peq(c);
            let xv = eq | mv;
            let xh = (((eq & pv).wrapping_add(pv)) ^ pv) | eq;
            let mut ph = mv | !(xh | pv);
            let mut mh = pv & xh;
            if ph & last != 0 {
                score += 1;
            } else if mh & last != 0 {
                score -= 1;
            }
            ph <<= 1;
            if global {
                ph |= 1;
            }
            mh <<= 1;
            pv = mh | !(xv | ph);
            mv = ph & xv;
            if !f(i + 1, score) {
                return;
            }
        }
    }
}

fn sim_chars(s: &str, ignore_case: bool) -> Vec<char> {
    if ignore_case {
        s.chars()
            .flat_map(char::to_lowercase)
            .take(SIM_CHARS)
            .collect()
    } else {
        s.chars().take(SIM_CHARS).collect()
    }
}

/// Normalised Levenshtein distance (0.0 equal ... 1.0) between the first
/// [`SIM_CHARS`] characters of `a` and `b`.
pub fn similarity_distance(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().take(SIM_CHARS).collect();
    let b: Vec<char> = b.chars().take(SIM_CHARS).collect();
    let n = a.len().max(b.len());
    if n == 0 {
        return 0.0;
    }
    Myers::new(&a).distance(b.iter().copied()) as f64 / n as f64
}

/// Distance scaled to an integer (parts per million).
fn ppm(d: usize, n: usize) -> u64 {
    if n == 0 {
        0
    } else {
        (d as u64 * 1_000_000) / n as u64
    }
}

struct Seed {
    myers: Myers,
}

/// 128-bit hash of a key (two independent SipHash runs).
pub fn hash128(s: &str) -> u128 {
    let mut a = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut a);
    let mut b = std::collections::hash_map::DefaultHasher::new();
    0x5bd1_e995u32.hash(&mut b);
    s.hash(&mut b);
    (u128::from(a.finish()) << 64) | u128::from(b.finish())
}

/// Computes the fixed-width key ([`DECOR_LEN`] ASCII bytes) of each line
/// for a decorated primary key. Lines must be given in document order
/// ([`SortKey::Group`] assigns clusters as it goes).
pub struct Decorator {
    key: SortKey,
    field: Field,
    descending: bool,
    ignore_case: bool,
    reference: Option<(Myers, usize)>,
    counts: HashMap<u128, u64>,
    seeds: Vec<Seed>,
}

impl Decorator {
    /// `None` when `spec` has no decorated primary key.
    pub fn for_spec(spec: &SortSpec) -> Option<Decorator> {
        if spec.shuffle.is_some() || !spec.key.is_decorated() {
            return None;
        }
        let reference = (spec.key == SortKey::Similarity).then(|| {
            let r = sim_chars(&spec.reference, spec.ignore_case);
            (Myers::new(&r), r.len())
        });
        Some(Decorator {
            key: spec.key,
            field: spec.field.clone(),
            descending: spec.descending,
            ignore_case: spec.ignore_case,
            reference,
            counts: HashMap::new(),
            seeds: Vec::new(),
        })
    }

    /// Whether every line must be [`observe`](Self::observe)d before the
    /// first [`key`](Self::key).
    pub fn needs_prepass(&self) -> bool {
        self.key == SortKey::Frequency
    }

    fn norm<'a>(&self, line: &'a str) -> std::borrow::Cow<'a, str> {
        let f = self.field.of(line);
        if self.ignore_case {
            std::borrow::Cow::Owned(f.to_lowercase())
        } else {
            std::borrow::Cow::Borrowed(f)
        }
    }

    /// First pass (frequency): counts the line.
    pub fn observe(&mut self, line: &str) {
        if self.key == SortKey::Frequency {
            let h = hash128(&self.norm(line));
            *self.counts.entry(h).or_insert(0) += 1;
        }
    }

    /// The key of `line`.
    pub fn key(&mut self, line: &str) -> String {
        let v: u64 = match self.key {
            SortKey::Frequency => {
                let n = self
                    .counts
                    .get(&hash128(&self.norm(line)))
                    .copied()
                    .unwrap_or(0);
                if self.descending {
                    u64::MAX - n
                } else {
                    n
                }
            }
            SortKey::Similarity => {
                let t = sim_chars(self.field.of(line), self.ignore_case);
                let (m, rl) = self.reference.as_ref().expect("similarity reference");
                let d = ppm(m.distance(t.iter().copied()), (*rl).max(t.len()));
                if self.descending {
                    u64::MAX - d
                } else {
                    d
                }
            }
            SortKey::Group => {
                let t = sim_chars(self.field.of(line), self.ignore_case);
                let mut best: Option<(usize, u64)> = None;
                for (i, s) in self.seeds.iter().enumerate() {
                    let n = s.myers.len().max(t.len());
                    // Length difference is a lower bound of the distance.
                    if let Some((_, b)) = best {
                        if ppm(s.myers.len().abs_diff(t.len()), n) >= b {
                            continue;
                        }
                    }
                    let d = ppm(s.myers.distance(t.iter().copied()), n);
                    if best.is_none_or(|(_, b)| d < b) {
                        best = Some((i, d));
                    }
                }
                let limit = (GROUP_THRESHOLD * 1_000_000.0) as u64;
                let (cluster, d) = match best {
                    Some((i, d)) if d <= limit || self.seeds.len() >= GROUP_SEEDS => (i, d),
                    _ => {
                        self.seeds.push(Seed {
                            myers: Myers::new(&t),
                        });
                        (self.seeds.len() - 1, 0)
                    }
                };
                ((cluster as u64) << 32) | d.min(u64::from(u32::MAX))
            }
            _ => 0,
        };
        format!("{v:016x}")
    }
}

// ----------------------------------------------------------------------
// Dates, IP addresses, collation
// ----------------------------------------------------------------------

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
    }
}

/// Month number of an English or Spanish month name or abbreviation
/// (lowercase, a trailing `.` allowed).
fn month_of(w: &str) -> Option<u32> {
    let w = w.trim_end_matches('.');
    const NAMES: [(&str, u32); 40] = [
        ("jan", 1),
        ("january", 1),
        ("ene", 1),
        ("enero", 1),
        ("feb", 2),
        ("february", 2),
        ("febrero", 2),
        ("mar", 3),
        ("march", 3),
        ("marzo", 3),
        ("apr", 4),
        ("april", 4),
        ("abr", 4),
        ("abril", 4),
        ("may", 5),
        ("mayo", 5),
        ("jun", 6),
        ("june", 6),
        ("junio", 6),
        ("jul", 7),
        ("july", 7),
        ("julio", 7),
        ("aug", 8),
        ("august", 8),
        ("ago", 8),
        ("agosto", 8),
        ("sep", 9),
        ("sept", 9),
        ("september", 9),
        ("septiembre", 9),
        ("set", 9),
        ("setiembre", 9),
        ("oct", 10),
        ("october", 10),
        ("octubre", 10),
        ("nov", 11),
        ("november", 11),
        ("noviembre", 11),
        ("dec", 12),
        ("dic", 12),
    ];
    match w {
        "december" | "diciembre" => Some(12),
        _ => NAMES.iter().find(|(n, _)| *n == w).map(|(_, m)| *m),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    /// Digits: value and number of digits.
    Num(u64, usize),
    /// Letters, lowercased.
    Word(String),
    /// One punctuation character.
    Sep(char),
    /// A run of whitespace.
    Space,
}

fn tokenize(s: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut it = s.chars().peekable();
    while let Some(&c) = it.peek() {
        if c.is_ascii_digit() {
            let (mut v, mut n) = (0u64, 0usize);
            while let Some(&d) = it.peek() {
                if !d.is_ascii_digit() {
                    break;
                }
                v = v
                    .saturating_mul(10)
                    .saturating_add(u64::from(d as u8 - b'0'));
                n += 1;
                it.next();
            }
            out.push(Tok::Num(v, n));
        } else if c.is_alphabetic() {
            let mut w = String::new();
            while let Some(&d) = it.peek() {
                if !d.is_alphabetic() {
                    break;
                }
                w.extend(d.to_lowercase());
                it.next();
            }
            out.push(Tok::Word(w));
        } else if c.is_whitespace() {
            while it.peek().is_some_and(|d| d.is_whitespace()) {
                it.next();
            }
            out.push(Tok::Space);
        } else {
            out.push(Tok::Sep(c));
            it.next();
        }
        if out.len() > 256 {
            break; // bounded work per line
        }
    }
    out
}

fn num(t: Option<&Tok>, min_digits: usize, max_digits: usize) -> Option<u64> {
    match t {
        Some(Tok::Num(v, n)) if (min_digits..=max_digits).contains(n) => Some(*v),
        _ => None,
    }
}

fn is_sep(t: Option<&Tok>, set: &[char]) -> bool {
    matches!(t, Some(Tok::Sep(c)) if set.contains(c))
}

/// A year of 2 digits: 70-99 → 19xx, else 20xx.
fn full_year(y: u64, digits: usize) -> i64 {
    if digits == 2 {
        if y >= 70 {
            1900 + y as i64
        } else {
            2000 + y as i64
        }
    } else {
        y as i64
    }
}

/// Tries a date at token `i`: `(year, month, day, tokens used)`.
fn date_at(t: &[Tok], i: usize) -> Option<(i64, u32, u32, usize)> {
    let ds = ['-', '/', '.'];
    // ISO-like: YYYY-MM-DD, YYYY/MM/DD, YYYY.MM.DD
    if let Some(y) = num(t.get(i), 4, 4) {
        if is_sep(t.get(i + 1), &ds) {
            let sep = t.get(i + 1);
            if let (Some(m), Some(d)) = (num(t.get(i + 2), 1, 2), num(t.get(i + 4), 1, 2)) {
                if t.get(i + 3) == sep {
                    return Some((y as i64, m as u32, d as u32, 5));
                }
            }
        }
        // YYYYMMDD is too ambiguous with plain numbers: not accepted.
    }
    // D/M/Y or M/D/Y (day first unless the first number cannot be a month
    // while the second can).
    if let (Some(a), true) = (num(t.get(i), 1, 2), is_sep(t.get(i + 1), &ds)) {
        if let (Some(b), Some(Tok::Num(y, yd))) = (num(t.get(i + 2), 1, 2), t.get(i + 4)) {
            if t.get(i + 3) == t.get(i + 1) && (*yd == 4 || *yd == 2) {
                let (d, m) = if a <= 12 && b > 12 { (b, a) } else { (a, b) };
                return Some((full_year(*y, *yd), m as u32, d as u32, 5));
            }
        }
        // D-Mon-YYYY
        if let (Some(Tok::Word(w)), Some(Tok::Num(y, 4))) = (t.get(i + 2), t.get(i + 4)) {
            if let Some(m) = month_of(w) {
                if t.get(i + 3) == t.get(i + 1) {
                    return Some((*y as i64, m, a as u32, 5));
                }
            }
        }
    }
    // D Mon YYYY / D de mes de YYYY / D. Mon. YYYY
    if let Some(d) = num(t.get(i), 1, 2) {
        let mut j = i + 1;
        let skip = |j: &mut usize| {
            while matches!(
                t.get(*j),
                Some(Tok::Space) | Some(Tok::Sep('.')) | Some(Tok::Sep(','))
            ) || matches!(t.get(*j), Some(Tok::Word(w)) if w == "de" || w == "of")
            {
                *j += 1;
            }
        };
        skip(&mut j);
        if let Some(Tok::Word(w)) = t.get(j) {
            if let Some(m) = month_of(w) {
                j += 1;
                skip(&mut j);
                if let Some(Tok::Num(y, 4)) = t.get(j) {
                    return Some((*y as i64, m, d as u32, j + 1 - i));
                }
            }
        }
    }
    // Mon D, YYYY
    if let Some(Tok::Word(w)) = t.get(i) {
        if let Some(m) = month_of(w) {
            let mut j = i + 1;
            while matches!(t.get(j), Some(Tok::Space) | Some(Tok::Sep('.'))) {
                j += 1;
            }
            if let Some(d) = num(t.get(j), 1, 2) {
                j += 1;
                while matches!(t.get(j), Some(Tok::Space) | Some(Tok::Sep(','))) {
                    j += 1;
                }
                if let Some(Tok::Num(y, 4)) = t.get(j) {
                    return Some((*y as i64, m, d as u32, j + 1 - i));
                }
            }
        }
    }
    None
}

/// Tries a time at token `i`: `(milliseconds of the day, offset in
/// minutes if a zone was given, tokens used)`.
fn time_at(t: &[Tok], i: usize) -> Option<(i64, Option<i64>, usize)> {
    let h = num(t.get(i), 1, 2)?;
    if !is_sep(t.get(i + 1), &[':']) {
        return None;
    }
    let mi = num(t.get(i + 2), 2, 2)?;
    let mut j = i + 3;
    let mut s = 0;
    let mut ms = 0;
    if is_sep(t.get(j), &[':']) {
        if let Some(v) = num(t.get(j + 1), 2, 2) {
            s = v;
            j += 2;
            if is_sep(t.get(j), &['.', ',']) {
                if let Some(Tok::Num(f, n)) = t.get(j + 1) {
                    let mut f = *f as f64 / 10f64.powi(*n as i32);
                    f *= 1000.0;
                    ms = f as u64;
                    j += 2;
                }
            }
        }
    }
    let mut h = h;
    // 12-hour clock: AM / PM, a. m. / p. m.
    let mut k = j;
    if t.get(k) == Some(&Tok::Space) {
        k += 1;
    }
    let ampm = match t.get(k) {
        Some(Tok::Word(w)) if w == "am" || w == "pm" => Some((w == "pm", k + 1)),
        Some(Tok::Word(w)) if (w == "a" || w == "p") && is_sep(t.get(k + 1), &['.']) => {
            let mut e = k + 2;
            if t.get(e) == Some(&Tok::Space) {
                e += 1;
            }
            if matches!(t.get(e), Some(Tok::Word(m)) if m == "m") {
                let e = if is_sep(t.get(e + 1), &['.']) {
                    e + 2
                } else {
                    e + 1
                };
                Some((w == "p", e))
            } else {
                None
            }
        }
        _ => None,
    };
    if let Some((pm, e)) = ampm {
        if !(1..=12).contains(&h) {
            return None;
        }
        h %= 12;
        if pm {
            h += 12;
        }
        j = e;
    }
    if h > 23 || mi > 59 || s > 60 {
        return None;
    }
    // Zone: Z, +hh:mm, -hhmm, +hh
    let mut zone = None;
    match t.get(j) {
        Some(Tok::Word(w)) if w == "z" || w == "utc" || w == "gmt" => {
            zone = Some(0);
            j += 1;
        }
        Some(Tok::Sep(c @ ('+' | '-'))) => {
            let sign = if *c == '-' { -1 } else { 1 };
            if let Some(Tok::Num(v, n)) = t.get(j + 1) {
                let (zh, zm, used) = if *n == 4 {
                    (*v / 100, *v % 100, 2)
                } else if *n <= 2 && is_sep(t.get(j + 2), &[':']) {
                    (*v, num(t.get(j + 3), 2, 2).unwrap_or(0), 4)
                } else if *n <= 2 {
                    (*v, 0, 2)
                } else {
                    (99, 0, 0)
                };
                if zh <= 14 && zm < 60 {
                    zone = Some(sign * (zh as i64 * 60 + zm as i64));
                    j += used;
                }
            }
        }
        _ => {}
    }
    let msd = ((h * 3600 + mi * 60 + s) * 1000 + ms) as i64;
    Some((msd, zone, j - i))
}

/// The first date and/or time in `s`, as milliseconds since 1970-01-01
/// (UTC when a zone is given, else the local wall time read as UTC).
///
/// Formats (detected per line): `YYYY-MM-DD` (also `/` or `.`), with an
/// optional `T` or space and time; `DD/MM/YYYY`, `DD-MM-YY`, `DD.MM.YYYY`
/// (month first when only that reading is valid, as `12/31/2024`); month
/// names in English or Spanish (`12 Jan 2024`, `12 de enero de 2024`,
/// `Jan 12, 2024`, `12-ene-2024`); times `HH:MM[:SS[.fff]]`, with `AM`/`PM`
/// or `a. m.`/`p. m.` and a zone `Z`, `UTC`, `+hh:mm`, `-hhmm`. A time
/// without a date counts from day 0.
pub fn parse_date(s: &str) -> Option<i64> {
    if !s.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let t = tokenize(s);
    for i in 0..t.len() {
        // A token in the middle of a bigger number is not a start.
        if i > 0 && matches!(t[i], Tok::Num(..)) && matches!(t[i - 1], Tok::Num(..)) {
            continue;
        }
        if let Some((y, m, d, used)) = date_at(&t, i) {
            if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
                continue;
            }
            let mut ms = days_from_civil(y, m, d) * 86_400_000;
            let mut j = i + used;
            if matches!(t.get(j), Some(Tok::Space) | Some(Tok::Sep(','))) {
                j += 1;
                if t.get(j) == Some(&Tok::Space) {
                    j += 1;
                }
            } else if let Some(Tok::Word(w)) = t.get(j) {
                if w == "t" {
                    j += 1;
                }
            } else if let Some(Tok::Word(w)) = t.get(j).filter(|_| false) {
                let _ = w;
            }
            // "2024-01-02T10:00" tokenizes the T glued to the digits.
            if let Some(Tok::Word(w)) = t.get(j) {
                if w == "t" {
                    j += 1;
                }
            }
            if let Some((tm, zone, _)) = time_at(&t, j) {
                ms += tm - zone.unwrap_or(0) * 60_000;
            }
            return Some(ms);
        }
    }
    for i in 0..t.len() {
        if i > 0 && matches!(t[i - 1], Tok::Num(..) | Tok::Sep(':')) {
            continue;
        }
        if let Some((tm, zone, _)) = time_at(&t, i) {
            return Some(tm - zone.unwrap_or(0) * 60_000);
        }
    }
    None
}

/// The first IPv4 address (`a.b.c.d`, each 0-255, not part of a longer
/// dotted number) in `s`.
pub fn find_ipv4(s: &str) -> Option<u32> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() || (i > 0 && (b[i - 1].is_ascii_digit() || b[i - 1] == b'.')) {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut parts = [0u32; 4];
        let mut ok = true;
        for (k, p) in parts.iter_mut().enumerate() {
            let st = j;
            let mut v = 0u32;
            while j < b.len() && b[j].is_ascii_digit() && j - st < 4 {
                v = v * 10 + u32::from(b[j] - b'0');
                j += 1;
            }
            if j == st || j - st > 3 || v > 255 {
                ok = false;
                break;
            }
            *p = v;
            if k < 3 {
                if j < b.len() && b[j] == b'.' {
                    j += 1;
                } else {
                    ok = false;
                    break;
                }
            }
        }
        let tail_ok = j >= b.len()
            || !(b[j].is_ascii_digit()
                || (b[j] == b'.' && b.get(j + 1).is_some_and(u8::is_ascii_digit)));
        if ok && tail_ok {
            return Some(parts.iter().fold(0, |a, &p| (a << 8) | p));
        }
        // Skip this run of digits and dots.
        while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
            i += 1;
        }
    }
    None
}

/// The first IPv6 address in `s` (also inside `[...]` or with a `%zone`);
/// an IPv4 address counts as `::ffff:a.b.c.d`.
pub fn find_ipv6(s: &str) -> Option<u128> {
    let is_c = |c: char| c.is_ascii_hexdigit() || c == ':' || c == '.';
    let mut best_v4: Option<(usize, u32)> = None;
    let mut i = 0;
    let b = s.as_bytes();
    while i < b.len() {
        if !is_c(b[i] as char) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < b.len() && is_c(b[j] as char) {
            j += 1;
        }
        let tok = &s[i..j];
        if tok.matches(':').count() >= 2 {
            if let Ok(a) = tok.parse::<std::net::Ipv6Addr>() {
                if best_v4.is_none_or(|(p, _)| i < p) {
                    return Some(u128::from(a));
                }
            }
            // "fe80::1:80"-like tails: try without the last group.
            if let Some(k) = tok.rfind(':') {
                if let Ok(a) = tok[..k].parse::<std::net::Ipv6Addr>() {
                    if best_v4.is_none_or(|(p, _)| i < p) {
                        return Some(u128::from(a));
                    }
                }
            }
        }
        if best_v4.is_none() {
            if let Some(v) = find_ipv4(tok) {
                best_v4 = Some((i, v));
            }
        }
        i = j;
    }
    best_v4.map(|(_, v)| u128::from(std::net::Ipv4Addr::from(v).to_ipv6_mapped()))
}

/// Primary weight of `c` (0: ignorable) and its accent and case weights.
fn collation_weights(c: char, spanish: bool) -> (u32, u32, u32) {
    use unicode_normalization::char::{decompose_canonical, is_combining_mark};
    if is_combining_mark(c) {
        return (0, c as u32, 0);
    }
    let mut base = None;
    let mut accent = 0u32;
    decompose_canonical(c, |d| {
        if base.is_none() {
            base = Some(d);
        } else {
            accent = accent.wrapping_mul(31).wrapping_add(d as u32);
        }
    });
    let base = base.unwrap_or(c);
    let lower = base.to_lowercase().next().unwrap_or(base);
    let upper = u32::from(lower != base);
    let class = if c.is_whitespace() {
        0
    } else if lower.is_alphabetic() {
        3
    } else if lower.is_numeric() {
        2
    } else {
        1
    };
    let mut primary = (class << 24) | ((lower as u32 & 0x003F_FFFF) << 1);
    if spanish && lower == 'n' && accent == 0x303 {
        // ñ: a letter of its own between n and o.
        primary |= 1;
        accent = 0;
    }
    (primary, accent, upper)
}

/// Locale-aware comparison without ICU: first by base letters ignoring
/// accents and case (spaces < punctuation < digits < letters), then by
/// accents, then lowercase before uppercase, finally by code point. With
/// `spanish`, `ñ` sorts as its own letter after `n`. `ignore_case` skips
/// the case level.
pub fn collate_cmp(a: &str, b: &str, spanish: bool, ignore_case: bool) -> Ordering {
    let w = |s: &str| {
        s.chars()
            .map(move |c| collation_weights(c, spanish))
            .collect::<Vec<_>>()
    };
    let (wa, wb) = (w(a), w(b));
    let prim = |v: &Vec<(u32, u32, u32)>| {
        v.iter()
            .map(|x| x.0)
            .filter(|&p| p != 0)
            .collect::<Vec<_>>()
    };
    prim(&wa)
        .cmp(&prim(&wb))
        .then_with(|| wa.iter().map(|x| x.1).cmp(wb.iter().map(|x| x.1)))
        .then_with(|| {
            if ignore_case {
                Ordering::Equal
            } else {
                wa.iter().map(|x| x.2).cmp(wb.iter().map(|x| x.2))
            }
        })
        .then_with(|| {
            if ignore_case {
                Ordering::Equal
            } else {
                a.cmp(b)
            }
        })
}

// ----------------------------------------------------------------------
// Sorting
// ----------------------------------------------------------------------

/// Sorts `bodies` under `spec` (stable; decorated keys and shuffle
/// included).
pub fn sort_bodies<'a>(bodies: &[&'a str], spec: &SortSpec) -> Vec<&'a str> {
    let mut v: Vec<&str> = bodies.to_vec();
    if let Some(seed) = spec.shuffle {
        let mut rng = Rng(seed | 1);
        for i in (1..v.len()).rev() {
            let j = (rng.next_u64() % (i as u64 + 1)) as usize;
            v.swap(i, j);
        }
    } else if let Some(mut d) = Decorator::for_spec(spec) {
        if d.needs_prepass() {
            for b in &v {
                d.observe(b);
            }
        }
        let mut keyed: Vec<(String, &str)> = v.iter().map(|b| (d.key(b), *b)).collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| compare(spec, a.1, b.1)));
        v = keyed.into_iter().map(|(_, b)| b).collect();
    } else {
        v.sort_by(|a, b| compare(spec, a, b));
    }
    if spec.unique {
        v.dedup();
    }
    v
}

/// Sorts (stable) or shuffles the lines of `text`.
pub fn sort_lines(text: &str, spec: &SortSpec, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let v = sort_bodies(&l.bodies, spec);
    l.render(&v)
}

/// Removes consecutive duplicate lines (keeps the first of each run).
pub fn dedupe_adjacent(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let mut v = l.bodies.clone();
    v.dedup();
    l.render(&v)
}

/// Removes every repeated line anywhere (keeps the first occurrence).
pub fn dedupe_global(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let mut seen = HashSet::new();
    let v: Vec<&str> = l
        .bodies
        .iter()
        .copied()
        .filter(|b| seen.insert(*b))
        .collect();
    l.render(&v)
}

/// One line per distinct line, in first-seen order, as `count<TAB>line`.
pub fn unique_count(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let mut order: Vec<&str> = Vec::new();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for b in &l.bodies {
        let n = counts.entry(b).or_insert(0);
        if *n == 0 {
            order.push(b);
        }
        *n += 1;
    }
    let v: Vec<String> = order
        .iter()
        .map(|b| format!("{}\t{}", counts[b], b))
        .collect();
    l.render(&v)
}

/// The delimiter of "cadenas divididas": the first of `,` `;` `|` tab
/// found in `text`, else whitespace (`None`).
pub fn split_delimiter(text: &str) -> Option<char> {
    [',', ';', '|', '\t']
        .into_iter()
        .find(|&c| text.contains(c))
}

/// "Ordenar / quitar duplicados de cadenas divididas": each line of `text`
/// is split at its delimiter ([`split_delimiter`] of the whole text),
/// the parts are trimmed, sorted (natural order, case-insensitive) or
/// de-duplicated (first kept), and joined back with the delimiter
/// followed by the spacing the line used after its first delimiter.
pub fn split_strings(text: &str, ctx: &Ctx, dedupe_only: bool) -> String {
    let delim = split_delimiter(text);
    let l = Lines::parse(text, ctx.eol);
    let out: Vec<String> = l
        .bodies
        .iter()
        .map(|line| {
            let lead = &line[..line.len() - line.trim_start().len()];
            let body = line.trim();
            let parts: Vec<&str> = match delim {
                Some(d) => body.split(d).map(str::trim).collect(),
                None => body.split_whitespace().collect(),
            };
            let sep = match delim {
                Some(d) => {
                    let after = body
                        .split_once(d)
                        .map_or("", |(_, r)| &r[..r.len() - r.trim_start().len()]);
                    format!("{d}{after}")
                }
                None => " ".to_string(),
            };
            let parts: Vec<&str> = if dedupe_only {
                let mut seen = HashSet::new();
                parts.into_iter().filter(|p| seen.insert(*p)).collect()
            } else {
                let mut p = parts;
                p.sort_by(|a, b| natural_cmp(a, b, true).then_with(|| a.cmp(b)));
                p
            };
            format!("{lead}{}", parts.join(&sep))
        })
        .collect();
    l.render(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c() -> Ctx {
        Ctx::default()
    }
    fn s(t: &str, spec: SortSpec) -> String {
        sort_lines(t, &spec, &c())
    }

    #[test]
    fn alpha() {
        let a = SortSpec::new(SortKey::Alpha);
        assert_eq!(s("b\na\nc\n", a.clone()), "a\nb\nc\n");
        assert_eq!(s("b\na\nc\n", a.clone().descending()), "c\nb\na\n");
        assert_eq!(s("b\nB\na\nA\n", a.clone()), "A\nB\na\nb\n");
        assert_eq!(s("b\nB\na\nA\n", a.clone().ignoring_case()), "a\nA\nb\nB\n");
        assert_eq!(s("b\na", a.clone()), "a\nb", "no final newline kept");
        assert_eq!(s("", a.clone()), "");
        assert_eq!(s("é\nz\na\n", a.clone()), "a\nz\né\n");
    }

    #[test]
    fn crlf_preserved() {
        let a = SortSpec::new(SortKey::Alpha);
        assert_eq!(s("b\r\na\r\n", a.clone()), "a\r\nb\r\n");
        assert_eq!(s("b\r\na", a), "a\r\nb");
    }

    #[test]
    fn natural() {
        let n = SortSpec::new(SortKey::Natural);
        assert_eq!(s("a10\na2\na1\n", n.clone()), "a1\na2\na10\n");
        assert_eq!(s("x01\nx1\nx001\n", n.clone()), "x1\nx01\nx001\n");
        assert_eq!(
            s("File2\nfile10\nFile1\n", n.clone().ignoring_case()),
            "File1\nFile2\nfile10\n"
        );
        assert_eq!(natural_cmp("a", "a1", false), Ordering::Less);
        assert_eq!(
            natural_cmp("99999999999999999999", "100000000000000000000", false),
            Ordering::Less
        );
    }

    #[test]
    fn numeric() {
        let n = SortSpec::new(SortKey::Numeric);
        assert_eq!(s("10 x\n-5\nabc\n2.5\n", n.clone()), "abc\n-5\n2.5\n10 x\n");
        assert_eq!(s("1\n3\n2\n", n.descending()), "3\n2\n1\n");
        assert_eq!(leading_number("  +2.75abc"), Some(2.75));
        assert_eq!(leading_number("."), None);
        assert_eq!(leading_number("5."), Some(5.0));
    }

    #[test]
    fn length_and_stability() {
        let l = SortSpec::new(SortKey::Length);
        assert_eq!(s("ccc\nb\naa\nd\n", l.clone()), "b\nd\naa\nccc\n");
        assert_eq!(s("ñññ\nab\n", l), "ab\nñññ\n");
    }

    #[test]
    fn column() {
        let spec = SortSpec::new(SortKey::Alpha).by_column(",", 2);
        assert_eq!(s("1,z\n2,a\n3\n", spec), "3\n2,a\n1,z\n");
        let num = SortSpec::new(SortKey::Numeric).by_column("\t", 2);
        assert_eq!(s("a\t10\nb\t9\n", num), "b\t9\na\t10\n");
    }

    #[test]
    fn unique_sort() {
        let u = SortSpec::new(SortKey::Alpha).unique();
        assert_eq!(s("b\na\nb\na\n", u), "a\nb\n");
        let ui = SortSpec::new(SortKey::Alpha).ignoring_case().unique();
        assert_eq!(s("b\nB\nb\n", ui), "B\nb\n");
    }

    #[test]
    fn words_count_and_nth_word() {
        let w = SortSpec::new(SortKey::Words);
        assert_eq!(
            s("a b c\nx\n  p  q \n\n", w.clone()),
            "\nx\n  p  q \na b c\n"
        );
        assert_eq!(s("a b c\nx\n", w.descending()), "a b c\nx\n");
        let nth = SortSpec::new(SortKey::Alpha).by_field(Field::Word(2));
        assert_eq!(
            s("1 zeta\n2 alfa\n3\n4  beta x\n", nth),
            "3\n2 alfa\n4  beta x\n1 zeta\n"
        );
        let n2 = SortSpec::new(SortKey::Numeric).by_field(Field::Word(3));
        assert_eq!(s("a b 10\na b 9\n", n2), "a b 9\na b 10\n");
    }

    #[test]
    fn char_range_field() {
        let f = Field::Chars { start: 3, len: 2 };
        assert_eq!(f.of("abcdef"), "cd");
        assert_eq!(f.of("ab"), "");
        assert_eq!(Field::Chars { start: 2, len: 0 }.of("ñandú"), "andú");
        assert_eq!(Field::Chars { start: 1, len: 9 }.of("ñu"), "ñu");
    }

    #[test]
    fn dates_in_common_formats() {
        let d = |x: &str| parse_date(x).unwrap_or_else(|| panic!("{x}"));
        let day = 86_400_000;
        assert_eq!(d("2024-01-02"), days_from_civil(2024, 1, 2) * day);
        assert_eq!(d("1970-01-01"), 0);
        assert_eq!(d("1969-12-31"), -day);
        assert_eq!(d("log 2024/03/05 x"), d("05/03/2024"));
        assert_eq!(d("05.03.2024"), d("2024-03-05"));
        assert_eq!(
            d("12/31/2024"),
            d("31/12/2024"),
            "month first when it must be"
        );
        assert_eq!(d("5 Mar 2024"), d("2024-03-05"));
        assert_eq!(d("5 de marzo de 2024"), d("2024-03-05"));
        assert_eq!(d("Mar 5, 2024"), d("2024-03-05"));
        assert_eq!(d("05-mar-2024"), d("2024-03-05"));
        assert_eq!(d("1 dic. 2023"), d("2023-12-01"));
        assert_eq!(d("01/02/99"), d("1999-02-01"));
        assert_eq!(d("2024-01-02T10:00:00Z"), d("2024-01-02") + 10 * 3_600_000);
        assert_eq!(
            d("2024-01-02 10:00:00+02:00"),
            d("2024-01-02") + 8 * 3_600_000
        );
        assert_eq!(d("2024-01-02 10:00:00.250"), d("2024-01-02") + 36_000_250);
        assert_eq!(d("Jan 2, 2024 3:15 PM"), d("2024-01-02 15:15"));
        assert_eq!(d("2 ene 2024 3:15 p. m."), d("2024-01-02 15:15"));
        assert_eq!(d("12:00 AM"), 0);
        assert_eq!(d("[10:30:05] arranque"), 37_805_000);
        assert_eq!(parse_date("versión 1.2.3"), None);
        assert_eq!(parse_date("2024-02-30"), None, "invalid day");
        assert_eq!(parse_date("sin fecha"), None);
        assert_eq!(parse_date("20240102"), None);
        let spec = SortSpec::new(SortKey::Date);
        assert_eq!(
            s(
                "b 2024-03-01\nnada\na 01/01/2023\nc Feb 1, 2024 10:00\n",
                spec.clone()
            ),
            "nada\na 01/01/2023\nc Feb 1, 2024 10:00\nb 2024-03-01\n"
        );
        assert_eq!(
            s("2024-01-01 09:00\n2024-01-01 10:00\n", spec.descending()),
            "2024-01-01 10:00\n2024-01-01 09:00\n"
        );
    }

    #[test]
    fn ip_addresses() {
        assert_eq!(find_ipv4("host 10.0.0.2:80"), Some(0x0A00_0002));
        assert_eq!(find_ipv4("v 1.2.3.4.5"), None);
        assert_eq!(find_ipv4("256.1.1.1 y 9.9.9.9"), Some(0x0909_0909));
        assert_eq!(find_ipv4("1.2.3"), None);
        let v4 = SortSpec::new(SortKey::Ipv4);
        assert_eq!(
            s("10.0.0.10\n9.255.0.1\nnone\n10.0.0.9\n", v4.clone()),
            "none\n9.255.0.1\n10.0.0.9\n10.0.0.10\n"
        );
        assert_eq!(
            s("1.1.1.1\n2.2.2.2\n", v4.descending()),
            "2.2.2.2\n1.1.1.1\n"
        );
        assert_eq!(find_ipv6("::1"), Some(1));
        assert_eq!(find_ipv6("addr [fe80::1]:8080"), Some(0xfe80 << 112 | 1));
        assert_eq!(
            find_ipv6("x 2001:db8::ff y"),
            Some(0x2001_0db8 << 96 | 0xff)
        );
        assert_eq!(find_ipv6("1.2.3.4"), Some(0xffff_0102_0304));
        assert_eq!(find_ipv6("12:30 nada"), None);
        let v6 = SortSpec::new(SortKey::Ipv6);
        assert_eq!(
            s("2001:db8::2\n::1\n2001:db8::10\nsin\n10.0.0.1\n", v6),
            "sin\n::1\n10.0.0.1\n2001:db8::2\n2001:db8::10\n"
        );
    }

    #[test]
    fn locale_collation() {
        let es = SortSpec::new(SortKey::LocaleEs);
        assert_eq!(
            s("ñu\nnube\noso\nÁrbol\nabeja\nárbol\nzorro\n", es),
            "abeja\nárbol\nÁrbol\nnube\nñu\noso\nzorro\n"
        );
        let gen = SortSpec::new(SortKey::Locale);
        assert_eq!(s("ñu\nnz\nna\n", gen.clone()), "na\nñu\nnz\n");
        assert_eq!(
            s("éclair\neclair\nEclair\nedad\n", gen.clone()),
            "eclair\nEclair\néclair\nedad\n"
        );
        assert_eq!(s("b\n10\n!x\n a\n", gen.clone()), " a\n!x\n10\nb\n");
        assert_eq!(
            collate_cmp("Ábaco", "abaco", false, true),
            Ordering::Greater
        );
        assert_eq!(collate_cmp("abaco", "ABACO", false, true), Ordering::Equal);
        assert_eq!(s("b\na\nc\n", gen.descending()), "c\nb\na\n");
    }

    #[test]
    fn frequency() {
        let f = SortSpec::new(SortKey::Frequency);
        assert_eq!(s("b\na\nc\na\nb\na\n", f.clone()), "c\nb\nb\na\na\na\n");
        assert_eq!(
            s("b\na\nc\na\nb\na\n", f.clone().descending()),
            "a\na\na\nb\nb\nc\n"
        );
        assert_eq!(s("x\nX\ny\n", f.clone().ignoring_case()), "y\nx\nX\n");
        assert_eq!(s("b\na\nb\na\nc\n", f.unique()), "c\na\nb\n");
    }

    #[test]
    fn myers_matches_reference_levenshtein() {
        fn lev(a: &[char], b: &[char]) -> usize {
            let mut prev: Vec<usize> = (0..=b.len()).collect();
            for (i, ca) in a.iter().enumerate() {
                let mut cur = vec![i + 1];
                for (j, cb) in b.iter().enumerate() {
                    let v = (prev[j] + usize::from(ca != cb))
                        .min(prev[j + 1] + 1)
                        .min(cur[j] + 1);
                    cur.push(v);
                }
                prev = cur;
            }
            prev[b.len()]
        }
        let mut rng = Rng(77);
        let al = ['a', 'b', 'c', 'ñ', ' '];
        for _ in 0..500 {
            let la = (rng.next_u64() % 64) as usize;
            let lb = (rng.next_u64() % 70) as usize;
            let a: Vec<char> = (0..la).map(|_| al[(rng.next_u64() % 5) as usize]).collect();
            let b: Vec<char> = (0..lb).map(|_| al[(rng.next_u64() % 5) as usize]).collect();
            assert_eq!(
                Myers::new(&a).distance(b.iter().copied()),
                lev(&a, &b),
                "{a:?} {b:?}"
            );
        }
        assert_eq!(similarity_distance("kitten", "sitting"), 3.0 / 7.0);
        assert_eq!(similarity_distance("", ""), 0.0);
    }

    #[test]
    fn similarity_to_reference() {
        let spec = SortSpec::new(SortKey::Similarity).with_reference("error de disco");
        assert_eq!(
            s(
                "aviso: memoria\nerror de disco\nerror de discos\nhola\n",
                spec.clone()
            ),
            "error de disco\nerror de discos\naviso: memoria\nhola\n"
        );
        let far = s(
            "aviso: memoria\nerror de disco\nerror de discos\nhola\n",
            spec.descending(),
        );
        assert!(far.ends_with("error de disco\n"), "{far}");
    }

    #[test]
    fn groups_of_similar_lines() {
        let spec = SortSpec::new(SortKey::Group);
        assert_eq!(
            s(
                "error de disco 1\nusuario conectado: ana\nerror de disco 2\nusuario conectado: luis\nerror de disco 10\n",
                spec
            ),
            "error de disco 1\nerror de disco 10\nerror de disco 2\nusuario conectado: ana\nusuario conectado: luis\n"
        );
        // More distinct lines than seeds: every line still placed.
        let t: String = (0..200)
            .map(|i| format!("{}\n", "x".repeat(i % 97)))
            .collect();
        let out = s(&t, SortSpec::new(SortKey::Group));
        let mut a: Vec<&str> = out.lines().collect();
        let mut b: Vec<&str> = t.lines().collect();
        a.sort();
        b.sort();
        assert_eq!(a, b);
    }

    #[test]
    fn multi_key() {
        let spec = SortSpec::from_keys(&[
            KeyDef::new(
                SortKey::Alpha,
                Field::Column {
                    delimiter: ",".into(),
                    index: 2,
                },
            ),
            KeyDef {
                descending: true,
                ..KeyDef::new(
                    SortKey::Numeric,
                    Field::Column {
                        delimiter: ",".into(),
                        index: 3,
                    },
                )
            },
            KeyDef::new(SortKey::Alpha, Field::Chars { start: 1, len: 1 }),
        ]);
        assert_eq!(
            s("b,x,1\na,y,5\nc,x,1\nd,x,7\n", spec),
            "d,x,7\nb,x,1\nc,x,1\na,y,5\n"
        );
        let ci = SortSpec::from_keys(&[KeyDef {
            ignore_case: true,
            ..KeyDef::new(SortKey::Alpha, Field::Word(1))
        }]);
        assert_eq!(s("B 1\na 2\nb 0\n", ci), "a 2\nB 1\nb 0\n");
    }

    #[test]
    fn split_strings_in_selection() {
        let c = c();
        assert_eq!(
            split_strings("c, a, b10, b2, a", &c, false),
            "a, a, b2, b10, c"
        );
        assert_eq!(split_strings("c, a, b, a", &c, true), "c, a, b");
        assert_eq!(split_strings("  z;y;z\n", &c, true), "  z;y\n");
        assert_eq!(split_strings("q w e", &c, false), "e q w");
    }

    #[test]
    fn shuffle_is_permutation() {
        let t: String = (0..50).map(|i| format!("l{i}\n")).collect();
        let r = sort_lines(&t, &SortSpec::shuffled(7), &c());
        assert_ne!(r, t);
        let mut a: Vec<&str> = r.lines().collect();
        let mut b: Vec<&str> = t.lines().collect();
        a.sort();
        b.sort();
        assert_eq!(a, b);
        assert_eq!(
            r,
            sort_lines(&t, &SortSpec::shuffled(7), &c()),
            "deterministic per seed"
        );
        assert!(r.ends_with('\n'));
    }

    #[test]
    fn dedupe() {
        assert_eq!(dedupe_adjacent("a\na\nb\na\n", &c()), "a\nb\na\n");
        assert_eq!(dedupe_global("a\nb\na\nc\nb", &c()), "a\nb\nc");
        assert_eq!(dedupe_global("a\r\na\r\n", &c()), "a\r\n");
        assert_eq!(unique_count("x\ny\nx\n", &c()), "2\tx\n1\ty\n");
        assert_eq!(dedupe_adjacent("", &c()), "");
    }

    #[test]
    fn property_sorted_is_ordered_permutation() {
        let mut rng = Rng(12345);
        for _ in 0..200 {
            let n = (rng.next_u64() % 30) as usize;
            let lines: Vec<String> = (0..n)
                .map(|_| {
                    let len = rng.next_u64() % 5;
                    (0..len)
                        .map(|_| {
                            ["a", "B", "1", "10", "é", " ", "1.2.3.4", "2024-01-0"]
                                [(rng.next_u64() % 8) as usize]
                        })
                        .collect()
                })
                .collect();
            let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
            for spec in [
                SortSpec::new(SortKey::Alpha),
                SortSpec::new(SortKey::Natural).ignoring_case(),
                SortSpec::new(SortKey::Length).descending(),
                SortSpec::new(SortKey::Words),
                SortSpec::new(SortKey::Date),
                SortSpec::new(SortKey::Ipv4).descending(),
                SortSpec::new(SortKey::Ipv6),
                SortSpec::new(SortKey::Locale),
                SortSpec::new(SortKey::LocaleEs).ignoring_case(),
            ] {
                let out = sort_lines(&text, &spec, &c());
                let got: Vec<&str> = out
                    .strip_suffix(char::from(10))
                    .unwrap_or(&out)
                    .split(char::from(10))
                    .collect();
                let mut want: Vec<&str> = text
                    .strip_suffix(char::from(10))
                    .unwrap_or(&text)
                    .split(char::from(10))
                    .collect();
                for w in got.windows(2) {
                    assert_ne!(compare(&spec, w[0], w[1]), Ordering::Greater, "{spec:?}");
                }
                let mut g2 = got.clone();
                g2.sort();
                want.sort();
                assert_eq!(g2, want, "text {text:?} out {out:?}");
            }
        }
    }
}
