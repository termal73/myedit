//! Printing: our own page layout (paper, margins and font size from "Página…",
//! header and footer, optional line numbers and syntax colours), shared by
//! the in-app preview, PDF export (every platform) and printing
//! (`print_sys.rs`: GDI on Windows, CUPS `lp` elsewhere).
//!
//! Pages are laid out lazily: a counting pass walks the lines once and
//! keeps one checkpoint per page (line, cell offset, lexer state); a page's
//! rows are built only when it is drawn. Jobs above [`MAX_PAGES`] pages are
//! refused before any work when the line count or the size already tells,
//! and as soon as the counting pass reaches the limit otherwise.

use std::ops::Range;

use eframe::egui::Color32;
use myedit_core::Document;
use serde::{Deserialize, Serialize};

use crate::display::PageSetup;
use crate::highlight::{self, Kind, LexCtx, LexState};

/// Most pages of one print job, preview or PDF.
pub const MAX_PAGES: usize = 2000;

/// Lines longer than this are printed without syntax colours.
const MAX_LEXED_LINE: usize = 64 << 10;

/// Print options remembered between jobs (settings.json, `print`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrintSettings {
    pub header: bool,
    pub footer: bool,
    pub line_numbers: bool,
    pub syntax: bool,
}

impl Default for PrintSettings {
    fn default() -> Self {
        PrintSettings {
            header: true,
            footer: true,
            line_numbers: false,
            syntax: true,
        }
    }
}

/// Page geometry in points (1/72 inch).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageGeom {
    pub width: f32,
    pub height: f32,
    pub margin: f32,
    pub font: f32,
    /// Advance of one character (monospace).
    pub char_w: f32,
    pub line_h: f32,
}

impl PageGeom {
    pub fn from_setup(p: &PageSetup) -> PageGeom {
        let (w, h) = p.paper.size_mm();
        let (w, h) = if p.landscape { (h, w) } else { (w, h) };
        let pt = |mm: f32| mm / 25.4 * 72.0;
        let font = p.font_pt.clamp(4.0, 72.0);
        PageGeom {
            width: pt(w),
            height: pt(h),
            margin: pt(p.margin_mm.clamp(0.0, 80.0)),
            font,
            char_w: 0.6 * font,
            line_h: 1.2 * font,
        }
    }

    /// Character cells per row (line numbers included).
    pub fn cells(&self) -> usize {
        (((self.width - 2.0 * self.margin) / self.char_w).floor() as usize).clamp(10, 1000)
    }

    fn band(&self) -> f32 {
        2.0 * self.line_h
    }

    /// Top of the text area (from the page top).
    pub fn body_top(&self, opts: &PrintSettings) -> f32 {
        self.margin + if opts.header { self.band() } else { 0.0 }
    }

    /// Text rows per page.
    pub fn rows(&self, opts: &PrintSettings) -> usize {
        let mut h = self.height - 2.0 * self.margin;
        if opts.header {
            h -= self.band();
        }
        if opts.footer {
            h -= self.band();
        }
        ((h / self.line_h).floor() as usize).clamp(1, 1000)
    }
}

/// A run of characters with one colour.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    /// First character cell of the run.
    pub col: usize,
    pub kind: Option<Kind>,
}

/// One printed row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    /// Line number (1-based) on the first row of a line.
    pub number: Option<u64>,
    pub runs: Vec<Run>,
}

