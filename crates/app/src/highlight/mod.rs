//! Syntax highlighting that stays fast on huge files.
//!
//! * Only the visible rows are coloured. Each language is a small state
//!   machine that lexes one line at a time ([`lex_line`]); the state that
//!   crosses lines (block comments, multi-line strings, Markdown fences...)
//!   is a tiny [`LexState`].
//! * The state at the start of every [`CHECKPOINT_LINES`]-th line that has
//!   been lexed is kept as a checkpoint, so scrolling resumes from the
//!   nearest one instead of from the top of the file.
//! * The work per frame is bounded: when the nearest checkpoint is more than
//!   [`MAX_CATCHUP_LINES`] lines (or [`MAX_CATCHUP_BYTES`]) above the
//!   viewport, lexing restarts [`SYNC_LINES`] lines above it from the
//!   initial state (like editors that "sync" from a few lines back), so
//!   jumping into the middle of a 1 GB file never scans the file.
//! * Edits invalidate the checkpoints after the first changed byte
//!   ([`Document::changed_since`]); the rest stay valid.
//! * Lines longer than [`LONG_LINE`] are coloured one display segment at a
//!   time, each from the initial state.

mod code;
pub mod colors;
mod langs;
mod other;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use myedit_core::Document;

pub use langs::LANGUAGES;

/// A checkpoint is kept at every line multiple of this.
pub const CHECKPOINT_LINES: u64 = 256;
/// Max lines lexed above the first visible line to reach it from a
/// checkpoint; further away, lexing resyncs.
pub const MAX_CATCHUP_LINES: u64 = 20_000;
/// Max bytes lexed above the first visible line (same purpose).
pub const MAX_CATCHUP_BYTES: u64 = 4 << 20;
/// Lines above the viewport lexed from the initial state on a resync.
pub const SYNC_LINES: u64 = 300;
/// Lines longer than this are coloured per display segment.
pub const LONG_LINE: u64 = 256 << 10;
/// Checkpoints kept per document (bounded memory: ~16 bytes each).
pub const DEFAULT_CHECKPOINTS: usize = 200_000;

/// What a piece of text is (its colour comes from [`colors`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Keyword,
    Type,
    Constant,
    Number,
    String,
    Escape,
    Comment,
    Preproc,
    Function,
    Variable,
    Tag,
    Attr,
    Key,
    Section,
    Heading,
    Emphasis,
    Strong,
    Code,
    Link,
    LogError,
    LogWarn,
    LogInfo,
    LogDebug,
    Date,
    /// CSV/TSV column (index modulo the number of column colours).
    Column(u8),
}

/// A token of a line: byte range relative to the lexed text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tok {
    pub start: u32,
    pub end: u32,
    pub kind: Kind,
}

/// A token with absolute document offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: u64,
    pub end: u64,
    pub kind: Kind,
}

/// Lexer state at a line start (what crosses line ends).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LexState {
    pub mode: u8,
    pub a: u8,
    pub b: u32,
}

/// Appends a token, merging it with the previous one when contiguous and of
/// the same kind. Empty ranges are ignored.
pub(crate) fn push(out: &mut Vec<Tok>, start: usize, end: usize, kind: Kind) {
    if end <= start {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.kind == kind && last.end as usize == start {
            last.end = end as u32;
            return;
        }
    }
    out.push(Tok {
        start: start as u32,
        end: end as u32,
        kind,
    });
}

/// How a language is lexed.
#[derive(Clone, Copy, Debug)]
pub enum Lexer {
    Plain,
    Code(&'static code::CodeDef),
    Markup,
    Markdown,
    Yaml,
    /// CSV with a fixed delimiter, or `None` to sniff it from the first line.
    Csv(Option<u8>),
    Log,
}

/// A bundled language.
#[derive(Debug)]
pub struct Language {
    /// Stable id (settings, commands): `rust`, `python`...
    pub id: &'static str,
    /// Spanish menu name.
    pub name: &'static str,
    pub exts: &'static [&'static str],
    /// Whole file names (`.bashrc`).
    pub names: &'static [&'static str],
    pub lexer: Lexer,
    /// Default tab width and "insert spaces" for the language.
    pub indent: Option<(u32, bool)>,
}

