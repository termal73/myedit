//! Display options of the text view (syntax highlighting, line numbers,
//! ruler, guides, marks, wrap modes, tab width, font) and the per-editor
//! decorations computed for the visible rows only: matching brackets and
//! occurrences of the word under the caret.
//!
//! Settings live in `settings.json` under `"display"`; the editor gets them
//! each frame as a [`ViewOptions`] resolved for the active document.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use eframe::egui::{self, Context, Id};
use myedit_core::Document;
use serde::{Deserialize, Deserializer, Serialize};

use crate::changes::ChangeMarks;
use crate::highlight::{Highlighter, Kind, Span, LANGUAGES};
use crate::tags::TagPair;
use crate::text;
use crate::theme_colors::{Elem, ThemeColors};

/// Column guides offered by default.
pub const DEFAULT_GUIDES: [u32; 2] = [80, 120];
/// Bytes scanned from a bracket to find its pair (both directions).
pub const MAX_BRACKET_SCAN: u64 = 1 << 20;
/// Occurrences of the word under the caret highlighted at most.
pub const MAX_WORD_HITS: usize = 2000;
/// Longest word (bytes) whose occurrences are highlighted.
pub const MAX_WORD_LEN: u64 = 256;

fn lenient<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(T::deserialize(v).unwrap_or_default())
}

fn lenient_true<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(bool::deserialize(v).unwrap_or(true))
}

/// `wrap_column`: a value that is not a number keeps the default (80).
fn lenient_wrap_column<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(u32::deserialize(v).unwrap_or(DEFAULT_WRAP_COLUMN))
}

/// `tab_width`: a value that is not a number keeps the default.
fn lenient_tab_width<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(u32::deserialize(v).unwrap_or(text::TAB_WIDTH))
}

/// Default "ajustar a la columna".
const DEFAULT_WRAP_COLUMN: u32 = 80;

/// What "Mostrar espacios en blanco" shows (each mark can be turned off).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Marks {
    pub spaces: bool,
    pub tabs: bool,
    /// Line ends, with distinct marks for CR+LF, LF and CR.
    pub eol: bool,
    pub eof: bool,
    /// Control characters get a box around their `^X`.
    pub control: bool,
    /// No-break and ideographic (wide) spaces.
    pub wide: bool,
}

impl Default for Marks {
    fn default() -> Self {
        Marks {
            spaces: true,
            tabs: true,
            eol: true,
            eof: true,
            control: true,
            wide: true,
        }
    }
}

impl Marks {
    pub const NONE: Marks = Marks {
        spaces: false,
        tabs: false,
        eol: false,
        eof: false,
        control: false,
        wide: false,
    };
}

/// Where word wrap breaks lines (when "Ajuste de línea" is on).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WrapMode {
    /// At the window width.
    #[default]
    Window,
    /// At a fixed number of columns.
    Column,
    /// At the printable width of a page ("Página…").
    Page,
}

/// Paper sizes for "ajustar a la página".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Paper {
    #[default]
    A4,
    A3,
    A5,
    Letter,
    Legal,
}

impl Paper {
    pub const ALL: [Paper; 5] = [Paper::A4, Paper::A3, Paper::A5, Paper::Letter, Paper::Legal];

    /// Width and height in millimetres (portrait).
    pub fn size_mm(self) -> (f32, f32) {
        match self {
            Paper::A4 => (210.0, 297.0),
            Paper::A3 => (297.0, 420.0),
            Paper::A5 => (148.0, 210.0),
            Paper::Letter => (215.9, 279.4),
            Paper::Legal => (215.9, 355.6),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Paper::A4 => "A4",
            Paper::A3 => "A3",
            Paper::A5 => "A5",
            Paper::Letter => "Carta",
            Paper::Legal => "Legal",
        }
    }
}

/// Page used by "ajustar a la página": the line width is the printable
/// width (paper minus margins) in characters of the print font.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PageSetup {
    pub paper: Paper,
    pub landscape: bool,
    /// Left and right margins, millimetres each.
    pub margin_mm: f32,
    /// Size of the (monospace) print font in points.
    pub font_pt: f32,
}

impl Default for PageSetup {
    fn default() -> Self {
        PageSetup {
            paper: Paper::A4,
            landscape: false,
            margin_mm: 20.0,
            font_pt: 10.0,
        }
    }
}

impl PageSetup {
    /// Characters per printed line (a monospace glyph is ~0.6 em wide).
    pub fn columns(&self) -> u32 {
        let (w, h) = self.paper.size_mm();
        let width = if self.landscape { h } else { w };
        let usable_mm = (width - 2.0 * self.margin_mm.clamp(0.0, 80.0)).max(10.0);
        let usable_pt = usable_mm / 25.4 * 72.0;
        let char_pt = 0.6 * self.font_pt.clamp(4.0, 72.0);
        ((usable_pt / char_pt).floor() as u32).clamp(10, 1000)
    }
}

/// Indentation of one language (overrides its default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LangIndent {
    pub tab_width: Option<u32>,
    pub insert_spaces: Option<bool>,
}

/// Rendering options (Ver › Fuente y representación).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct RenderSettings {
    /// Glyph outlines fitted to the pixel grid (sharper text).
    pub hinting: bool,
    /// Glyphs placed at fractions of a pixel (more even spacing, softer).
    pub subpixel: bool,
    /// Smoothed (anti-aliased) edges of lines and shapes.
    pub antialias: bool,
}

impl Default for RenderSettings {
    fn default() -> Self {
        RenderSettings {
            hinting: true,
            subpixel: true,
            antialias: true,
        }
    }
}

