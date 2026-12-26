//! Window and help features without UI (the UI is `winhelp_ui.rs`):
//!
//! * [`WindowSettings`]: window position, size and state remembered
//!   between runs, the start window, the tray icon, the favorites bar;
//! * favorites: files kept at hand in *Archivo › Favoritos* and the bar;
//! * [`ActiveString`]: patterns that make a piece of text a link (web
//!   addresses, e-mail, `myedit://` links, paths with a line number) and
//!   where it leads;
//! * the help topics (`docs/help.md`, built into the program) and their
//!   search;
//! * the feedback report (no network: copied or saved by the user).

use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Most favorites kept.
pub const MAX_FAVORITES: usize = 100;

/// Smallest window size restored (the window's own minimum).
pub const MIN_WINDOW: [f32; 2] = [420.0, 260.0];
/// Size of a first start.
pub const DEFAULT_WINDOW: [f32; 2] = [1100.0, 720.0];

fn yes() -> bool {
    true
}

/// `settings.json`, `window`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowSettings {
    /// Reopen the window where and how it was (position, size, maximized).
    #[serde(default = "yes")]
    pub remember: bool,
    /// Top-left corner of the window (points), when last closed.
    pub pos: Option<[f32; 2]>,
    /// Inner size (points) of the restored (not maximized) window.
    pub size: Option<[f32; 2]>,
    pub maximized: bool,
    /// Show the start window when the program starts without files.
    #[serde(default = "yes")]
    pub start_window: bool,
    /// Windows: icon in the notification area; minimizing hides the
    /// window there.
    pub tray: bool,
    /// The favorites bar under the menu.
    pub favorites_bar: bool,
    /// Keys this version does not know: kept and written back on save.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for WindowSettings {
    fn default() -> Self {
        WindowSettings {
            remember: true,
            pos: None,
            size: None,
            maximized: false,
            start_window: true,
            tray: false,
            favorites_bar: false,
            extra: serde_json::Map::new(),
        }
    }
}

/// How the window opens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub pos: Option<[f32; 2]>,
    pub size: [f32; 2],
    pub maximized: bool,
}

fn finite(v: [f32; 2]) -> bool {
    v.iter().all(|x| x.is_finite())
}

impl WindowSettings {
    /// Where the window opens. `visible(pos)` tells whether a point (in
    /// points) is on some monitor: a position left on a monitor that is
    /// gone is dropped (the system then places the window).
    pub fn placement(&self, visible: &dyn Fn([f32; 2]) -> bool) -> Placement {
        if !self.remember {
            return Placement {
                pos: None,
                size: DEFAULT_WINDOW,
                maximized: false,
            };
        }
        let size = self
            .size
            .filter(|s| finite(*s))
            .map_or(DEFAULT_WINDOW, |[w, h]| {
                [
                    w.clamp(MIN_WINDOW[0], 16384.0),
                    h.clamp(MIN_WINDOW[1], 16384.0),
                ]
            });
        // The title bar (a bit inside the corner) must be reachable.
        let pos = self
            .pos
            .filter(|p| finite(*p) && visible([p[0] + 40.0, p[1] + 10.0]));
        Placement {
            pos,
            size,
            maximized: self.maximized,
        }
    }

    /// Records the window as it is now. Minimized windows are not
    /// recorded; a maximized one keeps its restored size and position.
    /// True when something changed.
    pub fn record(
        &mut self,
        outer_min: Option<[f32; 2]>,
        inner_size: Option<[f32; 2]>,
        maximized: bool,
        minimized: bool,
    ) -> bool {
        if !self.remember || minimized {
            return false;
        }
        let before = (self.pos, self.size, self.maximized);
        self.maximized = maximized;
        if !maximized {
            if let Some(p) = outer_min.filter(|p| finite(*p)) {
                self.pos = Some(p.map(f32::round));
            }
            if let Some(s) = inner_size.filter(|s| finite(*s) && s[0] >= 1.0 && s[1] >= 1.0) {
                self.size = Some(s.map(f32::round));
            }
        }
        before != (self.pos, self.size, self.maximized)
    }
}

