//! Plain-text and regex search over the document, windowed so multi-GB files
//! never need a contiguous copy.
//!
//! The document is scanned in windows of [`WINDOW`] bytes. Consecutive windows
//! overlap by `pattern length + 3` (plain text) or [`REGEX_OVERLAP`] (regex),
//! and a match is only accepted by the window in whose non-overlapping part it
//! starts, so plain-text matches are found exactly once even across window and
//! piece boundaries. A few bytes before the window are included as look-behind
//! context so `^`, `\b`, etc. behave correctly.
//!
//! Engines: case-sensitive literals use `memchr::memmem` (SIMD); ASCII
//! case-insensitive literals use a SIMD two-byte prefilter with ASCII
//! folding ([`fastscan::AsciiCi`](crate::fastscan)); everything else uses
//! `regex::bytes`, whose meta engine already extracts prefix/inner/suffix
//! literals and runs a memchr/Teddy prefilter before the DFA.
//!
//! `find_next`/`find_prev` first scan a small window next to the start
//! position on the calling thread; if nothing is found there, the rest of the
//! document is split into windows searched in parallel on all cores (the
//! nearest window with a match wins), so a match 1.5 GB away is found at
//! multi-core speed. Parallel "find all" lives in [`crate::find_all`].
//!
//! Limitations: a regex match longer than [`REGEX_OVERLAP`] (64 KiB) that
//! crosses a window boundary may be missed or truncated. Case-insensitive
//! search of an ASCII literal folds ASCII only (it does not match the Kelvin
//! sign `K` for `k` or `ſ` for `s`, which Unicode folding would).

use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;

use memchr::memmem::Finder;
use regex::bytes::{Regex, RegexBuilder};

use crate::fastscan::{word_after, word_before, AsciiCi};
use crate::view::{with_scratch, Scratch, View};

pub use crate::find_all::{FindAll, Preview, SearchHit, DEFAULT_RESULT_CAP, PREVIEW_BYTES};

/// Size of the window scanned at once.
pub const WINDOW: u64 = 8 << 20;
/// Overlap between windows for regex searches (maximum reliable match length
/// across a window boundary).
pub const REGEX_OVERLAP: u64 = 64 << 10;
/// Suggested cap on highlighted matches; counting continues past it.
pub const MAX_HIGHLIGHT_MATCHES: u64 = 10_000;
pub(crate) const CONTEXT: u64 = 8;
/// Bytes scanned on the calling thread before going parallel.
const NEAR_WINDOW: u64 = 1 << 20;

/// How the pattern is interpreted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchMode {
    /// Literal text.
    Plain,
    /// Rust `regex` syntax; multi-line mode (`^`/`$` match at line
    /// boundaries, CRLF aware). With [`SearchQuery::advanced`], the
    /// backtracking engine (lookaround, backreferences; `$` does not stop
    /// before a `\r`).
    Regex,
    /// Numbers whose value lies in the range written as the pattern
    /// (`100..250`, `-5..5`, `..0`, `2.5..`); see `engines::NumRange`.
    NumberRange,
    /// Approximate text within [`SearchQuery::max_edits`] edits.
    Fuzzy,
    /// Warning characters ([`crate::warnchars`]); the pattern is ignored.
    Warning,
}

/// A search request. Compile it once with [`SearchQuery::compile`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    pub pattern: String,
    pub mode: SearchMode,
    pub case_sensitive: bool,
    /// Only matches not preceded nor followed by a word character
    /// (alphanumeric or `_`).
    pub whole_word: bool,
    /// Regex mode: the backtracking engine ("Regex avanzada").
    pub advanced: bool,
    /// Regex mode: `.` also matches `\n`.
    pub dot_all: bool,
    /// Fuzzy mode: edits tolerated.
    pub max_edits: u32,
}

impl SearchQuery {
    /// Case-sensitive literal search.
    pub fn plain(pattern: impl Into<String>) -> SearchQuery {
        SearchQuery {
            pattern: pattern.into(),
            mode: SearchMode::Plain,
            case_sensitive: true,
            whole_word: false,
            advanced: false,
            dot_all: false,
            max_edits: 0,
        }
    }

