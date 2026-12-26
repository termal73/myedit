//! Clipboard history ("Historial del portapapeles", Ctrl+Shift+V): a ring
//! of the last texts copied, cut or pasted in My Edit, most recent first.
//!
//! Huge copies are never kept in full: an entry larger than
//! [`MAX_ENTRY_BYTES`] keeps only a preview and cannot be pasted from the
//! history, and the total kept text is capped at [`DEFAULT_TOTAL_BYTES`] (configurable)
//! (oldest entries go first). Nothing is written to disk.

/// Largest text kept in full in one entry.
pub const MAX_ENTRY_BYTES: usize = 1 << 20;
/// Total text kept by all entries.
pub const DEFAULT_TOTAL_BYTES: usize = 16 << 20;
/// Characters of the preview shown in the list.
pub const PREVIEW_CHARS: usize = 120;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipEntry {
    /// The full text (`None` when it was too big to keep).
    pub text: Option<String>,
    /// Single-line preview.
    pub preview: String,
    /// Size of the original text.
    pub bytes: usize,
}

impl ClipEntry {
    fn new(text: &str) -> ClipEntry {
        let preview = preview(text);
        ClipEntry {
            text: (text.len() <= MAX_ENTRY_BYTES).then(|| text.to_string()),
            preview,
            bytes: text.len(),
        }
    }

    fn kept(&self) -> usize {
        self.text.as_ref().map_or(0, String::len) + self.preview.len()
    }
}

/// Single-line preview of `text`: line breaks and tabs shown as symbols.
pub fn preview(text: &str) -> String {
    let mut s = String::new();
    for (n, c) in text.chars().enumerate() {
        if n == PREVIEW_CHARS {
            s.push('…');
            break;
        }
        s.push(match c {
            '\n' => '↵',
            '\r' => continue,
            '\t' => '→',
            c if c.is_control() => '·',
            c => c,
        });
    }
    s
}

#[derive(Debug)]
pub struct ClipHistory {
    entries: Vec<ClipEntry>,
    max_entries: usize,
}

impl ClipHistory {
    pub fn new(max_entries: usize) -> ClipHistory {
        ClipHistory {
            entries: Vec::new(),
            max_entries: max_entries.max(1),
        }
    }

    pub fn set_max_entries(&mut self, n: usize) {
        self.max_entries = n.max(1);
        self.trim();
    }

    pub fn entries(&self) -> &[ClipEntry] {
        &self.entries
    }

    /// Bytes of text kept by the history.
    pub fn kept_bytes(&self) -> usize {
        self.entries.iter().map(ClipEntry::kept).sum()
    }

    /// Records `text` as the newest entry (an identical older one moves to
    /// the top instead of being repeated). Empty texts are ignored.
    pub fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(i) = self
            .entries
            .iter()
            .position(|e| e.bytes == text.len() && e.text.as_deref() == Some(text))
        {
            let e = self.entries.remove(i);
            self.entries.insert(0, e);
            return;
        }
        self.entries.insert(0, ClipEntry::new(text));
        self.trim();
    }

    /// Text of entry `i`, if it was kept in full.
    pub fn text(&self, i: usize) -> Option<&str> {
        self.entries.get(i)?.text.as_deref()
    }

    pub fn remove(&mut self, i: usize) {
        if i < self.entries.len() {
            self.entries.remove(i);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    fn trim(&mut self) {
        self.entries.truncate(self.max_entries);
        while self.entries.len() > 1
            && self.kept_bytes() > crate::panel_settings::clip_total_bytes()
        {
            self.entries.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_last_n_most_recent_first() {
        let mut h = ClipHistory::new(3);
        for t in ["a", "b", "c", "d"] {
            h.push(t);
        }
        let texts: Vec<_> = (0..3).map(|i| h.text(i).unwrap()).collect();
        assert_eq!(texts, ["d", "c", "b"]);
        h.push("b");
        assert_eq!(h.text(0), Some("b"));
        assert_eq!(h.entries().len(), 3);
        h.push("");
        assert_eq!(h.entries().len(), 3);
        h.set_max_entries(1);
        assert_eq!(h.entries().len(), 1);
    }

    #[test]
    fn huge_entries_keep_only_a_preview() {
        let mut h = ClipHistory::new(10);
        let big = "x".repeat(MAX_ENTRY_BYTES + 1);
        h.push(&big);
        let e = &h.entries()[0];
        assert_eq!(e.text, None);
        assert_eq!(e.bytes, MAX_ENTRY_BYTES + 1);
        assert!(e.preview.chars().count() <= PREVIEW_CHARS + 1);
        assert!(h.kept_bytes() < 1024);
        assert_eq!(h.text(0), None);
        // At the limit it is still kept.
        let edge = "y".repeat(MAX_ENTRY_BYTES);
        h.push(&edge);
        assert_eq!(h.text(0).map(str::len), Some(MAX_ENTRY_BYTES));
    }

    #[test]
    fn total_size_is_capped() {
        let mut h = ClipHistory::new(1000);
        for i in 0..40 {
            h.push(&format!("{i:02}{}", "z".repeat(MAX_ENTRY_BYTES - 2)));
        }
        assert!(h.kept_bytes() <= DEFAULT_TOTAL_BYTES);
        assert!(h.entries().len() < 40);
        assert!(h.text(0).unwrap().starts_with("39"), "newest kept");
    }

    #[test]
    fn preview_is_single_line() {
        assert_eq!(preview("a\r\nb\tc"), "a↵b→c");
        assert_eq!(preview(&"é".repeat(200)).chars().count(), PREVIEW_CHARS + 1);
    }
}