impl Row {
    #[cfg(test)]
    pub fn text(&self) -> String {
        let mut s = String::new();
        for r in &self.runs {
            while s.chars().count() < r.col {
                s.push(' ');
            }
            s += &r.text;
        }
        s
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    /// 0-based page index in the job.
    pub index: usize,
    pub rows: Vec<Row>,
}

/// Header / footer texts.
#[derive(Clone, Debug, Default)]
pub struct Titles {
    pub name: String,
    pub date: String,
}

#[derive(Clone, Copy, Debug)]
struct Checkpoint {
    line: u64,
    /// Cells of `line` already printed on earlier pages.
    skip: usize,
    lex: LexState,
}

/// Lazily paginated print job over a range of a document.
pub struct Job {
    pub range: Range<u64>,
    first_line: u64,
    last_line: u64,
    lex: Option<LexCtx>,
    tab: usize,
    pub geom: PageGeom,
    pub opts: PrintSettings,
    /// Cells of the line-number gutter (0 without numbers).
    gutter: usize,
    text_cols: usize,
    rows: usize,
    pages: Vec<Checkpoint>,
    pub titles: Titles,
}

/// One logical line as character cells (tabs expanded, control
/// characters shown as `·`) with their kinds.
fn cells(text: &str, toks: &[highlight::Tok], tab: usize) -> Vec<(char, Option<Kind>)> {
    let mut out = Vec::with_capacity(text.len());
    let mut t = 0;
    for (b, c) in text.char_indices() {
        while t < toks.len() && toks[t].end as usize <= b {
            t += 1;
        }
        let kind = toks
            .get(t)
            .filter(|k| k.start as usize <= b && b < k.end as usize)
            .map(|k| k.kind);
        match c {
            '\t' => {
                let n = tab - out.len() % tab;
                out.extend(std::iter::repeat_n((' ', kind), n));
            }
            c if c.is_control() => out.push(('·', kind)),
            c => out.push((c, kind)),
        }
    }
    out
}

fn count_cells(text: &str, tab: usize) -> usize {
    let mut n = 0;
    for c in text.chars() {
        n += if c == '\t' { tab - n % tab } else { 1 };
    }
    n
}

fn runs(cells: &[(char, Option<Kind>)]) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::new();
    for (i, (c, k)) in cells.iter().enumerate() {
        match out.last_mut() {
            Some(r) if r.kind == *k => r.text.push(*c),
            _ => out.push(Run {
                text: c.to_string(),
                col: i,
                kind: *k,
            }),
        }
    }
    // Trailing spaces need no run.
    if let Some(r) = out.last_mut() {
        let t = r.text.trim_end_matches(' ').len();
        r.text.truncate(t);
        if r.text.is_empty() {
            out.pop();
        }
    }
    out
}

/// Parses a page list such as `1-3, 5, 8-` (1-based, inclusive; empty =
/// every page) into 0-based indices below `total`.
pub fn parse_pages(s: &str, total: usize) -> Result<Vec<usize>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok((0..total).collect());
    }
    let mut out = Vec::new();
    for part in s.split([',', ';']).map(str::trim).filter(|p| !p.is_empty()) {
        let num = |t: &str| -> Result<usize, String> {
            t.trim()
                .parse::<usize>()
                .ok()
                .filter(|n| *n >= 1)
                .ok_or_else(|| format!("«{t}» no es un número de página"))
        };
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (
                if a.trim().is_empty() { 1 } else { num(a)? },
                if b.trim().is_empty() { total } else { num(b)? },
            ),
            None => {
                let n = num(part)?;
                (n, n)
            }
        };
        if a > b {
            return Err(format!("intervalo al revés: «{part}»"));
        }
        if a > total {
            return Err(format!("la página {a} no existe (hay {total})"));
        }
        out.extend((a - 1)..b.min(total));
    }
    out.sort_unstable();
    out.dedup();
    if out.is_empty() {
        return Err("no hay ninguna página que imprimir".into());
    }
    Ok(out)
}

