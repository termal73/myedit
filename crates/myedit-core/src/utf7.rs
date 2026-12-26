//! UTF-7 (RFC 2152), which `encoding_rs` does not provide: a streaming
//! decoder and encoder of our own.
//!
//! Encoding writes the RFC's "directly encoded" set D plus space, tab, CR
//! and LF as themselves, `+` as `+-` and everything else as modified Base64
//! runs (`+...-`), always closed with `-` so the next character can never
//! be mistaken for Base64. Decoding accepts any valid UTF-7 (optional
//! direct characters included); malformed input becomes U+FFFD.

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_value(b: u8) -> Option<u32> {
    Some(match b {
        b'A'..=b'Z' => b - b'A',
        b'a'..=b'z' => b - b'a' + 26,
        b'0'..=b'9' => b - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    } as u32)
}

/// Characters written as themselves (RFC 2152 set D, space, tab, CR, LF).
fn is_direct(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '\'' | '(' | ')' | ',' | '-' | '.' | '/' | ':' | '?' | ' ' | '\t' | '\r' | '\n'
        )
}

/// Streaming UTF-7 encoder: feed text in any pieces, then [`finish`].
///
/// [`finish`]: Utf7Encoder::finish
#[derive(Default)]
pub struct Utf7Encoder {
    in_b64: bool,
    bits: u32,
    nbits: u32,
}

impl Utf7Encoder {
    pub fn new() -> Utf7Encoder {
        Utf7Encoder::default()
    }

    fn push_unit(&mut self, u: u16, out: &mut Vec<u8>) {
        self.bits = (self.bits << 16) | u as u32;
        self.nbits += 16;
        while self.nbits >= 6 {
            self.nbits -= 6;
            out.push(B64[((self.bits >> self.nbits) & 63) as usize]);
        }
        self.bits &= (1 << self.nbits) - 1;
    }

    fn close(&mut self, out: &mut Vec<u8>) {
        if self.in_b64 {
            if self.nbits > 0 {
                out.push(B64[((self.bits << (6 - self.nbits)) & 63) as usize]);
            }
            out.push(b'-');
            self.in_b64 = false;
            self.bits = 0;
            self.nbits = 0;
        }
    }

    /// Appends the UTF-7 bytes of `s` to `out`.
    pub fn push_str(&mut self, s: &str, out: &mut Vec<u8>) {
        for c in s.chars() {
            if is_direct(c) {
                self.close(out);
                out.push(c as u8);
            } else if c == '+' && !self.in_b64 {
                out.extend_from_slice(b"+-");
            } else {
                if !self.in_b64 {
                    out.push(b'+');
                    self.in_b64 = true;
                }
                let mut buf = [0u16; 2];
                for &u in c.encode_utf16(&mut buf).iter() {
                    self.push_unit(u, out);
                }
            }
        }
    }

    /// Closes an open Base64 run.
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        self.close(out);
    }
}

/// The whole of `s` in UTF-7.
pub fn encode(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() + s.len() / 4);
    let mut e = Utf7Encoder::new();
    e.push_str(s, &mut out);
    e.finish(&mut out);
    out
}

/// Streaming UTF-7 decoder: input in arbitrary pieces (a Base64 run or a
/// surrogate pair split between pieces is carried over).
#[derive(Default)]
pub struct Utf7Decoder {
    in_b64: bool,
    /// Right after the `+` that opened the run (`+-` is a literal `+`).
    just_opened: bool,
    bits: u32,
    nbits: u32,
    high: Option<u16>,
}

impl Utf7Decoder {
    pub fn new() -> Utf7Decoder {
        Utf7Decoder::default()
    }

    fn unit(&mut self, u: u16, out: &mut String) {
        match (self.high.take(), u) {
            (Some(h), 0xDC00..=0xDFFF) => {
                let c = 0x10000 + (((h as u32) - 0xD800) << 10) + (u as u32 - 0xDC00);
                out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
            }
            (h, 0xD800..=0xDBFF) => {
                if h.is_some() {
                    out.push('\u{FFFD}');
                }
                self.high = Some(u);
            }
            (h, _) => {
                if h.is_some() {
                    out.push('\u{FFFD}');
                }
                out.push(char::from_u32(u as u32).unwrap_or('\u{FFFD}'));
            }
        }
    }

