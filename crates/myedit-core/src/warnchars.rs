//! "Caracteres de aviso" (Find Warning Character): characters that are
//! invisible, change the text direction, look like other characters or
//! are not text at all, and bytes that are not UTF-8.
//!
//! Used as a search engine ([`crate::SearchMode::Warning`]): find next /
//! previous and find all jump to them, and [`describe`] names them.

/// Why a character is suspicious.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WarnKind {
    /// C0 / C1 control characters other than tab, LF and CR.
    Control,
    /// Zero-width and other invisible characters (ZWSP, ZWJ, BOM, soft
    /// hyphen, invisible operators, tags...).
    Invisible,
    /// Bidirectional controls (LRE, RLO, isolates, marks...).
    Bidi,
    /// Spaces that are not U+0020 (NBSP, thin, ideographic...) and the
    /// line / paragraph separators.
    Space,
    /// A letter of another script that looks Latin, next to a Latin
    /// letter (Cyrillic `а`, Greek `ο`...), or a fullwidth Latin letter.
    Confusable,
    /// U+FFFD, noncharacters and private use characters.
    Replacement,
    /// Bytes that are not valid UTF-8.
    InvalidUtf8,
}

impl WarnKind {
    /// Spanish label.
    pub fn label(self) -> &'static str {
        match self {
            WarnKind::Control => "Carácter de control",
            WarnKind::Invisible => "Carácter invisible (ancho cero)",
            WarnKind::Bidi => "Control de dirección bidireccional",
            WarnKind::Space => "Espacio especial",
            WarnKind::Confusable => "Posible homógrafo (se parece a una letra latina)",
            WarnKind::Replacement => "Carácter de sustitución, no carácter o de uso privado",
            WarnKind::InvalidUtf8 => "Bytes no UTF-8",
        }
    }
}

/// Cyrillic, Greek and other letters that look like Latin ones.
const CONFUSABLES: &[char] = &[
    // Cyrillic
    'а', 'в', 'е', 'к', 'м', 'н', 'о', 'р', 'с', 'т', 'у', 'х', 'ѕ', 'і', 'ј', 'ԁ', 'ԛ', 'ԝ', 'ɡ',
    'А', 'В', 'Е', 'К', 'М', 'Н', 'О', 'Р', 'С', 'Т', 'Х', 'Ѕ', 'І', 'Ј', 'Ү', 'Ԛ', 'Ԝ',
    // Greek
    'α', 'ο', 'ν', 'ρ', 'τ', 'υ', 'ι', 'κ', 'Α', 'Β', 'Ε', 'Ζ', 'Η', 'Ι', 'Κ', 'Μ', 'Ν', 'Ο', 'Ρ',
    'Τ', 'Υ', 'Χ', // Armenian / others
    'օ', 'ս', 'ց', 'ɑ', 'ı', 'ℓ',
];

/// The kind of `c` when it is suspicious on its own (confusables need
/// their neighbours, see [`classify`]).
pub fn kind_of(c: char) -> Option<WarnKind> {
    let u = c as u32;
    Some(match u {
        0x09 | 0x0A | 0x0D => return None,
        0x00..=0x1F | 0x7F => WarnKind::Control,
        0x85 => WarnKind::Space,
        0x80..=0x9F => WarnKind::Control,
        0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 => {
            WarnKind::Space
        }
        0xAD
        | 0x34F
        | 0x115F
        | 0x1160
        | 0x17B4
        | 0x17B5
        | 0x180E
        | 0x200B..=0x200D
        | 0x2060..=0x2064
        | 0x3164
        | 0xFEFF
        | 0xFFA0
        | 0xE0000..=0xE007F => WarnKind::Invisible,
        0x61C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069 => WarnKind::Bidi,
        0xFFFD | 0xFFFE | 0xFFFF | 0xFDD0..=0xFDEF | 0xE000..=0xF8FF | 0xF0000..=0x10FFFF => {
            WarnKind::Replacement
        }
        _ => return None,
    })
}

fn latin(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_ascii_alphabetic())
}

/// The kind of `c` between `prev` and `next` (confusables only count next
/// to an ASCII letter, as in `pаypal` with a Cyrillic `а`).
pub fn classify(c: char, prev: Option<char>, next: Option<char>) -> Option<WarnKind> {
    if let Some(k) = kind_of(c) {
        return Some(k);
    }
    let fullwidth =
        ('\u{FF21}'..='\u{FF3A}').contains(&c) || ('\u{FF41}'..='\u{FF5A}').contains(&c);
    if (CONFUSABLES.contains(&c) || fullwidth) && (latin(prev) || latin(next)) {
        return Some(WarnKind::Confusable);
    }
    None
}

/// The character ending at byte `i` of `hay` (exclusive), if valid.
fn char_before(hay: &[u8], i: usize) -> Option<char> {
    let lo = i.saturating_sub(4);
    (lo..i).rev().find_map(|s| {
        std::str::from_utf8(&hay[s..i])
            .ok()
            .and_then(|t| t.chars().next())
    })
}