impl Job {
    /// Prepares a job over `range` of `doc` (the whole document or the
    /// selection) and counts its pages. Errors are user messages.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        doc: &Document,
        range: Range<u64>,
        lex: Option<LexCtx>,
        tab: usize,
        geom: PageGeom,
        opts: PrintSettings,
        titles: Titles,
    ) -> Result<Job, String> {
        let lc = doc.line_count();
        if !lc.complete {
            return Err("El documento aún se está indexando; espera a que termine".into());
        }
        let len = doc.byte_len();
        let range = range.start.min(len)..range.end.min(len);
        let first_line = doc.line_of_offset(range.start).unwrap_or(0);
        let last_line = if range.end > range.start {
            doc.line_of_offset(range.end.saturating_sub(1))
                .unwrap_or(first_line)
        } else {
            first_line
        };
        let digits = (last_line + 1).to_string().len();
        let gutter = if opts.line_numbers { digits + 1 } else { 0 };
        let total_cells = geom.cells();
        let text_cols = total_cells.saturating_sub(gutter).max(4);
        let rows = geom.rows(&opts);
        let per_page = rows as u64;
        let limit = MAX_PAGES as u64 * per_page;
        let too_many = || {
            format!(
                "El documento ocuparía más de {} páginas: imprime una selección o un intervalo más pequeño (o exporta a PDF por partes)",
                crate::format::num(MAX_PAGES as u64)
            )
        };
        if last_line - first_line + 1 > limit
            || range.end - range.start > limit * text_cols as u64 * 4
        {
            return Err(too_many());
        }
        let mut job = Job {
            range,
            first_line,
            last_line,
            lex,
            tab: tab.clamp(1, 16),
            geom,
            opts,
            gutter,
            text_cols,
            rows,
            pages: Vec::new(),
            titles,
        };
        job.count(doc).map_err(|_| too_many())?;
        Ok(job)
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    #[cfg(any(test, feature = "e2e"))]
    pub fn gutter(&self) -> usize {
        self.gutter
    }

    /// Text of line `n` limited to the job's range.
    fn line_text<'a>(&self, doc: &'a Document, n: u64) -> std::borrow::Cow<'a, str> {
        let Some(r) = doc.line_range(n) else {
            return "".into();
        };
        let s = r.start.max(self.range.start);
        let e = r.end.min(self.range.end).max(s);
        if s == r.start && e == r.end {
            doc.line(n).unwrap_or_default()
        } else {
            doc.text(s..e)
        }
    }

    fn lex_line(&self, text: &str, st: &mut LexState, out: &mut Vec<highlight::Tok>) {
        out.clear();
        if let Some(cx) = self.lex {
            if text.len() <= MAX_LEXED_LINE {
                highlight::lex_line(cx, text.as_bytes(), st, out);
            } else {
                *st = LexState::default();
            }
        }
    }

    /// The counting pass: one checkpoint per page.
    fn count(&mut self, doc: &Document) -> Result<(), ()> {
        let mut st = LexState::default();
        let mut toks = Vec::new();
        let mut row = 0usize;
        self.pages.clear();
        for n in self.first_line..=self.last_line {
            let text = self.line_text(doc, n);
            let at_line_start = st;
            let lines_cells = count_cells(&text, self.tab);
            let line_rows = lines_cells.div_ceil(self.text_cols).max(1);
            for k in 0..line_rows {
                if row.is_multiple_of(self.rows) {
                    if self.pages.len() == MAX_PAGES {
                        return Err(());
                    }
                    self.pages.push(Checkpoint {
                        line: n,
                        skip: k * self.text_cols,
                        lex: at_line_start,
                    });
                }
                row += 1;
            }
            if self.lex.is_some() {
                self.lex_line(&text, &mut st, &mut toks);
            }
        }
        if self.pages.is_empty() {
            self.pages.push(Checkpoint {
                line: self.first_line,
                skip: 0,
                lex: LexState::default(),
            });
        }
        Ok(())
    }

    /// The rows of page `index` (0-based).
    pub fn page(&self, doc: &Document, index: usize) -> Page {
        let mut rows = Vec::with_capacity(self.rows);
        let Some(cp) = self.pages.get(index).copied() else {
            return Page { index, rows };
        };
        let mut st = cp.lex;
        let mut toks = Vec::new();
        let mut n = cp.line;
        let mut skip = cp.skip;
        while rows.len() < self.rows && n <= self.last_line {
            let text = self.line_text(doc, n);
            if self.opts.syntax {
                self.lex_line(&text, &mut st, &mut toks);
            } else {
                toks.clear();
            }
            let cl = cells(&text, &toks, self.tab);
            let mut at = skip;
            loop {
                let end = (at + self.text_cols).min(cl.len());
                rows.push(Row {
                    number: (at == 0 && self.opts.line_numbers).then_some(n + 1),
                    runs: runs(&cl[at.min(cl.len())..end]),
                });
                at = end;
                if at >= cl.len() || rows.len() == self.rows {
                    break;
                }
            }
            if at < cl.len() {
                break; // continues on the next page
            }
            skip = 0;
            n += 1;
        }
        Page { index, rows }
    }

    /// Header text: (left, right). A long name (a path) keeps its end and
    /// leaves room for the date.
    pub fn header(&self) -> (String, String) {
        let room = self
            .geom
            .cells()
            .saturating_sub(self.titles.date.chars().count() + 2);
        let n = self.titles.name.chars().count();
        let left = if n > room && room > 1 {
            let tail: String = self.titles.name.chars().skip(n - (room - 1)).collect();
            format!("…{tail}")
        } else {
            self.titles.name.clone()
        };
        (left, self.titles.date.clone())
    }

    /// Footer text (centred).
    pub fn footer(&self, index: usize) -> String {
        format!("Página {} de {}", index + 1, self.page_count())
    }

    /// Lays out pages `pages` (0-based) once, for a printer or a PDF: the
    /// result no longer needs the document (it can go to another thread).
    pub fn render(&self, doc: &Document, pages: &[usize]) -> Rendered {
        Rendered {
            geom: self.geom,
            opts: self.opts.clone(),
            gutter: self.gutter,
            title: self.titles.name.clone(),
            header: self.header(),
            pages: pages
                .iter()
                .map(|&i| (self.page(doc, i), self.footer(i)))
                .collect(),
        }
    }
}