    /// Case-sensitive regex search.
    pub fn regex(pattern: impl Into<String>) -> SearchQuery {
        SearchQuery {
            mode: SearchMode::Regex,
            ..SearchQuery::plain(pattern)
        }
    }

    /// Numbers in a range (`100..250`).
    pub fn number_range(range: impl Into<String>) -> SearchQuery {
        SearchQuery {
            mode: SearchMode::NumberRange,
            ..SearchQuery::plain(range)
        }
    }

    /// Approximate text within `max_edits` edits.
    pub fn fuzzy(pattern: impl Into<String>, max_edits: u32) -> SearchQuery {
        SearchQuery {
            mode: SearchMode::Fuzzy,
            max_edits,
            ..SearchQuery::plain(pattern)
        }
    }

    /// Warning characters.
    pub fn warnings() -> SearchQuery {
        SearchQuery {
            mode: SearchMode::Warning,
            ..SearchQuery::plain("")
        }
    }

    /// Regex mode with the backtracking engine (lookaround,
    /// backreferences), bounded by a backtrack limit.
    pub fn advanced(mut self) -> SearchQuery {
        self.advanced = true;
        self
    }

    /// Regex mode: `.` matches line breaks too.
    pub fn dot_all(mut self) -> SearchQuery {
        self.dot_all = true;
        self
    }

    /// Makes the query case-insensitive (Unicode simple case folding; ASCII
    /// folding for ASCII literals).
    pub fn case_insensitive(mut self) -> SearchQuery {
        self.case_sensitive = false;
        self
    }

    /// Only whole words: matches next to a word character are skipped.
    pub fn whole_word(mut self) -> SearchQuery {
        self.whole_word = true;
        self
    }

    pub fn compile(&self) -> Result<Matcher, SearchError> {
        Matcher::new(self)
    }
}

/// Error compiling a [`SearchQuery`].
#[derive(Debug)]
pub enum SearchError {
    EmptyPattern,
    Regex(regex::Error),
    /// Any other invalid query (advanced regex, range, fuzzy), in Spanish.
    Invalid(String),
}

