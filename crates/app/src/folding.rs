//! Code folding: fold regions from indentation, brackets (`{}`, `[]`,
//! `()`, also JSON) or markup elements (XML/HTML tags, comments), plus
//! `#region` / `#endregion` markers in any kind of file.
//!
//! A region has a *header* line (always shown) and hides the lines
//! `start + 1 ..= end` when folded. Regions are found:
//!
//! * lazily for the viewport: [`is_header`] looks only at the line (and,
//!   for indentation, the next few lines) to draw the gutter markers;
//! * on demand: [`region_end`] scans forward from one header, with a byte
//!   limit, when the user folds it;
//! * for the whole document ([`FoldScanner`], one streaming pass) when
//!   folding everything or to a level; big documents run that pass in the
//!   background ([`FoldPass`]).

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use myedit_core::{Document, Snapshot};

/// Bytes [`region_end`] scans on the UI thread before giving up (the
/// whole-document pass runs in the background instead).
pub const SYNC_END_SCAN: u64 = 16 << 20;
/// Documents up to this size compute all their regions on the UI thread.
pub const SYNC_ALL: u64 = 8 << 20;
/// Most regions kept from a whole-document pass.
pub const MAX_REGIONS: usize = 4_000_000;

/// How regions are detected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldKind {
    Indent,
    Brackets,
    Markup,
}

impl FoldKind {
    /// The kind for a document, from its extension, else from its first
    /// bytes.
    pub fn detect(path: Option<&Path>, head: &[u8]) -> FoldKind {
        let ext = path
            .and_then(|p| p.extension())
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "xml" | "html" | "htm" | "xhtml" | "svg" | "xaml" | "csproj" | "vbproj" | "props"
            | "targets" | "config" | "plist" | "xsd" | "xsl" | "xslt" | "wsdl" | "rss" | "atom"
            | "vue" => return FoldKind::Markup,
            "py" | "pyw" | "yaml" | "yml" | "toml" | "ini" | "cfg" | "md" | "txt" | "nim"
            | "coffee" | "pug" | "haml" | "sass" => return FoldKind::Indent,
            "json" | "jsonl" | "ndjson" | "js" | "jsee" | "mjs" | "cjs" | "ts" | "tsx" | "jsx"
            | "rs" | "c" | "h" | "cpp" | "hpp" | "cc" | "cs" | "java" | "kt" | "go" | "swift"
            | "php" | "css" | "scss" | "less" | "sql" | "ps1" | "psm1" | "sh" | "dart"
            | "scala" | "groovy" | "gradle" => return FoldKind::Brackets,
            _ => {}
        }
        let t = head.trim_ascii_start();
        if t.starts_with(b"<?xml") || t.starts_with(b"<!DOCTYPE") || t.starts_with(b"<html") {
            return FoldKind::Markup;
        }
        if t.starts_with(b"{") || t.starts_with(b"[") {
            return FoldKind::Brackets;
        }
        let braces = head.iter().filter(|&&b| b == b'{' || b == b'}').count();
        let lines = memchr::memchr_iter(b'\n', head).count().max(1);
        if braces * 8 >= lines {
            FoldKind::Brackets
        } else {
            FoldKind::Indent
        }
    }
}

/// One fold region: header line `start`, hides `start + 1 ..= end`;
/// `level` 1 is the outermost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FoldRange {
    pub start: u64,
    pub end: u64,
    pub level: u16,
}

/// Indentation width of `line` (tabs = 4), `None` if blank.
fn indent_of(line: &[u8]) -> Option<u32> {
    let mut w = 0;
    for &b in line {
        match b {
            b' ' => w += 1,
            b'\t' => w += 4 - w % 4,
            b'\r' | b'\n' => return None,
            _ => return Some(w),
        }
    }
    None
}

/// Lexer state carried from line to line for brackets and markup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Lex {
    block_comment: bool,
    in_tag: bool,
    /// Inside a `<!-- -->` comment.
    xml_comment: bool,
}

#[derive(Clone, Debug)]
struct Open {
    line: u64,
    /// Closing byte (`}`, `]`, `)`) or tag name hash (markup).
    key: u64,
    indent: u32,
}

fn hash_name(n: &[u8]) -> u64 {
    n.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b.to_ascii_lowercase())).wrapping_mul(0x100_0000_01b3)
    })
}

