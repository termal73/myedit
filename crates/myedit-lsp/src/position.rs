//! Conversion between our byte offsets (UTF-8) and LSP positions
//! (`line`, `character`), where `character` counts UTF-16 code units by
//! default, or bytes / code points when the server negotiated
//! `positionEncoding` `utf-8` / `utf-32`.
//!
//! Lines end at `\n`, `\r\n` or a lone `\r` (as the LSP specification says).
//! A position past the end of its line is clamped to the line end; one in
//! the middle of a character (e.g. between the two UTF-16 units of an
//! emoji) snaps to the start of that character.

use serde_json::{json, Value};

/// How the `character` of a position is counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PositionEncoding {
    Utf8,
    #[default]
    Utf16,
    Utf32,
}

impl PositionEncoding {
    pub fn from_name(s: &str) -> Option<PositionEncoding> {
        match s {
            "utf-8" => Some(PositionEncoding::Utf8),
            "utf-16" => Some(PositionEncoding::Utf16),
            "utf-32" => Some(PositionEncoding::Utf32),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            PositionEncoding::Utf8 => "utf-8",
            PositionEncoding::Utf16 => "utf-16",
            PositionEncoding::Utf32 => "utf-32",
        }
    }

    /// Units of `c` in this encoding.
    fn units(self, c: char) -> u32 {
        match self {
            PositionEncoding::Utf8 => c.len_utf8() as u32,
            PositionEncoding::Utf16 => c.len_utf16() as u32,
            PositionEncoding::Utf32 => 1,
        }
    }
}

/// An LSP position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

/// An LSP range (end exclusive).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LspRange {
    pub start: Position,
    pub end: Position,
}

impl Position {
    pub fn new(line: u32, character: u32) -> Position {
        Position { line, character }
    }

    pub fn to_json(self) -> Value {
        json!({ "line": self.line, "character": self.character })
    }

    pub fn from_json(v: &Value) -> Option<Position> {
        Some(Position {
            line: v.get("line")?.as_u64()? as u32,
            character: v.get("character")?.as_u64()? as u32,
        })
    }
}

impl LspRange {
    pub fn to_json(self) -> Value {
        json!({ "start": self.start.to_json(), "end": self.end.to_json() })
    }

    pub fn from_json(v: &Value) -> Option<LspRange> {
        Some(LspRange {
            start: Position::from_json(v.get("start")?)?,
            end: Position::from_json(v.get("end")?)?,
        })
    }
}

/// Line starts of a text, for position conversions.
#[derive(Clone, Debug, Default)]
pub struct LineIndex {
    /// Byte offset where each line starts (the first is 0).
    starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: &str) -> LineIndex {
        let b = text.as_bytes();
        let mut starts = vec![0];
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'\n' => starts.push(i + 1),
                b'\r' => {
                    if b.get(i + 1) == Some(&b'\n') {
                        i += 1;
                    }
                    starts.push(i + 1);
                }
                _ => {}
            }
            i += 1;
        }
        LineIndex { starts }
    }

    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    pub fn line_start(&self, line: usize) -> Option<usize> {
        self.starts.get(line).copied()
    }

    /// Byte range of `line` without its terminator.
    pub fn line_range(&self, text: &str, line: usize) -> Option<std::ops::Range<usize>> {
        let s = *self.starts.get(line)?;
        let mut e = self.starts.get(line + 1).copied().unwrap_or(text.len());
        let b = text.as_bytes();
        if e > s && b[e - 1] == b'\n' {
            e -= 1;
        }
        if e > s && b[e - 1] == b'\r' {
            e -= 1;
        }
        Some(s..e)
    }

    /// Line containing byte `off` (clamped to the text).
    pub fn line_of(&self, off: usize) -> usize {
        self.starts.partition_point(|&s| s <= off).saturating_sub(1)
    }

    /// LSP position of byte offset `off` (clamped to the text and snapped
    /// back to a character boundary).
    pub fn position(&self, text: &str, off: usize, enc: PositionEncoding) -> Position {
        let mut off = off.min(text.len());
        while !text.is_char_boundary(off) {
            off -= 1;
        }
        let line = self.line_of(off);
        let r = self.line_range(text, line).unwrap_or(off..off);
        let upto = off.min(r.end).max(r.start);
        Position {
            line: line as u32,
            character: units_of(&text[r.start..upto], enc),
        }
    }

    /// Byte offset of an LSP position (clamped to its line; lines past the
    /// end go to the end of the text).
    pub fn offset(&self, text: &str, pos: Position, enc: PositionEncoding) -> usize {
        let Some(r) = self.line_range(text, pos.line as usize) else {
            return text.len();
        };
        r.start + byte_of_units(&text[r.clone()], pos.character, enc)
    }

    pub fn range(&self, text: &str, r: std::ops::Range<usize>, enc: PositionEncoding) -> LspRange {
        LspRange {
            start: self.position(text, r.start, enc),
            end: self.position(text, r.end, enc),
        }
    }

    pub fn offsets(
        &self,
        text: &str,
        r: LspRange,
        enc: PositionEncoding,
    ) -> std::ops::Range<usize> {
        let a = self.offset(text, r.start, enc);
        let b = self.offset(text, r.end, enc);
        a.min(b)..a.max(b)
    }
}

