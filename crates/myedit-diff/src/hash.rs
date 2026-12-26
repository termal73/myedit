//! Streaming line hashing with the comparison options applied on the fly
//! (case folding, whitespace rules, line terminators), so a line of any
//! length is hashed in constant memory.

use crate::{DiffOptions, Whitespace};

const K0: u64 = 0xa076_1d64_78bd_642f;
const K1: u64 = 0xe703_7ed1_a0b4_28db;
const K2: u64 = 0x8ebc_6af0_9c88_c6e3;

#[inline]
fn mum(a: u64, b: u64) -> u64 {
    let r = (a as u128) * (b as u128);
    (r as u64) ^ ((r >> 64) as u64)
}

/// 64-bit hash of a byte stream, fed in pieces (8 bytes per multiply).
#[derive(Clone, Copy)]
pub(crate) struct Hasher {
    h: u64,
    word: u64,
    n: u32,
    len: u64,
}

impl Hasher {
    pub fn new() -> Hasher {
        Hasher {
            h: K0,
            word: 0,
            n: 0,
            len: 0,
        }
    }

    #[inline]
    fn mix(&mut self, w: u64) {
        self.h = mum(self.h ^ K1, w ^ K2).wrapping_add(w);
    }

    #[inline]
    pub fn byte(&mut self, b: u8) {
        self.word |= (b as u64) << (8 * self.n);
        self.n += 1;
        self.len += 1;
        if self.n == 8 {
            let w = self.word;
            self.mix(w);
            self.word = 0;
            self.n = 0;
        }
    }

    pub fn bytes(&mut self, mut s: &[u8]) {
        while self.n != 0 && !s.is_empty() {
            self.byte(s[0]);
            s = &s[1..];
        }
        let (words, rest) = s.as_chunks::<8>();
        for w in words {
            self.mix(u64::from_le_bytes(*w));
        }
        self.len += (words.len() * 8) as u64;
        for &b in rest {
            self.byte(b);
        }
    }

    pub fn finish(mut self) -> u64 {
        if self.n > 0 {
            let w = self.word | (1u64 << (8 * self.n.min(7)));
            self.mix(w);
        }
        mum(self.h ^ self.len, K0 ^ K2)
    }
}

#[inline]
pub(crate) fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | 0x0b | 0x0c)
}

/// Hashes one line at a time: [`LineHash::content`] for the text (in any
/// number of pieces), then [`LineHash::end`] with its terminator.
pub(crate) struct LineHash {
    ws: Whitespace,
    case: bool,
    eol: bool,
    raw: bool,
    h: Hasher,
    at_start: bool,
    blank: bool,
    /// Whitespace seen but not emitted yet (trailing whitespace rules).
    pending: Vec<u8>,
    pending_ws: bool,
    utf8: [u8; 4],
    utf8_len: u8,
    utf8_need: u8,
    /// Comment stripping: marker, bytes of it matched so far (held back),
    /// inside a comment / a double-quoted string / after a backslash.
    comment: Option<crate::CommentMarker>,
    cm_match: u8,
    in_comment: bool,
    in_string: bool,
    escaped: bool,
}

impl LineHash {
    pub fn new(o: &DiffOptions) -> LineHash {
        LineHash {
            ws: o.whitespace,
            case: o.ignore_case,
            eol: o.ignore_eol,
            raw: o.whitespace == Whitespace::Exact && !o.ignore_case && o.ignore_comments.is_none(),
            h: Hasher::new(),
            at_start: true,
            blank: true,
            pending: Vec::new(),
            pending_ws: false,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            comment: o.ignore_comments,
            cm_match: 0,
            in_comment: false,
            in_string: false,
            escaped: false,
        }
    }

