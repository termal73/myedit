//! Encoders / decoders: Base64, percent, HTML entities, JSON strings,
//! Unicode normalization, full-width / half-width.

use super::TransformError;
use unicode_normalization::UnicodeNormalization;

type R = Result<String, TransformError>;

// ---------------------------------------------------------------- Base64

const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64_encode(bytes: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for ch in bytes.chunks(3) {
        let n = (ch[0] as u32) << 16
            | (*ch.get(1).unwrap_or(&0) as u32) << 8
            | *ch.get(2).unwrap_or(&0) as u32;
        out.push(alphabet[(n >> 18) as usize & 63] as char);
        out.push(alphabet[(n >> 12) as usize & 63] as char);
        if ch.len() > 1 {
            out.push(alphabet[(n >> 6) as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
        if ch.len() > 2 {
            out.push(alphabet[n as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

/// Standard Base64 (with `=` padding) of the UTF-8 bytes.
pub fn base64_encode(text: &str) -> String {
    b64_encode(text.as_bytes(), STD, true)
}

/// URL-safe Base64 (`-` `_`, no padding).
pub fn base64_url_encode(text: &str) -> String {
    b64_encode(text.as_bytes(), URL, false)
}

/// Decodes either alphabet, with or without padding, ignoring whitespace.
pub fn base64_decode(text: &str) -> R {
    let mut vals: Vec<u8> = Vec::with_capacity(text.len());
    let mut pads = 0;
    for c in text.chars() {
        let v = match c {
            'A'..='Z' => c as u8 - b'A',
            'a'..='z' => c as u8 - b'a' + 26,
            '0'..='9' => c as u8 - b'0' + 52,
            '+' | '-' => 62,
            '/' | '_' => 63,
            '=' => {
                pads += 1;
                continue;
            }
            c if c.is_whitespace() => continue,
            _ => {
                return Err(TransformError::new(format!(
                    "Base64 no válido: carácter «{c}»"
                )))
            }
        };
        if pads > 0 {
            return Err(TransformError::new(
                "Base64 no válido: datos tras el relleno",
            ));
        }
        vals.push(v);
    }
    if vals.len() % 4 == 1 {
        return Err(TransformError::new("Base64 no válido: longitud incorrecta"));
    }
    let mut bytes = Vec::with_capacity(vals.len() * 3 / 4);
    for ch in vals.chunks(4) {
        let n = ch.iter().fold(0u32, |a, v| a << 6 | *v as u32) << (6 * (4 - ch.len()));
        bytes.push((n >> 16) as u8);
        if ch.len() > 2 {
            bytes.push((n >> 8) as u8);
        }
        if ch.len() > 3 {
            bytes.push(n as u8);
        }
    }
    String::from_utf8(bytes)
        .map_err(|_| TransformError::new("El resultado no es texto UTF-8 válido"))
}

/// Standard Base64 (with `=` padding) of raw bytes.
pub fn base64_encode_bytes(bytes: &[u8]) -> String {
    b64_encode(bytes, STD, true)
}

/// Incremental Base64 decoder (either alphabet, padding optional,
/// whitespace ignored) for text too big to hold whole: feed it pieces of
/// any size, then [`finish`](Self::finish).
#[derive(Clone, Debug, Default)]
pub struct Base64Decoder {
    acc: u32,
    n: u8,
    pads: u32,
}

impl Base64Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes `text` (ASCII; anything else is an error) into `out`.
    pub fn feed(&mut self, text: &[u8], out: &mut Vec<u8>) -> Result<(), TransformError> {
        for &c in text {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                b'=' => {
                    self.pads += 1;
                    continue;
                }
                c if c.is_ascii_whitespace() => continue,
                _ => {
                    return Err(TransformError::new(if c.is_ascii() {
                        format!("Base64 no válido: carácter «{}»", c as char)
                    } else {
                        "Base64 no válido: carácter no ASCII".to_string()
                    }))
                }
            };
            if self.pads > 0 {
                return Err(TransformError::new(
                    "Base64 no válido: datos tras el relleno",
                ));
            }
            self.acc = self.acc << 6 | v as u32;
            self.n += 1;
            if self.n == 4 {
                out.extend_from_slice(&[
                    (self.acc >> 16) as u8,
                    (self.acc >> 8) as u8,
                    self.acc as u8,
                ]);
                self.acc = 0;
                self.n = 0;
            }
        }
        Ok(())
    }

    /// The last bytes (a final group of 2 or 3 characters).
    pub fn finish(self, out: &mut Vec<u8>) -> Result<(), TransformError> {
        // Padding, when present, completes the last group exactly:
        // `xx==` or `xxx=` (so `Zm9v=` and `Zg=` are refused).
        let pads_ok = matches!((self.n, self.pads), (_, 0) | (2, 2) | (3, 1));
        if !pads_ok {
            return Err(TransformError::new(
                "Base64 no válido: relleno «=» incorrecto",
            ));
        }
        match self.n {
            0 => {}
            1 => return Err(TransformError::new("Base64 no válido: longitud incorrecta")),
            2 => out.push((self.acc >> 4) as u8),
            _ => {
                let n = self.acc << 6;
                out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8]);
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------------------- UCN

/// Universal character names (C, C++): every character outside ASCII as
/// `\uXXXX`, or `\UXXXXXXXX` above the BMP.
pub fn ucn_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let u = c as u32;
        if u < 0x80 {
            out.push(c);
        } else if u <= 0xFFFF {
            out.push_str(&format!("\\u{u:04X}"));
        } else {
            out.push_str(&format!("\\U{u:08X}"));
        }
    }
    out
}

/// Turns `\uXXXX` and `\UXXXXXXXX` back into characters (a surrogate
/// pair written as two `\u` is joined); anything else is kept as it is.
pub fn ucn_decode(text: &str) -> R {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut last = 0;
    let hex = |s: usize, n: usize| -> Option<u32> {
        let t = text.get(s..s + n)?;
        t.bytes()
            .all(|c| c.is_ascii_hexdigit())
            .then(|| u32::from_str_radix(t, 16).ok())
            .flatten()
    };
    while i + 1 < b.len() {
        if b[i] != b'\\' {
            i += 1;
            continue;
        }
        let (n, step) = match b[i + 1] {
            b'u' => (4, 6),
            b'U' => (8, 10),
            b'\\' => {
                i += 2;
                continue;
            }
            _ => {
                i += 1;
                continue;
            }
        };
        let Some(mut u) = hex(i + 2, n) else {
            i += 1;
            continue;
        };
        let mut len = step;
        if (0xD800..0xDC00).contains(&u)
            && b.get(i + 6) == Some(&b'\\')
            && b.get(i + 7) == Some(&b'u')
        {
            if let Some(lo) = hex(i + 8, 4).filter(|lo| (0xDC00..0xE000).contains(lo)) {
                u = 0x10000 + ((u - 0xD800) << 10) + (lo - 0xDC00);
                len = 12;
            }
        }
        let Some(c) = char::from_u32(u) else {
            return Err(TransformError::new(format!(
                "Nombre universal no válido: {}",
                &text[i..i + len]
            )));
        };
        out.push_str(&text[last..i]);
        out.push(c);
        i += len;
        last = i;
    }
    out.push_str(&text[last..]);
    Ok(out)
}

// --------------------------------------------------------------- Percent

/// Percent-encodes everything except `A-Z a-z 0-9 - _ . ~`.
pub fn url_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Decodes `%XX` sequences (malformed ones are left as they are).
pub fn url_decode(text: &str) -> R {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).map_err(|_| TransformError::new("El resultado no es texto UTF-8 válido"))
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

// ------------------------------------------------------------------ HTML

/// Escapes `& < > " '`.
pub fn html_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// [`html_encode`] plus every non-ASCII character as `&#N;`.
pub fn html_encode_numeric(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in html_encode(text).chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            out.push_str(&format!("&#{};", c as u32));
        }
    }
    out
}

const NAMED: &[(&str, char)] = &[
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
    ("nbsp", '\u{a0}'),
    ("copy", '©'),
    ("reg", '®'),
    ("trade", '™'),
    ("euro", '€'),
    ("pound", '£'),
    ("yen", '¥'),
    ("cent", '¢'),
    ("sect", '§'),
    ("deg", '°'),
    ("plusmn", '±'),
    ("micro", 'µ'),
    ("para", '¶'),
    ("middot", '·'),
    ("times", '×'),
    ("divide", '÷'),
    ("laquo", '«'),
    ("raquo", '»'),
    ("iexcl", '¡'),
    ("iquest", '¿'),
    ("ndash", '–'),
    ("mdash", '—'),
    ("lsquo", '\u{2018}'),
    ("rsquo", '\u{2019}'),
    ("ldquo", '\u{201c}'),
    ("rdquo", '\u{201d}'),
    ("bull", '•'),
    ("hellip", '…'),
    ("aacute", 'á'),
    ("eacute", 'é'),
    ("iacute", 'í'),
    ("oacute", 'ó'),
    ("uacute", 'ú'),
    ("Aacute", 'Á'),
    ("Eacute", 'É'),
    ("Iacute", 'Í'),
    ("Oacute", 'Ó'),
    ("Uacute", 'Ú'),
    ("ntilde", 'ñ'),
    ("Ntilde", 'Ñ'),
    ("uuml", 'ü'),
    ("Uuml", 'Ü'),
    ("ccedil", 'ç'),
    ("Ccedil", 'Ç'),
];

/// Decodes the basic named entities and numeric ones (`&#233;`, `&#xE9;`).
/// Unknown or malformed entities are left untouched.
pub fn html_decode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(semi) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..semi];
        let decoded = if let Some(num) = name.strip_prefix('#') {
            let code = match num.strip_prefix(['x', 'X']) {
                Some(h) => u32::from_str_radix(h, 16).ok(),
                None => num.parse::<u32>().ok(),
            };
            code.and_then(char::from_u32)
        } else {
            NAMED.iter().find(|(n, _)| *n == name).map(|(_, c)| *c)
        };
        match decoded {
            Some(c) if !name.is_empty() => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

// ------------------------------------------------------------------ JSON

/// Escapes text for the inside of a JSON string (no surrounding quotes).
pub fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Reverses [`json_escape`] (also `\/` and `\uXXXX`, with surrogate pairs).
pub fn json_unescape(text: &str) -> R {
    let mut out = String::with_capacity(text.len());
    let mut it = text.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let bad = |s: &str| TransformError::new(format!("Secuencia de escape JSON no válida: {s}"));
        match it.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('/') => out.push('/'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some('u') => {
                let hi = hex4(&mut it).ok_or_else(|| bad("\\u"))?;
                if (0xD800..0xDC00).contains(&hi) {
                    let mut look = it.clone();
                    if look.next() == Some('\\') && look.next() == Some('u') {
                        if let Some(lo) = hex4(&mut look) {
                            if (0xDC00..0xE000).contains(&lo) {
                                it = look;
                                let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                                out.push(char::from_u32(cp).ok_or_else(|| bad("\\u"))?);
                                continue;
                            }
                        }
                    }
                    return Err(bad("sustituto sin pareja"));
                }
                out.push(char::from_u32(hi).ok_or_else(|| bad("\\u"))?);
            }
            Some(o) => return Err(bad(&format!("\\{o}"))),
            None => return Err(bad("\\ al final")),
        }
    }
    Ok(out)
}

fn hex4(it: &mut std::str::Chars) -> Option<u32> {
    let mut v = 0;
    for _ in 0..4 {
        v = v << 4 | it.next()?.to_digit(16)?;
    }
    Some(v)
}

// --------------------------------------------------------- Normalization

pub fn nfc(text: &str) -> String {
    text.nfc().collect()
}
pub fn nfd(text: &str) -> String {
    text.nfd().collect()
}
pub fn nfkc(text: &str) -> String {
    text.nfkc().collect()
}
pub fn nfkd(text: &str) -> String {
    text.nfkd().collect()
}

// -------------------------------------------------- Full / half width

/// ASCII (and space) to the full-width forms (`A` -> `Ａ`, space -> U+3000).
pub fn to_fullwidth(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            ' ' => '\u{3000}',
            '!'..='~' => char::from_u32(c as u32 + 0xFEE0).unwrap_or(c),
            '¢' => '\u{FFE0}',
            '£' => '\u{FFE1}',
            '¬' => '\u{FFE2}',
            '¯' => '\u{FFE3}',
            '¥' => '\u{FFE5}',
            '₩' => '\u{FFE6}',
            c => c,
        })
        .collect()
}

/// Full-width forms back to ASCII (and U+3000 to a space).
pub fn to_halfwidth(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{3000}' => ' ',
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            '\u{FFE0}' => '¢',
            '\u{FFE1}' => '£',
            '\u{FFE2}' => '¬',
            '\u{FFE3}' => '¯',
            '\u{FFE5}' => '¥',
            '\u{FFE6}' => '₩',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_stream_decoder() {
        let bytes: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let text = base64_encode_bytes(&bytes);
        // Fed in uneven pieces with line breaks: the same bytes.
        let wrapped: String = text
            .as_bytes()
            .chunks(76)
            .map(|c| format!("{}\r\n", std::str::from_utf8(c).unwrap()))
            .collect();
        for step in [1, 3, 7, 1000] {
            let mut d = Base64Decoder::new();
            let mut out = Vec::new();
            for piece in wrapped.as_bytes().chunks(step) {
                d.feed(piece, &mut out).unwrap();
            }
            d.finish(&mut out).unwrap();
            assert_eq!(out, bytes, "step {step}");
        }
        for (t, want) in [("Zg==", &b"f"[..]), ("Zm8", b"fo"), ("Pz8_", b"???")] {
            let mut d = Base64Decoder::new();
            let mut out = Vec::new();
            d.feed(t.as_bytes(), &mut out).unwrap();
            d.finish(&mut out).unwrap();
            assert_eq!(out, want, "{t}");
        }
        let mut out = Vec::new();
        for bad in [
            "Zm9v=", "Zm9v==", "Zg=", "Zg===", "Zm8==", "=", "Zm9vYg=", "====",
        ] {
            let mut d = Base64Decoder::new();
            let fed = d.feed(bad.as_bytes(), &mut out);
            assert!(
                fed.is_err() || d.finish(&mut out).is_err(),
                "{bad} accepted"
            );
        }
        assert!(Base64Decoder::new().feed(b"Zg=x", &mut out).is_err());
        assert!(Base64Decoder::new()
            .feed("añ".as_bytes(), &mut out)
            .is_err());
        let mut d = Base64Decoder::new();
        d.feed(b"Z", &mut out).unwrap();
        assert!(d.finish(&mut out).is_err());
    }

    #[test]
    fn universal_character_names() {
        assert_eq!(ucn_encode("año €𝄞!"), "a\\u00F1o \\u20AC\\U0001D11E!");
        assert_eq!(
            ucn_decode("a\\u00F1o \\u20AC\\U0001D11E!").unwrap(),
            "año €𝄞!"
        );
        assert_eq!(ucn_decode("\\uD834\\uDD1E").unwrap(), "𝄞", "surrogate pair");
        assert_eq!(
            ucn_decode("c:\\\\users \\uZZZZ \\u12").unwrap(),
            "c:\\\\users \\uZZZZ \\u12"
        );
        assert!(ucn_decode("\\uD800 solo").is_err());
        let s = "texto con ñ y 漢字";
        assert_eq!(ucn_decode(&ucn_encode(s)).unwrap(), s);
    }

    #[test]
    fn base64() {
        assert_eq!(base64_encode(""), "");
        assert_eq!(base64_encode("f"), "Zg==");
        assert_eq!(base64_encode("fo"), "Zm8=");
        assert_eq!(base64_encode("foo"), "Zm9v");
        assert_eq!(base64_encode("foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode("ñandú €"), "w7FhbmTDuiDigqw=");
        assert_eq!(base64_decode("w7FhbmTDuiDigqw=").unwrap(), "ñandú €");
        assert_eq!(base64_url_encode("???>>>"), "Pz8_Pj4-");
        assert_eq!(base64_url_encode("f"), "Zg");
        assert_eq!(base64_decode("Pz8_Pj4-").unwrap(), "???>>>");
        assert_eq!(base64_decode("Zm9v\r\nYmFy").unwrap(), "foobar");
        assert_eq!(base64_decode("Zg").unwrap(), "f");
        assert!(base64_decode("Zm9v*").is_err());
        assert!(base64_decode("Z").is_err());
        assert!(base64_decode("/w==").is_err(), "0xFF is not UTF-8");
    }

    #[test]
    fn percent() {
        assert_eq!(url_encode("a b&c/ñ~"), "a%20b%26c%2F%C3%B1~");
        assert_eq!(url_decode("a%20b%26c%2F%C3%B1~").unwrap(), "a b&c/ñ~");
        assert_eq!(url_decode("100%").unwrap(), "100%");
        assert_eq!(url_decode("%zz%4").unwrap(), "%zz%4");
        assert_eq!(url_decode("%41").unwrap(), "A");
        assert!(url_decode("%FF").is_err());
    }

    #[test]
    fn html() {
        assert_eq!(
            html_encode("<a href=\"x\">'&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
        assert_eq!(html_encode_numeric("é<"), "&#233;&lt;");
        assert_eq!(
            html_decode("&lt;p&gt; &amp; &eacute; &#233; &#xE9; &euro;"),
            "<p> & é é é €"
        );
        assert_eq!(
            html_decode("a & b &unknown; &#xZZ; &;"),
            "a & b &unknown; &#xZZ; &;"
        );
        assert_eq!(html_decode("&amp"), "&amp");
        assert_eq!(html_decode("&#128512;"), "\u{1F600}");
    }

    #[test]
    fn json() {
        assert_eq!(
            json_escape("a\"b\\c\n\r\t\u{1}ñ"),
            "a\\\"b\\\\c\\n\\r\\t\\u0001ñ"
        );
        assert_eq!(
            json_unescape("a\\\"b\\\\c\\n\\r\\t\\u0001\\u00f1\\/").unwrap(),
            "a\"b\\c\n\r\t\u{1}ñ/"
        );
        assert_eq!(json_unescape("\\ud83d\\ude00").unwrap(), "\u{1F600}");
        assert!(json_unescape("\\ud83d").is_err());
        assert!(json_unescape("\\q").is_err());
        assert!(json_unescape("abc\\").is_err());
        let s = "line1\r\nline2\t\"q\" \\ \u{1F600}";
        assert_eq!(json_unescape(&json_escape(s)).unwrap(), s);
    }

    #[test]
    fn normalization() {
        let composed = "é";
        let decomposed = "e\u{301}";
        assert_eq!(nfd(composed), decomposed);
        assert_eq!(nfc(decomposed), composed);
        assert_eq!(nfkc("ﬁ ①"), "fi 1");
        assert_eq!(nfkd("ﬁ"), "fi");
        assert_eq!(nfc(""), "");
    }

    #[test]
    fn width() {
        assert_eq!(to_fullwidth("Ab1 !"), "Ａｂ１\u{3000}！");
        assert_eq!(to_halfwidth("Ａｂ１\u{3000}！"), "Ab1 !");
        assert_eq!(to_halfwidth(&to_fullwidth("Hello, ñ ~")), "Hello, ñ ~");
        assert_eq!(to_fullwidth("a\r\nb"), "ａ\r\nｂ");
    }
}
