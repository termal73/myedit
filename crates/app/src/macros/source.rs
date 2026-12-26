//! Reading `.jsee` files like EmEditor: UTF-16 (with BOM, as EmEditor
//! saves its bundled macros) or UTF-8, and the header directives
//! (`#title=`, `#tooltip=`, `#icon=`, `#language=`, `#async=`,
//! `#include "file"`). Directive lines become `//` comments so error line
//! numbers still match the file.

use std::path::{Path, PathBuf};

use super::engine::{Script, Source};

/// Header of a macro file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub title: Option<String>,
    pub language: Option<String>,
    pub includes: Vec<String>,
    /// `#async = on` (My Edit always runs macros without blocking).
    pub is_async: bool,
}

/// Decodes the bytes of a macro file (BOM: UTF-8, UTF-16 LE/BE; without
/// BOM: UTF-8, or UTF-16 LE when every other byte is zero).
pub fn decode(bytes: &[u8]) -> String {
    let utf16 = |b: &[u8], le: bool| {
        let units: Vec<u16> = b
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(b) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(b).into_owned();
    }
    if let Some(b) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(b, true);
    }
    if let Some(b) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(b, false);
    }
    if bytes.len() >= 4 && bytes[1] == 0 && bytes[3] == 0 && bytes[0] != 0 {
        return utf16(bytes, true);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Value of `#name = "value"` / `#name=value` (quotes removed; for
/// `#tooltip="a",1033,...` only the first string).
fn directive_value(rest: &str) -> String {
    let v = rest.trim_start().trim_start_matches('=').trim();
    if let Some(q) = v.strip_prefix('"') {
        q.split('"').next().unwrap_or("").to_string()
    } else {
        v.to_string()
    }
}

/// Splits the header directives off `text`. Every `#` line at the start
/// of a line (EmEditor allows them anywhere) becomes a comment.
pub fn preprocess(text: &str) -> (String, Header) {
    let mut h = Header::default();
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let t = line.trim_start_matches('\u{feff}').trim_start();
        let lower = t.to_ascii_lowercase();
        let is_directive = lower.starts_with('#')
            && [
                "#title",
                "#tooltip",
                "#icon",
                "#language",
                "#async",
                "#include",
                "#status",
            ]
            .iter()
            .any(|d| lower.starts_with(d));
        if !is_directive {
            out += line;
            continue;
        }
        if lower.starts_with("#title") {
            h.title = Some(directive_value(&t[6..])).filter(|s| !s.is_empty());
        } else if lower.starts_with("#language") {
            h.language = Some(directive_value(&t[9..]));
        } else if lower.starts_with("#async") {
            h.is_async = directive_value(&t[6..]).eq_ignore_ascii_case("on");
        } else if lower.starts_with("#include") {
            h.includes.push(directive_value(&t[8..]));
        }
        let _ = i;
        out += "//";
        out += line;
    }
    (out, h)
}

/// A macro file read and ready to run.
#[derive(Clone, Debug)]
pub struct Loaded {
    pub script: Script,
    #[cfg_attr(not(test), allow(dead_code))] // tests; #title for a future toolbar
    pub header: Header,
}

/// Reads `path` and its `#include` files (relative to the macro's folder).
pub fn load(path: &Path) -> Result<Loaded, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("No se pudo leer «{}»: {e}", path.display()))?;
    let (text, header) = preprocess(&decode(&bytes));
    if let Some(lang) = &header.language {
        let l = lang.to_ascii_lowercase();
        if !(l.contains("jscript") || l.contains("javascript") || l.contains("v8") || l.is_empty())
        {
            return Err(format!(
                "«{}» está escrita en {lang}: My Edit solo ejecuta macros de JavaScript",
                path.display()
            ));
        }
    }
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut includes = Vec::new();
    for inc in &header.includes {
        let p = {
            let p = PathBuf::from(inc);
            if p.is_absolute() {
                p
            } else {
                dir.join(p)
            }
        };
        let bytes = std::fs::read(&p)
            .map_err(|e| format!("#include \"{inc}\": no se pudo leer «{}»: {e}", p.display()))?;
        let (t, _) = preprocess(&decode(&bytes));
        includes.push(Source {
            name: file_name(&p),
            text: t,
        });
    }
    Ok(Loaded {
        script: Script {
            includes,
            main: Source {
                name: file_name(path),
                text,
            },
        },
        header,
    })
}

pub fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_files_with_bom_are_decoded() {
        let text = "#title=\"Suma\"\nalert(1);\n";
        let mut b = vec![0xFF, 0xFE];
        for u in text.encode_utf16() {
            b.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode(&b), text);
        let mut be = vec![0xFE, 0xFF];
        for u in text.encode_utf16() {
            be.extend_from_slice(&u.to_be_bytes());
        }
        assert_eq!(decode(&be), text);
        assert_eq!(decode("año".as_bytes()), "año");
        assert_eq!(decode(&[0xEF, 0xBB, 0xBF, b'x']), "x");
    }

    #[test]
    fn directives_become_comments_keeping_lines() {
        let (t, h) = preprocess(
            "#title = \"Mi macro\"\n#tooltip=\"Hola\",1033,\"x\"\n#include \"util.js\"\n#async = on\nvar a = 1;\nvar b = '#title';\n",
        );
        assert_eq!(h.title.as_deref(), Some("Mi macro"));
        assert_eq!(h.includes, vec!["util.js".to_string()]);
        assert!(h.is_async);
        assert_eq!(t.lines().count(), 6);
        assert!(t.lines().take(4).all(|l| l.starts_with("//#")));
        assert_eq!(t.lines().nth(4), Some("var a = 1;"));
        assert_eq!(t.lines().nth(5), Some("var b = '#title';"));
    }
}