    /// One content byte through comment stripping.
    fn strip(&mut self, b: u8) {
        let Some(m) = self.comment else {
            self.push(b);
            return;
        };
        if self.in_comment {
            return;
        }
        let mk = m.as_bytes();
        if !self.in_string {
            if b == mk[self.cm_match as usize] {
                self.cm_match += 1;
                if self.cm_match as usize == mk.len() {
                    self.in_comment = true;
                    self.cm_match = 0;
                }
                return;
            }
            // A partial marker was content after all.
            if self.cm_match > 0 {
                let held = self.cm_match as usize;
                self.cm_match = 0;
                for &q in &mk[..held] {
                    self.push(q);
                }
                if b == mk[0] {
                    self.cm_match = 1;
                    return;
                }
            }
        }
        if self.in_string {
            if self.escaped {
                self.escaped = false;
            } else if b == b'\\' {
                self.escaped = true;
            } else if b == b'"' {
                self.in_string = false;
            }
        } else if b == b'"' {
            self.in_string = true;
        }
        self.push(b);
    }

    #[inline]
    fn flush_utf8_raw(&mut self) {
        for i in 0..self.utf8_len as usize {
            self.h.byte(self.utf8[i]);
        }
        self.utf8_len = 0;
        self.utf8_need = 0;
    }

    /// Emits one content byte after whitespace rules (case folding here).
    #[inline]
    fn emit(&mut self, b: u8) {
        if !self.case {
            self.h.byte(b);
            return;
        }
        if self.utf8_len > 0 {
            if b & 0xC0 == 0x80 {
                self.utf8[self.utf8_len as usize] = b;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_need {
                    let n = self.utf8_len as usize;
                    match std::str::from_utf8(&self.utf8[..n])
                        .ok()
                        .and_then(|s| s.chars().next())
                    {
                        Some(c) => {
                            let mut buf = [0u8; 4];
                            for lc in c.to_lowercase() {
                                self.h.bytes(lc.encode_utf8(&mut buf).as_bytes());
                            }
                            self.utf8_len = 0;
                            self.utf8_need = 0;
                        }
                        None => self.flush_utf8_raw(),
                    }
                }
                return;
            }
            self.flush_utf8_raw();
        }
        let need = match b {
            0x00..=0x7F => {
                self.h.byte(b.to_ascii_lowercase());
                return;
            }
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => {
                self.h.byte(b);
                return;
            }
        };
        self.utf8[0] = b;
        self.utf8_len = 1;
        self.utf8_need = need;
    }

    pub fn content(&mut self, s: &[u8]) {
        if self.raw {
            if self.blank {
                self.blank = s.iter().all(|&b| is_ws(b));
            }
            self.h.bytes(s);
            return;
        }
        for &b in s {
            self.strip(b);
        }
    }

    /// One content byte after comment stripping (whitespace rules).
    fn push(&mut self, b: u8) {
        {
            let ws = is_ws(b);
            if !ws {
                self.blank = false;
            }
            match self.ws {
                Whitespace::Exact => self.emit(b),
                Whitespace::All => {
                    if !ws {
                        self.emit(b)
                    }
                }
                Whitespace::LeadingTrailing => {
                    if ws {
                        if !self.at_start {
                            self.pending.push(b);
                        }
                    } else {
                        self.at_start = false;
                        if !self.pending.is_empty() {
                            let p = std::mem::take(&mut self.pending);
                            for &q in &p {
                                self.emit(q);
                            }
                            self.pending = p;
                            self.pending.clear();
                        }
                        self.emit(b);
                    }
                }
                Whitespace::Amount => {
                    if ws {
                        self.pending_ws = true;
                    } else {
                        if self.pending_ws {
                            self.emit(b' ');
                            self.pending_ws = false;
                        }
                        self.emit(b);
                    }
                }
            }
        }
    }

    /// Ends the line; returns `(hash, blank)` and resets for the next one.
    pub fn end(&mut self, terminator: &[u8]) -> (u64, bool) {
        if self.cm_match > 0 {
            let m = self.comment.expect("matching a marker");
            for &q in &m.as_bytes()[..self.cm_match as usize] {
                self.push(q);
            }
        }
        self.cm_match = 0;
        self.in_comment = false;
        self.in_string = false;
        self.escaped = false;
        if self.utf8_len > 0 {
            self.flush_utf8_raw();
        }
        let mut h = self.h;
        if !self.eol {
            h.byte(0xFF);
            h.bytes(terminator);
        }
        let r = (h.finish(), self.blank);
        self.h = Hasher::new();
        self.at_start = true;
        self.blank = true;
        self.pending.clear();
        self.pending_ws = false;
        r
    }
}

