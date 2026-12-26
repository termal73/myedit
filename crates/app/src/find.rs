//! Find / replace: query compilation, background "find next/previous" on a
//! snapshot (a 2 GB scan never blocks the UI) and single-match replacement.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

use eframe::egui;
use myedit_core::{Document, Matcher, ReplacePhase, ReplacePlan, ReplaceProgress, SearchQuery};

/// What the query of the find bar describes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FindKind {
    /// Text or (with [`Search::regex`]) a regular expression.
    #[default]
    Text,
    /// Numbers whose value lies in the range written (`100..250`).
    NumberRange,
    /// Approximate text ([`Search::fuzzy_edits`] differences).
    Fuzzy,
    /// Warning characters (invisible, confusable, bidi...); the query is
    /// ignored.
    Warning,
}

impl FindKind {
    pub const ALL: [FindKind; 4] = [
        FindKind::Text,
        FindKind::NumberRange,
        FindKind::Fuzzy,
        FindKind::Warning,
    ];

    pub fn label(self) -> &'static str {
        match self {
            FindKind::Text => "Texto o expresión regular",
            FindKind::NumberRange => "Rango numérico (100..250)",
            FindKind::Fuzzy => "Aproximada (con diferencias)",
            FindKind::Warning => "Caracteres de aviso",
        }
    }
}

/// Options of the find bar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Search {
    pub query: String,
    pub replacement: String,
    pub regex: bool,
    pub match_case: bool,
    pub whole_word: bool,
    /// Plain-text mode: `\n`, `\t`, `\xNN`, `\uNNNN`... in the query and
    /// the replacement.
    pub escapes: bool,
    /// Find next / previous / all go through every open tab.
    pub all_tabs: bool,
    pub kind: FindKind,
    /// Regex: the backtracking engine (look-around, backreferences).
    pub advanced: bool,
    /// Regex: `.` also matches line breaks.
    pub dot_all: bool,
    /// "Buscar siguiente" also finds matches that overlap the selected one
    /// (it starts one character after its start, not at its end).
    pub overlapping: bool,
    /// Approximate search: differences tolerated (0 counts as 1).
    pub fuzzy_edits: u32,
}

impl Search {
    /// Compiles the query, with a Spanish error message.
    pub fn matcher(&self) -> Result<Matcher, String> {
        let q = match self.kind {
            FindKind::Text => self.text_query()?,
            FindKind::NumberRange => SearchQuery::number_range(self.query.clone()),
            FindKind::Fuzzy => SearchQuery::fuzzy(self.query.clone(), self.fuzzy_edits.max(1)),
            FindKind::Warning => SearchQuery::warnings(),
        };
        let q = if self.match_case || self.kind != FindKind::Fuzzy {
            q
        } else {
            q.case_insensitive()
        };
        let q = if self.whole_word && self.kind != FindKind::Warning {
            q.whole_word()
        } else {
            q
        };
        q.compile().map_err(|e| e.spanish())
    }

    /// Whether replacements expand `$1` / `${name}`.
    pub fn expands(&self) -> bool {
        self.regex && self.kind == FindKind::Text
    }

    fn text_query(&self) -> Result<SearchQuery, String> {
        let q = if self.regex {
            let q = SearchQuery::regex(self.query.clone());
            let q = if self.advanced { q.advanced() } else { q };
            if self.dot_all {
                q.dot_all()
            } else {
                q
            }
        } else if self.escapes {
            SearchQuery::plain(unescape(&self.query).map_err(|e| format!("Buscar: {e}"))?)
        } else {
            SearchQuery::plain(self.query.clone())
        };
        Ok(if self.match_case {
            q
        } else {
            q.case_insensitive()
        })
    }

    /// The replacement text (escape sequences expanded in plain mode
    /// when enabled).
    pub fn replacement_text(&self) -> Result<String, String> {
        if self.escapes && !self.expands() {
            unescape(&self.replacement).map_err(|e| format!("Reemplazar: {e}"))
        } else {
            Ok(self.replacement.clone())
        }
    }

    /// Identifies what is searched (changing it invalidates highlights).
    pub fn key(&self) -> Search {
        Search {
            replacement: String::new(),
            all_tabs: false,
            ..self.clone()
        }
    }
}