// ----------------------------------------------------------------------
// Favorites
// ----------------------------------------------------------------------

/// Adds `path` at the end of the favorites. False if it was already there
/// (or the list is full).
pub fn add_favorite(list: &mut Vec<PathBuf>, path: &Path) -> bool {
    if list.iter().any(|p| p == path) || list.len() >= MAX_FAVORITES {
        return false;
    }
    list.push(path.to_path_buf());
    true
}

/// Moves favorite `i` one place up (`up`) or down.
pub fn move_favorite(list: &mut [PathBuf], i: usize, up: bool) -> bool {
    let j = if up { i.checked_sub(1) } else { Some(i + 1) };
    match j.filter(|j| *j < list.len() && i < list.len()) {
        Some(j) => {
            list.swap(i, j);
            true
        }
        None => false,
    }
}

/// Label of a favorite: its file name (the full path for roots).
pub fn favorite_label(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

// ----------------------------------------------------------------------
// Active strings
// ----------------------------------------------------------------------

/// A pattern that turns text into a link: `pattern` (regular expression)
/// and `target` with `$0` (the whole match), `$1`… (groups).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveString {
    pub name: String,
    pub pattern: String,
    pub target: String,
    #[serde(default = "yes")]
    pub enabled: bool,
}

impl ActiveString {
    fn new(name: &str, pattern: &str, target: &str) -> ActiveString {
        ActiveString {
            name: name.into(),
            pattern: pattern.into(),
            target: target.into(),
            enabled: true,
        }
    }
}

/// The predefined active strings (also "Restaurar predeterminadas").
pub fn default_active_strings() -> Vec<ActiveString> {
    vec![
        ActiveString::new(
            "Dirección web",
            r#"https?://[^\s<>"'`]*[^\s<>"'`.,;:!?)\]}]"#,
            "$0",
        ),
        ActiveString::new("Enlace de My Edit", r#"myedit://[^\s<>"'`]+"#, "$0"),
        ActiveString::new(
            "Correo electrónico",
            r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+",
            "mailto:$0",
        ),
        ActiveString::new(
            "Ruta de Windows con línea",
            r#"[A-Za-z]:[\\/][^\s:*?"<>|]+(?::\d+(?::\d+)?)?"#,
            "$0",
        ),
        ActiveString::new(
            "Ruta absoluta con línea",
            r"(?:^|[\s(\[=])(/[\w.\-/]+(?::\d+(?::\d+)?)?)",
            "$1",
        ),
    ]
}

/// What a target opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// In the browser / mail program (`http`, `https`, `mailto`).
    External(String),
    /// A file in the editor, optionally at a 1-based line and column.
    File {
        path: PathBuf,
        line: Option<u64>,
        col: Option<u64>,
    },
}

/// Classifies an expanded target. Only web and mail addresses go to the
/// system; `myedit://`/`file://` links and absolute paths open here.
pub fn classify(target: &str) -> Result<Target, String> {
    let t = target.trim();
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
    {
        if t.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!("Dirección no válida: {t}"));
        }
        return Ok(Target::External(t.to_string()));
    }
    if myedit_shell::uri::is_uri(t) {
        let u = myedit_shell::uri::parse(t)?;
        return Ok(Target::File {
            path: u.path,
            line: u.line,
            col: u.col,
        });
    }
    // `ruta:línea[:columna]` is split even when the file does not exist
    // (opening it then reports that).
    let whole = Path::new(t);
    let f = crate::instance::split_position(whole, &|p: &Path| {
        // Never asks a server named in the text whether the file exists.
        p != whole || (!myedit_lsp::remote::is_remote(p) && p.exists())
    });
    if f.path.is_absolute() {
        return Ok(Target::File {
            path: f.path,
            line: f.line,
            col: f.col,
        });
    }
    Err(format!("No se sabe abrir «{t}»"))
}

