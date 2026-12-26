//! ctags fallback for "go to definition" and symbol search when no language
//! server is available: reads a `tags` file (Exuberant / Universal ctags
//! format) or runs a `ctags` executable found on `PATH` on one file.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Biggest `tags` file loaded (a runaway index must not eat the RAM).
pub const MAX_TAGS_FILE: u64 = 256 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum Address {
    /// 1-based line.
    Line(u64),
    /// Search pattern (`/^fn main() {$/`), already unescaped, without the
    /// anchors; `anchored_end` when it ended with `$`.
    Pattern { text: String, anchored_end: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tag {
    pub name: String,
    pub file: PathBuf,
    pub address: Address,
    /// Kind letter or name (`f`, `function`...).
    pub kind: String,
    /// `line:` extension field, when present.
    pub line: Option<u64>,
    /// Scope (`class:Foo`, `impl:Bar`...).
    pub scope: Option<String>,
}

fn unescape_pattern(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    let mut it = p.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            if let Some(n) = it.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parses one line of a tags file (`None` for `!_TAG_` headers and junk).
/// Relative file names are resolved against `base` (the tags file's
/// folder).
pub fn parse_line(line: &str, base: &Path) -> Option<Tag> {
    if line.starts_with("!_") || line.is_empty() {
        return None;
    }
    let mut parts = line.splitn(3, '\t');
    let name = parts.next()?.to_string();
    let file = parts.next()?;
    let rest = parts.next()?;
    // The address ends at `;"` (followed by extension fields) or the line end.
    let (addr, ext) = match rest.find(";\"") {
        Some(i) => (&rest[..i], &rest[i + 2..]),
        None => (rest, ""),
    };
    let address = if let Ok(n) = addr.trim().parse::<u64>() {
        Address::Line(n)
    } else {
        let a = addr.trim();
        let inner = a
            .strip_prefix('/')
            .and_then(|s| s.strip_suffix('/'))
            .or_else(|| a.strip_prefix('?').and_then(|s| s.strip_suffix('?')))?;
        let inner = inner.strip_prefix('^').unwrap_or(inner);
        let (inner, anchored_end) = match inner.strip_suffix('$') {
            Some(s) if !s.ends_with('\\') => (s, true),
            _ => (inner, false),
        };
        Address::Pattern {
            text: unescape_pattern(inner),
            anchored_end,
        }
    };
    let mut kind = String::new();
    let mut line_no = None;
    let mut scope = None;
    for f in ext.split('\t').map(str::trim).filter(|f| !f.is_empty()) {
        match f.split_once(':') {
            Some(("kind", v)) => kind = v.to_string(),
            Some(("line", v)) => line_no = v.parse().ok(),
            Some(("file", _)) => {}
            Some((k, v)) if !v.is_empty() && !k.is_empty() => {
                if matches!(
                    k,
                    "class"
                        | "struct"
                        | "namespace"
                        | "impl"
                        | "module"
                        | "interface"
                        | "enum"
                        | "function"
                        | "scope"
                ) {
                    scope = Some(format!("{k}:{v}"));
                }
            }
            None if kind.is_empty() => kind = f.to_string(),
            _ => {}
        }
    }
    let p = Path::new(file);
    let file = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    // A tag never sends the editor to another computer.
    if crate::remote::leaves_share(&file, base) {
        return None;
    }
    Some(Tag {
        name,
        file,
        line: line_no.or(match address {
            Address::Line(n) => Some(n),
            _ => None,
        }),
        address,
        kind,
        scope,
    })
}

/// All tags of a `tags` file.
pub fn load(path: &Path) -> std::io::Result<Vec<Tag>> {
    let meta = std::fs::metadata(path)?;
    if meta.len() > MAX_TAGS_FILE {
        return Err(std::io::Error::other(format!(
            "el archivo de etiquetas es demasiado grande ({} MB)",
            meta.len() >> 20
        )));
    }
    let base = path.parent().unwrap_or(Path::new("."));
    let r = BufReader::new(std::fs::File::open(path)?);
    let mut out = Vec::new();
    for l in r.split(b'\n') {
        let l = l?;
        let s = String::from_utf8_lossy(&l);
        if let Some(t) = parse_line(s.trim_end_matches('\r'), base) {
            out.push(t);
        }
    }
    Ok(out)
}

/// The nearest `tags` (or `TAGS`-less `.tags`) file in `dir` or above.
pub fn find_tags_file(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .flat_map(|d| [d.join("tags"), d.join(".tags")])
        .find(|p| p.is_file())
}

/// 1-based line of a tag in `text` (its file's content).
pub fn resolve_line(tag: &Tag, text: &str) -> Option<u64> {
    if let Some(n) = tag.line {
        return Some(n);
    }
    let Address::Pattern {
        text: pat,
        anchored_end,
    } = &tag.address
    else {
        return None;
    };
    for (i, l) in text.lines().enumerate() {
        let ok = if *anchored_end {
            l == pat
        } else {
            l.starts_with(pat.as_str())
        };
        if ok {
            return Some(i as u64 + 1);
        }
    }
    // Loose match (trailing spaces or CR differences).
    text.lines()
        .position(|l| l.contains(pat.trim()))
        .map(|i| i as u64 + 1)
}

/// Runs `ctags` on one file and returns its tags (blocking: call it from a
/// worker thread).
pub fn run_on_file(ctags: &Path, file: &Path) -> std::io::Result<Vec<Tag>> {
    let mut c = Command::new(ctags);
    c.args(["-f", "-", "--fields=+nKs", "--sort=no"])
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // ctags reads options (`.ctags.d`) from its working folder: never the
    // document's, which nobody may trust.
    if let Some(d) = ctags.parent().filter(|d| d.is_dir()) {
        c.current_dir(d);
    }
    no_window(&mut c);
    let out = c.output()?;
    let base = file.parent().unwrap_or(Path::new("."));
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| parse_line(l, base))
        .collect())
}

/// Runs `ctags -R` in `root`, writing `root/tags` (blocking).
pub fn generate(ctags: &Path, root: &Path) -> std::io::Result<PathBuf> {
    let mut c = Command::new(ctags);
    c.args(["-R", "--fields=+nKs", "-f", "tags", "."])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    no_window(&mut c);
    let out = c.output()?;
    if !out.status.success() {
        return Err(std::io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(root.join("tags"))
}

fn no_window(c: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let _ = c;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_lines() {
        let base = Path::new("proj");
        let t = parse_line("main\tsrc/main.rs\t/^fn main() {$/;\"\tf\tline:3", base).unwrap();
        assert_eq!(t.name, "main");
        assert_eq!(t.file, base.join("src/main.rs"));
        assert_eq!(t.kind, "f");
        assert_eq!(t.line, Some(3));
        assert_eq!(
            t.address,
            Address::Pattern {
                text: "fn main() {".into(),
                anchored_end: true
            }
        );
        let t = parse_line("Foo\tx.c\t42;\"\tkind:struct\tfile:", base).unwrap();
        assert_eq!((t.line, t.kind.as_str()), (Some(42), "struct"));
        let t = parse_line(
            "bar\tx.py\t/^    def bar(self, a\\/b):$/;\"\tm\tclass:Foo",
            base,
        )
        .unwrap();
        assert_eq!(t.scope.as_deref(), Some("class:Foo"));
        assert_eq!(
            resolve_line(
                &Tag { line: None, ..t },
                "class Foo:\n    def bar(self, a/b):\n        pass\n"
            ),
            Some(2)
        );
        assert!(parse_line("!_TAG_FILE_FORMAT\t2\t/extended format/", base).is_none());
        assert!(parse_line("junk", base).is_none());
    }

    #[test]
    fn tags_file_on_disk() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("a/b")).unwrap();
        std::fs::write(
            d.path().join("tags"),
            "!_TAG_FILE_SORTED\t1\t//\nuno\ta/b/x.rs\t5;\"\tf\ndos\ta/y.rs\t/^struct dos$/;\"\ts\r\n",
        )
        .unwrap();
        let f = find_tags_file(&d.path().join("a/b")).unwrap();
        let tags = load(&f).unwrap();
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[1].file, d.path().join("a/y.rs"));
    }
}