/// Expands `\n` `\r` `\t` `\0` `\\` `\xNN` `\uNNNN` `\u{N…}` in `s`.
pub fn unescape(s: &str) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(e) = it.next() else {
            return Err("«\\» al final del texto".into());
        };
        match e {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '0' => out.push('\0'),
            '\\' => out.push('\\'),
            'x' | 'u' => {
                let braces = e == 'u' && it.peek() == Some(&'{');
                if braces {
                    it.next();
                }
                let want = if e == 'x' { 2 } else { 4 };
                let mut hex = String::new();
                while let Some(&h) = it.peek() {
                    if braces && h == '}' {
                        it.next();
                        break;
                    }
                    if !h.is_ascii_hexdigit() || (!braces && hex.len() == want) || hex.len() == 6 {
                        break;
                    }
                    hex.push(h);
                    it.next();
                }
                if hex.is_empty() || (!braces && hex.len() != want) {
                    return Err(format!("secuencia «\\{e}» incompleta"));
                }
                let v =
                    u32::from_str_radix(&hex, 16).map_err(|_| "secuencia no válida".to_string())?;
                let ch = char::from_u32(v).ok_or_else(|| format!("U+{v:04X} no es un carácter"))?;
                out.push(ch);
            }
            other => return Err(format!("secuencia de escape desconocida «\\{other}»")),
        }
    }
    Ok(out)
}

/// Result of a "find next" through every tab: the tab, the match and
/// whether the search went around.
pub type TabsFindResult = (Option<(u64, Range<u64>)>, bool);

/// Window of the scoped scans ([`scan_scope`]): bytes read per step.
const SCOPE_WINDOW: u64 = 4 << 20;
/// Extra bytes read past a window so a match that starts in it is whole
/// (matches longer than this are cut at the window end).
const SCOPE_OVERLAP: u64 = 1 << 20;
/// Bytes read before a window: look-behind context (`\b`, whole word).
const SCOPE_CONTEXT: u64 = 64;

/// Calls `f` with every match of `m` that starts at or after `from` and
/// lies inside `scope` (it never ends past `scope.end`), in order, until
/// `f` returns false. Reads `scope` in windows through `read`: bounded
/// memory, and never a byte past `scope.end` (a search confined to a
/// selection or the narrowed lines no longer scans to the end of file).
pub fn scan_scope<R: AsRef<[u8]>>(
    read: impl Fn(Range<u64>) -> R,
    m: &Matcher,
    from: u64,
    scope: Range<u64>,
    mut f: impl FnMut(Range<u64>) -> bool,
) {
    let mut cs = from.max(scope.start);
    if cs > scope.end {
        return;
    }
    loop {
        let we = cs.saturating_add(SCOPE_WINDOW).min(scope.end);
        let he = we.saturating_add(SCOPE_OVERLAP).min(scope.end);
        let last = he == scope.end;
        let hs = cs.saturating_sub(SCOPE_CONTEXT);
        let buf = read(hs..he);
        let hay = buf.as_ref();
        let mut at = (cs - hs) as usize;
        let mut next = we;
        while at <= hay.len() {
            let Some((s, e)) = m.find_in(hay, at) else {
                break;
            };
            let r = hs + s as u64..hs + e as u64;
            if r.start >= we && !last {
                break; // found again, whole, in the next window
            }
            if !f(r.clone()) {
                return;
            }
            next = next.max(r.end);
            at = if e == s { e + 1 } else { e };
        }
        if last || next >= scope.end {
            return;
        }
        cs = next;
    }
}

/// First match at or after `from` inside `scope` ([`scan_scope`]).
pub fn find_next_in<R: AsRef<[u8]>>(
    read: impl Fn(Range<u64>) -> R,
    m: &Matcher,
    from: u64,
    scope: Range<u64>,
) -> Option<Range<u64>> {
    let mut hit = None;
    scan_scope(read, m, from, scope, |r| {
        hit = Some(r);
        false
    });
    hit
}