/// The active string of `line` that contains byte `at` (or ends there):
/// the first one of the list that matches. Returns the match and its
/// expanded target. Invalid patterns are skipped.
pub fn find_at(list: &[ActiveString], line: &str, at: usize) -> Option<(Range<usize>, String)> {
    for a in list.iter().filter(|a| a.enabled) {
        let Ok(re) = regex::Regex::new(&a.pattern) else {
            continue;
        };
        for caps in re.captures_iter(line) {
            let m = caps.get(0)?;
            // The link is the last group that took part (the whole match
            // for patterns without groups).
            let span = (1..caps.len())
                .rev()
                .find_map(|i| caps.get(i))
                .unwrap_or(m)
                .range();
            if m.start() <= at && at <= m.end() {
                let mut out = String::new();
                caps.expand(&a.target, &mut out);
                return Some((span, out));
            }
            if m.start() > at {
                break;
            }
        }
    }
    None
}

/// Checks a pattern and a target (the "Cadenas activas" dialog).
pub fn validate(a: &ActiveString) -> Result<(), String> {
    if a.name.trim().is_empty() {
        return Err("Falta el nombre".into());
    }
    regex::Regex::new(&a.pattern).map_err(|e| format!("Expresión no válida: {e}"))?;
    if a.target.trim().is_empty() {
        return Err("Falta el destino".into());
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Help
// ----------------------------------------------------------------------

/// The user guide, built into the program.
pub const HELP_MD: &str = include_str!("../../../docs/help.md");

/// One `## ` section of the guide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Topic {
    pub title: String,
    pub body: String,
}

/// The sections of `md` (text before the first `## ` is the first topic,
/// titled by the `# ` heading).
pub fn topics(md: &str) -> Vec<Topic> {
    let mut out: Vec<Topic> = Vec::new();
    let mut cur = Topic {
        title: String::new(),
        body: String::new(),
    };
    for line in md.lines() {
        if let Some(t) = line.strip_prefix("## ") {
            if !cur.title.is_empty() || !cur.body.trim().is_empty() {
                out.push(cur);
            }
            cur = Topic {
                title: t.trim().to_string(),
                body: String::new(),
            };
        } else if let Some(t) = line.strip_prefix("# ").filter(|_| cur.title.is_empty()) {
            cur.title = t.trim().to_string();
        } else {
            cur.body += line;
            cur.body.push('\n');
        }
    }
    if !cur.title.is_empty() || !cur.body.trim().is_empty() {
        out.push(cur);
    }
    for t in &mut out {
        t.body = t.body.trim().to_string();
    }
    out
}

/// Lower case without accents, for searching Spanish text.
pub fn fold(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            c => c,
        })
        .collect()
}

/// Topics containing every word of `query` (title matches first). An
/// empty query lists every topic.
pub fn search(topics: &[Topic], query: &str) -> Vec<usize> {
    let words: Vec<String> = fold(query).split_whitespace().map(String::from).collect();
    let mut hits: Vec<(usize, usize)> = Vec::new();
    for (i, t) in topics.iter().enumerate() {
        let title = fold(&t.title);
        let body = fold(&t.body);
        if words.iter().all(|w| title.contains(w) || body.contains(w)) {
            let in_title = words.iter().filter(|w| title.contains(*w)).count();
            hits.push((usize::MAX - in_title, i));
        }
    }
    hits.sort();
    hits.into_iter().map(|(_, i)| i).collect()
}

/// Command ids written in the guide as `` `menu.command` ``.
#[cfg(test)]
pub fn mentioned_ids(md: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for (k, part) in md.split('`').enumerate() {
        let is_id = k % 2 == 1
            && part.contains('.')
            && !part.contains(' ')
            && part
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == '.' || c == '_')
            && part.split('.').all(|s| !s.is_empty())
            && !part.ends_with(".md")
            && !part.ends_with(".json");
        if is_id && !out.contains(&part) {
            out.push(part);
        }
    }
    out
}