/// Applies the rendering options once (and again when they change).
pub fn sync_render(ctx: &Context, r: RenderSettings) {
    let id = Id::unique("myedit-applied-render");
    if ctx.data(|d| d.get_temp::<RenderSettings>(id)) == Some(r) {
        return;
    }
    ctx.data_mut(|d| d.insert_temp(id, r));
    ctx.all_styles_mut(|s| {
        s.visuals.text_options.font_hinting = r.hinting;
        s.visuals.text_options.subpixel_binning = r.subpixel;
    });
    ctx.options_mut(|o| o.tessellation_options.feathering = r.antialias);
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplaySettings {
    #[serde(deserialize_with = "lenient_true")]
    pub syntax: bool,
    #[serde(deserialize_with = "lenient_true")]
    pub line_numbers: bool,
    #[serde(deserialize_with = "lenient")]
    pub relative_numbers: bool,
    #[serde(deserialize_with = "lenient")]
    pub ruler: bool,
    #[serde(deserialize_with = "lenient_true")]
    pub current_line: bool,
    #[serde(deserialize_with = "lenient_true")]
    pub indent_guides: bool,
    #[serde(deserialize_with = "lenient")]
    pub column_guides_on: bool,
    #[serde(deserialize_with = "lenient")]
    pub column_guides: Vec<u32>,
    #[serde(deserialize_with = "lenient_true")]
    pub highlight_word: bool,
    #[serde(deserialize_with = "lenient_true")]
    pub bracket_match: bool,
    #[serde(deserialize_with = "lenient")]
    pub marks: Marks,
    #[serde(deserialize_with = "lenient")]
    pub wrap_mode: WrapMode,
    #[serde(deserialize_with = "lenient_wrap_column")]
    pub wrap_column: u32,
    #[serde(deserialize_with = "lenient")]
    pub wrap_indent: bool,
    /// Tab width and "insert spaces" of languages without their own.
    #[serde(deserialize_with = "lenient_tab_width")]
    pub tab_width: u32,
    #[serde(deserialize_with = "lenient")]
    pub insert_spaces: bool,
    /// Per language id (`"python"`), set from Ver › Tabulación y sangría.
    #[serde(deserialize_with = "lenient")]
    pub languages: BTreeMap<String, LangIndent>,
    /// Extra extension associations: `"txt": "markdown"`.
    #[serde(deserialize_with = "lenient")]
    pub extensions: BTreeMap<String, String>,
    /// Font file for the text (`None`: the built-in monospace font).
    #[serde(deserialize_with = "lenient")]
    pub font: Option<PathBuf>,
    /// Font for the scripts the text font lacks (CJK, Arabic, Hebrew,
    /// Devanagari...): EmEditor's per-script fonts, as a fallback.
    #[serde(deserialize_with = "lenient")]
    pub fallback_font: Option<PathBuf>,
    /// How text and shapes are drawn.
    #[serde(deserialize_with = "lenient")]
    pub render: RenderSettings,
    /// Bars in the gutter on lines changed since opening / saving.
    #[serde(deserialize_with = "lenient_true")]
    pub change_marks: bool,
    /// "Colores del tema": `"dark.keyword": "#C792EA"` (theme_colors.rs).
    #[serde(deserialize_with = "lenient")]
    pub colors: BTreeMap<String, String>,
    /// Page for "ajustar a la página".
    #[serde(deserialize_with = "lenient")]
    pub page: PageSetup,
    /// Keys this version does not know (written by a newer one): kept and
    /// written back on save.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        DisplaySettings {
            syntax: true,
            line_numbers: true,
            relative_numbers: false,
            ruler: false,
            current_line: true,
            indent_guides: true,
            column_guides_on: false,
            column_guides: DEFAULT_GUIDES.to_vec(),
            highlight_word: true,
            bracket_match: true,
            marks: Marks::default(),
            wrap_mode: WrapMode::Window,
            wrap_column: DEFAULT_WRAP_COLUMN,
            wrap_indent: false,
            tab_width: text::TAB_WIDTH,
            insert_spaces: false,
            languages: BTreeMap::new(),
            extensions: BTreeMap::new(),
            font: None,
            fallback_font: None,
            render: RenderSettings::default(),
            change_marks: true,
            colors: BTreeMap::new(),
            page: PageSetup::default(),
            extra: serde_json::Map::new(),
        }
    }
}

impl DisplaySettings {
    /// Tab width and "insert spaces" for language `lang`: the user's
    /// choice for it, else the language's default, else the global one.
    pub fn indent_for(&self, lang: usize) -> (u32, bool) {
        let l = &LANGUAGES[lang.min(LANGUAGES.len() - 1)];
        let over = self.languages.get(l.id).copied().unwrap_or_default();
        let (dw, ds) = l.indent.unwrap_or((self.tab_width, self.insert_spaces));
        (
            over.tab_width.unwrap_or(dw).clamp(1, 16),
            over.insert_spaces.unwrap_or(ds),
        )
    }

    pub fn set_tab_width_for(&mut self, lang: usize, w: u32) {
        let id = LANGUAGES[lang].id.to_string();
        self.languages.entry(id).or_default().tab_width = Some(w);
    }

    pub fn set_insert_spaces_for(&mut self, lang: usize, on: bool) {
        let id = LANGUAGES[lang].id.to_string();
        self.languages.entry(id).or_default().insert_spaces = Some(on);
    }

    /// Identifies the extension associations (re-detection when changed).
    pub fn assoc_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.extensions.hash(&mut h);
        h.finish()
    }

    /// Valid wrap column (10-1000).
    pub fn wrap_col(&self) -> u32 {
        self.wrap_column.clamp(10, 1000)
    }
}