/// Last match starting before `before` inside `scope` ([`scan_scope`]).
pub fn find_prev_in<R: AsRef<[u8]>>(
    read: impl Fn(Range<u64>) -> R,
    m: &Matcher,
    before: u64,
    scope: Range<u64>,
) -> Option<Range<u64>> {
    let mut hit = None;
    scan_scope(read, m, scope.start, scope, |r| {
        if r.start < before {
            hit = Some(r);
            true
        } else {
            false
        }
    });
    hit
}

/// "Find next / previous" through the open tabs: the current one from the
/// caret, then the others in tab order, then the start of the current one.
pub struct TabsFindJob {
    rx: Receiver<TabsFindResult>,
}

impl TabsFindJob {
    /// `tabs`: `(tab id, snapshot, scope)` starting with the current tab,
    /// where `scope` confines the search to the narrowed lines of that tab;
    /// `from`: the caret offset in it.
    pub fn spawn(
        ctx: &egui::Context,
        tabs: Vec<TabToSearch>,
        m: Matcher,
        from: u64,
        backwards: bool,
    ) -> TabsFindJob {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let res = find_in_tabs(&tabs, &m, from, backwards);
            let _ = tx.send(res);
            ctx.request_repaint();
        });
        TabsFindJob { rx }
    }

    pub fn poll(&self) -> Option<TabsFindResult> {
        self.rx.try_recv().ok()
    }
}

/// A tab for [`TabsFindJob`]: id, snapshot and the narrowed bytes, if any.
pub type TabToSearch = (u64, myedit_core::Snapshot, Option<Range<u64>>);

/// Next / previous match in one tab, inside its scope when narrowed.
fn find_in_tab(
    snap: &myedit_core::Snapshot,
    scope: &Option<Range<u64>>,
    m: &Matcher,
    at: u64,
    backwards: bool,
) -> Option<Range<u64>> {
    match scope {
        None if backwards => snap.find_prev(m, at),
        None => snap.find_next(m, at),
        Some(sc) => {
            let read = |r: Range<u64>| snap.bytes(r);
            if backwards {
                find_prev_in(read, m, at, sc.clone())
            } else {
                find_next_in(read, m, at, sc.clone())
            }
        }
    }
}

/// The search of [`TabsFindJob`] (`tabs[0]` is the current tab).
pub fn find_in_tabs(
    tabs: &[TabToSearch],
    m: &Matcher,
    from: u64,
    backwards: bool,
) -> TabsFindResult {
    let Some((cur, snap, scope)) = tabs.first() else {
        return (None, false);
    };
    if let Some(r) = find_in_tab(snap, scope, m, from, backwards) {
        return (Some((*cur, r)), false);
    }
    let n = tabs.len();
    for k in 1..n {
        let i = if backwards { n - k } else { k };
        let (id, s, scope) = &tabs[i];
        let at = if backwards { s.len() + 1 } else { 0 };
        if let Some(r) = find_in_tab(s, scope, m, at, backwards) {
            return (Some((*id, r)), false);
        }
    }
    let at = if backwards { snap.len() + 1 } else { 0 };
    let wrapped = find_in_tab(snap, scope, m, at, backwards);
    (wrapped.map(|r| (*cur, r)), true)
}

/// Result of a background find: the match and whether the search wrapped
/// around the document end.
pub type FindResult = (Option<Range<u64>>, bool);

/// A running "find next/previous".
pub struct FindJob {
    pub tab: u64,
    pub version: u64,
    rx: Receiver<FindResult>,
}

