//! JSON / JSON Lines detection by extension and content sniffing.

use std::path::Path;

use serde::de::IgnoredAny;

/// Bytes from the start of the file the caller should pass to [`detect`].
pub const SNIFF_BYTES: u64 = 256 << 10;

/// Lines checked when sniffing JSON Lines.
const SNIFF_LINES: usize = 64;

/// How records are laid out in a JSON file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    /// One JSON value (usually an array of records or an object holding one).
    Document,
    /// JSON Lines / NDJSON: one JSON value per line.
    Lines,
}

impl Mode {
    /// Spanish name for the UI.
    pub fn label(self) -> &'static str {
        match self {
            Mode::Document => "documento JSON",
            Mode::Lines => "JSON Lines",
        }
    }
}

pub(crate) fn skip_bom(b: &[u8]) -> usize {
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    }
}

pub(crate) fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

pub(crate) fn trim(b: &[u8]) -> (usize, &[u8]) {
    let s = b.iter().position(|&c| !is_ws(c)).unwrap_or(b.len());
    let e = b.iter().rposition(|&c| !is_ws(c)).map_or(s, |i| i + 1);
    (s, &b[s..e.max(s)])
}

fn parses_whole(line: &[u8]) -> bool {
    serde_json::from_slice::<IgnoredAny>(line).is_ok()
}

/// Several consecutive lines that each hold one complete JSON value.
fn looks_like_lines(head: &[u8], complete: bool) -> bool {
    let mut lines: Vec<&[u8]> = head.split(|&b| b == b'\n').collect();
    if !complete {
        lines.pop(); // possibly cut in the middle
    }
    let mut good = 0;
    for l in lines.into_iter().take(SNIFF_LINES) {
        let (_, t) = trim(l);
        if t.is_empty() {
            continue;
        }
        if !parses_whole(t) {
            return false;
        }
        good += 1;
    }
    if good >= 2 {
        return true;
    }
    // One huge first line that did not fit: accept it if it parsed and the
    // next one starts like another value.
    if good == 1 && !complete {
        if let Some(nl) = memchr::memchr(b'\n', head) {
            let (_, rest) = trim(&head[nl + 1..]);
            return rest.first().is_some_and(|&c| c == b'{' || c == b'[');
        }
    }
    false
}

/// A prefix of a single JSON value (parses, or fails only because it ends).
fn looks_like_document(head: &[u8], complete: bool) -> bool {
    let mut de = serde_json::Deserializer::from_slice(head);
    match serde::Deserialize::deserialize(&mut de) {
        Ok(IgnoredAny) => !complete || de.end().is_ok(),
        Err(e) => !complete && e.classify() == serde_json::error::Category::Eof,
    }
}

/// Detects JSON content. `head` is the start of the file (up to
/// [`SNIFF_BYTES`]) and `total_len` its full length.
///
/// * `.jsonl` / `.ndjson` → [`Mode::Lines`].
/// * Content starting with `{` or `[`: JSON Lines when several lines are
///   complete values, otherwise [`Mode::Document`] when the prefix parses
///   (or the extension is `.json` / `.geojson`).
pub fn detect(path: Option<&Path>, head: &[u8], total_len: u64) -> Option<Mode> {
    let ext = path
        .and_then(|p| p.extension())
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let body = &head[skip_bom(head)..];
    let first = body.iter().copied().find(|&c| !is_ws(c))?;
    if matches!(ext.as_str(), "jsonl" | "ndjson") {
        return Some(Mode::Lines);
    }
    if first != b'{' && first != b'[' {
        return None;
    }
    let complete = head.len() as u64 >= total_len;
    if looks_like_lines(body, complete) {
        return Some(Mode::Lines);
    }
    if matches!(ext.as_str(), "json" | "geojson") || looks_like_document(body, complete) {
        return Some(Mode::Document);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(name: &str, s: &str) -> Option<Mode> {
        detect(Some(Path::new(name)), s.as_bytes(), s.len() as u64)
    }

    #[test]
    fn by_extension_and_content() {
        assert_eq!(d("a.jsonl", "{\"a\":1}"), Some(Mode::Lines));
        assert_eq!(d("a.ndjson", "{}\n{}"), Some(Mode::Lines));
        assert_eq!(d("a.json", "[1,2,3]"), Some(Mode::Document));
        assert_eq!(d("a.json", "{\n  \"a\": 1\n}\n"), Some(Mode::Document));
        assert_eq!(d("a.txt", "{\"a\":1}\n{\"a\":2}\n"), Some(Mode::Lines));
        assert_eq!(d("a.json", "{\"a\":1}\n{\"a\":2}\n"), Some(Mode::Lines));
        assert_eq!(d("a.log", "{\"a\":1} trailing"), None);
        assert_eq!(d("a.txt", "hola"), None);
        assert_eq!(d("a.json", "   "), None);
        assert_eq!(d("x", "\u{feff}[{\"a\":1}]"), Some(Mode::Document));
        assert_eq!(d("x", "[\n{\"a\":1},\n{\"a\":2}\n]"), Some(Mode::Document));
    }

    #[test]
    fn truncated_head() {
        let s = "[{\"a\":1},{\"a\":2},{\"a\":";
        assert_eq!(detect(None, s.as_bytes(), 1 << 30), Some(Mode::Document));
        assert_eq!(detect(None, s.as_bytes(), s.len() as u64), None);
        let l = "{\"a\":1}\n{\"a\":2}\n{\"a\":";
        assert_eq!(detect(None, l.as_bytes(), 1 << 30), Some(Mode::Lines));
    }
}