/// Bracket events of one line: `(true, closer)` opens, `(false, closer)`
/// closes. Skips strings and comments.
fn bracket_events(line: &[u8], lex: &mut Lex, out: &mut Vec<(bool, u8)>) {
    let mut i = 0;
    while i < line.len() {
        let b = line[i];
        if lex.block_comment {
            if b == b'*' && line.get(i + 1) == Some(&b'/') {
                lex.block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                i += 1;
                while i < line.len() && line[i] != b'"' {
                    i += if line[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'/' if line.get(i + 1) == Some(&b'/') => return,
            b'/' if line.get(i + 1) == Some(&b'*') => {
                lex.block_comment = true;
                i += 1;
            }
            b'{' => out.push((true, b'}')),
            b'[' => out.push((true, b']')),
            b'(' => out.push((true, b')')),
            b'}' | b']' | b')' => out.push((false, b)),
            _ => {}
        }
        i += 1;
    }
}

/// Markup events of one line: `(true, name)` opens an element, `(false,
/// name)` closes one; comments are elements named `!--`.
fn markup_events(line: &[u8], lex: &mut Lex, out: &mut Vec<(bool, u64)>) {
    let comment = hash_name(b"!--");
    let mut i = 0;
    while i < line.len() {
        if lex.xml_comment {
            match memchr::memmem::find(&line[i..], b"-->") {
                Some(j) => {
                    lex.xml_comment = false;
                    out.push((false, comment));
                    i += j + 3;
                    continue;
                }
                None => return,
            }
        }
        if lex.in_tag {
            match memchr::memchr(b'>', &line[i..]) {
                Some(j) => {
                    lex.in_tag = false;
                    if i + j > 0 && line[i + j - 1] == b'/' {
                        // Self-closing after all: undo the open.
                        out.push((false, u64::MAX));
                    }
                    i += j + 1;
                    continue;
                }
                None => return,
            }
        }
        let Some(j) = memchr::memchr(b'<', &line[i..]) else {
            return;
        };
        let p = i + j;
        let rest = &line[p + 1..];
        if rest.starts_with(b"!--") {
            match memchr::memmem::find(&rest[3..], b"-->") {
                Some(k) => i = p + 1 + 3 + k + 3,
                None => {
                    lex.xml_comment = true;
                    out.push((true, comment));
                    return;
                }
            }
            continue;
        }
        if rest.starts_with(b"?") || rest.starts_with(b"!") {
            i = p + 1 + memchr::memchr(b'>', rest).map_or(rest.len(), |k| k + 1);
            continue;
        }
        let close = rest.first() == Some(&b'/');
        let ns = if close { 1 } else { 0 };
        let name_len = rest[ns..]
            .iter()
            .take_while(|&&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b':' | b'.'))
            .count();
        if name_len == 0 {
            i = p + 1;
            continue;
        }
        let name = hash_name(&rest[ns..ns + name_len]);
        let after = p + 1 + ns + name_len;
        if close {
            out.push((false, name));
            i = after + memchr::memchr(b'>', &line[after..]).map_or(line.len() - after, |k| k + 1);
            continue;
        }
        match memchr::memchr(b'>', &line[after..]) {
            Some(k) => {
                let gt = after + k;
                if line[gt - 1] != b'/' {
                    out.push((true, name));
                }
                i = gt + 1;
            }
            None => {
                out.push((true, name));
                lex.in_tag = true;
                return;
            }
        }
    }
}

fn region_marker(line: &[u8]) -> Option<bool> {
    let t = line.trim_ascii();
    if t.len() > 200 {
        return None;
    }
    let f = |n: &[u8]| memchr::memmem::find(t, n).is_some();
    if f(b"#endregion") || f(b"#end region") || f(b"endregion") && f(b"//") {
        Some(false)
    } else if f(b"#region") || f(b"// region") || f(b"//region") {
        Some(true)
    } else {
        None
    }
}

/// Streaming detector of every region of a document, fed line by line.
pub struct FoldScanner {
    kind: FoldKind,
    stack: Vec<Open>,
    regions: Vec<FoldRange>,
    markers: Vec<u64>,
    lex: Lex,
    line: u64,
    last_nonblank: Option<u64>,
    ev: Vec<(bool, u8)>,
    mev: Vec<(bool, u64)>,
    pub truncated: bool,
}

impl FoldScanner {
    pub fn new(kind: FoldKind) -> FoldScanner {
        FoldScanner {
            kind,
            stack: Vec::new(),
            regions: Vec::new(),
            markers: Vec::new(),
            lex: Lex::default(),
            line: 0,
            last_nonblank: None,
            ev: Vec::new(),
            mev: Vec::new(),
            truncated: false,
        }
    }

    fn add(&mut self, start: u64, end: u64) {
        if end > start {
            if self.regions.len() >= MAX_REGIONS {
                self.truncated = true;
                return;
            }
            self.regions.push(FoldRange {
                start,
                end,
                level: 0,
            });
        }
    }

    /// Feeds the next line (without terminator).
    pub fn push(&mut self, text: &[u8]) {
        let l = self.line;
        self.line += 1;
        match region_marker(text) {
            Some(true) => self.markers.push(l),
            Some(false) => {
                if let Some(s) = self.markers.pop() {
                    self.add(s, l.saturating_sub(1));
                }
            }
            None => {}
        }
        match self.kind {
            FoldKind::Indent => {
                let Some(w) = indent_of(text) else { return };
                while self.stack.last().is_some_and(|o| o.indent >= w) {
                    let o = self.stack.pop().expect("checked");
                    if let Some(e) = self.last_nonblank {
                        self.add(o.line, e);
                    }
                }
                self.stack.push(Open {
                    line: l,
                    key: 0,
                    indent: w,
                });
                self.last_nonblank = Some(l);
            }
            FoldKind::Brackets => {
                let mut ev = std::mem::take(&mut self.ev);
                ev.clear();
                bracket_events(text, &mut self.lex, &mut ev);
                for &(open, c) in &ev {
                    if open {
                        self.stack.push(Open {
                            line: l,
                            key: u64::from(c),
                            indent: 0,
                        });
                    } else if let Some(pos) = self.stack.iter().rposition(|o| o.key == u64::from(c))
                    {
                        let o = self.stack[pos].clone();
                        self.stack.truncate(pos);
                        self.add(o.line, l.saturating_sub(1));
                    }
                }
                self.ev = ev;
            }
            FoldKind::Markup => {
                let mut ev = std::mem::take(&mut self.mev);
                ev.clear();
                markup_events(text, &mut self.lex, &mut ev);
                for &(open, name) in &ev {
                    if open {
                        self.stack.push(Open {
                            line: l,
                            key: name,
                            indent: 0,
                        });
                    } else if name == u64::MAX {
                        self.stack.pop();
                    } else if let Some(pos) = self.stack.iter().rposition(|o| o.key == name) {
                        let o = self.stack[pos].clone();
                        self.stack.truncate(pos);
                        self.add(o.line, l.saturating_sub(1));
                    }
                }
                self.mev = ev;
            }
        }
    }

    /// The regions, sorted by header, one per header (the largest), with
    /// nesting levels.
    pub fn finish(mut self) -> Vec<FoldRange> {
        if self.kind == FoldKind::Indent {
            if let Some(e) = self.last_nonblank {
                while let Some(o) = self.stack.pop() {
                    self.add(o.line, e);
                }
            }
        }
        normalize(self.regions)
    }
}

/// Sorts, keeps the largest region per header and computes levels.
pub fn normalize(mut regions: Vec<FoldRange>) -> Vec<FoldRange> {
    regions.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    regions.dedup_by_key(|r| r.start);
    let mut ends: Vec<u64> = Vec::new();
    for r in &mut regions {
        while ends.last().is_some_and(|&e| e < r.start) {
            ends.pop();
        }
        r.level = (ends.len() + 1).min(u16::MAX as usize) as u16;
        ends.push(r.end);
    }
    regions
}

/// Every region of a small document (UI thread).
pub fn all_regions(doc: &Document, kind: FoldKind) -> Vec<FoldRange> {
    let mut sc = FoldScanner::new(kind);
    let n = doc.line_count().known;
    for l in 0..n {
        let t = doc.line(l).unwrap_or_default();
        sc.push(t.as_bytes());
    }
    sc.finish()
}

/// Whether `line` starts a region, judging from the line itself (and the
/// next non-blank line for indentation). Cheap: used for the gutter.
pub fn is_header(doc: &Document, line: u64, kind: FoldKind) -> bool {
    let Some(t) = doc.line_slice(line, 0, 4096) else {
        return false;
    };
    let t = t.as_bytes();
    if region_marker(t) == Some(true) {
        return true;
    }
    match kind {
        FoldKind::Indent => {
            let Some(w) = indent_of(t) else { return false };
            let n = doc.line_count().known;
            for l in line + 1..(line + 64).min(n) {
                if let Some(t2) = doc.line_slice(l, 0, 512) {
                    if let Some(w2) = indent_of(t2.as_bytes()) {
                        return w2 > w;
                    }
                }
            }
            false
        }
        FoldKind::Brackets => {
            let mut ev = Vec::new();
            bracket_events(t, &mut Lex::default(), &mut ev);
            let mut depth = 0i32;
            let mut min_after_open = 0i32;
            for &(open, _) in &ev {
                depth += if open { 1 } else { -1 };
                min_after_open = min_after_open.min(depth);
            }
            depth > 0 && depth > min_after_open
        }
        FoldKind::Markup => {
            let mut ev = Vec::new();
            markup_events(t, &mut Lex::default(), &mut ev);
            let mut depth = 0i32;
            for &(open, _) in &ev {
                depth += if open { 1 } else { -1 };
            }
            depth > 0
        }
    }
}

/// Last hidden line of the region headed by `line`, scanning forward at
/// most `limit` bytes. `Err(())` when the limit was reached (run the
/// background pass); `Ok(None)` when `line` heads no region.
#[allow(clippy::result_unit_err)]
pub fn region_end(
    doc: &Document,
    line: u64,
    kind: FoldKind,
    limit: u64,
) -> Result<Option<u64>, ()> {
    let n = doc.line_count().known;
    let head = doc.line_slice(line, 0, 1 << 16).unwrap_or_default();
    // Region markers.
    if region_marker(head.as_bytes()) == Some(true) {
        let mut depth = 0;
        let mut scanned = 0u64;
        for l in line + 1..n {
            let t = doc.line_slice(l, 0, 4096).unwrap_or_default();
            scanned += t.len() as u64 + 1;
            match region_marker(t.as_bytes()) {
                Some(true) => depth += 1,
                Some(false) if depth == 0 => return Ok((l > line + 1).then(|| l - 1)),
                Some(false) => depth -= 1,
                None => {}
            }
            if scanned > limit {
                return Err(());
            }
        }
        return Ok(None);
    }
    let mut sc = FoldScanner::new(kind);
    // Feed from the header; the first region starting at the header and
    // closing is the answer.
    sc.line = line;
    let mut scanned = 0u64;
    for l in line..n {
        let t = doc.line(l).unwrap_or_default();
        scanned += t.len() as u64 + 1;
        sc.push(t.as_bytes());
        if let Some(r) = sc
            .regions
            .iter()
            .filter(|r| r.start == line)
            .map(|r| r.end)
            .max()
        {
            // Brackets/markup close exactly once the header's last opener
            // closes: wait until nothing opened on the header is left.
            if !sc.stack.iter().any(|o| o.line == line) {
                return Ok(Some(r));
            }
        }
        if kind != FoldKind::Indent && l > line && !sc.stack.iter().any(|o| o.line == line) {
            return Ok(None);
        }
        if kind == FoldKind::Indent && l > line && sc.stack.first().is_some_and(|o| o.line != line)
        {
            break;
        }
        if scanned > limit {
            return Err(());
        }
    }
    let regions = sc.finish();
    Ok(regions.iter().find(|r| r.start == line).map(|r| r.end))
}

/// Background whole-document pass for big documents.
pub struct FoldPass {
    pub version: u64,
    total: u64,
    progress: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Option<(Vec<FoldRange>, bool)>>,
}

impl FoldPass {
    pub fn spawn(ctx: &eframe::egui::Context, snap: Snapshot, kind: FoldKind) -> FoldPass {
        let progress = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (p, c, ctx) = (Arc::clone(&progress), Arc::clone(&cancel), ctx.clone());
        let total = snap.len();
        let version = snap.version();
        thread::spawn(move || {
            let mut sc = FoldScanner::new(kind);
            let ok = snap.for_each_line(0..snap.len(), Some(&c), Some(&p), |_, l| {
                let body = l.strip_suffix(b"\n").unwrap_or(l);
                let body = body.strip_suffix(b"\r").unwrap_or(body);
                sc.push(body);
                true
            });
            let res = ok.then(|| {
                let t = sc.truncated;
                (sc.finish(), t)
            });
            let _ = tx.send(res);
            ctx.request_repaint();
        });
        FoldPass {
            version,
            total,
            progress,
            cancel,
            rx,
        }
    }

    pub fn progress(&self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            (self.progress.load(Ordering::Relaxed) as f64 / self.total as f64) as f32
        }
    }

    pub fn poll(&self) -> Option<Option<(Vec<FoldRange>, bool)>> {
        self.rx.try_recv().ok()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for FoldPass {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Regions of `all` that contain `line` in their hidden part.
pub fn containing(all: &[FoldRange], line: u64) -> impl Iterator<Item = &FoldRange> {
    let n = all.partition_point(|r| r.start < line);
    all[..n]
        .iter()
        .filter(move |r| (r.start + 1..=r.end).contains(&line))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn regions(text: &str, kind: FoldKind) -> Vec<(u64, u64, u16)> {
        let doc = Document::from_text(text);
        all_regions(&doc, kind)
            .iter()
            .map(|r| (r.start, r.end, r.level))
            .collect()
    }

    #[test]
    fn indentation_regions() {
        let t = "def a():\n    x = 1\n    if x:\n        y\n\n    z\nb\n  c\n";
        assert_eq!(
            regions(t, FoldKind::Indent),
            vec![(0, 5, 1), (2, 3, 2), (6, 7, 1)]
        );
        let doc = Document::from_text(t);
        assert!(is_header(&doc, 0, FoldKind::Indent));
        assert!(!is_header(&doc, 1, FoldKind::Indent));
        assert_eq!(region_end(&doc, 0, FoldKind::Indent, 1 << 20), Ok(Some(5)));
        assert_eq!(region_end(&doc, 2, FoldKind::Indent, 1 << 20), Ok(Some(3)));
        assert_eq!(region_end(&doc, 1, FoldKind::Indent, 1 << 20), Ok(None));
    }

    #[test]
    fn bracket_regions_skip_strings_and_comments() {
        let t = "{\n  \"a\": [\n    1, \"}\",\n    2\n  ],\n  // {\n  \"b\": {}\n}\n";
        assert_eq!(regions(t, FoldKind::Brackets), vec![(0, 6, 1), (1, 3, 2)]);
        let doc = Document::from_text(t);
        assert!(is_header(&doc, 0, FoldKind::Brackets));
        assert!(is_header(&doc, 1, FoldKind::Brackets));
        assert!(!is_header(&doc, 6, FoldKind::Brackets));
        assert_eq!(
            region_end(&doc, 1, FoldKind::Brackets, 1 << 20),
            Ok(Some(3))
        );
        assert_eq!(
            region_end(&doc, 0, FoldKind::Brackets, 1 << 20),
            Ok(Some(6))
        );
        assert_eq!(region_end(&doc, 2, FoldKind::Brackets, 1 << 20), Ok(None));
        // The limit is reported.
        assert_eq!(region_end(&doc, 0, FoldKind::Brackets, 4), Err(()));
    }

    #[test]
    fn markup_regions() {
        let t = "<?xml version=\"1.0\"?>\n<a>\n  <b x=\"1\"\n     y=\"2\">\n    <c/>\n  </b>\n  <!--\n  nota\n  -->\n</a>\n";
        assert_eq!(
            regions(t, FoldKind::Markup),
            vec![(1, 8, 1), (2, 4, 2), (6, 7, 2)]
        );
        let doc = Document::from_text(t);
        assert!(is_header(&doc, 1, FoldKind::Markup));
        assert!(!is_header(&doc, 4, FoldKind::Markup));
        assert_eq!(region_end(&doc, 1, FoldKind::Markup, 1 << 20), Ok(Some(8)));
    }

    #[test]
    fn region_markers_and_detection() {
        let t = "x\n// #region cosas\na\nb\n// #endregion\ny\n";
        assert_eq!(regions(t, FoldKind::Brackets), vec![(1, 3, 1)]);
        assert_eq!(
            FoldKind::detect(Some(Path::new("a.json")), b""),
            FoldKind::Brackets
        );
        assert_eq!(FoldKind::detect(None, b"<?xml"), FoldKind::Markup);
        assert_eq!(FoldKind::detect(None, b"a\n  b\n"), FoldKind::Indent);
    }

    /// Folding all regions of a big synthetic JSON-like file: time and
    /// memory of the whole-document pass.
    #[test]
    fn big_synthetic_file_pass() {
        let mut s = String::from("[\n");
        for i in 0..100_000 {
            s.push_str(&format!(
                "  {{\n    \"id\": {i},\n    \"tags\": [\n      \"a\"\n    ]\n  }},\n"
            ));
        }
        s.push_str("]\n");
        let mut doc = Document::from_text(&s);
        let t = std::time::Instant::now();
        let ctx = eframe::egui::Context::default();
        let pass = FoldPass::spawn(&ctx, doc.snapshot(), FoldKind::Brackets);
        let (all, truncated) = loop {
            if let Some(r) = pass.poll() {
                break r.unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let el = t.elapsed();
        assert!(!truncated);
        assert_eq!(all.len(), 1 + 2 * 100_000);
        assert_eq!(all[0].level, 1);
        assert_eq!(all[1].level, 2);
        assert_eq!(all[2].level, 3);
        let bytes = all.len() * std::mem::size_of::<FoldRange>();
        eprintln!(
            "fold pass over {} lines / {} MB: {el:?}, {bytes} bytes of regions",
            doc.line_count().known,
            s.len() >> 20
        );
        assert!(el.as_secs_f64() < 30.0);
    }
}