/// Pages laid out for output, with their footers.
#[derive(Clone, Debug)]
pub struct Rendered {
    pub geom: PageGeom,
    pub opts: PrintSettings,
    pub gutter: usize,
    /// Document title (PDF info, print job name).
    pub title: String,
    pub header: (String, String),
    pub pages: Vec<(Page, String)>,
}

impl Rendered {
    /// Text of a line number in the gutter.
    pub fn number(&self, n: u64) -> String {
        format!("{n:>w$}", w = self.gutter.saturating_sub(1))
    }

    /// Colour of a run (black when syntax colours are off).
    pub fn ink(&self, kind: Option<Kind>) -> Color32 {
        if self.opts.syntax {
            ink(kind)
        } else {
            Color32::BLACK
        }
    }
}

/// Colour of a run on paper (light theme colours; plain text in black).
pub fn ink(kind: Option<Kind>) -> Color32 {
    kind.map_or(Color32::BLACK, |k| highlight::colors::color(k, false))
}

pub const GRAY: Color32 = Color32::from_rgb(0x70, 0x70, 0x70);

// ----------------------------------------------------------------------
// PDF
// ----------------------------------------------------------------------

/// The embedded font (Hack, the editor's monospace font).
fn font_bytes() -> &'static [u8] {
    epaint_default_fonts::HACK_REGULAR
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The minimal TrueType reading needed to embed a font: tables, the
/// Unicode character map (formats 4 and 12) and the metrics.
struct Ttf<'a> {
    data: &'a [u8],
    cmap4: Option<usize>,
    cmap12: Option<usize>,
    units: u16,
    advance: u16,
    bbox: [i16; 4],
    ascent: i16,
    descent: i16,
}

impl<'a> Ttf<'a> {
    fn table(data: &[u8], tag: &[u8; 4]) -> Option<usize> {
        let n = be16(data, 4)? as usize;
        (0..n).find_map(|i| {
            let rec = 12 + 16 * i;
            (data.get(rec..rec + 4)? == tag).then(|| be32(data, rec + 8).map(|o| o as usize))?
        })
    }