/// Hash and blank flag of one whole line (content without terminator).
pub fn hash_line(o: &DiffOptions, content: &[u8], terminator: &[u8]) -> (u64, bool) {
    let mut l = LineHash::new(o);
    l.content(content);
    l.end(terminator)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(o: &DiffOptions, s: &str) -> u64 {
        hash_line(o, s.as_bytes(), b"\n").0
    }

    #[test]
    fn pieces_hash_like_the_whole() {
        let o = DiffOptions::default();
        let s = b"the quick brown fox jumps over the lazy dog 0123456789";
        let whole = hash_line(&o, s, b"\n");
        for cut in 0..s.len() {
            let mut l = LineHash::new(&o);
            l.content(&s[..cut]);
            l.content(&s[cut..]);
            assert_eq!(l.end(b"\n"), whole, "cut {cut}");
        }
        assert_ne!(h(&o, "ab"), h(&o, "ba"));
        assert_ne!(h(&o, "a"), h(&o, "a\0"));
        assert_ne!(h(&o, ""), h(&o, "\0"));
    }

    #[test]
    fn options_normalise() {
        let ci = DiffOptions {
            ignore_case: true,
            ..Default::default()
        };
        assert_eq!(h(&ci, "HeLLo ÁRBOL"), h(&ci, "hello árbol"));
        assert_ne!(h(&ci, "hello"), h(&ci, "hellO!"));
        let all = DiffOptions {
            whitespace: Whitespace::All,
            ..Default::default()
        };
        assert_eq!(h(&all, " a b\tc "), h(&all, "abc"));
        let lt = DiffOptions {
            whitespace: Whitespace::LeadingTrailing,
            ..Default::default()
        };
        assert_eq!(h(&lt, "  a  b \t"), h(&lt, "a  b"));
        assert_ne!(h(&lt, "a  b"), h(&lt, "a b"));
        let am = DiffOptions {
            whitespace: Whitespace::Amount,
            ..Default::default()
        };
        assert_eq!(h(&am, "a   b\t"), h(&am, "a b"));
        assert_ne!(h(&am, "ab"), h(&am, "a b"));
        let d = DiffOptions::default();
        assert_ne!(hash_line(&d, b"x", b"\r\n").0, hash_line(&d, b"x", b"\n").0);
        let eol = DiffOptions {
            ignore_eol: true,
            ..Default::default()
        };
        assert_eq!(
            hash_line(&eol, b"x", b"\r\n").0,
            hash_line(&eol, b"x", b"").0
        );
        assert!(hash_line(&d, b" \t", b"\n").1);
        assert!(!hash_line(&d, b" x", b"\n").1);
    }

    #[test]
    fn comments_are_ignored() {
        let c = DiffOptions {
            ignore_comments: crate::CommentMarker::new("//"),
            ..Default::default()
        };
        assert_eq!(h(&c, "a = 1; // uno"), h(&c, "a = 1; // one"));
        assert_ne!(h(&c, "a = 1; // uno"), h(&c, "a = 2; // uno"));
        // Inside a string it is not a comment; a lone "/" is content.
        assert_ne!(h(&c, "s = \"//x\""), h(&c, "s = \"//y\""));
        assert_ne!(h(&c, "a / b"), h(&c, "a  b"));
        assert_eq!(h(&c, "a /"), h(&c, "a /"));
        assert_ne!(h(&c, "a /"), h(&c, "a "));
        // A comment-only line is blank.
        assert!(hash_line(&c, b"   // nada", b"\n").1);
        // Pieces hash like the whole line.
        let mut l = LineHash::new(&c);
        l.content(b"x /");
        l.content(b"/ y");
        assert_eq!(l.end(b"\n"), hash_line(&c, b"x // y", b"\n"));
        let w = DiffOptions {
            whitespace: Whitespace::LeadingTrailing,
            ..c
        };
        assert_ne!(h(&w, "x  # a"), h(&w, "x"), "markers are per language");
        let hash = DiffOptions {
            ignore_comments: crate::CommentMarker::new("#"),
            whitespace: Whitespace::LeadingTrailing,
            ..Default::default()
        };
        assert_eq!(h(&hash, "x  # a"), h(&hash, "x"));
    }
}