/// Length of `s` in units of `enc`.
pub fn units_of(s: &str, enc: PositionEncoding) -> u32 {
    match enc {
        PositionEncoding::Utf8 => s.len() as u32,
        PositionEncoding::Utf16 => s.encode_utf16().count() as u32,
        PositionEncoding::Utf32 => s.chars().count() as u32,
    }
}

/// Byte index in `line` of the character at `units` units of `enc`; a
/// count past the end gives the line length, one inside a character gives
/// that character's start.
pub fn byte_of_units(line: &str, units: u32, enc: PositionEncoding) -> usize {
    let mut n = 0u32;
    for (i, c) in line.char_indices() {
        let w = enc.units(c);
        if n + w > units {
            return i;
        }
        n += w;
        if n == units {
            return i + c.len_utf8();
        }
    }
    line.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use PositionEncoding::*;

    #[test]
    fn utf16_with_emoji_and_cjk() {
        // "a😀b漢字c": a(1B,1u) 😀(4B,2u) b(1B,1u) 漢(3B,1u) 字(3B,1u) c
        let line = "a😀b漢字c";
        assert_eq!(byte_of_units(line, 0, Utf16), 0);
        assert_eq!(byte_of_units(line, 1, Utf16), 1);
        // Inside the surrogate pair: snaps to the emoji start.
        assert_eq!(byte_of_units(line, 2, Utf16), 1);
        assert_eq!(byte_of_units(line, 3, Utf16), 5);
        assert_eq!(byte_of_units(line, 4, Utf16), 6);
        assert_eq!(byte_of_units(line, 5, Utf16), 9);
        assert_eq!(byte_of_units(line, 6, Utf16), 12);
        assert_eq!(byte_of_units(line, 7, Utf16), 13);
        assert_eq!(byte_of_units(line, 99, Utf16), 13);
        assert_eq!(units_of(&line[..5], Utf16), 3);
        assert_eq!(units_of(&line[..12], Utf16), 6);
        // Other encodings.
        assert_eq!(byte_of_units(line, 5, Utf8), 5);
        assert_eq!(byte_of_units(line, 3, Utf8), 1, "inside the emoji");
        assert_eq!(byte_of_units(line, 2, Utf32), 5);
        assert_eq!(units_of(line, Utf32), 6);
        assert_eq!(units_of(line, Utf8), 13);
    }

    #[test]
    fn positions_round_trip_on_every_boundary() {
        let text = "fn 😀() {\r\n  let 名前 = \"🎉x\";\n}\rúltima";
        let idx = LineIndex::new(text);
        assert_eq!(idx.line_count(), 4);
        for enc in [Utf8, Utf16, Utf32] {
            for (off, _) in text.char_indices().chain([(text.len(), ' ')]) {
                let p = idx.position(text, off, enc);
                let back = idx.offset(text, p, enc);
                // Offsets on a line terminator map to the line end.
                let line = idx.line_range(text, p.line as usize).unwrap();
                assert_eq!(back, off.min(line.end), "{enc:?} {off} {p:?}");
            }
        }
        // Line 1, after "  let 名前" = 2+4 units + 2 CJK.
        let off = text.find(" = ").unwrap();
        assert_eq!(idx.position(text, off, Utf16), Position::new(1, 8));
        assert_eq!(idx.position(text, off, Utf8), Position::new(1, 12));
        // After the party emoji: 2 units in UTF-16.
        let x = text.find("x\"").unwrap();
        let p = idx.position(text, x, Utf16);
        assert_eq!(p, Position::new(1, 14));
        assert_eq!(idx.offset(text, p, Utf16), x);
        // Past the end of a line / of the text.
        assert_eq!(idx.offset(text, Position::new(0, 500), Utf16), 11);
        assert_eq!(idx.offset(text, Position::new(9, 0), Utf16), text.len());
        // A lone CR ends a line.
        assert_eq!(idx.position(text, text.len(), Utf16), Position::new(3, 6));
    }

    #[test]
    fn offsets_inside_a_character_snap_back() {
        let text = "😀";
        let idx = LineIndex::new(text);
        assert_eq!(idx.position(text, 2, Utf16), Position::new(0, 0));
        assert_eq!(idx.position(text, 4, Utf16), Position::new(0, 2));
    }
}