/// Parses "80, 120" into sorted, deduplicated columns (1-1000).
pub fn parse_columns(s: &str) -> Result<Vec<u32>, String> {
    let mut v = Vec::new();
    for part in s.split([',', ';', ' ']).filter(|p| !p.trim().is_empty()) {
        let n: u32 = part
            .trim()
            .parse()
            .map_err(|_| format!("«{}» no es un número de columna", part.trim()))?;
        if !(1..=1000).contains(&n) {
            return Err(format!("La columna {n} está fuera del rango 1-1000"));
        }
        v.push(n);
    }
    v.sort_unstable();
    v.dedup();
    if v.len() > 16 {
        return Err("Como máximo 16 guías".into());
    }
    Ok(v)
}

/// Options of the text view for one frame, resolved for the active tab.
#[derive(Clone, Debug)]
pub struct ViewOptions<'a> {
    pub syntax: bool,
    pub line_numbers: bool,
    pub relative_numbers: bool,
    pub ruler: bool,
    pub current_line: bool,
    pub indent_guides: bool,
    pub column_guides: &'a [u32],
    pub highlight_word: bool,
    pub bracket_match: bool,
    /// Marks to draw (all off when "Mostrar espacios en blanco" is off).
    pub marks: Marks,
    /// Wrap at this many columns instead of the window width.
    pub wrap_column: Option<u32>,
    pub wrap_indent: bool,
    pub tab_width: u32,
    pub insert_spaces: bool,
    pub extensions: &'a BTreeMap<String, String>,
    pub assoc_hash: u64,
    pub change_marks: bool,
    /// Element colours (user's or built-in).
    pub colors: ThemeColors,
}

impl<'a> ViewOptions<'a> {
    pub fn new(s: &'a DisplaySettings, show_whitespace: bool, lang: usize) -> ViewOptions<'a> {
        let (tab_width, insert_spaces) = s.indent_for(lang);
        ViewOptions {
            syntax: s.syntax,
            line_numbers: s.line_numbers,
            relative_numbers: s.relative_numbers,
            ruler: s.ruler,
            current_line: s.current_line,
            indent_guides: s.indent_guides,
            column_guides: if s.column_guides_on {
                &s.column_guides
            } else {
                &[]
            },
            highlight_word: s.highlight_word,
            bracket_match: s.bracket_match,
            marks: if show_whitespace {
                s.marks
            } else {
                Marks::NONE
            },
            wrap_column: match s.wrap_mode {
                WrapMode::Window => None,
                WrapMode::Column => Some(s.wrap_col()),
                WrapMode::Page => Some(s.page.columns()),
            },
            wrap_indent: s.wrap_indent,
            tab_width,
            insert_spaces,
            extensions: &s.extensions,
            assoc_hash: s.assoc_hash(),
            change_marks: s.change_marks,
            colors: ThemeColors::new(&s.colors),
        }
    }
}

// ----------------------------------------------------------------------
// Per-editor decorations
// ----------------------------------------------------------------------

/// A visible display segment: `(line, segment byte range)`.
pub type VisSeg = (u64, Range<u64>);

/// Display state of one editor: highlighter and caches of the
/// decorations of the visible rows.
#[derive(Default)]
pub struct EditorDisplay {
    pub hl: Highlighter,
    /// Matching brackets around the caret.
    pub brackets: Option<(u64, u64)>,
    bracket_key: Option<(u64, u64)>,
    /// Occurrences of the word under the caret in the visible segments.
    pub words: Vec<Range<u64>>,
    words_key: Option<(u64, u64, u64, u64)>,
    /// Tab width / insert spaces in effect (Tab key).
    pub tab_width: u32,
    pub insert_spaces: bool,
    /// XML/HTML tag pair around the caret.
    pub tags: Option<TagPair>,
    tag_key: Option<(u64, u64)>,
    /// Lines changed since opening / saving.
    pub changes: ChangeMarks,
}

impl EditorDisplay {
    /// Updates the highlighting and decorations for the visible segments.
    /// `caret` is the single caret (`None` with a selection or several).
    pub fn prepare(
        &mut self,
        doc: &Document,
        segs: &[VisSeg],
        caret: Option<u64>,
        o: &ViewOptions,
    ) {
        self.tab_width = o.tab_width;
        self.insert_spaces = o.insert_spaces;
        self.hl.detect_for(doc, o.extensions, o.assoc_hash);
        let keys: Vec<(u64, u64)> = segs.iter().map(|(l, r)| (*l, r.start)).collect();
        if o.syntax {
            self.hl.prepare(doc, &keys);
        } else {
            self.hl.prepare(doc, &[]);
        }
        let v = doc.version();
        self.changes.update(doc);
        // Tags (XML/HTML).
        let markup = matches!(
            LANGUAGES[self.hl.language()].lexer,
            crate::highlight::Lexer::Markup
        );
        match caret.filter(|_| o.bracket_match && markup) {
            Some(c) => {
                if self.tag_key != Some((v, c)) {
                    self.tag_key = Some((v, c));
                    let html = LANGUAGES[self.hl.language()].id == "html";
                    self.tags = crate::tags::match_tag(doc, c, html);
                }
            }
            None => {
                self.tags = None;
                self.tag_key = None;
            }
        }
        // Brackets.
        match caret.filter(|_| o.bracket_match) {
            Some(c) => {
                if self.bracket_key != Some((v, c)) {
                    self.bracket_key = Some((v, c));
                    let hl = &self.hl;
                    self.brackets = match_bracket(doc, c, &|off| !o.syntax || hl.is_code(off));
                }
            }
            None => {
                self.brackets = None;
                self.bracket_key = None;
            }
        }
        // Word occurrences.
        let span = (
            segs.first().map_or(0, |s| s.1.start),
            segs.last().map_or(0, |s| s.1.end),
        );
        match caret.filter(|_| o.highlight_word) {
            Some(c) => {
                // Recomputed only when the caret, the text or the view moved.
                let key = (v, c, span.0, span.1);
                if self.words_key != Some(key) {
                    self.words_key = Some(key);
                    self.words.clear();
                    if let Some(w) = word_under(doc, c) {
                        let word = doc.bytes(w).into_owned();
                        self.words = find_occurrences(doc, &word, segs, MAX_WORD_HITS);
                        // A word that only appears once is not worth marking.
                        if self.words.len() < 2 {
                            self.words.clear();
                        }
                    }
                }
            }
            None => {
                self.words.clear();
                self.words_key = None;
            }
        }
    }

