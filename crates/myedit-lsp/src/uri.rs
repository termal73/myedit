//! `file://` URIs <-> local paths.
//!
//! Windows paths become `file:///C:/dir/a%20b.rs`; UNC paths
//! `file://server/share/x`. Every byte outside the unreserved set (and `/`)
//! is percent-encoded. Parsing accepts an encoded drive colon (`c%3A`, as
//! VS Code-based servers send it) and any case of the drive letter.

use std::path::{Path, PathBuf};

fn keep(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/')
}

fn encode(s: &str, out: &mut String) {
    for &b in s.as_bytes() {
        if keep(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && s.is_char_boundary(i + 3) {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `file://` URI of an absolute path.
pub fn from_path(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if let Some(rest) = s.strip_prefix("//") {
        // UNC: //server/share/...
        let (host, p) = rest.split_once('/').unwrap_or((rest, ""));
        out.push_str(host);
        out.push('/');
        encode(p, &mut out);
        return out;
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        // Drive letter: keep the colon readable.
        out.push('/');
        out.push(bytes[0] as char);
        out.push(':');
        encode(&s[2..], &mut out);
        return out;
    }
    encode(&s, &mut out);
    out
}

/// Local path of a `file://` URI (`None` for other schemes).
pub fn to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .strip_prefix("file://")
        .or_else(|| uri.strip_prefix("FILE://"))?;
    let rest = decode(rest);
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest.as_str(), ""),
    };
    let b = path.as_bytes();
    let drive = b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':';
    let p = if !host.is_empty() && host != "localhost" {
        format!("//{host}{path}")
    } else if drive {
        path[1..].to_string()
    } else {
        path.to_string()
    };
    #[cfg(windows)]
    let p = p.replace('/', "\\");
    Some(PathBuf::from(p))
}

/// Same file? Compares the decoded paths (drive letter case-insensitive on
/// Windows), so `file:///c%3A/x` matches `file:///C:/x`.
pub fn same(a: &str, b: &str) -> bool {
    match (to_path(a), to_path(b)) {
        (Some(x), Some(y)) => {
            if cfg!(windows) {
                x.to_string_lossy().to_lowercase() == y.to_string_lossy().to_lowercase()
            } else {
                x == y
            }
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_paths() {
        let p = Path::new(r"C:\Users\Ana\mi proyecto\src\main.rs");
        let u = from_path(p);
        assert_eq!(u, "file:///C:/Users/Ana/mi%20proyecto/src/main.rs");
        assert_eq!(to_path(&u).unwrap(), p);
        assert_eq!(
            to_path("file:///c%3A/Users/x/%C3%B1.rs").unwrap(),
            Path::new(r"c:\Users\x\ñ.rs")
        );
        assert!(same("file:///c%3A/a/b.rs", "file:///C:/a/b.rs"));
        let unc = Path::new(r"\\srv\share\a b.txt");
        let u = from_path(unc);
        assert_eq!(u, "file://srv/share/a%20b.txt");
        assert_eq!(to_path(&u).unwrap(), unc);
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_paths() {
        let p = Path::new("/home/ana/código/a#b.rs");
        let u = from_path(p);
        assert_eq!(u, "file:///home/ana/c%C3%B3digo/a%23b.rs");
        assert_eq!(to_path(&u).unwrap(), p);
    }

    #[test]
    fn other_schemes() {
        assert!(to_path("untitled:Untitled-1").is_none());
        assert_eq!(decode("a%2"), "a%2");
    }
}