impl FindJob {
    /// Searches from `from` (forward) or before `from` (backwards), wrapping
    /// around once, on a snapshot in a worker thread.
    pub fn spawn(
        ctx: &egui::Context,
        doc: &mut Document,
        tab: u64,
        m: Matcher,
        from: u64,
        backwards: bool,
    ) -> FindJob {
        let snap = doc.snapshot();
        let version = doc.version();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let len = snap.len();
            let res = if backwards {
                match snap.find_prev(&m, from) {
                    Some(r) => (Some(r), false),
                    None if from < len => (snap.find_prev(&m, len + 1), true),
                    None => (None, false),
                }
            } else {
                match snap.find_next(&m, from) {
                    Some(r) => (Some(r), false),
                    None if from > 0 => (snap.find_next(&m, 0), true),
                    None => (None, false),
                }
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
        FindJob { tab, version, rx }
    }

    /// Like [`FindJob::spawn`] but only matches inside `scope` count
    /// ("Buscar solo en la selección"); wraps around inside it.
    pub fn spawn_scoped(
        ctx: &egui::Context,
        doc: &mut Document,
        tab: u64,
        m: Matcher,
        from: u64,
        backwards: bool,
        scope: Range<u64>,
    ) -> FindJob {
        let snap = doc.snapshot();
        let version = doc.version();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let (s, e) = (scope.start, scope.end);
            let inside = |r: &Range<u64>| r.start >= s && r.end <= e;
            let res = if backwards {
                let from = from.clamp(s, e);
                match snap.find_prev(&m, from).filter(inside) {
                    Some(r) => (Some(r), false),
                    None => (snap.find_prev(&m, e).filter(inside), true),
                }
            } else {
                let from = from.clamp(s, e);
                match snap.find_next(&m, from).filter(inside) {
                    Some(r) => (Some(r), false),
                    None => (snap.find_next(&m, s).filter(inside), true),
                }
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
        FindJob { tab, version, rx }
    }

    /// The result, once available.
    pub fn poll(&self) -> Option<FindResult> {
        self.rx.try_recv().ok()
    }
}

/// A running "replace all": matches and the new piece table are computed on
/// a snapshot in a worker; the result is applied in O(1) on the UI thread.
pub struct ReplaceJob {
    pub tab: u64,
    total: u64,
    progress: Arc<ReplaceProgress>,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Option<ReplacePlan>>,
}

impl ReplaceJob {
    pub fn spawn(
        ctx: &egui::Context,
        doc: &mut Document,
        tab: u64,
        m: Matcher,
        replacement: String,
    ) -> ReplaceJob {
        let snap = doc.snapshot_for_replace();
        let total = snap.len();
        let progress = Arc::new(ReplaceProgress::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (p, c, ctx) = (Arc::clone(&progress), Arc::clone(&cancel), ctx.clone());
        thread::spawn(move || {
            let plan = snap.plan_replace_all_tracked(&m, &replacement, Some(&c), &p);
            let _ = tx.send(plan);
            ctx.request_repaint();
        });
        ReplaceJob {
            tab,
            total,
            progress,
            cancel,
            rx,
        }
    }

    /// `Some(plan)` when finished (`Some(None)` if cancelled).
    pub fn poll(&self) -> Option<Option<ReplacePlan>> {
        match self.rx.try_recv() {
            Ok(p) => Some(p),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(None),
        }
    }

    /// Fraction of the document scanned.
    pub fn progress(&self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            (self.progress.scanned() as f64 / self.total as f64).min(1.0) as f32
        }
    }

    /// Status text: searching with the fraction scanned, then applying.
    pub fn label(&self) -> String {
        match self.progress.phase() {
            ReplacePhase::Searching => {
                format!("Reemplazando: buscando… {:.0} %", self.progress() * 100.0)
            }
            ReplacePhase::Applying | ReplacePhase::Done => "Reemplazando: aplicando…".into(),
        }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// If `selected` is exactly one match of `m`, the text that replaces it
/// (with `$1`/`${name}` expanded in regex mode).
pub fn replacement_for(
    m: &Matcher,
    selected: &str,
    replacement: &str,
    regex: bool,
) -> Option<String> {
    if selected.is_empty() {
        return None;
    }
    let mut tiny = Document::from_text(selected);
    let len = tiny.byte_len();
    if tiny.find_next(m, 0) != Some(0..len) {
        return None;
    }
    if !regex {
        return Some(replacement.to_string());
    }
    tiny.replace_all(m, replacement).ok()?;
    Some(tiny.text(0..tiny.byte_len()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(q: &str, regex: bool, case: bool) -> Matcher {
        Search {
            query: q.into(),
            regex,
            match_case: case,
            ..Search::default()
        }
        .matcher()
        .unwrap()
    }

    #[test]
    fn compile_errors_are_spanish() {
        assert!(Search::default().matcher().unwrap_err().contains("Escribe"));
        let e = Search {
            query: "(".into(),
            regex: true,
            ..Search::default()
        }
        .matcher()
        .unwrap_err();
        assert!(e.starts_with("Expresión regular no válida"));
    }

    #[test]
    fn single_replacement() {
        assert_eq!(
            replacement_for(&search("hola", false, false), "HOLA", "adiós", false).as_deref(),
            Some("adiós")
        );
        assert_eq!(
            replacement_for(&search("hola", false, true), "HOLA", "x", false),
            None
        );
        assert_eq!(
            replacement_for(&search("hola", false, false), "hola!", "x", false),
            None
        );
        let re = search(r"(\w+)@(\w+)", true, true);
        assert_eq!(
            replacement_for(&re, "ana@casa", "$2:$1", true).as_deref(),
            Some("casa:ana")
        );
        assert_eq!(replacement_for(&re, "", "x", true), None);
    }

    #[test]
    fn background_replace_all_applies_as_one_step() {
        let ctx = egui::Context::default();
        let mut doc = Document::from_text("uno dos uno");
        let job = ReplaceJob::spawn(&ctx, &mut doc, 1, search("uno", false, true), "1".into());
        let plan = loop {
            if let Some(p) = job.poll() {
                break p.unwrap();
            }
            std::thread::yield_now();
        };
        assert_eq!(job.progress(), 1.0);
        assert_eq!(doc.apply_replace_plan(plan).unwrap(), 2);
        assert_eq!(doc.text(0..doc.byte_len()), "1 dos 1");
        doc.undo();
        assert_eq!(doc.text(0..doc.byte_len()), "uno dos uno");
        let job = ReplaceJob::spawn(&ctx, &mut doc, 1, search("uno", false, true), "1".into());
        job.cancel();
        let r = loop {
            if let Some(p) = job.poll() {
                break p;
            }
            std::thread::yield_now();
        };
        // Either cancelled before scanning or finished first.
        if let Some(plan) = r {
            assert_eq!(plan.count(), 2);
        }
    }

    #[test]
    fn background_find_wraps_around() {
        let ctx = egui::Context::default();
        let mut doc = Document::from_text("uno dos uno");
        let m = search("uno", false, true);
        let job = FindJob::spawn(&ctx, &mut doc, 1, m.clone(), 9, false);
        let res = loop {
            if let Some(r) = job.poll() {
                break r;
            }
            std::thread::yield_now();
        };
        assert_eq!(res, (Some(0..3), true));
        let job = FindJob::spawn(&ctx, &mut doc, 1, m, 8, true);
        let res = loop {
            if let Some(r) = job.poll() {
                break r;
            }
            std::thread::yield_now();
        };
        assert_eq!(res, (Some(0..3), false));
    }
}

#[cfg(test)]
mod escape_tests {
    use super::*;

    #[test]
    fn escapes_expand_and_errors_are_spanish() {
        assert_eq!(unescape(r"a\tb\nc\\d").unwrap(), "a\tb\nc\\d");
        assert_eq!(unescape(r"\x41\u00f1\u{1F600}").unwrap(), "Añ😀");
        assert!(unescape(r"\q").unwrap_err().contains("desconocida"));
        assert!(unescape(r"\x4").is_err());
        assert!(unescape("fin\\").is_err());
        let s = Search {
            query: r"uno\tdos".into(),
            replacement: r"\n".into(),
            escapes: true,
            match_case: true,
            ..Search::default()
        };
        let mut doc = Document::from_text("x uno\tdos y");
        assert_eq!(doc.find_next(&s.matcher().unwrap(), 0), Some(2..9));
        assert_eq!(s.replacement_text().unwrap(), "\n");
        let _ = doc.snapshot();
    }

    #[test]
    fn find_through_tabs_in_order_and_wraps() {
        let mut a = Document::from_text("aguja uno");
        let mut b = Document::from_text("nada");
        let mut c = Document::from_text("x aguja");
        let tabs = vec![
            (1, a.snapshot(), None),
            (2, b.snapshot(), None),
            (3, c.snapshot(), None),
        ];
        let m = SearchQuery::plain("aguja").compile().unwrap();
        assert_eq!(find_in_tabs(&tabs, &m, 1, false), (Some((3, 2..7)), false));
        assert_eq!(find_in_tabs(&tabs, &m, 0, false), (Some((1, 0..5)), false));
        assert_eq!(find_in_tabs(&tabs, &m, 9, true), (Some((1, 0..5)), false));
        assert_eq!(find_in_tabs(&tabs, &m, 0, true), (Some((3, 2..7)), false));
        let tabs1 = vec![(1, a.snapshot(), None)];
        assert_eq!(find_in_tabs(&tabs1, &m, 3, false), (Some((1, 0..5)), true));
    }

    /// "Find in all tabs" searched the hidden text of narrowed tabs, so the
    /// following Replace edited outside the narrowing (finding H2).
    #[test]
    fn find_through_tabs_stays_inside_narrowing() {
        let mut a = Document::from_text("aguja\nlibre\naguja\n");
        let mut b = Document::from_text("aguja\nx aguja\n");
        let m = SearchQuery::plain("aguja").compile().unwrap();
        // Tab 1 narrowed to its second line, tab 2 to "x agu".
        let tabs = vec![
            (1, a.snapshot(), Some(6..11)),
            (2, b.snapshot(), Some(6..11)),
        ];
        assert_eq!(find_in_tabs(&tabs, &m, 0, false), (None, true));
        assert_eq!(find_in_tabs(&tabs, &m, 6, true), (None, true));
        let tabs = vec![
            (1, a.snapshot(), Some(6..18)),
            (2, b.snapshot(), Some(6..13)),
        ];
        assert_eq!(
            find_in_tabs(&tabs, &m, 0, false),
            (Some((1, 12..17)), false)
        );
        assert_eq!(
            find_in_tabs(&tabs, &m, 13, false),
            (Some((2, 8..13)), false)
        );
        assert_eq!(
            find_in_tabs(&tabs, &m, 13, true),
            (Some((1, 12..17)), false)
        );
        assert_eq!(find_in_tabs(&tabs, &m, 12, true), (Some((2, 8..13)), false));
    }

    /// The scoped scan never reads past the scope, finds matches across
    /// its windows exactly once and agrees with the whole-document search.
    #[test]
    fn scoped_scan_is_bounded_and_complete() {
        let unit = "abc aguja ";
        let n = (2 * SCOPE_WINDOW as usize + 777) / unit.len();
        let text = unit.repeat(n) + "aguja";
        let doc = Document::from_text(&text);
        let len = doc.byte_len();
        let m = SearchQuery::plain("aguja").compile().unwrap();
        let scope = 3..len - 5; // the last "aguja" is outside
        let max_read = std::cell::Cell::new(0u64);
        let read = |r: Range<u64>| {
            assert!(r.end <= scope.end, "read past the scope: {r:?}");
            max_read.set(max_read.get().max(r.end - r.start));
            doc.bytes(r)
        };
        let mut found = Vec::new();
        scan_scope(read, &m, 0, scope.clone(), |r| {
            found.push(r);
            true
        });
        let mut all = Vec::new();
        let mut at = 0;
        while let Some(r) = doc.find_next(&m, at) {
            at = r.end;
            if r.start >= scope.start && r.end <= scope.end {
                all.push(r);
            }
        }
        assert_eq!(found.len(), n);
        assert_eq!(found, all);
        assert!(max_read.get() <= SCOPE_WINDOW + SCOPE_OVERLAP + SCOPE_CONTEXT);
        // Regex look-behind context and empty matches.
        let re = SearchQuery::regex(r"\baguja").compile().unwrap();
        let d2 = Document::from_text("xaguja aguja");
        assert_eq!(find_next_in(|r| d2.bytes(r), &re, 0, 1..12), Some(7..12));
        let e = SearchQuery::regex("^").compile().unwrap();
        let d3 = Document::from_text("a\nb\nc");
        let mut hits = Vec::new();
        scan_scope(
            |r| d3.bytes(r),
            &e,
            0,
            2..5,
            |r| {
                hits.push(r);
                true
            },
        );
        assert_eq!(hits, vec![2..2, 4..4]);
        assert_eq!(find_prev_in(|r| d2.bytes(r), &m, 12, 0..12), Some(7..12));
        assert_eq!(find_prev_in(|r| d2.bytes(r), &m, 7, 0..12), Some(1..6));
    }
}