    /// Cursor over the tokens of a visible segment.
    pub fn spans(&self, line: u64, seg_start: u64) -> SpanCursor<'_> {
        SpanCursor {
            spans: self.hl.spans(line, seg_start),
            i: 0,
        }
    }
}

/// Walks the tokens of a segment in increasing offsets.
pub struct SpanCursor<'a> {
    spans: &'a [Span],
    i: usize,
}

impl SpanCursor<'_> {
    /// Kind of the token covering `off` (offsets must not decrease between
    /// calls, except to restart at a row start: then call `seek`).
    pub fn kind_at(&mut self, off: u64) -> Option<Kind> {
        while self.i < self.spans.len() && self.spans[self.i].end <= off {
            self.i += 1;
        }
        self.spans
            .get(self.i)
            .filter(|s| s.start <= off)
            .map(|s| s.kind)
    }

    pub fn seek(&mut self, off: u64) {
        self.i = self.spans.partition_point(|s| s.end <= off);
    }
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// The word (letters, digits, `_`) at or just before `off`.
pub fn word_under(doc: &Document, off: u64) -> Option<Range<u64>> {
    let w = text::word_at(doc, off);
    if w.is_empty() || w.end - w.start > MAX_WORD_LEN {
        return None;
    }
    let b = doc.bytes(w.clone());
    b.iter().all(|&c| is_word_byte(c)).then_some(w)
}

/// Whole-word occurrences of `word` in the segments (at most `cap`).
pub fn find_occurrences(
    doc: &Document,
    word: &[u8],
    segs: &[VisSeg],
    cap: usize,
) -> Vec<Range<u64>> {
    let mut out: Vec<Range<u64>> = Vec::new();
    if word.is_empty() {
        return out;
    }
    let mut seen_until = 0u64;
    for (_, r) in segs {
        if r.end <= seen_until {
            continue;
        }
        let start = r.start.max(seen_until);
        // A little context on both sides for the word boundary checks.
        let a = start.saturating_sub(4);
        let b = (r.end + 4).min(doc.byte_len());
        let bytes = doc.bytes(a..b);
        let mut i = (start - a) as usize;
        let end = (r.end - a) as usize;
        while i + word.len() <= bytes.len() && i < end {
            match bytes[i..].windows(word.len()).position(|w| w == word) {
                Some(p) if i + p < end => {
                    let s = i + p;
                    let e = s + word.len();
                    let before = s == 0 || !is_word_byte(bytes[s - 1]) || a + s as u64 == 0;
                    let after = e >= bytes.len() || !is_word_byte(bytes[e]);
                    if before && after {
                        out.push(a + s as u64..a + e as u64);
                        if out.len() >= cap {
                            return out;
                        }
                    }
                    i = s + 1;
                }
                _ => break,
            }
        }
        seen_until = r.end;
    }
    out
}

/// The bracket pair touching `caret` (the bracket after it, else the one
/// before it), searching at most [`MAX_BRACKET_SCAN`] bytes. Brackets for
/// which `is_code` is false (in strings, comments) are skipped when the
/// starting bracket is code.
pub fn match_bracket(
    doc: &Document,
    caret: u64,
    is_code: &dyn Fn(u64) -> bool,
) -> Option<(u64, u64)> {
    let len = doc.byte_len();
    let at = |off: u64| -> Option<u8> {
        (off < len)
            .then(|| doc.bytes(off..off + 1).first().copied())
            .flatten()
    };
    let cands = [Some(caret), caret.checked_sub(1)];
    for off in cands.into_iter().flatten() {
        let Some(c) = at(off) else { continue };
        let (open, close, fwd) = match c {
            b'(' => (b'(', b')', true),
            b'[' => (b'[', b']', true),
            b'{' => (b'{', b'}', true),
            b')' => (b'(', b')', false),
            b']' => (b'[', b']', false),
            b'}' => (b'{', b'}', false),
            _ => continue,
        };
        let code = is_code(off);
        let skip = |o: u64| code && !is_code(o);
        const CHUNK: u64 = 64 << 10;
        let mut depth = 0i64;
        if fwd {
            let mut pos = off;
            let limit = (off + MAX_BRACKET_SCAN).min(len);
            while pos < limit {
                let end = (pos + CHUNK).min(limit);
                let b = doc.bytes(pos..end);
                for (i, &x) in b.iter().enumerate() {
                    let o = pos + i as u64;
                    if x == open && !skip(o) {
                        depth += 1;
                    } else if x == close && !skip(o) {
                        depth -= 1;
                        if depth == 0 {
                            return Some((off, o));
                        }
                    }
                }
                pos = end;
            }
        } else {
            let mut end = off + 1;
            let limit = off.saturating_sub(MAX_BRACKET_SCAN);
            while end > limit {
                let start = end.saturating_sub(CHUNK).max(limit);
                let b = doc.bytes(start..end);
                for (i, &x) in b.iter().enumerate().rev() {
                    let o = start + i as u64;
                    if x == close && !skip(o) {
                        depth += 1;
                    } else if x == open && !skip(o) {
                        depth -= 1;
                        if depth == 0 {
                            return Some((o, off));
                        }
                    }
                }
                end = start;
            }
        }
        return None;
    }
    None
}