    fn parse(data: &'a [u8]) -> Option<Ttf<'a>> {
        let head = Self::table(data, b"head")?;
        let hhea = Self::table(data, b"hhea")?;
        let hmtx = Self::table(data, b"hmtx")?;
        let cmap = Self::table(data, b"cmap")?;
        let i16at = |at: usize| be16(data, at).map(|v| v as i16);
        let mut cmap4 = None;
        let mut cmap12 = None;
        for i in 0..be16(data, cmap + 2)? as usize {
            let rec = cmap + 4 + 8 * i;
            let (pid, eid) = (be16(data, rec)?, be16(data, rec + 2)?);
            let off = cmap + be32(data, rec + 4)? as usize;
            match (pid, eid, be16(data, off)?) {
                (3, 1, 4) | (0, 3, 4) => cmap4 = cmap4.or(Some(off)),
                (3, 10, 12) | (0, 4, 12) => cmap12 = cmap12.or(Some(off)),
                _ => {}
            }
        }
        Some(Ttf {
            data,
            cmap4,
            cmap12,
            units: be16(data, head + 18)?,
            bbox: [
                i16at(head + 36)?,
                i16at(head + 38)?,
                i16at(head + 40)?,
                i16at(head + 42)?,
            ],
            ascent: i16at(hhea + 4)?,
            descent: i16at(hhea + 6)?,
            advance: be16(data, hmtx)?,
        })
    }

    fn glyph(&self, c: char) -> u16 {
        let cp = c as u32;
        let d = self.data;
        if let Some(t) = self.cmap12 {
            let groups = be32(d, t + 12).unwrap_or(0) as usize;
            let (mut lo, mut hi) = (0, groups);
            while lo < hi {
                let mid = (lo + hi) / 2;
                let g = t + 16 + 12 * mid;
                let (s, e) = (be32(d, g).unwrap_or(0), be32(d, g + 4).unwrap_or(0));
                if cp < s {
                    hi = mid;
                } else if cp > e {
                    lo = mid + 1;
                } else {
                    return (be32(d, g + 8).unwrap_or(0) + cp - s) as u16;
                }
            }
            return 0;
        }
        let Some(t) = self.cmap4 else { return 0 };
        if cp > 0xFFFF {
            return 0;
        }
        let cp = cp as u16;
        let segx2 = be16(d, t + 6).unwrap_or(0) as usize;
        let ends = t + 14;
        let starts = ends + segx2 + 2;
        let deltas = starts + segx2;
        let ranges = deltas + segx2;
        for i in 0..segx2 / 2 {
            let end = be16(d, ends + 2 * i).unwrap_or(0);
            if cp > end {
                continue;
            }
            let start = be16(d, starts + 2 * i).unwrap_or(0);
            if cp < start {
                return 0;
            }
            let delta = be16(d, deltas + 2 * i).unwrap_or(0);
            let ro = be16(d, ranges + 2 * i).unwrap_or(0) as usize;
            if ro == 0 {
                return cp.wrapping_add(delta);
            }
            let at = ranges + 2 * i + ro + 2 * (cp - start) as usize;
            let g = be16(d, at).unwrap_or(0);
            return if g == 0 { 0 } else { g.wrapping_add(delta) };
        }
        0
    }

    fn scale(&self, v: i32) -> i32 {
        v * 1000 / self.units.max(1) as i32
    }
}

fn pdf_string(s: &str) -> String {
    // Literal string in UTF-16BE with BOM (Info dictionary).
    let mut out = String::from("<FEFF");
    for u in s.encode_utf16() {
        out += &format!("{u:04X}");
    }
    out + ">"
}

fn color_op(c: Color32) -> String {
    format!(
        "{:.3} {:.3} {:.3} rg",
        c.r() as f32 / 255.0,
        c.g() as f32 / 255.0,
        c.b() as f32 / 255.0
    )
}

/// Writes rendered pages as a PDF document.
pub fn pdf(job: &Rendered) -> Vec<u8> {
    let font = font_bytes();
    let ttf = Ttf::parse(font).expect("Hack is a valid TrueType font");
    let mut used: std::collections::BTreeMap<u16, char> = std::collections::BTreeMap::new();
    let mut hex_of = |s: &str| -> String {
        let mut h = String::with_capacity(s.len() * 4);
        for c in s.chars() {
            let g = ttf.glyph(c);
            used.entry(g).or_insert(c);
            h += &format!("{g:04X}");
        }
        h
    };
    let g = &job.geom;
    let text = |x: f32, y: f32, size: f32, color: Color32, hex: &str| {
        format!(
            "BT /F1 {size:.2} Tf {} {x:.2} {y:.2} Td <{hex}> Tj ET\n",
            color_op(color)
        )
    };
    let mut contents = Vec::new();
    for (page, footer) in &job.pages {
        let mut c = String::new();
        let top = g.height - g.margin;
        let body = g.height - g.body_top(&job.opts);
        let base = |row: usize| body - (row as f32 + 0.8) * g.line_h;
        if job.opts.header {
            let (l, r) = &job.header;
            let y = top - 0.8 * g.line_h;
            c += &text(g.margin, y, g.font, GRAY, &hex_of(l));
            let w = r.chars().count() as f32 * g.char_w;
            c += &text(g.width - g.margin - w, y, g.font, GRAY, &hex_of(r));
            let ly = top - 1.4 * g.line_h;
            c += &format!(
                "0.6 0.6 0.6 RG 0.5 w {:.2} {ly:.2} m {:.2} {ly:.2} l S\n",
                g.margin,
                g.width - g.margin
            );
        }
        for (k, row) in page.rows.iter().enumerate() {
            let y = base(k);
            if let Some(n) = row.number {
                c += &text(g.margin, y, g.font, GRAY, &hex_of(&job.number(n)));
            }
            let x0 = g.margin + job.gutter as f32 * g.char_w;
            for r in &row.runs {
                let col = job.ink(r.kind);
                c += &text(
                    x0 + r.col as f32 * g.char_w,
                    y,
                    g.font,
                    col,
                    &hex_of(&r.text),
                );
            }
        }
        if job.opts.footer {
            let w = footer.chars().count() as f32 * g.char_w;
            let y = g.margin + 0.4 * g.line_h;
            c += &text((g.width - w) / 2.0, y, g.font, GRAY, &hex_of(footer));
        }
        contents.push(c);
    }

    // Objects: 1 catalog, 2 pages, 3 Type0 font, 4 CIDFont, 5 descriptor,
    // 6 ToUnicode, 7 font file, 8 info, then (page, content) pairs.
    let mut objs: Vec<Vec<u8>> = Vec::new();
    let n = contents.len();
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 9 + 2 * i)).collect();
    objs.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    objs.push(format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).into_bytes());
    objs.push(
        b"<< /Type /Font /Subtype /Type0 /BaseFont /Hack-Regular /Encoding /Identity-H /DescendantFonts [4 0 R] /ToUnicode 6 0 R >>"
            .to_vec(),
    );
    let dw = ttf.scale(ttf.advance as i32);
    objs.push(format!(
        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Hack-Regular /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 5 0 R /DW {dw} /CIDToGIDMap /Identity >>"
    ).into_bytes());
    let b = ttf.bbox.map(|v| ttf.scale(v as i32));
    objs.push(format!(
        "<< /Type /FontDescriptor /FontName /Hack-Regular /Flags 33 /FontBBox [{} {} {} {}] /ItalicAngle 0 /Ascent {} /Descent {} /CapHeight {} /StemV 80 /FontFile2 7 0 R >>",
        b[0], b[1], b[2], b[3],
        ttf.scale(ttf.ascent as i32),
        ttf.scale(ttf.descent as i32),
        ttf.scale(ttf.ascent as i32),
    ).into_bytes());
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
    );
    let pairs: Vec<(&u16, &char)> = used.iter().filter(|(g, _)| **g != 0).collect();
    for chunk in pairs.chunks(100) {
        cmap += &format!("{} beginbfchar\n", chunk.len());
        for (g, c) in chunk {
            let mut u = String::new();
            for x in c.encode_utf16(&mut [0; 2]) {
                u += &format!("{x:04X}");
            }
            cmap += &format!("<{g:04X}> <{u}>\n");
        }
        cmap += "endbfchar\n";
    }
    cmap += "endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n";
    let stream = |dict: &str, data: &[u8]| -> Vec<u8> {
        let mut o = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
        o.extend_from_slice(data);
        o.extend_from_slice(b"\nendstream");
        o
    };
    objs.push(stream("", cmap.as_bytes()));
    objs.push(stream(&format!("/Length1 {}", font.len()), font));
    objs.push(
        format!(
            "<< /Title {} /Producer {} /Creator {} >>",
            pdf_string(&job.title),
            pdf_string(&format!("My Edit {}", crate::app::VERSION)),
            pdf_string("My Edit")
        )
        .into_bytes(),
    );
    for (i, c) in contents.iter().enumerate() {
        objs.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {:.2} {:.2}] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                g.width,
                g.height,
                10 + 2 * i
            )
            .into_bytes(),
        );
        objs.push(stream("", c.as_bytes()));
    }

    let mut out: Vec<u8> = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::with_capacity(objs.len());
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(o);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info 8 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objs.len() + 1
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geom() -> PageGeom {
        PageGeom::from_setup(&PageSetup::default())
    }

    fn job(text: &str, opts: PrintSettings) -> (Document, Job) {
        let doc = Document::from_text(text);
        let j = Job::new(
            &doc,
            0..doc.byte_len(),
            None,
            4,
            geom(),
            opts,
            Titles {
                name: "prueba.txt".into(),
                date: "30/11/2026".into(),
            },
        )
        .unwrap();
        (doc, j)
    }

    #[test]
    fn long_names_keep_their_end_in_the_header() {
        let doc = Document::from_text(
            "x
",
        );
        let name = format!("/{}archivo.txt", "carpeta/".repeat(20));
        let date = "30/11/2026 22:16".to_string();
        let j = Job::new(
            &doc,
            0..doc.byte_len(),
            None,
            4,
            geom(),
            PrintSettings::default(),
            Titles {
                name,
                date: date.clone(),
            },
        )
        .unwrap();
        let (l, r) = j.header();
        assert_eq!(r, date);
        assert!(l.starts_with('…') && l.ends_with("archivo.txt"), "{l}");
        assert_eq!(l.chars().count() + r.chars().count() + 2, geom().cells());
    }

    #[test]
    fn geometry_follows_the_page_setup() {
        let g = geom();
        assert_eq!(g.cells(), 80, "A4, 20 mm, 10 pt like PageSetup::columns");
        let o = PrintSettings::default();
        assert!(g.rows(&o) > 50 && g.rows(&o) < 65, "{}", g.rows(&o));
        let bare = PrintSettings {
            header: false,
            footer: false,
            ..o.clone()
        };
        assert!(g.rows(&bare) > g.rows(&o));
    }

    #[test]
    fn long_lines_wrap_and_pages_split() {
        let rows = geom().rows(&PrintSettings::default());
        let mut text = "x".repeat(200) + "\n";
        for i in 0..rows * 2 {
            text += &format!("línea {i}\n");
        }
        let (doc, j) = job(&text, PrintSettings::default());
        // 200 chars = 3 rows; then rows*2 lines; plus the empty last line.
        let total_rows = 3 + rows * 2 + 1;
        assert_eq!(j.page_count(), total_rows.div_ceil(rows));
        let p0 = j.page(&doc, 0);
        assert_eq!(p0.rows.len(), rows);
        assert_eq!(p0.rows[0].text().len(), 80);
        assert_eq!(p0.rows[2].text().len(), 40);
        assert_eq!(p0.rows[3].text(), "línea 0");
        let p1 = j.page(&doc, 1);
        assert_eq!(p1.rows[0].text(), format!("línea {}", rows - 3));
        assert!(j.page(&doc, 99).rows.is_empty());
        assert_eq!(j.footer(1), format!("Página 2 de {}", j.page_count()));
    }

    #[test]
    fn line_numbers_tabs_and_controls() {
        let opts = PrintSettings {
            line_numbers: true,
            ..Default::default()
        };
        let text = format!("a\tb\u{1}\n{}\n", "y".repeat(100));
        let (doc, j) = job(&text, opts);
        assert_eq!(j.gutter(), 2);
        let p = j.page(&doc, 0);
        assert_eq!(p.rows[0].number, Some(1));
        assert_eq!(p.rows[0].text(), "a   b·");
        assert_eq!(p.rows[1].number, Some(2));
        assert_eq!(p.rows[1].text().len(), 78);
        assert_eq!(p.rows[2].number, None, "continuation row");
        assert_eq!(p.rows.len(), 3, "no empty row after the last newline");
    }

    #[test]
    fn selection_ranges_start_mid_line() {
        let doc = Document::from_text("uno dos\ntres cuatro\ncinco\n");
        let j = Job::new(
            &doc,
            4..13,
            None,
            4,
            geom(),
            PrintSettings::default(),
            Titles::default(),
        )
        .unwrap();
        let p = j.page(&doc, 0);
        let t: Vec<String> = p.rows.iter().map(Row::text).collect();
        assert_eq!(t, ["dos", "tres"]);
    }

    #[test]
    fn syntax_colours_follow_the_lexer() {
        let doc = Document::from_text("fn main() { // hola\n}\n");
        let cx = LexCtx {
            lang: highlight::language_index("rust").unwrap(),
            delim: b',',
        };
        let j = Job::new(
            &doc,
            0..doc.byte_len(),
            Some(cx),
            4,
            geom(),
            PrintSettings::default(),
            Titles::default(),
        )
        .unwrap();
        let p = j.page(&doc, 0);
        let kinds: Vec<Option<Kind>> = p.rows[0].runs.iter().map(|r| r.kind).collect();
        assert_eq!(kinds.first(), Some(&Some(Kind::Keyword)));
        assert!(kinds.contains(&Some(Kind::Comment)), "{kinds:?}");
        assert_ne!(ink(Some(Kind::Comment)), Color32::BLACK);
    }

    #[test]
    fn huge_jobs_are_refused() {
        let rows = geom().rows(&PrintSettings::default());
        let text = "a\n".repeat(rows * MAX_PAGES + 5);
        let doc = Document::from_text(&text);
        let r = Job::new(
            &doc,
            0..doc.byte_len(),
            None,
            4,
            geom(),
            PrintSettings::default(),
            Titles::default(),
        );
        let e = r.err().unwrap();
        assert!(e.contains("2.000 páginas") || e.contains("2000"), "{e}");
        // Few lines but each very long: refused by the counting pass.
        let text = "b".repeat(80 * rows * 3) + "\n";
        let doc = Document::from_text(&text.repeat(MAX_PAGES / 3 + 2));
        assert!(Job::new(
            &doc,
            0..doc.byte_len(),
            None,
            4,
            geom(),
            PrintSettings::default(),
            Titles::default()
        )
        .is_err());
    }

    #[test]
    fn page_lists() {
        assert_eq!(parse_pages("", 3).unwrap(), [0, 1, 2]);
        assert_eq!(parse_pages("1-2, 5", 9).unwrap(), [0, 1, 4]);
        assert_eq!(parse_pages("8-", 9).unwrap(), [7, 8]);
        assert_eq!(parse_pages("-2;2", 9).unwrap(), [0, 1]);
        assert_eq!(parse_pages("3-20", 5).unwrap(), [2, 3, 4]);
        assert!(parse_pages("0", 5).is_err());
        assert!(parse_pages("4-2", 5).is_err());
        assert!(parse_pages("9", 5).is_err());
        assert!(parse_pages("a", 5).is_err());
    }

    #[test]
    fn font_maps_characters() {
        let t = Ttf::parse(font_bytes()).unwrap();
        assert_ne!(t.glyph('A'), 0);
        assert_ne!(t.glyph('ñ'), 0);
        assert_ne!(t.glyph('€'), 0);
        assert_ne!(t.glyph('A'), t.glyph('B'));
        assert_eq!(t.scale(t.advance as i32), 602, "Hack: 1233/2048 em");
    }

    #[test]
    fn pdf_structure() {
        let rows = geom().rows(&PrintSettings::default());
        let text = (0..rows * 2 + 3)
            .map(|i| format!("línea {i} ñandú €\n"))
            .collect::<String>();
        let (doc, j) = job(&text, PrintSettings::default());
        assert_eq!(j.page_count(), 3);
        let r = j.render(&doc, &[0, 2]);
        assert_eq!(r.pages[1].1, "Página 3 de 3");
        let pdf = pdf(&r);
        assert!(pdf.starts_with(b"%PDF-1.4"));
        assert!(pdf.ends_with(b"%%EOF\n"));
        let s = String::from_utf8_lossy(&pdf);
        assert!(s.contains("/Count 2"), "two pages");
        assert_eq!(s.matches("/Type /Page ").count(), 2);
        // Every xref offset points at its "N 0 obj" (byte offsets: the
        // embedded font is binary).
        let sx = pdf.windows(10).rposition(|w| w == b"startxref\n").unwrap() + 10;
        let x: usize = String::from_utf8_lossy(&pdf[sx..])
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let table = String::from_utf8_lossy(&pdf[x..]).into_owned();
        assert!(table.starts_with("xref\n"));
        for (i, l) in table.lines().skip(3).take(10).enumerate() {
            let off: usize = l[..10].parse().unwrap();
            assert!(
                pdf[off..].starts_with(format!("{} 0 obj", i + 1).as_bytes()),
                "object {}",
                i + 1
            );
        }
        assert!(s.contains("beginbfchar"));
        assert!(s.contains("<00F1>"), "ñ in the ToUnicode map");
    }
}