/// Index of language `id` in [`LANGUAGES`].
pub fn language_index(id: &str) -> Option<usize> {
    LANGUAGES.iter().position(|l| l.id == id)
}

pub const PLAIN: usize = 0;

/// Identifier lookup tables, one per language (lowercase keys for the
/// case-insensitive ones).
fn keyword_table(lang: usize) -> &'static HashMap<Box<[u8]>, Kind> {
    static TABLES: OnceLock<Vec<HashMap<Box<[u8]>, Kind>>> = OnceLock::new();
    &TABLES.get_or_init(|| {
        LANGUAGES
            .iter()
            .map(|l| {
                let mut m = HashMap::new();
                if let Lexer::Code(def) = l.lexer {
                    let mut add = |words: &[&str], k: Kind| {
                        for w in words {
                            let key: Box<[u8]> = if def.case_insensitive {
                                w.to_ascii_lowercase().into_bytes().into()
                            } else {
                                w.as_bytes().into()
                            };
                            m.entry(key).or_insert(k);
                        }
                    };
                    add(def.keywords, Kind::Keyword);
                    add(def.constants, Kind::Constant);
                    add(def.types, Kind::Type);
                }
                m
            })
            .collect()
    })[lang]
}

/// Lexing context of a document: its language and, for CSV, the delimiter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LexCtx {
    pub lang: usize,
    pub delim: u8,
}

/// Lexes one line (without its terminator) from state `st`, which is
/// updated to the state at the start of the next line. Tokens are appended
/// to `out` (plain text produces none).
pub fn lex_line(cx: LexCtx, line: &[u8], st: &mut LexState, out: &mut Vec<Tok>) {
    match LANGUAGES[cx.lang].lexer {
        Lexer::Plain => {}
        Lexer::Code(def) => {
            let table = keyword_table(cx.lang);
            code::lex(def, &|w| table.get(w).copied(), line, st, out);
        }
        Lexer::Markup => other::markup(line, st, out),
        Lexer::Markdown => other::markdown(line, st, out),
        Lexer::Yaml => other::yaml(line, st, out),
        Lexer::Csv(d) => other::csv(line, d.unwrap_or(cx.delim), st, out),
        Lexer::Log => other::log(line, out),
    }
}

/// Language for a file name, its first line (shebang, `<?xml`...) and the
/// user's extension associations (`ext -> language id`).
pub fn detect(path: Option<&Path>, first_line: &[u8], assoc: &BTreeMap<String, String>) -> usize {
    if let Some(p) = path {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = p
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if let Some(i) = assoc.get(&ext).and_then(|id| language_index(id)) {
            return i;
        }
        if let Some(i) = LANGUAGES
            .iter()
            .position(|l| l.names.iter().any(|n| n.eq_ignore_ascii_case(&name)))
        {
            return i;
        }
        if !ext.is_empty() {
            if let Some(i) = LANGUAGES
                .iter()
                .position(|l| l.exts.contains(&ext.as_str()))
            {
                return i;
            }
        }
        if name.eq_ignore_ascii_case("makefile") || name.eq_ignore_ascii_case("dockerfile") {
            return language_index("shell").unwrap_or(PLAIN);
        }
    }
    let first =
        String::from_utf8_lossy(&first_line[..first_line.len().min(256)]).to_ascii_lowercase();
    let first = first.trim_start_matches('\u{feff}').trim();
    let by = |id| language_index(id).unwrap_or(PLAIN);
    if let Some(sb) = first.strip_prefix("#!") {
        return if sb.contains("python") {
            by("python")
        } else if sb.contains("node") || sb.contains("deno") {
            by("javascript")
        } else if sb.contains("pwsh") || sb.contains("powershell") {
            by("powershell")
        } else if sb.contains("php") {
            by("php")
        } else {
            by("shell")
        };
    }
    if first.starts_with("<?xml") {
        return by("xml");
    }
    if first.starts_with("<!doctype html") || first.starts_with("<html") {
        return by("html");
    }
    if first.starts_with("<?php") {
        return by("php");
    }
    PLAIN
}

/// The lexing state at the start of a line.
#[derive(Clone, Copy, Debug)]
struct Checkpoint {
    /// Offset of the line start (edits before it invalidate it).
    off: u64,
    st: LexState,
}