/// Leading indentation (in columns) of a laid-out segment; `None` for a
/// blank one.
pub fn leading_columns(lay: &text::SegLayout) -> Option<u32> {
    for c in &lay.cells {
        if !(c.kind == text::CellKind::Tab || c.ch == ' ') {
            return Some(c.x);
        }
    }
    None
}

/// Mark for the line terminator at `off` (`None` at the end of the file).
pub fn eol_mark(doc: &Document, off: u64) -> Option<&'static str> {
    let len = doc.byte_len();
    if off >= len {
        return None;
    }
    let b = doc.bytes(off..(off + 2).min(len));
    Some(match (b.first(), b.get(1)) {
        (Some(b'\r'), Some(b'\n')) => "↵",
        (Some(b'\r'), _) => "←",
        _ => "↓",
    })
}

// ----------------------------------------------------------------------
// Painting helpers
// ----------------------------------------------------------------------

/// Colours of the decorations for the current theme.
pub struct Decor {
    pub guide: egui::Color32,
    pub indent: egui::Color32,
    pub word: egui::Color32,
    pub bracket: egui::Color32,
    pub bracket_fill: egui::Color32,
    pub control: egui::Color32,
    pub background: egui::Color32,
    pub text: egui::Color32,
    pub current_line: egui::Color32,
    pub line_numbers: egui::Color32,
    pub selection: egui::Color32,
    pub changed_unsaved: egui::Color32,
    pub changed_saved: egui::Color32,
}

impl Decor {
    pub fn new(v: &egui::Visuals, c: &ThemeColors) -> Decor {
        let control = if v.dark_mode {
            egui::Color32::from_rgba_unmultiplied(230, 150, 60, 50)
        } else {
            egui::Color32::from_rgba_unmultiplied(230, 140, 30, 60)
        };
        Decor {
            guide: c.get(Elem::ColumnGuide, v),
            indent: c.get(Elem::IndentGuide, v),
            word: c.get(Elem::WordHighlight, v),
            bracket: if v.dark_mode {
                egui::Color32::from_rgb(150, 150, 150)
            } else {
                egui::Color32::from_rgb(120, 120, 120)
            },
            bracket_fill: c.get(Elem::Bracket, v),
            control,
            background: c.get(Elem::Background, v),
            text: c.get(Elem::Text, v),
            current_line: c.get(Elem::CurrentLine, v),
            line_numbers: c.get(Elem::LineNumbers, v),
            selection: c.get(Elem::Selection, v),
            changed_unsaved: c.get(Elem::ChangedUnsaved, v),
            changed_saved: c.get(Elem::ChangedSaved, v),
        }
    }
}

/// The column ruler above the text: ticks every column, longer every 5,
/// numbers every 10, and a marker at the caret column. `x0` is the x of
/// column 0 (scrolled), `left` where the text area starts.
pub fn paint_ruler(
    ui: &egui::Ui,
    rect: egui::Rect,
    x0: f32,
    left: f32,
    char_w: f32,
    font_size: f32,
    caret_x: Option<f32>,
) {
    use egui::{pos2, Align2, FontId, Stroke};
    let vis = ui.visuals();
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 0.0, vis.panel_fill);
    let line = vis.widgets.noninteractive.bg_stroke.color;
    let dim = vis.weak_text_color();
    p.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, line));
    let font = FontId::monospace((font_size * 0.7).max(6.0));
    let first = ((left - x0) / char_w).floor().max(0.0) as u32;
    let last = ((rect.right() - x0) / char_w).ceil().max(0.0) as u32;
    for c in first..=last {
        let x = (x0 + c as f32 * char_w).round() + 0.5;
        if x < left {
            continue;
        }
        let h = if c % 10 == 0 {
            rect.height() * 0.45
        } else if c % 5 == 0 {
            rect.height() * 0.3
        } else {
            rect.height() * 0.15
        };
        p.vline(x, rect.bottom() - h..=rect.bottom(), Stroke::new(1.0, dim));
        if c % 10 == 0 && c > 0 {
            p.text(
                pos2(x + 2.0, rect.top()),
                Align2::LEFT_TOP,
                c.to_string(),
                font.clone(),
                dim,
            );
        }
    }
    if let Some(x) = caret_x.filter(|x| *x >= left) {
        let c = vis.text_cursor.stroke.color;
        p.vline(x.round() + 0.5, rect.y_range(), Stroke::new(2.0, c));
    }
}

// ----------------------------------------------------------------------
// Fonts
// ----------------------------------------------------------------------