impl SearchError {
    /// The message to show (Spanish).
    pub fn spanish(&self) -> String {
        match self {
            SearchError::EmptyPattern => "Escribe el texto a buscar".to_string(),
            SearchError::Regex(e) => format!("Expresión regular no válida: {e}"),
            SearchError::Invalid(e) => e.clone(),
        }
    }
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SearchError::EmptyPattern => f.write_str("empty search pattern"),
            SearchError::Regex(e) => write!(f, "invalid regex: {e}"),
            SearchError::Invalid(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for SearchError {}

#[derive(Clone, Debug)]
enum Kind {
    Literal(Box<Finder<'static>>, usize),
    AsciiCi(Box<AsciiCi>),
    Regex(Regex),
    /// Whole-word regex: `find` is `(?:\A|[^W])(p)(?:[^W]|\z)` with `W` the
    /// plain-mode word characters (match = group 1); `exact` is `(?:p)\z`,
    /// used on the haystack cut at the match end to expand `$n` with the
    /// pattern's own group numbers.
    WordRegex(Box<WordRegex>),
    /// "Regex avanzada" (fancy-regex).
    Fancy(Box<crate::engines::Fancy>),
    NumRange(crate::engines::NumRange),
    Fuzzy(Box<crate::engines::Fuzzy>),
    Warning,
}

#[derive(Clone, Debug)]
struct WordRegex {
    find: Regex,
    exact: Regex,
}

/// Word characters as in plain mode (`char::is_alphanumeric` or `_`, see
/// `fastscan::word_before`): Unicode Alphabetic, numbers (Nd, Nl, No) and
/// `_`. Unlike the regex `\b`/`\w`, combining marks and other connector
/// punctuation are not word characters.
const WORD_CHARS: &str = r"\p{Alphabetic}\p{N}_";

/// A compiled query. Cheap to clone (a clone of a regex gets its own cache
/// pool, so give each worker thread its own clone), `Send + Sync`.
#[derive(Clone, Debug)]
pub struct Matcher {
    kind: Kind,
    /// Replacement strings expand `$1`/`${name}` (regex mode only).
    expand: bool,
    /// Whole-word post-filter (literal engines; regexes are wrapped instead).
    whole_word: bool,
    /// Matches always have a fixed length (literal engines).
    fixed_len: bool,
}

impl Matcher {
    pub fn new(q: &SearchQuery) -> Result<Matcher, SearchError> {
        let other = |kind: Kind, expand: bool, whole_word: bool| Matcher {
            kind,
            expand,
            whole_word,
            fixed_len: false,
        };
        match q.mode {
            SearchMode::Warning => return Ok(other(Kind::Warning, false, false)),
            SearchMode::NumberRange => {
                let r =
                    crate::engines::NumRange::parse(&q.pattern).map_err(SearchError::Invalid)?;
                return Ok(other(Kind::NumRange(r), false, q.whole_word));
            }
            SearchMode::Fuzzy => {
                if q.pattern.is_empty() {
                    return Err(SearchError::EmptyPattern);
                }
                let f = crate::engines::Fuzzy::new(&q.pattern, q.max_edits, q.case_sensitive)
                    .map_err(SearchError::Invalid)?;
                return Ok(other(Kind::Fuzzy(Box::new(f)), false, q.whole_word));
            }
            SearchMode::Regex if q.advanced => {
                if q.pattern.is_empty() {
                    return Err(SearchError::EmptyPattern);
                }
                let f = crate::engines::Fancy::new(
                    &q.pattern,
                    q.case_sensitive,
                    q.whole_word,
                    q.dot_all,
                )
                .map_err(|e| SearchError::Invalid(format!("Expresión avanzada no válida: {e}")))?;
                return Ok(other(Kind::Fancy(Box::new(f)), true, false));
            }
            _ => {}
        }
        if q.pattern.is_empty() {
            return Err(SearchError::EmptyPattern);
        }
        let expand = q.mode == SearchMode::Regex;
        let p = q.pattern.as_bytes();
        let kind = match (q.mode, q.case_sensitive) {
            (SearchMode::Plain, true) => {
                Kind::Literal(Box::new(Finder::new(p).into_owned()), p.len())
            }
            (SearchMode::Plain, false) => match AsciiCi::new(p) {
                Some(f) => Kind::AsciiCi(Box::new(f)),
                None => regex_kind(&regex::escape(&q.pattern), false, q.whole_word)?,
            },
            (_, cs) => {
                let p = if q.dot_all {
                    format!("(?s:{})", q.pattern)
                } else {
                    q.pattern.clone()
                };
                regex_kind(&p, cs, q.whole_word)?
            }
        };
        let literal = matches!(kind, Kind::Literal(..) | Kind::AsciiCi(_));
        Ok(Matcher {
            kind,
            expand,
            whole_word: q.whole_word && literal,
            fixed_len: literal,
        })
    }

    /// Whether replacements expand `$1`/`${name}` (regex mode).
    pub(crate) fn expands(&self) -> bool {
        self.expand
            && matches!(
                self.kind,
                Kind::Regex(_) | Kind::WordRegex(_) | Kind::Fancy(_)
            )
    }

    /// The error that stopped a search with the advanced regex engine
    /// (a pattern too costly for the backtrack limit), in Spanish. Once
    /// set, the matcher (and its clones) find nothing more.
    pub fn runtime_error(&self) -> Option<String> {
        match &self.kind {
            Kind::Fancy(f) => f.error(),
            _ => None,
        }
    }

    /// Bytes before a window given as look-behind context.
    pub(crate) fn context(&self) -> u64 {
        match &self.kind {
            Kind::Fancy(_) => crate::engines::FANCY_CONTEXT as u64,
            _ => CONTEXT,
        }
    }

    /// Appends `replacement` with `$n`/`${name}` expanded for the match
    /// `s..e` of `hay` (found by this matcher).
    pub(crate) fn expand_into(
        &self,
        hay: &[u8],
        s: usize,
        e: usize,
        replacement: &[u8],
        dst: &mut Vec<u8>,
    ) {
        let caps = match &self.kind {
            Kind::Fancy(f) => {
                f.expand_into(hay, s, e, replacement, dst);
                return;
            }
            Kind::Regex(r) => r.captures_at(hay, s),
            Kind::WordRegex(w) => w.exact.captures_at(&hay[..e], s),
            _ => None,
        };
        if let Some(c) = caps {
            c.expand(replacement, dst);
        }
    }

    /// First match starting at or after byte `at` of `hay` (the same engines
    /// and whole-word rules as the editor); `None` when there is none.
    pub fn find_in(&self, hay: &[u8], at: usize) -> Option<(usize, usize)> {
        self.find_at(hay, at)
    }

    /// True when every match has the same length (literal searches).
    pub fn fixed_len(&self) -> bool {
        self.fixed_len
    }

    pub(crate) fn overlap(&self) -> u64 {
        match &self.kind {
            // + 4: room to look at the character after a match (whole word,
            // CRLF classification).
            Kind::Literal(_, n) => *n as u64 + 3,
            Kind::AsciiCi(f) => f.len() as u64 + 3,
            Kind::Regex(_) | Kind::WordRegex(_) | Kind::Fancy(_) => REGEX_OVERLAP,
            Kind::NumRange(r) => r.overlap(),
            Kind::Fuzzy(f) => f.overlap(),
            Kind::Warning => 8,
        }
    }

    #[inline]
    fn raw_find_at(&self, hay: &[u8], at: usize) -> Option<(usize, usize)> {
        match &self.kind {
            Kind::Literal(f, n) => f.find(hay.get(at..)?).map(|i| (at + i, at + i + n)),
            Kind::AsciiCi(f) => f.find(hay.get(at..)?).map(|i| (at + i, at + i + f.len())),
            Kind::Regex(r) => r.find_at(hay, at).map(|m| (m.start(), m.end())),
            Kind::Fancy(f) => f.find(hay, at),
            Kind::NumRange(r) => r.find(hay, at),
            Kind::Fuzzy(f) => f.find(hay, at),
            Kind::Warning => crate::warnchars::find_warning(hay, at).map(|(s, e, _)| (s, e)),
            Kind::WordRegex(w) => {
                // Start one character early so a word starting at `at` can
                // consume its (non-word) predecessor.
                let mut from = at.min(hay.len());
                if from > 0 {
                    from -= 1;
                    while from > 0 && at - from < 4 && hay[from] & 0xC0 == 0x80 {
                        from -= 1;
                    }
                }
                let g = w.find.captures_at(hay, from)?.get(1)?;
                if g.start() >= at {
                    return Some((g.start(), g.end()));
                }
                let g = w.find.captures_at(hay, at)?.get(1)?;
                Some((g.start(), g.end()))
            }
        }
    }

    /// First match starting at or after `at`.
    #[inline]
    pub(crate) fn find_at(&self, hay: &[u8], mut at: usize) -> Option<(usize, usize)> {
        loop {
            let (s, e) = self.raw_find_at(hay, at)?;
            if !self.whole_word || (!word_before(hay, s) && !word_after(hay, e)) {
                return Some((s, e));
            }
            at = s + 1;
        }
    }

    /// Last match whose start lies in `from..to`.
    fn rfind_in(&self, hay: &[u8], from: usize, to: usize) -> Option<(usize, usize)> {
        if from >= to {
            return None;
        }
        match &self.kind {
            Kind::Literal(..) | Kind::AsciiCi(_) => self.rfind_literal(hay, from, to),
            _ => {
                let mut at = from;
                let mut last = None;
                while at <= hay.len() {
                    match self.find_at(hay, at) {
                        Some((s, e)) if s < to => {
                            last = Some((s, e));
                            at = if e > s { e } else { e + 1 };
                        }
                        _ => break,
                    }
                }
                last
            }
        }
    }

    /// [`rfind_in`](Self::rfind_in) for the literal engines.
    fn rfind_literal(&self, hay: &[u8], from: usize, to: usize) -> Option<(usize, usize)> {
        {
            {
                // Literals: forward SIMD scans of growing sub-windows ending
                // at `to` (much faster than a reverse two-way search), every
                // occurrence considered (overlapping), so the result is the
                // true last occurrence.
                let mut hi = to;
                let mut size = 4096;
                loop {
                    let lo = hi.saturating_sub(size).max(from);
                    let mut at = lo;
                    let mut last = None;
                    while let Some((s, e)) = self.find_at(hay, at) {
                        if s >= hi {
                            break;
                        }
                        last = Some((s, e));
                        at = s + 1;
                    }
                    if last.is_some() || lo == from {
                        return last;
                    }
                    hi = lo;
                    size = size.saturating_mul(8);
                }
            }
        }
    }
}

fn regex_kind(p: &str, case_sensitive: bool, whole_word: bool) -> Result<Kind, SearchError> {
    if !whole_word {
        return Ok(Kind::Regex(build_regex(p, case_sensitive)?));
    }
    // Validate the pattern on its own first so errors point at the user's text.
    build_regex(p, case_sensitive)?;
    let find = build_regex(
        &format!(r"(?:\A|[^{w}])((?:{p}))(?:[^{w}]|\z)", w = WORD_CHARS),
        case_sensitive,
    )?;
    let exact = build_regex(&format!(r"(?:{p})\z"), case_sensitive)?;
    Ok(Kind::WordRegex(Box::new(WordRegex { find, exact })))
}

fn build_regex(p: &str, case_sensitive: bool) -> Result<Regex, SearchError> {
    RegexBuilder::new(p)
        .multi_line(true)
        .crlf(true)
        .case_insensitive(!case_sensitive)
        .size_limit(64 << 20)
        .build()
        .map_err(SearchError::Regex)
}

/// Bytes of `r`, borrowed when contiguous, otherwise copied into `scratch`.
/// Large windows of a file read with unbuffered I/O come from disk (see
/// [`View::read_bulk`]).
pub(crate) fn window_bytes<'s, 'a: 's>(
    view: &View<'a>,
    r: Range<u64>,
    scratch: &'s mut Scratch,
) -> &'s [u8] {
    let total = (r.end.min(view.len()) - r.start.min(r.end)) as usize;
    if view.has_direct() {
        return view.read_bulk(r, scratch);
    }
    let mut it = view.chunks(r.clone());
    let Some(first) = it.next() else { return &[] };
    if first.len() == total {
        return first;
    }
    let scratch = &mut scratch.vec;
    scratch.clear();
    scratch.extend_from_slice(first);
    for c in it {
        scratch.extend_from_slice(c);
    }
    scratch
}

/// A match reported by [`scan_forward`], with the window it was found in.
pub(crate) struct Found<'h> {
    pub start: u64,
    pub end: u64,
    pub hay: &'h [u8],
    pub hay_start: u64,
}