/// Tokens of the visible lines (absolute offsets).
#[derive(Default)]
struct LineSpans {
    line: u64,
    /// Byte range of the line (without terminator): `kind_at` finds the
    /// line of an offset by binary search.
    range: std::ops::Range<u64>,
    spans: Vec<Span>,
}

/// Per-document highlighting state: language and checkpoint cache.
pub struct Highlighter {
    /// Language chosen in the "Resaltado" menu (`None`: by extension).
    manual: Option<usize>,
    /// Detected language and the path/association key it was detected for.
    detected: usize,
    detected_for: Option<(Option<std::path::PathBuf>, u64, bool)>,
    delim: u8,
    version: u64,
    lang_of_cache: usize,
    checkpoints: BTreeMap<u64, Checkpoint>,
    /// Visible lines (sorted) and their tokens, for the current version.
    lines: Vec<LineSpans>,
    /// Tokens of visible segments of very long lines, keyed by start offset.
    long: Vec<(u64, Vec<Span>)>,
    /// Lines and segments the cache was built for.
    key: Vec<(u64, u64)>,
    /// Lines lexed by the last `prepare` (tests, perf checks).
    pub last_work_lines: u64,
    pub last_work_bytes: u64,
    scratch: Vec<Tok>,
}

impl Default for Highlighter {
    fn default() -> Self {
        Highlighter {
            manual: None,
            detected: PLAIN,
            detected_for: None,
            delim: b',',
            version: u64::MAX,
            lang_of_cache: usize::MAX,
            checkpoints: BTreeMap::new(),
            lines: Vec::new(),
            long: Vec::new(),
            key: Vec::new(),
            last_work_lines: 0,
            last_work_bytes: 0,
            scratch: Vec::new(),
        }
    }
}

impl Highlighter {
    /// The language in use (manual choice or detected).
    pub fn language(&self) -> usize {
        self.manual.unwrap_or(self.detected)
    }

    /// Manual language, or `None` to go back to detection by extension.
    pub fn set_manual(&mut self, lang: Option<usize>) {
        self.manual = lang;
    }

    pub fn manual(&self) -> Option<usize> {
        self.manual
    }

    /// The language detected from the file name / first line.
    pub fn detected(&self) -> usize {
        self.detected
    }

    /// Detects the language when the document's path (or the associations)
    /// changed. `assoc_hash` identifies the associations in effect.
    pub fn detect_for(
        &mut self,
        doc: &Document,
        assoc: &BTreeMap<String, String>,
        assoc_hash: u64,
    ) {
        // Detected again when the path, the associations or emptiness (a
        // file still being copied or converted) change.
        let empty = doc.byte_len() == 0;
        if self
            .detected_for
            .as_ref()
            .is_some_and(|(p, h, e)| p.as_deref() == doc.path() && *h == assoc_hash && *e == empty)
        {
            return;
        }
        let key = (doc.path().map(Path::to_path_buf), assoc_hash, empty);
        let first = doc
            .line_range(0)
            .map(|r| doc.bytes(r.start..r.end.min(r.start + 4096)).into_owned())
            .unwrap_or_default();
        if doc.line_count().known <= 1 && doc.byte_len() == 0 && doc.path().is_none() {
            // Untitled and empty: detect again once it has content.
            self.detected = PLAIN;
            return;
        }
        self.detected = detect(doc.path(), &first, assoc);
        self.delim = other::sniff_delimiter(&first);
        self.detected_for = Some(key);
    }

    pub fn cx(&self) -> LexCtx {
        LexCtx {
            lang: self.language(),
            delim: self.delim,
        }
    }

    /// Drops everything derived from the text before the first change.
    fn sync_version(&mut self, doc: &Document) {
        let lang = self.language();
        if lang != self.lang_of_cache {
            self.checkpoints.clear();
            self.key.clear();
            self.lang_of_cache = lang;
            self.version = doc.version();
            return;
        }
        let v = doc.version();
        if v == self.version {
            return;
        }
        if let Some(from) = doc.changed_since(self.version) {
            // A checkpoint holds the state after the bytes before it.
            let keep = self
                .checkpoints
                .iter()
                .position(|(_, c)| c.off > from)
                .unwrap_or(self.checkpoints.len());
            if let Some((&line, _)) = self.checkpoints.iter().nth(keep) {
                self.checkpoints.split_off(&line);
            }
        }
        self.key.clear();
        self.version = v;
    }

