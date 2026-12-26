//! Tag Jump (F10): finds `file:line[:col]` references in a line of text:
//! grep / ripgrep output, GCC / Clang / Go / TypeScript errors, rustc's
//! `--> file:line:col`, MSVC / EmEditor grep `file(line[,col])`, Python
//! tracebacks (`File "x.py", line 12`) and Node / Java stack frames.

use std::sync::OnceLock;

use regex::Regex;

/// A reference to a place in a file. `line` and `col` are 1-based.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagRef {
    pub path: String,
    pub line: u64,
    pub col: Option<u64>,
    /// Byte range of the whole reference in the line.
    pub span: std::ops::Range<usize>,
}

fn patterns() -> &'static [Regex] {
    static P: OnceLock<Vec<Regex>> = OnceLock::new();
    P.get_or_init(|| {
        [
            // Python traceback.
            r#"File "(?P<p>[^"]+)", line (?P<l>\d+)"#,
            // MSVC / EmEditor: path(line) or path(line,col), path may have
            // spaces when it starts the line (C:\Program Files\x.h(3): ...).
            r#"^\s*(?P<p>(?:[A-Za-z]:)?[^:"<>|*?()\t]+?)\((?P<l>\d+)(?:,(?P<c>\d+))?\)"#,
            // Same inside text (Java frames "(Main.java:12)" are below).
            r#"(?P<p>(?:[A-Za-z]:)?[^\s:"'<>|*?()]+)\((?P<l>\d+)(?:,(?P<c>\d+))?\)"#,
            // path:line[:col] (grep -n, gcc, rustc "-->", go, tsc, node).
            r#"(?P<p>(?:[A-Za-z]:[\\/])?[^\s:"'<>|*?()\[\]]+):(?P<l>\d+)(?::(?P<c>\d+))?"#,
        ]
        .iter()
        .map(|p| Regex::new(p).expect("valid tag jump pattern"))
        .collect()
    })
}

/// Every reference in `line`, the one under (or nearest to) byte `caret`
/// first; duplicates removed.
pub fn find_refs(line: &str, caret: usize) -> Vec<TagRef> {
    let mut out: Vec<TagRef> = Vec::new();
    for re in patterns() {
        for c in re.captures_iter(line) {
            let (Some(p), Some(l)) = (c.name("p"), c.name("l")) else {
                continue;
            };
            let Ok(ln) = l.as_str().parse::<u64>() else {
                continue;
            };
            let path = p.as_str().trim().trim_start_matches("file://").to_string();
            if path.is_empty() || ln == 0 || path.chars().all(|ch| ch.is_ascii_digit()) {
                continue;
            }
            let m = c.get(0).unwrap();
            let r = TagRef {
                path,
                line: ln,
                col: c
                    .name("c")
                    .and_then(|c| c.as_str().parse().ok())
                    .filter(|&c| c > 0),
                span: p.start()..m.end(),
            };
            if !out.iter().any(|o| o.path == r.path && o.line == r.line) {
                out.push(r);
            }
        }
    }
    let dist = |r: &TagRef| {
        if r.span.contains(&caret) || r.span.end == caret {
            0
        } else if caret < r.span.start {
            r.span.start - caret
        } else {
            caret - r.span.end
        }
    };
    // Stable: equal distances keep the pattern priority.
    out.sort_by_key(dist);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(line: &str) -> (String, u64, Option<u64>) {
        let r = find_refs(line, 0).into_iter().next().expect(line);
        (r.path, r.line, r.col)
    }

    #[test]
    fn compiler_and_grep_formats() {
        assert_eq!(
            first("src/main.rs:12:5: error"),
            ("src/main.rs".into(), 12, Some(5))
        );
        assert_eq!(
            first("   --> crates/app/src/x.rs:7:13"),
            ("crates/app/src/x.rs".into(), 7, Some(13))
        );
        assert_eq!(
            first("notas.txt:3:hola: mundo"),
            ("notas.txt".into(), 3, None)
        );
        assert_eq!(
            first(r"C:\proj\a.c:40:2: warning: x"),
            (r"C:\proj\a.c".into(), 40, Some(2))
        );
        assert_eq!(
            first(r"C:\Program Files\x\y.h(118): error C2065: 'z'"),
            (r"C:\Program Files\x\y.h".into(), 118, None)
        );
        assert_eq!(
            first("main.cpp(9,17): error"),
            ("main.cpp".into(), 9, Some(17))
        );
        assert_eq!(
            first(r#"  File "C:\py\app.py", line 31, in <module>"#),
            (r"C:\py\app.py".into(), 31, None)
        );
        assert_eq!(
            first("    at run (/home/ana/app/índice.js:5:10)"),
            ("/home/ana/app/índice.js".into(), 5, Some(10))
        );
        assert_eq!(
            first("\tat com.x.Main.go(Main.java:12)"),
            ("Main.java".into(), 12, None)
        );
        assert_eq!(
            first("./cmd/main.go:3:1: syntax error"),
            ("./cmd/main.go".into(), 3, Some(1))
        );
    }

    #[test]
    fn nearest_to_caret_and_nothing_found() {
        let line = "a.rs:1:1 y b.rs:2:2";
        assert_eq!(find_refs(line, 0)[0].path, "a.rs");
        assert_eq!(find_refs(line, 14)[0].path, "b.rs");
        assert!(find_refs("sin referencias aquí", 0).is_empty());
        assert!(
            find_refs("hora 12:30:00", 0).is_empty(),
            "numbers are not paths"
        );
    }
}
