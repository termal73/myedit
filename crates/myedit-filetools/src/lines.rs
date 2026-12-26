//! Streaming reader that cuts a file into bounded "pieces" at line ends,
//! aware of UTF-16 (where a line feed is two bytes).

use std::io::{self, Read};

use myedit_core::Encoding;

/// A piece is never longer than this (bounded memory for any line length).
pub const PIECE_MAX: usize = 1 << 20;
const BUF: usize = 4 << 20;

/// How a line end is encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// Single byte `0A` (UTF-8 and every ASCII-compatible encoding).
    Byte,
    /// `0A 00` at an even offset.
    Utf16Le,
    /// `00 0A` at an even offset.
    Utf16Be,
}

impl Unit {
    pub fn of(enc: Encoding) -> Unit {
        match enc {
            Encoding::Utf16Le => Unit::Utf16Le,
            Encoding::Utf16Be => Unit::Utf16Be,
            _ => Unit::Byte,
        }
    }

    /// Size in bytes of a code unit.
    pub fn width(self) -> usize {
        match self {
            Unit::Byte => 1,
            _ => 2,
        }
    }
}

/// Index just after the first line feed in `s` (aligned for UTF-16).
pub fn find_eol(s: &[u8], unit: Unit) -> Option<usize> {
    match unit {
        Unit::Byte => memchr::memchr(b'\n', s).map(|i| i + 1),
        Unit::Utf16Le => {
            let mut from = 0;
            while let Some(i) = memchr::memchr(b'\n', &s[from..]) {
                let i = from + i;
                if i % 2 == 0 && s.get(i + 1) == Some(&0) {
                    return Some(i + 2);
                }
                from = i + 1;
            }
            None
        }
        Unit::Utf16Be => {
            let mut from = 0;
            while let Some(i) = memchr::memchr(b'\n', &s[from..]) {
                let i = from + i;
                if i % 2 == 1 && s[i - 1] == 0 {
                    return Some(i + 1);
                }
                from = i + 1;
            }
            None
        }
    }
}

/// One piece of the stream, as indices into [`LineReader::buf`].
#[derive(Clone, Copy, Debug)]
pub struct Piece {
    pub start: usize,
    pub end: usize,
    /// First piece of its line.
    pub starts_line: bool,
    /// Ends with a line feed.
    pub ends_line: bool,
}

impl Piece {
    pub fn len(&self) -> usize {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.end == self.start
    }
}

pub struct LineReader<R: Read> {
    r: R,
    buf: Vec<u8>,
    pos: usize,
    end: usize,
    eof: bool,
    unit: Unit,
    prev_ended: bool,
    /// Bytes consumed (returned as pieces) so far.
    consumed: u64,
}

impl<R: Read> LineReader<R> {
    pub fn new(r: R, unit: Unit) -> Self {
        LineReader {
            r,
            buf: vec![0u8; BUF + PIECE_MAX],
            pos: 0,
            end: 0,
            eof: false,
            unit,
            prev_ended: true,
            consumed: 0,
        }
    }

    pub fn consumed(&self) -> u64 {
        self.consumed
    }

    pub fn bytes(&self, p: &Piece) -> &[u8] {
        &self.buf[p.start..p.end]
    }

    fn refill(&mut self) -> io::Result<()> {
        self.buf.copy_within(self.pos..self.end, 0);
        self.end -= self.pos;
        self.pos = 0;
        while self.end < self.buf.len() && !self.eof {
            let n = self.r.read(&mut self.buf[self.end..])?;
            if n == 0 {
                self.eof = true;
            }
            self.end += n;
            // One read is enough unless it was tiny.
            if self.end >= PIECE_MAX * 2 {
                break;
            }
        }
        Ok(())
    }

    /// The next piece, or `None` at the end of the stream.
    pub fn next_piece(&mut self) -> io::Result<Option<Piece>> {
        loop {
            let avail = self.end - self.pos;
            let limit = avail.min(PIECE_MAX);
            let region = &self.buf[self.pos..self.pos + limit];
            let (len, ends) = if let Some(e) = find_eol(region, self.unit) {
                (e, true)
            } else if avail >= PIECE_MAX {
                (PIECE_MAX, false)
            } else if self.eof {
                if avail == 0 {
                    return Ok(None);
                }
                (avail, false)
            } else {
                self.refill()?;
                continue;
            };
            let p = Piece {
                start: self.pos,
                end: self.pos + len,
                starts_line: self.prev_ended,
                ends_line: ends,
            };
            self.pos += len;
            self.consumed += len as u64;
            self.prev_ended = ends;
            return Ok(Some(p));
        }
    }
}

/// Largest cut `<= want` (within `bytes`) that does not split a character
/// of `enc`.
pub fn align_cut(enc: Encoding, bytes: &[u8], want: usize) -> usize {
    let mut cut = want.min(bytes.len());
    match enc {
        Encoding::Utf16Le | Encoding::Utf16Be => {
            cut &= !1;
            // Do not separate a surrogate pair.
            if cut >= 2 && cut < bytes.len() {
                let hi = if enc == Encoding::Utf16Le {
                    bytes[cut - 1]
                } else {
                    bytes[cut - 2]
                };
                if (0xD8..0xDC).contains(&hi) {
                    cut -= 2;
                }
            }
        }
        Encoding::Utf8 => {
            while cut > 0 && cut < bytes.len() && (bytes[cut] & 0xC0) == 0x80 {
                cut -= 1;
            }
        }
        _ => {}
    }
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_follow_lines() {
        let data = b"ab\ncd\r\nef";
        let mut r = LineReader::new(&data[..], Unit::Byte);
        let mut got = Vec::new();
        while let Some(p) = r.next_piece().unwrap() {
            got.push((r.bytes(&p).to_vec(), p.starts_line, p.ends_line));
        }
        assert_eq!(
            got,
            vec![
                (b"ab\n".to_vec(), true, true),
                (b"cd\r\n".to_vec(), true, true),
                (b"ef".to_vec(), true, false),
            ]
        );
    }

    #[test]
    fn long_lines_are_chunked() {
        let mut data = vec![b'a'; PIECE_MAX * 2 + 10];
        data.push(b'\n');
        let mut r = LineReader::new(&data[..], Unit::Byte);
        let mut n = 0;
        let mut starts = 0;
        while let Some(p) = r.next_piece().unwrap() {
            assert!(p.len() <= PIECE_MAX);
            n += p.len();
            starts += p.starts_line as usize;
        }
        assert_eq!(n, data.len());
        assert_eq!(starts, 1);
    }

    #[test]
    fn utf16_line_feeds_are_aligned() {
        // "a\n" "Ċ" (0A 01) "\n" in UTF-16LE.
        let data = [0x61, 0, 0x0A, 0, 0x0A, 0x01, 0x0A, 0];
        let mut r = LineReader::new(&data[..], Unit::Utf16Le);
        let a = r.next_piece().unwrap().unwrap();
        assert_eq!((a.start, a.end), (0, 4));
        let b = r.next_piece().unwrap().unwrap();
        assert_eq!((b.start, b.end), (4, 8));
        assert!(r.next_piece().unwrap().is_none());
    }

    #[test]
    fn cuts_keep_characters_whole() {
        let s = "aé".as_bytes(); // 61 C3 A9
        assert_eq!(align_cut(Encoding::Utf8, s, 2), 1);
        assert_eq!(align_cut(Encoding::Utf8, s, 3), 3);
        assert_eq!(align_cut(Encoding::Utf16Le, &[0x61, 0, 0x62, 0], 3), 2);
    }
}