    /// Lexes what is needed to colour the visible `segments` (`(line,
    /// segment start offset)`, in display order). Cheap when nothing
    /// changed since the last call.
    pub fn prepare(&mut self, doc: &Document, segments: &[(u64, u64)]) {
        self.last_work_lines = 0;
        self.last_work_bytes = 0;
        self.sync_version(doc);
        if self.language() == PLAIN {
            self.lines.clear();
            self.long.clear();
            self.key.clear();
            return;
        }
        if self.key.as_slice() == segments {
            return;
        }
        self.key = segments.to_vec();
        self.lines.clear();
        self.long.clear();
        let cx = self.cx();
        let mut wanted: Vec<u64> = segments.iter().map(|s| s.0).collect();
        wanted.sort_unstable();
        wanted.dedup();
        // Very long lines: each visible segment on its own.
        let mut normal = Vec::with_capacity(wanted.len());
        for &line in &wanted {
            let Some(r) = doc.line_range(line) else {
                continue;
            };
            if r.end - r.start <= LONG_LINE {
                normal.push(line);
                continue;
            }
            for &(_, seg_start) in segments.iter().filter(|s| s.0 == line) {
                let seg_end = crate::text::seg_boundary(
                    doc,
                    &r,
                    crate::text::seg_of_offset(doc, &r, seg_start) + 1,
                );
                let bytes = doc.bytes(seg_start..seg_end.max(seg_start));
                let mut st = LexState::default();
                self.scratch.clear();
                lex_line(cx, &bytes, &mut st, &mut self.scratch);
                self.last_work_bytes += bytes.len() as u64;
                let spans = self
                    .scratch
                    .iter()
                    .map(|t| Span {
                        start: seg_start + t.start as u64,
                        end: seg_start + t.end as u64,
                        kind: t.kind,
                    })
                    .collect();
                self.long.push((seg_start, spans));
            }
        }
        // Normal lines: lex forward from the best start for each run.
        let mut k = 0;
        while k < normal.len() {
            let first = normal[k];
            let (mut line, mut st) = self.start_for(doc, first);
            while k < normal.len() {
                let target = normal[k];
                if target > line + MAX_CATCHUP_LINES
                    || catchup_bytes(doc, line, target) > MAX_CATCHUP_BYTES
                {
                    // A far gap (hidden lines, or long lines between):
                    // start again from a bounded checkpoint / resync point.
                    break;
                }
                // Lex up to and including `target`.
                while line <= target {
                    let Some(r) = doc.line_range(line) else {
                        k = normal.len();
                        break;
                    };
                    if line % CHECKPOINT_LINES == 0 && line > 0 {
                        self.add_checkpoint(line, r.start, st);
                    }
                    let keep = line == target;
                    if r.end - r.start > LONG_LINE {
                        st = LexState::default();
                    } else {
                        let bytes = doc.bytes(r.clone());
                        self.scratch.clear();
                        lex_line(cx, &bytes, &mut st, &mut self.scratch);
                        self.last_work_lines += 1;
                        self.last_work_bytes += bytes.len() as u64;
                        if keep {
                            let spans = self
                                .scratch
                                .iter()
                                .map(|t| Span {
                                    start: r.start + t.start as u64,
                                    end: r.start + t.end as u64,
                                    kind: t.kind,
                                })
                                .collect();
                            self.lines.push(LineSpans {
                                line,
                                range: r.clone(),
                                spans,
                            });
                        }
                    }
                    line += 1;
                }
                k += 1;
            }
        }
    }

    fn add_checkpoint(&mut self, line: u64, off: u64, st: LexState) {
        if self.checkpoints.len() >= crate::panel_settings::highlight_checkpoints() {
            // Keep memory bounded: forget the older half (by position).
            let mid = *self
                .checkpoints
                .keys()
                .nth(crate::panel_settings::highlight_checkpoints() / 2)
                .unwrap_or(&0);
            if line >= mid {
                self.checkpoints = self.checkpoints.split_off(&mid);
            } else {
                self.checkpoints.split_off(&mid);
            }
        }
        self.checkpoints.insert(line, Checkpoint { off, st });
    }