/// Monospace fonts looked for in the system font folders: display name and
/// file names.
const KNOWN_FONTS: &[(&str, &[&str])] = &[
    (
        "Cascadia Mono",
        &["CascadiaMono.ttf", "CascadiaMono-Regular.ttf"],
    ),
    (
        "Cascadia Code",
        &["CascadiaCode.ttf", "CascadiaCode-Regular.ttf"],
    ),
    ("Consolas", &["consola.ttf"]),
    (
        "Courier New",
        &["cour.ttf", "Courier New.ttf", "Courier_New.ttf"],
    ),
    ("Lucida Console", &["lucon.ttf"]),
    ("JetBrains Mono", &["JetBrainsMono-Regular.ttf"]),
    ("Fira Code", &["FiraCode-Regular.ttf"]),
    ("Fira Mono", &["FiraMono-Regular.ttf"]),
    (
        "Source Code Pro",
        &["SourceCodePro-Regular.ttf", "SourceCodePro-Regular.otf"],
    ),
    ("DejaVu Sans Mono", &["DejaVuSansMono.ttf"]),
    ("Liberation Mono", &["LiberationMono-Regular.ttf"]),
    (
        "Ubuntu Mono",
        &["UbuntuMono-R.ttf", "UbuntuMono-Regular.ttf"],
    ),
    ("Noto Sans Mono", &["NotoSansMono-Regular.ttf"]),
    ("Hack", &["Hack-Regular.ttf"]),
    (
        "Inconsolata",
        &["Inconsolata-Regular.ttf", "Inconsolata.otf"],
    ),
    ("Roboto Mono", &["RobotoMono-Regular.ttf"]),
    ("IBM Plex Mono", &["IBMPlexMono-Regular.ttf"]),
];

fn font_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if cfg!(windows) {
        let win =
            std::env::var_os("WINDIR").map_or_else(|| PathBuf::from("C:\\Windows"), PathBuf::from);
        v.push(win.join("Fonts"));
        if let Some(l) = std::env::var_os("LOCALAPPDATA") {
            v.push(PathBuf::from(l).join("Microsoft\\Windows\\Fonts"));
        }
    } else {
        v.push(PathBuf::from("/usr/share/fonts"));
        v.push(PathBuf::from("/usr/local/share/fonts"));
        if let Some(h) = std::env::var_os("HOME") {
            v.push(PathBuf::from(&h).join(".local/share/fonts"));
            v.push(PathBuf::from(h).join(".fonts"));
        }
    }
    v
}

/// Finds `name` under `dir` (a few levels deep, as on Linux).
fn find_file(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    let p = dir.join(name);
    if p.is_file() {
        return Some(p);
    }
    if depth == 0 {
        return None;
    }
    let rd = std::fs::read_dir(dir).ok()?;
    for e in rd.flatten().take(2000) {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            if let Some(f) = find_file(&e.path(), name, depth - 1) {
                return Some(f);
            }
        }
    }
    None
}

/// Installed monospace fonts among the well-known ones.
pub fn font_candidates() -> Vec<(String, PathBuf)> {
    let dirs = font_dirs();
    let depth = if cfg!(windows) { 0 } else { 3 };
    let mut out = Vec::new();
    for (name, files) in KNOWN_FONTS {
        'f: for f in *files {
            for d in &dirs {
                if let Some(p) = find_file(d, f, depth) {
                    out.push((name.to_string(), p));
                    break 'f;
                }
            }
        }
    }
    out
}

/// Display name of a font file (known name or file stem).
pub fn font_name(p: &Path) -> String {
    let file = p
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    KNOWN_FONTS
        .iter()
        .find(|(_, files)| files.iter().any(|f| f.eq_ignore_ascii_case(&file)))
        .map_or_else(
            || {
                p.file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            },
            |(n, _)| n.to_string(),
        )
}

const FONT_KEY: &str = "myedit-user-mono";

const FALLBACK_KEY: &str = "myedit-user-fallback";

/// Reads a .ttf/.otf/.ttc file and checks that it parses: egui panics on
/// a font it cannot parse, so a damaged or truncated file never reaches it.
/// The error says whether the file was read and is damaged (`true`) or
/// could not be read (missing, unplugged drive...: `false`).
fn read_font(p: &Path) -> Result<Vec<u8>, (String, bool)> {
    let data = std::fs::read(p).map_err(|e| {
        (
            format!("No se puede leer la fuente {}: {e}", p.display()),
            false,
        )
    })?;
    check_font_bytes(&data).map_err(|e| (format!("{}: {e}", p.display()), true))?;
    Ok(data)
}

/// The same parse egui does when it installs a font (face 0, the one
/// `FontData::from_owned` uses, also in a .ttc collection).
fn check_font_bytes(data: &[u8]) -> Result<(), String> {
    use skrifa::MetadataProvider;
    if data.len() < 12
        || !(data.starts_with(&[0, 1, 0, 0])
            || data.starts_with(b"OTTO")
            || data.starts_with(b"true")
            || data.starts_with(b"ttcf"))
    {
        return Err(crate::i18n::tr("no es una fuente TrueType u OpenType").to_string());
    }
    let font = skrifa::FontRef::from_index(data, 0)
        .map_err(|e| crate::i18n::trf("la fuente está dañada o incompleta ({})", &[&e]))?;
    // Every table inside the file (a truncated file is cut short) and the
    // ones egui needs to lay out text.
    use skrifa::raw::TableProvider;
    let short = || crate::i18n::tr("la fuente está incompleta").to_string();
    for rec in font.table_directory().table_records() {
        if font.table_data(rec.tag()).is_none() {
            return Err(short());
        }
    }
    if font.head().is_err() || font.maxp().is_err() || font.cmap().is_err() || font.hhea().is_err()
    {
        return Err(short());
    }
    // Units per em out of the range the format allows: 0 trips an epaint
    // assertion and 1 makes the glyph rasteriser run for ever.
    let upem = font.head().map(|h| h.units_per_em()).unwrap_or(0);
    if !(16..=16384).contains(&upem) {
        return Err(crate::i18n::trf(
            "la fuente tiene un tamaño de cuadrícula no válido ({})",
            &[&upem],
        ));
    }
    // What egui reads right after: the character map and the metrics.
    let _ = font.charmap().map('a');
    let _ = font.metrics(
        skrifa::instance::Size::unscaled(),
        skrifa::instance::LocationRef::default(),
    );
    Ok(())
}

