//! Document synchronisation: a shadow copy of the text the server has, and
//! the incremental change (`TextDocumentContentChangeEvent` with a range)
//! that turns it into the current text.
//!
//! The replaced range comes from the document's change log (the byte
//! spans of the edits since the last sync, [`from_spans`]); when the log
//! does not know them (reload, replace all, too far behind) it is found by
//! comparing the shadow with the new text ([`diff`]: common prefix and
//! suffix). Several edits in one sync (multiple carets) become one change
//! spanning all of them, which is still a valid incremental update. Only
//! documents below the size threshold are synced.

use serde_json::{json, Value};

use crate::position::{LineIndex, PositionEncoding};

/// One replacement in byte offsets of the old text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub range: std::ops::Range<usize>,
    pub text: String,
}

/// The replacement that turns `old` into `new` (`None` if equal). Ranges
/// are on character boundaries of both texts.
pub fn diff(old: &str, new: &str) -> Option<Change> {
    if old == new {
        return None;
    }
    let (a, b) = (old.as_bytes(), new.as_bytes());
    let max = a.len().min(b.len());
    let mut p = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    while p > 0 && !(old.is_char_boundary(p) && new.is_char_boundary(p)) {
        p -= 1;
    }
    let mut s = 0;
    while s < max - p && a[a.len() - 1 - s] == b[b.len() - 1 - s] {
        s += 1;
    }
    while s > 0 && !(old.is_char_boundary(a.len() - s) && new.is_char_boundary(b.len() - s)) {
        s -= 1;
    }
    // Never split a CRLF: a position between \r and \n does not exist
    // for the server.
    let splits = |t: &[u8], i: usize| i > 0 && i < t.len() && t[i - 1] == b'\r' && t[i] == b'\n';
    while p > 0 && (splits(a, p) || splits(b, p)) {
        p -= 1;
    }
    while s > 0 && (splits(a, a.len() - s) || splits(b, b.len() - s)) {
        s -= 1;
    }
    let start = p;
    let old_end = (a.len() - s).max(start);
    let new_end = (b.len() - s).max(start);
    Some(Change {
        range: start..old_end.max(start),
        text: new[start..new_end].to_string(),
    })
}

/// One edit of the change log: `removed` bytes at `at` replaced by
/// `inserted` bytes, each in the offsets left by the previous ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub at: usize,
    pub removed: usize,
    pub inserted: usize,
}

/// The one replacement covering the edits `spans` that turned `old` into
/// `new`, from the log alone (no text comparison): nothing before the
/// lowest edit position and nothing after the last byte any edit reached
/// changed. `None` when the spans do not describe `old` -> `new` (the
/// caller then compares the texts) or there are none.
pub fn from_spans(old: &str, new: &str, spans: &[Span]) -> Option<Change> {
    let mut len = old.len();
    let mut start = usize::MAX;
    let mut suffix = usize::MAX;
    for s in spans {
        if s.at.checked_add(s.removed)? > len {
            return None;
        }
        len = len - s.removed + s.inserted;
        start = start.min(s.at);
        suffix = suffix.min(len - s.at - s.inserted);
    }
    if spans.is_empty() || len != new.len() {
        return None;
    }
    let (a, b) = (old.as_bytes(), new.as_bytes());
    let mut start = start.min(a.len()).min(b.len());
    let mut suffix = suffix.min(a.len() - start).min(b.len() - start);
    // Character boundaries of both texts, and never inside a CRLF.
    let splits = |t: &[u8], i: usize| i > 0 && i < t.len() && t[i - 1] == b'\r' && t[i] == b'\n';
    while start > 0
        && (!old.is_char_boundary(start)
            || !new.is_char_boundary(start)
            || splits(a, start)
            || splits(b, start))
    {
        start -= 1;
    }
    while suffix > 0
        && (!old.is_char_boundary(a.len() - suffix)
            || !new.is_char_boundary(b.len() - suffix)
            || splits(a, a.len() - suffix)
            || splits(b, b.len() - suffix))
    {
        suffix -= 1;
    }
    // The untouched parts must really be equal (else the log is not about
    // this shadow).
    if a[..start] != b[..start] || a[a.len() - suffix..] != b[b.len() - suffix..] {
        return None;
    }
    Some(Change {
        range: start..a.len() - suffix,
        text: new[start..b.len() - suffix].to_string(),
    })
}

/// The server's view of one open document.
#[derive(Debug)]
pub struct DocSync {
    pub uri: String,
    pub language_id: String,
    pub version: i32,
    text: String,
    index: LineIndex,
}