/// First suspicious character or invalid byte sequence starting at or
/// after `at`: `(start, end, kind)`.
pub fn find_warning(hay: &[u8], at: usize) -> Option<(usize, usize, WarnKind)> {
    let mut i = at;
    while i < hay.len() {
        // Fast skip over plain ASCII text.
        let b = hay[i];
        if (0x20..0x7F).contains(&b) {
            i += 1;
            continue;
        }
        if b < 0x80 {
            if let Some(k) = kind_of(b as char) {
                return Some((i, i + 1, k));
            }
            i += 1;
            continue;
        }
        let end = (i + 4).min(hay.len());
        match std::str::from_utf8(&hay[i..end]) {
            Ok(s) => {
                let c = s.chars().next()?;
                let n = c.len_utf8();
                if let Some(k) = classify(c, char_before(hay, i), next_char(hay, i + n)) {
                    return Some((i, i + n, k));
                }
                i += n;
            }
            Err(e) if e.valid_up_to() > 0 => {
                let s = std::str::from_utf8(&hay[i..i + e.valid_up_to()]).ok()?;
                let c = s.chars().next()?;
                let n = c.len_utf8();
                if let Some(k) = classify(c, char_before(hay, i), next_char(hay, i + n)) {
                    return Some((i, i + n, k));
                }
                i += n;
            }
            Err(e) => {
                // A sequence cut by the end of a search window lies in its
                // overlap: the next window sees it whole.
                let n = e.error_len().unwrap_or(end - i);
                return Some((i, i + n, WarnKind::InvalidUtf8));
            }
        }
    }
    None
}

fn next_char(hay: &[u8], i: usize) -> Option<char> {
    let end = (i + 4).min(hay.len());
    match std::str::from_utf8(&hay[i.min(end)..end]) {
        Ok(s) => s.chars().next(),
        Err(e) => std::str::from_utf8(&hay[i..i + e.valid_up_to()])
            .ok()
            .and_then(|s| s.chars().next()),
    }
}

/// A short Spanish description of the match `bytes` (e.g. `U+200B
/// Carácter invisible (ancho cero)`).
pub fn describe(bytes: &[u8], kind: WarnKind) -> String {
    match std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.chars().next())
    {
        Some(c) if kind != WarnKind::InvalidUtf8 => {
            format!("U+{:04X} {}{}", c as u32, kind.label(), name_hint(c))
        }
        _ => {
            let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
            format!("{} ({})", kind.label(), hex.join(" "))
        }
    }
}

/// The common name of the best-known suspicious characters.
fn name_hint(c: char) -> &'static str {
    match c as u32 {
        0xA0 => ": espacio de no separación",
        0x202F => ": espacio estrecho de no separación",
        0x200B => ": espacio de ancho cero",
        0x200C => ": no unión de ancho cero",
        0x200D => ": unión de ancho cero",
        0x2060 => ": unión de palabras",
        0xFEFF => ": marca de orden de bytes (BOM)",
        0xAD => ": guion virtual",
        0x200E => ": marca izquierda a derecha",
        0x200F => ": marca derecha a izquierda",
        0x202E => ": invertir dirección (RLO)",
        0x2028 => ": separador de línea",
        0x2029 => ": separador de párrafo",
        0x3000 => ": espacio ideográfico",
        0xFFFD => ": carácter de sustitución",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(s: &[u8]) -> Vec<(usize, usize, WarnKind)> {
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(m) = find_warning(s, at) {
            at = m.1;
            out.push(m);
        }
        out
    }

    #[test]
    fn finds_each_kind() {
        let t = "a\u{200B}b\tc\u{202E}d\u{A0}e pаypal x\u{1}y \u{FFFD} ok\r\n";
        let k: Vec<WarnKind> = all(t.as_bytes()).iter().map(|m| m.2).collect();
        assert_eq!(
            k,
            vec![
                WarnKind::Invisible,
                WarnKind::Bidi,
                WarnKind::Space,
                WarnKind::Confusable,
                WarnKind::Control,
                WarnKind::Replacement
            ]
        );
        let first = all(t.as_bytes())[0];
        assert_eq!(&t.as_bytes()[first.0..first.1], "\u{200B}".as_bytes());
    }

    #[test]
    fn plain_text_cyrillic_is_not_flagged() {
        assert!(all("привет мир, Ελληνικά".as_bytes()).is_empty());
        assert!(all("ñandú café — “comillas” …\ttab\n".as_bytes()).is_empty());
    }

    #[test]
    fn invalid_bytes() {
        let m = all(b"ok\xFFok\xE2\x82");
        assert_eq!(
            m,
            vec![(2, 3, WarnKind::InvalidUtf8), (5, 7, WarnKind::InvalidUtf8)]
        );
        assert!(describe(b"\xFF", WarnKind::InvalidUtf8).contains("FF"));
        assert_eq!(
            describe("\u{200B}".as_bytes(), WarnKind::Invisible),
            "U+200B Carácter invisible (ancho cero): espacio de ancho cero"
        );
    }
}