    fn end_run(&mut self, out: &mut String) {
        // Leftover bits must be zero padding shorter than 6 bits.
        if self.nbits >= 6 || (self.bits & ((1 << self.nbits) - 1)) != 0 {
            out.push('\u{FFFD}');
        }
        if self.high.take().is_some() {
            out.push('\u{FFFD}');
        }
        self.in_b64 = false;
        self.bits = 0;
        self.nbits = 0;
    }

    /// Decodes `input` (more follows unless `last`), appending to `out`.
    pub fn feed(&mut self, input: &[u8], last: bool, out: &mut String) {
        for &b in input {
            if self.in_b64 {
                if let Some(v) = b64_value(b) {
                    self.just_opened = false;
                    self.bits = (self.bits << 6) | v;
                    self.nbits += 6;
                    if self.nbits >= 16 {
                        self.nbits -= 16;
                        let u = (self.bits >> self.nbits) as u16;
                        self.bits &= (1 << self.nbits) - 1;
                        self.unit(u, out);
                    }
                    continue;
                }
                let opened = std::mem::take(&mut self.just_opened);
                self.end_run(out);
                if b == b'-' {
                    if opened {
                        out.push('+');
                    }
                    continue;
                }
            }
            if b == b'+' {
                self.in_b64 = true;
                self.just_opened = true;
            } else if b < 0x80 {
                out.push(b as char);
            } else {
                out.push('\u{FFFD}');
            }
        }
        if last && self.in_b64 {
            let opened = std::mem::take(&mut self.just_opened);
            self.end_run(out);
            if opened {
                out.push('\u{FFFD}');
            }
        }
    }
}

/// The whole of `bytes` decoded from UTF-7.
pub fn decode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    Utf7Decoder::new().feed(bytes, true, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_examples() {
        // RFC 2152 examples.
        assert_eq!(decode(b"A+ImIDkQ."), "A\u{2262}\u{0391}.");
        assert_eq!(decode(b"Hi Mom -+Jjo--!"), "Hi Mom -\u{263A}-!");
        assert_eq!(decode(b"+ZeVnLIqe-"), "\u{65E5}\u{672C}\u{8A9E}");
        assert_eq!(decode(b"1 +- 1 = 2"), "1 + 1 = 2");
        // "=" is not in set D: it goes in a Base64 run.
        assert_eq!(encode("1 + 1 = 2"), b"1 +- 1 +AD0- 2");
        assert_eq!(encode("A\u{2262}\u{0391}."), b"A+ImIDkQ-.");
        assert_eq!(encode("\u{65E5}\u{672C}\u{8A9E}"), b"+ZeVnLIqe-");
    }

    #[test]
    fn round_trips_everything() {
        let s = "Hola, señor: ñandú ~ \\ \"quoted\" {x} [y] 日本語 😀 a+b=c\r\nfin\t!";
        let e = encode(s);
        assert!(e.iter().all(|b| b.is_ascii()));
        assert_eq!(decode(&e), s);
        // Streaming in awkward pieces gives the same result.
        let mut out = String::new();
        let mut d = Utf7Decoder::new();
        let chunks: Vec<&[u8]> = e.chunks(3).collect();
        for (i, c) in chunks.iter().enumerate() {
            d.feed(c, i + 1 == chunks.len(), &mut out);
        }
        assert_eq!(out, s);
        let mut enc = Utf7Encoder::new();
        let mut bytes = Vec::new();
        for piece in ["Hola, se", "ñ", "or 😀", "😀 fin"] {
            enc.push_str(piece, &mut bytes);
        }
        enc.finish(&mut bytes);
        assert_eq!(decode(&bytes), "Hola, señor 😀😀 fin");
    }

    #[test]
    fn malformed_input_is_replaced() {
        assert_eq!(decode(b"a\xFFb"), "a\u{FFFD}b");
        // A lone high surrogate.
        assert_eq!(decode(&encode("x")), "x");
        assert!(decode(b"+2D3-").contains('\u{FFFD}'));
        // An unterminated "+" at the very end.
        assert_eq!(decode(b"abc+"), "abc\u{FFFD}");
    }
}