    /// Where to start lexing to reach `target`: a near checkpoint, the file
    /// start, or a resync point a few lines above.
    fn start_for(&mut self, doc: &Document, target: u64) -> (u64, LexState) {
        let target_off = doc.offset_of_line(target).unwrap_or(0);
        if let Some((&l, c)) = self.checkpoints.range(..=target).next_back() {
            if target - l <= MAX_CATCHUP_LINES
                && target_off - c.off.min(target_off) <= MAX_CATCHUP_BYTES
            {
                return (l, c.st);
            }
        }
        if target <= MAX_CATCHUP_LINES && target_off <= MAX_CATCHUP_BYTES {
            return (0, LexState::default());
        }
        // A resync point: SYNC_LINES above, fewer when those lines hold
        // more than MAX_CATCHUP_BYTES (the closest line within the budget).
        let (mut lo, mut hi) = (target.saturating_sub(SYNC_LINES), target);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if catchup_bytes(doc, mid, target) > MAX_CATCHUP_BYTES {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let start = lo;
        if let Some(off) = doc.offset_of_line(start) {
            // A resync point: remembered so scrolling nearby is cheap.
            self.add_checkpoint(start, off, LexState::default());
        }
        (start, LexState::default())
    }

    /// Tokens of the visible segment starting at `seg_start` of `line`
    /// (absolute offsets, sorted), as prepared by [`prepare`](Self::prepare).
    pub fn spans(&self, line: u64, seg_start: u64) -> &[Span] {
        if let Some((_, s)) = self.long.iter().find(|(o, _)| *o == seg_start) {
            return s;
        }
        match self.lines.binary_search_by_key(&line, |l| l.line) {
            Ok(i) => &self.lines[i].spans,
            Err(_) => &[],
        }
    }

    /// Kind of the token at `off` if its line is visible (bracket matching
    /// skips brackets in strings and comments). `None` right away outside
    /// the prepared lines; the line is found by binary search.
    pub fn kind_at(&self, off: u64) -> Option<Kind> {
        let find = |spans: &[Span]| {
            let i = spans.partition_point(|s| s.end <= off);
            spans.get(i).filter(|s| s.start <= off).map(|s| s.kind)
        };
        for (_, s) in &self.long {
            if let Some(k) = find(s) {
                return Some(k);
            }
        }
        let (first, last) = (self.lines.first()?, self.lines.last()?);
        if off < first.range.start || off >= last.range.end {
            return None;
        }
        let i = self.lines.partition_point(|l| l.range.end <= off);
        let l = self.lines.get(i).filter(|l| l.range.start <= off)?;
        find(&l.spans)
    }

    /// Number of checkpoints held (tests).
    #[cfg(test)]
    pub fn checkpoint_count(&self) -> usize {
        self.checkpoints.len()
    }

    /// Whether the visible text at `off` is code (not a string or comment).
    pub fn is_code(&self, off: u64) -> bool {
        !matches!(
            self.kind_at(off),
            Some(Kind::String | Kind::Comment | Kind::Escape | Kind::Code)
        )
    }
}

/// Bytes between the start of line `from` and the start of line `to`
/// (0 when unknown).
fn catchup_bytes(doc: &Document, from: u64, to: u64) -> u64 {
    match (doc.offset_of_line(from), doc.offset_of_line(to)) {
        (Some(a), Some(b)) => b.saturating_sub(a),
        _ => 0,
    }
}

/// Tokens of every line of `text` lexed as `lang` (tests).
#[cfg(test)]
pub fn lex_text(lang: &str, text: &str) -> Vec<Vec<(String, Kind)>> {
    let cx = LexCtx {
        lang: language_index(lang).unwrap(),
        delim: other::sniff_delimiter(text.lines().next().unwrap_or("").as_bytes()),
    };
    let mut st = LexState::default();
    text.split('\n')
        .map(|l| {
            let mut out = Vec::new();
            lex_line(cx, l.as_bytes(), &mut st, &mut out);
            out.iter()
                .map(|t| (l[t.start as usize..t.end as usize].to_string(), t.kind))
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests;
