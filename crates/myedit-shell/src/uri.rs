//! `myedit://` links (and `file://` URLs) that open a file at a position.
//!
//! Accepted forms (the scheme is case-insensitive):
//!
//! * `myedit://open?file=<ruta>&line=<n>&column=<n>` (`path` / `col` are
//!   accepted too; `line` and `column` are optional and 1-based);
//! * `myedit:///C:/carpeta/archivo.txt:12:5` and `myedit:///home/u/a.txt:12`
//!   (the path in the URI, optionally followed by `:línea[:columna]`);
//! * `file:///C:/carpeta/archivo.txt` (what Linux file managers pass with
//!   the `%U` field code).
//!
//! Paths are percent-decoded as UTF-8 (`+` is a literal plus sign). Links
//! come from web pages and other programs, so only absolute paths on a
//! local drive are accepted: network (UNC) paths would make Windows
//! authenticate against the named server, and device paths (`\\?\`,
//! `\\.\`) are never files to edit.

use std::path::{Path, PathBuf};

/// Where a link points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UriTarget {
    pub path: PathBuf,
    pub line: Option<u64>,
    pub col: Option<u64>,
}

/// Whether `arg` looks like a link this module handles (not a file name).
pub fn is_uri(arg: &str) -> bool {
    let lower = arg.get(..9).unwrap_or(arg).to_ascii_lowercase();
    lower.starts_with("myedit:") || lower.starts_with("file://")
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decoding; invalid escapes or non-UTF-8 results are errors.
pub fn percent_decode(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let (Some(h), Some(l)) = (
                b.get(i + 1).copied().and_then(hex),
                b.get(i + 2).copied().and_then(hex),
            ) else {
                return Err(format!("escape «%» no válido en «{s}»"));
            };
            out.push(h * 16 + l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "la ruta no es UTF-8 válido".to_string())
}

/// Percent-encodes everything except unreserved characters and `/`, `:`
/// and `\` (kept readable in paths).
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/:\\".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn number(s: &str, what: &str) -> Result<Option<u64>, String> {
    if s.is_empty() {
        return Ok(None);
    }
    s.parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .map(Some)
        .ok_or_else(|| format!("{what} no válida: «{s}»"))
}

/// Checks that a decoded path is an absolute local path and normalises
/// `/C:/x` to `C:/x`.
fn local_path(p: &str) -> Result<PathBuf, String> {
    if p.contains('\0') {
        return Err("la ruta contiene un carácter nulo".into());
    }
    let bytes = p.as_bytes();
    // "/C:/..." (URI path of a Windows drive) -> "C:/...".
    let p = if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        &p[1..]
    } else {
        p
    };
    let b = p.as_bytes();
    let unc =
        |s: &[u8]| s.len() >= 2 && matches!(s[0], b'/' | b'\\') && matches!(s[1], b'/' | b'\\');
    if unc(b) {
        return Err(
            "los enlaces a rutas de red (\\\\servidor\\…) no se abren por seguridad".into(),
        );
    }
    let drive =
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\');
    let unix_abs = !cfg!(windows) && b.first() == Some(&b'/');
    if !drive && !unix_abs {
        return Err(format!("la ruta «{p}» no es absoluta"));
    }
    let path = if cfg!(windows) {
        PathBuf::from(p.replace('/', "\\"))
    } else {
        PathBuf::from(p)
    };
    Ok(path)
}

/// Splits `:line[:col]` off the end of a path from a URI.
fn split_suffix(p: &str) -> (&str, Option<u64>, Option<u64>) {
    let num = |t: &str| -> Option<u64> {
        (!t.is_empty() && t.len() < 19 && t.bytes().all(|c| c.is_ascii_digit()))
            .then(|| t.parse().ok())
            .flatten()
            .filter(|n| *n > 0)
    };
    if let Some((rest, b)) = p.rsplit_once(':') {
        if let Some(b) = num(b) {
            if let Some((rest2, a)) = rest.rsplit_once(':') {
                if let Some(a) = num(a) {
                    // Not the drive letter colon ("C:12" is not a path).
                    if rest2.len() > 2 {
                        return (rest2, Some(a), Some(b));
                    }
                }
            }
            if rest.len() > 2 || (rest.starts_with('/') && rest.len() > 1) {
                return (rest, Some(b), None);
            }
        }
    }
    (p, None, None)
}