/// Calls `f` for every non-overlapping match starting at or after `from`, in
/// order, until it returns false.
pub(crate) fn scan_forward(
    view: &View,
    m: &Matcher,
    from: u64,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    f: impl FnMut(Found) -> bool,
) {
    scan_forward_windows(view, m, from, cancel, progress, f, |_, _, _| {});
}

/// [`scan_forward`] that also calls `done(hay, hay_start, upto)` after the
/// matches of each window: the scan will not look at the document before
/// `upto` again (`upto <= hay_start + hay.len()`, and the next window starts
/// at or before it). Not called after `f` returns false or on cancellation.
pub(crate) fn scan_forward_windows(
    view: &View,
    m: &Matcher,
    from: u64,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    mut f: impl FnMut(Found) -> bool,
    mut done: impl FnMut(&[u8], u64, u64),
) {
    let len = view.len();
    if from > len {
        return;
    }
    let overlap = m.overlap();
    let window = WINDOW.max(overlap * 2 + 1);
    let mut scratch = Scratch::new();
    let mut pos = from;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return;
        }
        let ws = pos.saturating_sub(m.context());
        let we = (pos + window).min(len);
        let commit = if we == len { u64::MAX } else { we - overlap };
        let hay = window_bytes(view, ws..we, &mut scratch);
        let mut at = (pos - ws) as usize;
        let mut next = commit;
        while at <= hay.len() {
            let Some((s, e)) = m.find_at(hay, at) else {
                break;
            };
            let abs = ws + s as u64;
            if abs >= commit {
                break;
            }
            if !f(Found {
                start: abs,
                end: ws + e as u64,
                hay,
                hay_start: ws,
            }) {
                return;
            }
            next = next.max(ws + e as u64);
            at = if e > s { e } else { e + 1 };
        }
        if we >= len {
            done(hay, ws, len);
            if let Some(p) = progress {
                p.store(len, Ordering::Relaxed);
            }
            return;
        }
        done(hay, ws, next);
        pos = next;
        if let Some(p) = progress {
            p.store(pos, Ordering::Relaxed);
        }
    }
}