// ----------------------------------------------------------------------
// Feedback
// ----------------------------------------------------------------------

/// The system the program runs on, for the feedback report.
pub fn system_description() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// The text of a feedback report: the user's message and what helps to
/// reproduce it (version and system; never file names or contents).
pub fn feedback_report(kind: &str, message: &str, version: &str, system: &str) -> String {
    format!(
        "Tipo: {kind}\nVersión: My Edit {version}\nSistema: {system}\n\n{}\n",
        message.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_restores_and_drops_lost_positions() {
        let mut w = WindowSettings::default();
        let p = w.placement(&|_| true);
        assert_eq!(p.size, DEFAULT_WINDOW);
        assert_eq!(p.pos, None);
        assert!(w.record(Some([100.4, 50.0]), Some([800.0, 600.0]), false, false));
        assert!(!w.record(Some([100.4, 50.0]), Some([800.0, 600.0]), false, false));
        let p = w.placement(&|_| true);
        assert_eq!(p.pos, Some([100.0, 50.0]));
        assert_eq!(p.size, [800.0, 600.0]);
        assert_eq!(w.placement(&|_| false).pos, None, "monitor gone");
        // Maximized: the restored geometry is kept.
        assert!(w.record(Some([-8.0, -8.0]), Some([1920.0, 1000.0]), true, false));
        assert_eq!(w.size, Some([800.0, 600.0]));
        assert!(w.placement(&|_| true).maximized);
        // Minimized: nothing recorded.
        assert!(!w.record(Some([0.0, 0.0]), Some([10.0, 10.0]), false, true));
        // Tiny or broken sizes are clamped.
        w.size = Some([10.0, f32::NAN]);
        assert_eq!(w.placement(&|_| true).size, DEFAULT_WINDOW);
        w.size = Some([10.0, 10.0]);
        assert_eq!(w.placement(&|_| true).size, MIN_WINDOW);
        // Off: nothing restored or recorded.
        w.remember = false;
        assert_eq!(w.placement(&|_| true).pos, None);
        assert!(!w.record(Some([1.0, 1.0]), Some([500.0, 500.0]), false, false));
    }

    #[test]
    fn window_settings_read_leniently() {
        let w: WindowSettings = serde_json::from_str(r#"{"tray": true, "x": 1}"#).unwrap();
        assert!(w.tray && w.remember && w.start_window);
        assert_eq!(w.extra.get("x"), Some(&serde_json::json!(1)));
    }

    #[test]
    fn favorites_list() {
        let mut l = Vec::new();
        assert!(add_favorite(&mut l, Path::new("/a/uno.txt")));
        assert!(add_favorite(&mut l, Path::new("/b/dos.txt")));
        assert!(!add_favorite(&mut l, Path::new("/a/uno.txt")));
        assert!(move_favorite(&mut l, 1, true));
        assert_eq!(l[0], Path::new("/b/dos.txt"));
        assert!(!move_favorite(&mut l, 0, true));
        assert!(!move_favorite(&mut l, 1, false));
        assert_eq!(favorite_label(&l[0]), "dos.txt");
        for i in 0..MAX_FAVORITES {
            add_favorite(&mut l, Path::new(&format!("/c/{i}")));
        }
        assert_eq!(l.len(), MAX_FAVORITES);
    }

    #[test]
    fn active_strings_find_the_link_under_the_caret() {
        let l = default_active_strings();
        for a in &l {
            validate(a).unwrap();
        }
        let line = "ver https://example.com/a?b=1. o escribe a ana.p@correo.es ya";
        let (r, t) = find_at(&l, line, 10).unwrap();
        assert_eq!(&line[r], "https://example.com/a?b=1");
        assert_eq!(t, "https://example.com/a?b=1");
        let at = line.find("ana").unwrap() + 2;
        assert_eq!(find_at(&l, line, at).unwrap().1, "mailto:ana.p@correo.es");
        assert_eq!(find_at(&l, line, 1), None);
        // Caret right after the link still counts.
        let end = line.find(". o").unwrap();
        assert!(find_at(&l, line, end).is_some());

        let line = r"error en C:\proy\src\main.rs:12:5 y en /home/u/a.rs:3";
        let at = line.find("main").unwrap();
        assert_eq!(
            find_at(&l, line, at).unwrap().1,
            r"C:\proy\src\main.rs:12:5"
        );
        let at = line.find("/home").unwrap() + 3;
        assert_eq!(find_at(&l, line, at).unwrap().1, "/home/u/a.rs:3");
        let line = "abre myedit:///C:/x/y.txt:4 ahora";
        assert_eq!(find_at(&l, line, 8).unwrap().1, "myedit:///C:/x/y.txt:4");

        // Disabled and broken patterns are skipped; groups expand.
        let custom = vec![
            ActiveString::new("roto", "(", "$0"),
            ActiveString {
                enabled: false,
                ..ActiveString::new("off", "caso", "x")
            },
            ActiveString::new("caso", r"CAS-(\d+)", "https://example.com/caso/$1"),
        ];
        let (r, t) = find_at(&custom, "ver CAS-42 hoy", 6).unwrap();
        assert_eq!(r, 8..10, "the last group is the link");
        assert_eq!(t, "https://example.com/caso/42");
        assert!(validate(&custom[0]).is_err());
    }

    #[test]
    fn targets_are_classified() {
        assert_eq!(
            classify("https://example.com"),
            Ok(Target::External("https://example.com".into()))
        );
        assert!(matches!(classify("mailto:a@b.es"), Ok(Target::External(_))));
        assert!(classify("javascript:alert(1)").is_err());
        assert!(classify("relativo.txt").is_err());
        let abs = if cfg!(windows) {
            r"C:\no\existe.txt:7"
        } else {
            "/no/existe.txt:7"
        };
        match classify(abs).unwrap() {
            Target::File { line, .. } => assert_eq!(line, Some(7)),
            t => panic!("{t:?}"),
        }
        let link = if cfg!(windows) {
            "myedit:///C:/x/y.txt:4:2"
        } else {
            "myedit:///x/y.txt:4:2"
        };
        match classify(link).unwrap() {
            Target::File { line, col, .. } => assert_eq!((line, col), (Some(4), Some(2))),
            t => panic!("{t:?}"),
        }
    }

    #[test]
    fn help_topics_and_search() {
        let t = topics(HELP_MD);
        assert!(t.len() >= 10, "{}", t.len());
        assert!(t.iter().all(|t| !t.title.is_empty() && !t.body.is_empty()));
        let all = search(&t, "");
        assert_eq!(all.len(), t.len());
        let hits = search(&t, "IMPRESIÓN pdf");
        assert!(!hits.is_empty());
        assert!(
            fold(&t[hits[0]].title).contains("imprim"),
            "{}",
            t[hits[0]].title
        );
        assert!(search(&t, "palabraquenoexiste").is_empty());
        assert_eq!(fold("Ñandú ÁRBOL"), "ñandu arbol");
        let small = topics("# Guía\nintro\n## Uno\nabc\n## Dos\nxyz abc\n");
        assert_eq!(small[0].title, "Guía");
        assert_eq!(search(&small, "dos"), [2]);
        assert_eq!(search(&small, "abc"), [1, 2]);
        assert_eq!(
            mentioned_ids("usa `file.print` o `Ctrl+P`, `settings.json` y `a b.c`"),
            ["file.print"]
        );
    }

    #[test]
    fn feedback_has_no_file_details() {
        let r = feedback_report("Error", "  falla al abrir\n", "0.5.0", "windows x86_64");
        assert!(r.starts_with("Tipo: Error\nVersión: My Edit 0.5.0\nSistema: windows x86_64\n"));
        assert!(r.ends_with("falla al abrir\n"));
    }
}
