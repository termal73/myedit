//! Characters, words and lines of UTF-8 text fed in arbitrary chunks.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub bytes: u64,
    pub chars: u64,
    pub chars_no_space: u64,
    pub words: u64,
    pub lines: u64,
    pub non_blank_lines: u64,
}

/// Incremental counter; chunks may split characters.
#[derive(Default)]
pub struct Counter {
    s: Stats,
    carry: Vec<u8>,
    in_word: bool,
    /// An apostrophe right after a word char: part of the word only if a
    /// letter follows.
    pending_apos: bool,
    line_has_text: bool,
    last_was_newline: bool,
}

impl Counter {
    pub fn new() -> Counter {
        Counter {
            last_was_newline: true,
            ..Default::default()
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        self.s.bytes += chunk.len() as u64;
        let mut data = std::mem::take(&mut self.carry);
        let owned;
        let bytes: &[u8] = if data.is_empty() {
            chunk
        } else {
            data.extend_from_slice(chunk);
            owned = data;
            &owned
        };
        let mut rest = bytes;
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    self.text(s);
                    break;
                }
                Err(e) => {
                    let (ok, bad) = rest.split_at(e.valid_up_to());
                    self.text(std::str::from_utf8(ok).unwrap_or(""));
                    match e.error_len() {
                        Some(n) => {
                            self.ch('\u{FFFD}');
                            rest = &bad[n..];
                        }
                        None => {
                            // Truncated sequence at the end: wait for more.
                            self.carry = bad.to_vec();
                            break;
                        }
                    }
                }
            }
        }
    }

    fn text(&mut self, s: &str) {
        for c in s.chars() {
            self.ch(c);
        }
    }

    fn ch(&mut self, c: char) {
        self.s.chars += 1;
        let is_space = c.is_whitespace();
        if !is_space {
            self.s.chars_no_space += 1;
            self.line_has_text = true;
        }
        self.last_was_newline = c == '\n';
        if c == '\n' {
            self.s.lines += 1;
            if self.line_has_text {
                self.s.non_blank_lines += 1;
            }
            self.line_has_text = false;
        }
        let word_char = c.is_alphanumeric() || c == '_';
        if word_char {
            if !self.in_word {
                self.s.words += 1;
                self.in_word = true;
            }
            self.pending_apos = false;
        } else if (c == '\'' || c == '\u{2019}') && self.in_word && !self.pending_apos {
            self.pending_apos = true;
        } else {
            self.in_word = false;
            self.pending_apos = false;
        }
    }

    pub fn finish(mut self) -> Stats {
        if !self.carry.is_empty() {
            self.ch('\u{FFFD}');
        }
        if self.s.bytes > 0 && !self.last_was_newline {
            self.s.lines += 1;
            if self.line_has_text {
                self.s.non_blank_lines += 1;
            }
        }
        self.s
    }
}

/// Statistics of `range` of a snapshot, reading it in windows (so progress
/// and cancellation work on huge documents).
pub fn stats_of(
    snap: &myedit_core::Snapshot,
    range: std::ops::Range<u64>,
    progress: &crate::Progress,
) -> crate::ToolResult<Stats> {
    const WINDOW: u64 = 8 << 20;
    let end = range.end.min(snap.len());
    let mut pos = range.start.min(end);
    progress.set_total(end - pos);
    progress.set_done(0);
    let mut c = Counter::new();
    while pos < end {
        progress.check()?;
        let to = (pos + WINDOW).min(end);
        c.feed(&snap.bytes(pos..to));
        progress.add_done(to - pos);
        pos = to;
    }
    Ok(c.finish())
}

pub fn count_text(s: &str) -> Stats {
    let mut c = Counter::new();
    c.feed(s.as_bytes());
    c.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts() {
        let s = count_text("Hola mundo, don't panic.\n\nÉl  dice: ñandú\n");
        assert_eq!(s.words, 7);
        assert_eq!(s.lines, 3);
        assert_eq!(s.non_blank_lines, 2);
        assert_eq!(
            s.chars,
            "Hola mundo, don't panic.\n\nÉl  dice: ñandú\n"
                .chars()
                .count() as u64
        );
        assert_eq!(count_text("a b").lines, 1);
        assert_eq!(count_text("").lines, 0);
    }

    #[test]
    fn snapshot_stats() {
        let mut doc = myedit_core::Document::from_text(
            "uno dos
tres
",
        );
        let snap = doc.snapshot();
        let p = crate::Progress::new();
        let all = stats_of(&snap, 0..snap.len(), &p).unwrap();
        assert_eq!((all.words, all.lines), (3, 2));
        let part = stats_of(&snap, 0..7, &p).unwrap();
        assert_eq!((part.words, part.lines), (2, 1));
    }

    #[test]
    fn chunks_may_split_characters() {
        let text = "ñandú émigré 日本語 ok";
        let whole = count_text(text);
        let mut c = Counter::new();
        for b in text.as_bytes().chunks(1) {
            c.feed(b);
        }
        assert_eq!(c.finish(), whole);
    }
}