/// Most worker threads of parallel scans (0: one per core, up to 32).
static MAX_THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Limits the worker threads of parallel scans (find, find all, replace
/// all, line indexing passes) to `n`; 0 restores the default (one per
/// core, at most 32).
pub fn set_max_threads(n: usize) {
    MAX_THREADS.store(n, std::sync::atomic::Ordering::Relaxed);
}

/// Worker threads used for parallel scans.
pub(crate) fn threads() -> usize {
    let auto = thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 32);
    match MAX_THREADS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => auto,
        n => n.clamp(1, 256),
    }
}

/// Evaluates `f(0)`, `f(1)`, … `f(count - 1)` on all cores, in increasing
/// order of start, and returns the `Some` result with the smallest index.
/// Indices beyond an already found one are not evaluated.
fn par_first<T: Send>(count: u64, f: impl Fn(u64) -> Option<T> + Sync) -> Option<T> {
    let n = (threads() as u64).min(count) as usize;
    if n <= 1 {
        return (0..count).find_map(f);
    }
    let next = AtomicU64::new(0);
    let best = AtomicU64::new(u64::MAX);
    let found: Mutex<Vec<(u64, T)>> = Mutex::new(Vec::new());
    thread::scope(|s| {
        for _ in 0..n {
            s.spawn(|| loop {
                let k = next.fetch_add(1, Ordering::Relaxed);
                if k >= count || k > best.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(r) = f(k) {
                    best.fetch_min(k, Ordering::Relaxed);
                    found.lock().unwrap_or_else(|e| e.into_inner()).push((k, r));
                    break;
                }
            });
        }
    });
    found
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .min_by_key(|(k, _)| *k)
        .map(|(_, r)| r)
}