impl DocSync {
    pub fn new(uri: String, language_id: String, text: String) -> DocSync {
        DocSync {
            index: LineIndex::new(&text),
            uri,
            language_id,
            version: 1,
            text,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn index(&self) -> &LineIndex {
        &self.index
    }

    /// `textDocument/didOpen` params.
    pub fn did_open(&self) -> Value {
        json!({ "textDocument": {
            "uri": self.uri, "languageId": self.language_id,
            "version": self.version, "text": self.text } })
    }

    /// `textDocument/didChange` params bringing the server to `new`, or
    /// `None` when nothing changed. `incremental` sends a ranged change,
    /// else the full text.
    pub fn update(
        &mut self,
        new: String,
        incremental: bool,
        enc: PositionEncoding,
    ) -> Option<Value> {
        self.update_with(new, None, incremental, enc)
    }

    /// Like [`update`](DocSync::update), with the edits of the change log
    /// since the last sync when they are known (`spans`).
    pub fn update_with(
        &mut self,
        new: String,
        spans: Option<&[Span]>,
        incremental: bool,
        enc: PositionEncoding,
    ) -> Option<Value> {
        if self.text == new {
            return None;
        }
        let ch = spans
            .and_then(|s| from_spans(&self.text, &new, s))
            .or_else(|| diff(&self.text, &new))?;
        let event = if incremental {
            let r = self.index.range(&self.text, ch.range.clone(), enc);
            json!({ "range": r.to_json(), "text": ch.text })
        } else {
            json!({ "text": new })
        };
        self.version += 1;
        self.text = new;
        self.index = LineIndex::new(&self.text);
        Some(json!({
            "textDocument": { "uri": self.uri, "version": self.version },
            "contentChanges": [event],
        }))
    }
}

/// Applies `didChange` content changes to `text` (used by the test server
/// and to check that incremental updates reproduce the document).
pub fn apply_changes(text: &mut String, changes: &Value, enc: PositionEncoding) {
    let Some(list) = changes.as_array() else {
        return;
    };
    for c in list {
        let new = c.get("text").and_then(Value::as_str).unwrap_or("");
        match c
            .get("range")
            .and_then(crate::position::LspRange::from_json)
        {
            Some(r) => {
                let idx = LineIndex::new(text);
                let br = idx.offsets(text, r, enc);
                text.replace_range(br, new);
            }
            None => *text = new.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(old: &str, new: &str) {
        for enc in [
            PositionEncoding::Utf16,
            PositionEncoding::Utf8,
            PositionEncoding::Utf32,
        ] {
            let mut d = DocSync::new("file:///x".into(), "rust".into(), old.into());
            let p = d.update(new.into(), true, enc);
            let mut t = old.to_string();
            if let Some(p) = p {
                apply_changes(&mut t, &p["contentChanges"], enc);
            }
            assert_eq!(t, new, "{old:?} -> {new:?} ({enc:?})");
        }
    }

    #[test]
    fn changes_from_the_log() {
        let sp = |at, removed, inserted| Span {
            at,
            removed,
            inserted,
        };
        // Typing "a" after the first "a" of "aa": the log says where.
        let c = from_spans("aa", "aaa", &[sp(1, 0, 1)]).unwrap();
        assert_eq!((c.range, c.text.as_str()), (1..1, "a"));
        // Two carets: one change covering both.
        let c = from_spans("x 1 y 2 z", "x 10 y 20 z", &[sp(3, 0, 1), sp(8, 0, 1)]).unwrap();
        assert_eq!((c.range, c.text.as_str()), (3..7, "0 y 20"));
        // Inconsistent with the texts: no change from the log.
        assert!(from_spans("abc", "abcd", &[sp(0, 1, 1)]).is_none());
        assert!(from_spans("abc", "abc!", &[sp(9, 0, 1)]).is_none());
        // Every encoding reproduces the text through the log.
        for enc in [PositionEncoding::Utf16, PositionEncoding::Utf8] {
            let old = "línea\r\n😀 b";
            let new = "línea\r\n😀 bc";
            let mut d = DocSync::new("file:///x".into(), "rust".into(), old.into());
            let p = d
                .update_with(new.into(), Some(&[sp(old.len(), 0, 1)]), true, enc)
                .unwrap();
            let mut t = old.to_string();
            apply_changes(&mut t, &p["contentChanges"], enc);
            assert_eq!(t, new);
        }
    }

    #[test]
    fn incremental_changes_reproduce_the_text() {
        check("hola mundo", "hola gran mundo");
        check("abc", "");
        check("", "x");
        check("😀😀", "😀a😀");
        // Same first bytes of different characters (é vs è share 0xC3).
        check("caé", "caè");
        check("漢字\n😀\r\nx", "漢字\n😀!\r\nx");
        check("a\r\nb", "a\nb");
        check("a\nb", "a\r\nb");
        check("x\r\n", "x\r\n\r\n");
        check("aaaa", "aa");
        check("línea 1\nlínea 2\n", "línea 1\nlínea 1\nlínea 2\n");
    }

    #[test]
    fn diff_is_minimal() {
        let c = diff("let x = 1;", "let xy = 1;").unwrap();
        assert_eq!((c.range, c.text.as_str()), (5..5, "y"));
        assert!(diff("a", "a").is_none());
    }
}