/// Parses a `myedit:` or `file:` link.
pub fn parse(uri: &str) -> Result<UriTarget, String> {
    let uri = uri.trim();
    let (scheme, rest) = uri
        .split_once(':')
        .ok_or_else(|| format!("«{uri}» no es un enlace"))?;
    let scheme = scheme.to_ascii_lowercase();
    match scheme.as_str() {
        "file" => {
            let rest = rest
                .strip_prefix("//")
                .ok_or_else(|| format!("enlace file: no válido: «{uri}»"))?;
            // file://host/path: only an empty host or "localhost".
            let (host, path) = match rest.find('/') {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, ""),
            };
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                return Err(
                    "los enlaces a otros equipos (file://servidor/…) no se abren por seguridad"
                        .into(),
                );
            }
            let path = path.split(['?', '#']).next().unwrap_or("");
            Ok(UriTarget {
                path: local_path(&percent_decode(path)?)?,
                line: None,
                col: None,
            })
        }
        "myedit" => {
            let rest = rest.strip_prefix("//").unwrap_or(rest);
            let rest = rest.split('#').next().unwrap_or("");
            let (head, query) = match rest.split_once('?') {
                Some((h, q)) => (h, Some(q)),
                None => (rest, None),
            };
            let head = head.trim_end_matches('/');
            if let Some(q) = query {
                if !(head.is_empty() || head.eq_ignore_ascii_case("open")) {
                    return Err(format!("acción desconocida «{head}» en el enlace"));
                }
                let (mut file, mut line, mut col) = (None, None, None);
                for pair in q.split('&').filter(|p| !p.is_empty()) {
                    let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                    let v = percent_decode(v)?;
                    match k.to_ascii_lowercase().as_str() {
                        "file" | "path" => file = Some(v),
                        "line" | "linea" | "línea" => line = number(&v, "línea")?,
                        "column" | "col" | "columna" => col = number(&v, "columna")?,
                        _ => {}
                    }
                }
                let file = file.ok_or("falta «file=» en el enlace")?;
                return Ok(UriTarget {
                    path: local_path(&file)?,
                    line,
                    col,
                });
            }
            // myedit:///C:/x.txt:12:5, myedit://open/C:/x.txt, myedit:C:/x.txt
            let head = head
                .strip_prefix("open/")
                .or_else(|| head.strip_prefix("OPEN/"))
                .unwrap_or(head);
            let decoded = percent_decode(head)?;
            let (p, line, col) = split_suffix(&decoded);
            Ok(UriTarget {
                path: local_path(p)?,
                line,
                col,
            })
        }
        _ => Err(format!("esquema «{scheme}:» no admitido")),
    }
}

/// The `myedit://` link of a file position (`myedit://open?file=…`).
pub fn make(path: &Path, line: Option<u64>, col: Option<u64>) -> String {
    let mut s = format!(
        "myedit://open?file={}",
        percent_encode(&path.to_string_lossy())
    );
    if let Some(l) = line {
        s += &format!("&line={l}");
        if let Some(c) = col {
            s += &format!("&column={c}");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(s.replace('/', "\\"))
        } else {
            PathBuf::from(s)
        }
    }

    #[test]
    fn query_form() {
        let t = parse("myedit://open?file=C%3A%5Cdatos%5Cmi%20log.txt&line=12&column=5").unwrap();
        assert_eq!(t.path, p("C:\\datos\\mi log.txt"));
        assert_eq!((t.line, t.col), (Some(12), Some(5)));
        let t = parse("MYEDIT://open/?path=C:/a+b.txt").unwrap();
        assert_eq!(t.path, p("C:/a+b.txt"), "+ is literal");
        assert_eq!((t.line, t.col), (None, None));
        assert!(parse("myedit://open?line=3").is_err());
        assert!(parse("myedit://open?file=C:/a.txt&line=x").is_err());
        assert!(parse("myedit://open?file=C:/a.txt&line=0").is_err());
        assert!(parse("myedit://borrar?file=C:/a.txt").is_err());
    }

    #[test]
    fn path_form() {
        let t = parse("myedit:///C:/datos/a.txt:12:5").unwrap();
        assert_eq!(t.path, p("C:/datos/a.txt"));
        assert_eq!((t.line, t.col), (Some(12), Some(5)));
        let t = parse("myedit:///C:/datos/a%20b.txt:7").unwrap();
        assert_eq!(t.path, p("C:/datos/a b.txt"));
        assert_eq!((t.line, t.col), (Some(7), None));
        let t = parse("myedit://open/C:/x.txt").unwrap();
        assert_eq!(t.path, p("C:/x.txt"));
        let t = parse("myedit:C:\\x.txt:3").unwrap();
        assert_eq!(t.path, p("C:\\x.txt"));
        assert_eq!(t.line, Some(3));
    }

    #[test]
    fn file_urls() {
        let t = parse("file:///C:/Users/a/%C3%B1.txt").unwrap();
        assert_eq!(t.path, p("C:/Users/a/ñ.txt"));
        assert!(parse("file://localhost/C:/a.txt").is_ok());
        assert!(parse("file://servidor/share/a.txt").is_err());
    }

    #[test]
    fn unsafe_paths_are_refused() {
        for bad in [
            "myedit://open?file=%5C%5Cservidor%5Ccarpeta%5Ca.txt",
            "myedit://open?file=//servidor/carpeta/a.txt",
            "myedit:////servidor/a.txt",
            "myedit://open?file=%5C%5C%3F%5CC%3A%5Ca.txt",
            "myedit://open?file=relativo.txt",
            "myedit://open?file=C%3Aa.txt",
            "myedit://open?file=C:/a%00.txt",
            "myedit://open?file=C:/%FF.txt",
            "http://example.com/a.txt",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn make_round_trips() {
        let path = p("C:/Mis datos/año 2026/log#1.txt");
        let u = make(&path, Some(40), Some(2));
        assert!(u.starts_with("myedit://open?file="), "{u}");
        let t = parse(&u).unwrap();
        assert_eq!(t.path, path);
        assert_eq!((t.line, t.col), (Some(40), Some(2)));
        assert!(is_uri(&u));
        assert!(is_uri("FILE:///C:/a"));
        assert!(!is_uri("C:\\myedit.txt"));
    }
}