/// First match starting in `cs..ce` (`ce == len` accepts matches up to the
/// end).
fn first_in(
    view: &View,
    m: &Matcher,
    cs: u64,
    ce: u64,
    scratch: &mut Scratch,
) -> Option<Range<u64>> {
    let len = view.len();
    let ws = cs.saturating_sub(m.context());
    let we = ce.saturating_add(m.overlap()).min(len);
    let commit = if ce >= len { u64::MAX } else { ce };
    let hay = window_bytes(view, ws..we, scratch);
    let (s, e) = m.find_at(hay, (cs - ws) as usize)?;
    let abs = ws + s as u64;
    (abs < commit).then_some(abs..ws + e as u64)
}

/// Last match starting in `cs..ce`.
fn last_in(
    view: &View,
    m: &Matcher,
    cs: u64,
    ce: u64,
    scratch: &mut Scratch,
) -> Option<Range<u64>> {
    let len = view.len();
    let hs = cs.saturating_sub(m.context());
    let he = ce.saturating_add(m.overlap()).min(len);
    let hay = window_bytes(view, hs..he, scratch);
    let (s, e) = m.rfind_in(hay, (cs - hs) as usize, (ce - hs) as usize)?;
    Some(hs + s as u64..hs + e as u64)
}

/// First match starting at or after `from`.
pub(crate) fn find_next(view: &View, m: &Matcher, from: u64) -> Option<Range<u64>> {
    let len = view.len();
    if from > len {
        return None;
    }
    let near_end = from.saturating_add(NEAR_WINDOW).min(len);
    let mut scratch = Scratch::new();
    if let Some(r) = first_in(view, m, from, near_end, &mut scratch) {
        return Some(r);
    }
    if near_end >= len {
        return None;
    }
    let count = (len - near_end).div_ceil(WINDOW);
    par_first(count, |k| {
        let cs = near_end + k * WINDOW;
        let ce = (cs + WINDOW).min(len);
        with_scratch(|s| first_in(view, m, cs, ce, s))
    })
}