/// Whether `p` is a font egui can use (checked before saving the choice).
pub fn check_font(p: &Path) -> Result<(), String> {
    read_font(p).map(|_| ()).map_err(|e| e.0)
}

/// A font that could not be used: the message and which one it was.
pub struct FontFailure {
    pub message: String,
    /// The text font was read and is damaged (forget it).
    pub font: bool,
    /// The font for other scripts was read and is damaged (forget it).
    pub fallback: bool,
}

/// Installs `font` as the first monospace font and `fallback` as the font
/// for the characters it lacks (other scripts), in the text and in the
/// interface. An unusable file is reported and left out.
pub fn apply_fonts(
    ctx: &Context,
    font: Option<&Path>,
    fallback: Option<&Path>,
) -> Result<(), FontFailure> {
    let mut defs = egui::FontDefinitions::default();
    let mut err: Option<String> = None;
    let (mut bad_font, mut bad_fallback) = (false, false);
    let mut main = false;
    if let Some(p) = font {
        match read_font(p) {
            Ok(data) => {
                defs.font_data.insert(
                    FONT_KEY.into(),
                    std::sync::Arc::new(egui::FontData::from_owned(data)),
                );
                defs.families
                    .entry(egui::FontFamily::Monospace)
                    .or_default()
                    .insert(0, FONT_KEY.into());
                main = true;
            }
            Err((e, damaged)) => {
                err = Some(e);
                bad_font = damaged;
            }
        }
    }
    if let Some(p) = fallback {
        match read_font(p) {
            Ok(data) => {
                defs.font_data.insert(
                    FALLBACK_KEY.into(),
                    std::sync::Arc::new(egui::FontData::from_owned(data)),
                );
                // Right after the text font: its glyphs win over the
                // built-in fallbacks for the scripts it covers.
                defs.families
                    .entry(egui::FontFamily::Monospace)
                    .or_default()
                    .insert(usize::from(main) + 1, FALLBACK_KEY.into());
                defs.families
                    .entry(egui::FontFamily::Proportional)
                    .or_default()
                    .insert(1, FALLBACK_KEY.into());
            }
            Err((e, damaged)) => {
                err = err.or(Some(e));
                bad_fallback = damaged;
            }
        }
    }
    ctx.set_fonts(defs);
    err.map_or(Ok(()), |message| {
        Err(FontFailure {
            message,
            font: bad_font,
            fallback: bad_fallback,
        })
    })
}

/// Applies the font setting once (and again when it changes).
pub fn sync_font(
    ctx: &Context,
    font: &Option<PathBuf>,
    fallback: &Option<PathBuf>,
) -> Option<FontFailure> {
    let id = Id::unique("myedit-applied-font");
    let want = (font.clone(), fallback.clone());
    let applied: Option<(Option<PathBuf>, Option<PathBuf>)> = ctx.data(|d| d.get_temp(id));
    if applied.as_ref() == Some(&want) {
        return None;
    }
    ctx.data_mut(|d| d.insert_temp(id, want));
    apply_fonts(ctx, font.as_deref(), fallback.as_deref()).err()
}