/// Last match starting strictly before `before`.
pub(crate) fn find_prev(view: &View, m: &Matcher, before: u64) -> Option<Range<u64>> {
    let limit = before.min(view.len());
    if limit == 0 {
        return None;
    }
    let near_start = limit.saturating_sub(NEAR_WINDOW);
    let mut scratch = Scratch::new();
    if let Some(r) = last_in(view, m, near_start, limit, &mut scratch) {
        return Some(r);
    }
    if near_start == 0 {
        return None;
    }
    let count = near_start.div_ceil(WINDOW);
    par_first(count, |k| {
        let ce = near_start - k * WINDOW;
        let cs = ce.saturating_sub(WINDOW);
        with_scratch(|s| last_in(view, m, cs, ce, s))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Document;

    /// Sequential references over the whole text.
    fn all_starts(d: &mut Document, m: &Matcher, overlapping: bool) -> Vec<Range<u64>> {
        let snap = d.snapshot();
        let mut out = Vec::new();
        if overlapping {
            let mut at = 0;
            while let Some(r) = first_in(&snap.view(), m, at, snap.len(), &mut Scratch::new()) {
                at = r.start + 1;
                out.push(r);
            }
        } else {
            scan_forward(&snap.view(), m, 0, None, None, |f| {
                out.push(f.start..f.end);
                true
            });
        }
        out
    }

    #[test]
    fn far_matches_use_parallel_windows() {
        // Matches far apart (beyond the near window and several parallel
        // windows) in both directions.
        let w = WINDOW as usize;
        let mut s = vec![b'.'; NEAR_WINDOW as usize + 5 * w + 1000];
        let spots = [
            10usize,
            NEAR_WINDOW as usize + 3,
            NEAR_WINDOW as usize + 2 * w - 2,
            NEAR_WINDOW as usize + 4 * w + 7,
            s.len() - 6,
        ];
        for &p in &spots {
            s[p..p + 5].copy_from_slice(b"Word ");
        }
        let d = Document::from_text(std::str::from_utf8(&s).unwrap());
        for q in [
            SearchQuery::plain("Word"),
            SearchQuery::plain("WORD").case_insensitive(),
            SearchQuery::plain("word").case_insensitive().whole_word(),
            SearchQuery::regex(r"W\w+"),
            SearchQuery::regex(r"[A-Z][a-z]{3}").whole_word(),
        ] {
            let m = q.compile().unwrap();
            let mut fwd = Vec::new();
            let mut pos = 0;
            while let Some(r) = d.find_next(&m, pos) {
                pos = r.end;
                fwd.push(r.start as usize);
            }
            assert_eq!(fwd, spots, "{q:?}");
            let mut back = Vec::new();
            let mut pos = d.byte_len();
            while let Some(r) = d.find_prev(&m, pos) {
                pos = r.start;
                back.push(r.start as usize);
            }
            back.reverse();
            assert_eq!(back, spots, "{q:?}");
        }
    }

    #[test]
    fn find_next_prev_match_reference_on_random_text() {
        let mut rng = 0x1234_5678_9abc_def1u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let alphabet = ["a", "b", "A", "ab ", " ", "\n", "\r\n", "é", "_"];
        let mut s = String::new();
        for _ in 0..3000 {
            s.push_str(alphabet[(next() % alphabet.len() as u64) as usize]);
        }
        let mut d = Document::from_text(&s);
        for q in [
            SearchQuery::plain("ab"),
            SearchQuery::plain("aA").case_insensitive(),
            SearchQuery::plain("ab").whole_word(),
            SearchQuery::plain("é"),
            SearchQuery::regex(r"a+"),
        ] {
            let m = q.compile().unwrap();
            let fwd = all_starts(&mut d, &m, false);
            let every = all_starts(&mut d, &m, true);
            for _ in 0..300 {
                let at = next() % (d.byte_len() + 1);
                let want = every.iter().find(|r| r.start >= at).cloned();
                assert_eq!(d.find_next(&m, at), want, "{q:?} next from {at}");
                if !m.fixed_len() {
                    continue;
                }
                let want = every.iter().rev().find(|r| r.start < at).cloned();
                assert_eq!(d.find_prev(&m, at), want, "{q:?} prev before {at}");
            }
            if m.fixed_len() {
                assert!(fwd.iter().all(|r| every.contains(r)));
            }
        }
    }

    #[test]
    fn whole_word_semantics() {
        let d = Document::from_text("cat cats scat cat_ (cat) gato_cat ñcat catñ cat");
        let m = SearchQuery::plain("cat").whole_word().compile().unwrap();
        let mut got = Vec::new();
        let mut pos = 0;
        while let Some(r) = d.find_next(&m, pos) {
            got.push(r.start);
            pos = r.end;
        }
        let n = "cat cats scat cat_ (cat) gato_cat ñcat catñ ".len() as u64;
        assert_eq!(got, vec![0, 20, n]);
        let re = SearchQuery::regex("c.t").whole_word().compile().unwrap();
        assert_eq!(d.find_next(&re, 1), Some(20..23));
        let ci = SearchQuery::plain("CAT")
            .case_insensitive()
            .whole_word()
            .compile()
            .unwrap();
        assert_eq!(d.find_prev(&ci, n), Some(20..23));
    }

    fn all(d: &Document, m: &Matcher) -> Vec<Range<u64>> {
        let mut out = Vec::new();
        let mut pos = 0;
        while let Some(r) = d.find_next(m, pos) {
            pos = if r.end > r.start { r.end } else { r.end + 1 };
            out.push(r);
        }
        out
    }

    #[test]
    fn whole_word_regex_uses_the_plain_word_definition() {
        // Combining marks (U+0301), superscript digits (No), undertie (Pc),
        // non-ASCII letters, start/end of text.
        let text = "cafe\u{301} cafe cafe² ²cafe cafe\u{203f}x xcafe cafeñ cafe_ (cafe) cafe";
        let d = Document::from_text(text);
        for (plain, re) in [
            (
                SearchQuery::plain("cafe").whole_word(),
                SearchQuery::regex("cafe").whole_word(),
            ),
            (
                SearchQuery::plain("cafe").whole_word(),
                SearchQuery::regex("c.fe").whole_word(),
            ),
            (
                SearchQuery::plain("CAFE").case_insensitive().whole_word(),
                SearchQuery::regex("CAFE").case_insensitive().whole_word(),
            ),
            (
                SearchQuery::plain("x").whole_word(),
                SearchQuery::regex("x").whole_word(),
            ),
        ] {
            let want = all(&d, &plain.compile().unwrap());
            assert_eq!(all(&d, &re.compile().unwrap()), want, "{re:?}");
        }
        let want = all(
            &d,
            &SearchQuery::plain("cafe").whole_word().compile().unwrap(),
        );
        let starts: Vec<u64> = want.iter().map(|r| r.start).collect();
        // Plain mode: a combining mark is not a word character; "²" is.
        assert_eq!(starts, vec![0, 7, 26, 55, 61], "{want:?}");
        // Alternatives: the longest whole word is found, not a prefix.
        let d = Document::from_text("abc ab abcd");
        let m = SearchQuery::regex("ab|abc").whole_word().compile().unwrap();
        assert_eq!(all(&d, &m), vec![0..3, 4..6]);
        // Words right at a search position and backwards search.
        assert_eq!(d.find_next(&m, 4), Some(4..6));
        assert_eq!(d.find_prev(&m, 11), Some(4..6));
    }

    #[test]
    fn whole_word_regex_replacement_keeps_group_numbers() {
        let mut d = Document::from_text("ab-cd abx-cd ab-cd");
        let m = SearchQuery::regex(r"(\w+)-(\w+)")
            .whole_word()
            .compile()
            .unwrap();
        assert_eq!(d.replace_all(&m, "$2+$1").unwrap(), 3);
        assert_eq!(d.text(0..d.byte_len()), "cd+ab cd+abx cd+ab");
        let mut d = Document::from_text("x ab abc");
        let m = SearchQuery::regex("(ab)(c)?")
            .whole_word()
            .compile()
            .unwrap();
        d.replace_all(&m, "[$1|$2]").unwrap();
        assert_eq!(d.text(0..d.byte_len()), "x [ab|] [ab|c]");
    }
}