/// Spanish name of a highlight language.
pub fn language_name(lang: usize) -> &'static str {
    LANGUAGES[lang.min(LANGUAGES.len() - 1)].name
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::highlight::{self, PLAIN};

    /// A damaged font is refused before egui sees it (egui panics on a
    /// font it cannot parse, and the path is saved in the settings).
    #[test]
    fn damaged_fonts_are_refused() {
        let good = egui::FontDefinitions::default()
            .font_data
            .values()
            .next()
            .map(|f| f.bytes().to_vec())
            .unwrap();
        assert!(check_font_bytes(&good).is_ok());
        let truncated = &good[..good.len().min(200)];
        assert!(check_font_bytes(truncated).is_err(), "truncated");
        let mut garbage = vec![0u8, 1, 0, 0];
        garbage.extend((0..500u32).map(|i| (i * 7919 % 251) as u8));
        assert!(check_font_bytes(&garbage).is_err(), "garbage");
        let mut ttc = b"ttcf".to_vec();
        ttc.extend([0u8; 40]);
        assert!(check_font_bytes(&ttc).is_err(), "empty collection");
        assert!(check_font_bytes(b"").is_err());
        // units_per_em (offset 18 of "head") 0 and 1 are refused.
        let head = {
            use skrifa::raw::TableProvider;
            let f = skrifa::FontRef::from_index(&good, 0).unwrap();
            let rec = f
                .table_directory()
                .table_records()
                .iter()
                .find(|r| r.tag() == skrifa::raw::types::Tag::new(b"head"))
                .unwrap();
            let _ = f.head().unwrap();
            rec.offset() as usize
        };
        for upem in [0u16, 1, 16385] {
            let mut bad = good.clone();
            bad[head + 18..head + 20].copy_from_slice(&upem.to_be_bytes());
            assert!(check_font_bytes(&bad).is_err(), "upem {upem}");
        }
        let mut ok = good.clone();
        ok[head + 18..head + 20].copy_from_slice(&2048u16.to_be_bytes());
        assert!(check_font_bytes(&ok).is_ok(), "upem 2048");
        // From a file, and the whole install path: nothing is installed.
        let dir = std::env::temp_dir().join(format!("myedit-badfont-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("rota.ttf");
        std::fs::write(&p, truncated).unwrap();
        assert!(check_font(&p).is_err());
        let ctx = Context::default();
        let e = apply_fonts(&ctx, Some(&p), Some(&p)).unwrap_err();
        assert!(e.font && e.fallback);
        // A file that cannot be read is not "damaged": the setting stays.
        let missing = dir.join("no-existe.ttf");
        let e = apply_fonts(&ctx, Some(&missing), Some(&missing)).unwrap_err();
        assert!(!e.font && !e.fallback);
        // The next frame builds the fonts: no panic, nothing damaged in.
        let mut o = ctx.run_ui(Default::default(), |_| {});
        o.textures_delta.clear();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_round_trip_and_lenient() {
        let s: DisplaySettings = serde_json::from_str(
            r#"{"syntax": "x", "ruler": true, "column_guides": [72], "marks": {"eol": false}, "wrap_mode": "Nope", "languages": {"python": {"tab_width": 2}}}"#,
        )
        .unwrap();
        assert!(s.syntax, "bad value -> default");
        assert!(s.ruler);
        assert_eq!(s.column_guides, vec![72]);
        assert!(!s.marks.eol && s.marks.spaces);
        assert_eq!(s.wrap_mode, WrapMode::Window);
        let py = highlight::language_index("python").unwrap();
        assert_eq!(s.indent_for(py), (2, true), "override + language default");
        let json = serde_json::to_string(&s).unwrap();
        let back: DisplaySettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn indentation_per_language() {
        let mut s = DisplaySettings::default();
        let go = highlight::language_index("go").unwrap();
        let yaml = highlight::language_index("yaml").unwrap();
        assert_eq!(s.indent_for(PLAIN), (4, false));
        assert_eq!(s.indent_for(yaml), (2, true));
        assert_eq!(s.indent_for(go), (4, false));
        s.set_tab_width_for(go, 8);
        s.set_insert_spaces_for(PLAIN, true);
        assert_eq!(s.indent_for(go), (8, false));
        assert_eq!(s.indent_for(PLAIN), (4, true));
        s.tab_width = 3;
        let c = highlight::language_index("c").unwrap();
        assert_eq!(s.indent_for(c), (3, false), "global default");
    }

    #[test]
    fn page_widths() {
        let p = PageSetup::default();
        assert_eq!(p.columns(), 80, "A4, 20 mm margins, 10 pt");
        let l = PageSetup {
            landscape: true,
            ..p
        };
        assert!(l.columns() > 110);
        let small = PageSetup { font_pt: 12.0, ..p };
        assert!(small.columns() < 80);
        let s: DisplaySettings =
            serde_json::from_str(r#"{"wrap_mode": "Page", "page": {"paper": "Letter"}}"#).unwrap();
        assert_eq!(s.wrap_mode, WrapMode::Page);
        assert_eq!(s.page.paper, Paper::Letter);
        assert_eq!(s.page.margin_mm, 20.0);
        let o = ViewOptions::new(&s, false, 0);
        assert_eq!(o.wrap_column, Some(s.page.columns()));
    }

    #[test]
    fn column_lists_parse() {
        assert_eq!(parse_columns("120, 80 80"), Ok(vec![80, 120]));
        assert_eq!(parse_columns(""), Ok(vec![]));
        assert!(parse_columns("80, x").is_err());
        assert!(parse_columns("0").is_err());
    }

    #[test]
    fn brackets_match_across_lines_and_skip_strings() {
        let doc = Document::from_text("fn f() {\n  let s = \"}\";\n  g(a[1], (b));\n}\n");
        let always = |_: u64| true;
        let close = doc.text(0..doc.byte_len()).rfind('}').unwrap() as u64;
        let in_string = 20u64; // the `}` inside "…"
        assert_eq!(doc.text(in_string..in_string + 1), "}");
        // Caret before the first `{` (offset 7); without token kinds the
        // `}` in the string closes it.
        assert_eq!(match_bracket(&doc, 7, &always), Some((7, in_string)));
        let skip = move |o: u64| o != in_string;
        assert_eq!(match_bracket(&doc, 7, &skip), Some((7, close)));
        // Caret after a closing bracket.
        assert_eq!(match_bracket(&doc, close + 1, &skip), Some((7, close)));
        let lb = doc.text(0..doc.byte_len()).find('[').unwrap() as u64;
        assert_eq!(match_bracket(&doc, lb, &always), Some((lb, lb + 2)));
        assert_eq!(match_bracket(&doc, 1, &always), None);
        // Unbalanced.
        let d2 = Document::from_text("((a)");
        assert_eq!(match_bracket(&d2, 0, &always), None);
    }

    #[test]
    fn word_occurrences_are_whole_words_and_capped() {
        let doc = Document::from_text("foo bar foo_x foo\nxfoo foo.");
        let segs: Vec<VisSeg> = (0..2).map(|l| (l, doc.line_range(l).unwrap())).collect();
        let w = word_under(&doc, 1).unwrap();
        assert_eq!(w, 0..3);
        let hits = find_occurrences(&doc, b"foo", &segs, 100);
        let texts: Vec<u64> = hits.iter().map(|r| r.start).collect();
        assert_eq!(texts, vec![0, 14, 23]);
        assert_eq!(find_occurrences(&doc, b"foo", &segs, 2).len(), 2);
        assert!(word_under(&Document::from_text("  ..  "), 3).is_none());
    }

    #[test]
    fn eol_marks_distinguish_terminators() {
        let doc = Document::from_text("a\r\nb\nc\rd");
        assert_eq!(eol_mark(&doc, 1), Some("↵"));
        assert_eq!(eol_mark(&doc, 4), Some("↓"));
        assert_eq!(eol_mark(&doc, 6), Some("←"));
        assert_eq!(eol_mark(&doc, 8), None);
    }
}
