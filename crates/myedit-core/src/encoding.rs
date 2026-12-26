//! Encoding detection, transcoding to UTF-8 on load and re-encoding on save.
//!
//! The document always works on UTF-8 bytes internally:
//! * UTF-8 files are mapped as-is (invalid sequences are shown as U+FFFD but
//!   written back byte-for-byte unless edited).
//! * UTF-16 LE/BE and legacy (Windows-1252, Shift_JIS, ...) files are
//!   transcoded to UTF-8 once: in
//!   memory below [`INLINE_TRANSCODE_LIMIT`], otherwise into a temporary file
//!   (in `%TEMP%`) by a background thread with progress, which is then mapped.
//!   Saving re-encodes to the original encoding.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Files in a non-UTF-8 encoding up to this size are transcoded synchronously
/// in memory; larger ones are transcoded to a temp file in the background.
pub const INLINE_TRANSCODE_LIMIT: u64 = 16 << 20;

/// How many bytes are inspected to detect the encoding.
pub(crate) const SNIFF_LEN: usize = 512 << 10;

/// Text encodings supported for reading and writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Windows1252,
    /// UTF-7 (RFC 2152), our own codec (`encoding_rs` has none).
    Utf7,
    /// Any other encoding supported by `encoding_rs` (detected by
    /// `chardetng`, e.g. Shift_JIS, GBK, ISO-8859-2, windows-1251).
    Other(&'static encoding_rs::Encoding),
}

impl Encoding {
    /// Human-readable name.
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
            Encoding::Windows1252 => "Windows-1252",
            Encoding::Utf7 => "UTF-7",
            Encoding::Other(e) => e.name(),
        }
    }

    /// The byte-order mark for this encoding (empty for legacy encodings).
    pub fn bom(self) -> &'static [u8] {
        match self {
            Encoding::Utf8 => &[0xEF, 0xBB, 0xBF],
            Encoding::Utf16Le => &[0xFF, 0xFE],
            Encoding::Utf16Be => &[0xFE, 0xFF],
            Encoding::Windows1252 | Encoding::Utf7 | Encoding::Other(_) => &[],
        }
    }

    /// Whether a BOM is written by default when saving into this encoding
    /// (used by save-as into a different encoding).
    pub fn default_bom(self) -> bool {
        matches!(self, Encoding::Utf16Le | Encoding::Utf16Be)
    }

    /// The `encoding_rs` codec (`None` for UTF-7, decoded by our own).
    pub fn encoding_rs(self) -> Option<&'static encoding_rs::Encoding> {
        Some(match self {
            Encoding::Utf8 => encoding_rs::UTF_8,
            Encoding::Utf16Le => encoding_rs::UTF_16LE,
            Encoding::Utf16Be => encoding_rs::UTF_16BE,
            Encoding::Windows1252 => encoding_rs::WINDOWS_1252,
            Encoding::Utf7 => return None,
            Encoding::Other(e) => e,
        })
    }

    /// Decodes a whole buffer (without BOM); malformed input becomes
    /// U+FFFD.
    pub fn decode_all(self, bytes: &[u8]) -> String {
        match self.encoding_rs() {
            Some(e) => e.decode_without_bom_handling(bytes).0.into_owned(),
            None => crate::utf7::decode(bytes),
        }
    }

    /// Encodes a whole string; `None` when a character cannot be
    /// represented (UTF-7 and the UTFs can represent everything).
    pub fn encode_all(self, s: &str) -> Option<Vec<u8>> {
        match self {
            Encoding::Utf8 => Some(s.as_bytes().to_vec()),
            Encoding::Utf16Le => Some(s.encode_utf16().flat_map(u16::to_le_bytes).collect()),
            Encoding::Utf16Be => Some(s.encode_utf16().flat_map(u16::to_be_bytes).collect()),
            Encoding::Utf7 => Some(crate::utf7::encode(s)),
            Encoding::Windows1252 | Encoding::Other(_) => {
                let (b, _, bad) = self.encoding_rs()?.encode(s);
                (!bad).then(|| b.into_owned())
            }
        }
    }

    /// The encoding named `label` (`"UTF-7"`, `"utf-7"` or any WHATWG
    /// label `encoding_rs` knows).
    pub fn from_label(label: &str) -> Option<Encoding> {
        let l = label.trim();
        if l.eq_ignore_ascii_case("utf-7") || l.eq_ignore_ascii_case("utf7") {
            return Some(Encoding::Utf7);
        }
        encoding_rs::Encoding::for_label(l.as_bytes()).map(Encoding::from_encoding_rs)
    }

    /// Maps an `encoding_rs` encoding to this enum.
    pub fn from_encoding_rs(e: &'static encoding_rs::Encoding) -> Encoding {
        if e == encoding_rs::UTF_8 {
            Encoding::Utf8
        } else if e == encoding_rs::UTF_16LE {
            Encoding::Utf16Le
        } else if e == encoding_rs::UTF_16BE {
            Encoding::Utf16Be
        } else if e == encoding_rs::WINDOWS_1252 {
            Encoding::Windows1252
        } else {
            Encoding::Other(e)
        }
    }
}

/// Dominant line terminator of a document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LineEnding {
    Lf,
    CrLf,
    Cr,
}

impl LineEnding {
    /// The terminator text; what the UI should insert for "new line".
    pub fn as_str(self) -> &'static str {
        match self {
            LineEnding::Lf => "\n",
            LineEnding::CrLf => "\r\n",
            LineEnding::Cr => "\r",
        }
    }

    /// Most frequent terminator in `sample` (CRLF when there is none).
    pub fn detect_in(sample: &[u8]) -> LineEnding {
        LineEnding::detect(sample)
    }

    /// Most frequent terminator in `sample`; CRLF when there is none.
    pub(crate) fn detect(sample: &[u8]) -> LineEnding {
        let (mut lf, mut crlf, mut cr) = (0usize, 0usize, 0usize);
        for i in memchr::memchr2_iter(b'\n', b'\r', sample) {
            if sample[i] == b'\n' {
                if i > 0 && sample[i - 1] == b'\r' {
                    crlf += 1;
                } else {
                    lf += 1;
                }
            } else if sample.get(i + 1) != Some(&b'\n') {
                cr += 1;
            }
        }
        if lf > crlf && lf >= cr {
            LineEnding::Lf
        } else if cr > crlf && cr > lf {
            LineEnding::Cr
        } else {
            LineEnding::CrLf
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Detected {
    pub encoding: Encoding,
    pub bom: bool,
    pub bom_len: usize,
}

/// Public form of the detection used when opening a document: returns the
/// encoding, whether a BOM is present and the BOM length in bytes.
pub fn detect_encoding(bytes: &[u8]) -> (Encoding, bool, usize) {
    let d = detect(bytes);
    (d.encoding, d.bom, d.bom_len)
}

/// Detects the encoding of a file from its leading bytes: BOM first, then a
/// strong UTF-16 (no BOM) pattern, then UTF-8 validity of the first
/// [`SNIFF_LEN`] bytes, then `chardetng` (legacy encodings; usually
/// Windows-1252 for Western text).
pub(crate) fn detect(bytes: &[u8]) -> Detected {
    for enc in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
        let bom = enc.bom();
        if bytes.starts_with(bom) {
            return Detected {
                encoding: enc,
                bom: true,
                bom_len: bom.len(),
            };
        }
    }
    let none = |encoding| Detected {
        encoding,
        bom: false,
        bom_len: 0,
    };
    if let Some(enc) = sniff_utf16(bytes) {
        return none(enc);
    }
    let sample = &bytes[..bytes.len().min(SNIFF_LEN)];
    match std::str::from_utf8(sample) {
        Ok(_) => none(Encoding::Utf8),
        // Truncated multi-byte sequence at the end of the sample: still UTF-8.
        Err(e) if e.error_len().is_none() => none(Encoding::Utf8),
        Err(_) if mostly_utf8(sample) => none(Encoding::Utf8),
        Err(_) => {
            let mut det = chardetng::EncodingDetector::new();
            det.feed(sample, sample.len() == bytes.len());
            none(Encoding::from_encoding_rs(det.guess(None, false)))
        }
    }
}

/// True when `sample` has valid multibyte UTF-8 sequences and its invalid
/// bytes are under 0.1 % of all non-ASCII bytes: a UTF-8 file with a few
/// corrupt bytes (shown lossily) rather than a legacy 8-bit encoding.
fn mostly_utf8(sample: &[u8]) -> bool {
    let non_ascii = |b: &[u8]| b.iter().filter(|b| !b.is_ascii()).count();
    let (mut valid, mut invalid, mut rest) = (0usize, 0usize, sample);
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(_) => {
                valid += non_ascii(rest);
                break;
            }
            Err(e) => {
                let ok = e.valid_up_to();
                valid += non_ascii(&rest[..ok]);
                let Some(bad) = e.error_len() else { break };
                invalid += bad;
                rest = &rest[ok + bad..];
            }
        }
    }
    valid > 0 && invalid * 1000 < valid + invalid
}

/// Detection result when the caller forces an encoding: only a matching BOM
/// is skipped.
pub(crate) fn detect_forced(enc: Encoding, bytes: &[u8]) -> Detected {
    let bom = enc.bom();
    if !bom.is_empty() && bytes.starts_with(bom) {
        Detected {
            encoding: enc,
            bom: true,
            bom_len: bom.len(),
        }
    } else {
        Detected {
            encoding: enc,
            bom: false,
            bom_len: 0,
        }
    }
}

fn sniff_utf16(bytes: &[u8]) -> Option<Encoding> {
    let sample = &bytes[..bytes.len().min(64 << 10) & !1];
    if sample.len() < 16 {
        return None;
    }
    let pairs = sample.len() / 2;
    let even_zero = sample.iter().step_by(2).filter(|&&b| b == 0).count();
    let odd_zero = sample
        .iter()
        .skip(1)
        .step_by(2)
        .filter(|&&b| b == 0)
        .count();
    // Real UTF-16 text has (almost) no NUL code units.
    let nul_units = sample
        .as_chunks::<2>()
        .0
        .iter()
        .filter(|c| c[0] == 0 && c[1] == 0)
        .count();
    if nul_units * 100 > pairs {
        return None;
    }
    if odd_zero * 4 >= pairs * 3 && even_zero * 20 <= pairs {
        Some(Encoding::Utf16Le)
    } else if even_zero * 4 >= pairs * 3 && odd_zero * 20 <= pairs {
        Some(Encoding::Utf16Be)
    } else {
        None
    }
}

/// Streaming decoder from `enc` to UTF-8: input may be fed in arbitrary
/// pieces (sequences split between pieces are carried over).
pub struct Transcoder {
    dec: Decoder,
    buf: Vec<u8>,
}

enum Decoder {
    Rs(encoding_rs::Decoder),
    Utf7(crate::utf7::Utf7Decoder, String),
}

impl Transcoder {
    pub fn new(enc: Encoding) -> Transcoder {
        Transcoder {
            dec: match enc.encoding_rs() {
                Some(e) => Decoder::Rs(e.new_decoder_without_bom_handling()),
                None => Decoder::Utf7(crate::utf7::Utf7Decoder::new(), String::new()),
            },
            buf: vec![0u8; 256 << 10],
        }
    }

    /// Decodes `input` (followed by more unless `last`) into `out`.
    /// Malformed input becomes U+FFFD.
    pub fn feed(&mut self, mut input: &[u8], last: bool, out: &mut impl Write) -> io::Result<()> {
        let dec = match &mut self.dec {
            Decoder::Rs(d) => d,
            Decoder::Utf7(d, s) => {
                for piece in input.chunks(256 << 10) {
                    s.clear();
                    d.feed(piece, false, s);
                    out.write_all(s.as_bytes())?;
                }
                if last {
                    s.clear();
                    d.feed(&[], true, s);
                    out.write_all(s.as_bytes())?;
                }
                return Ok(());
            }
        };
        loop {
            let (res, read, written, _) = dec.decode_to_utf8(input, &mut self.buf, last);
            out.write_all(&self.buf[..written])?;
            input = &input[read..];
            if res == encoding_rs::CoderResult::InputEmpty {
                return Ok(());
            }
        }
    }
}

/// Decodes `src` (without BOM) from `enc` into UTF-8, writing to `out`.
/// Malformed input becomes U+FFFD.
pub(crate) fn transcode_to_utf8(
    src: &[u8],
    enc: Encoding,
    out: &mut impl Write,
    progress: Option<&AtomicU64>,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    let mut tr = Transcoder::new(enc);
    let step = 1 << 20;
    let mut done = 0usize;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "transcoding cancelled",
            ));
        }
        let end = (done + step).min(src.len());
        let last = end == src.len();
        tr.feed(&src[done..end], last, out)?;
        done = end;
        if let Some(p) = progress {
            p.store(done as u64, Ordering::Relaxed);
        }
        if last {
            return Ok(());
        }
    }
}

/// Splits a stream of UTF-8 byte chunks (arbitrary boundaries, possibly
/// invalid) into `&str` pieces; invalid sequences become U+FFFD.
struct Utf8Stream {
    carry: Vec<u8>,
    staging: Vec<u8>,
}

impl Utf8Stream {
    fn feed(
        &mut self,
        chunk: &[u8],
        emit: &mut impl FnMut(&str) -> io::Result<()>,
    ) -> io::Result<()> {
        for sub in chunk.chunks(1 << 20) {
            self.staging.clear();
            self.staging.append(&mut self.carry);
            self.staging.extend_from_slice(sub);
            let mut data = &self.staging[..];
            loop {
                match std::str::from_utf8(data) {
                    Ok(s) => {
                        emit(s)?;
                        break;
                    }
                    Err(e) => {
                        let v = e.valid_up_to();
                        if v > 0 {
                            emit(std::str::from_utf8(&data[..v]).unwrap_or_default())?;
                        }
                        match e.error_len() {
                            Some(n) => {
                                emit("\u{FFFD}")?;
                                data = &data[v + n..];
                            }
                            None => {
                                self.carry.extend_from_slice(&data[v..]);
                                break;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self, emit: &mut impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
        if !self.carry.is_empty() {
            self.carry.clear();
            emit("\u{FFFD}")?;
        }
        Ok(())
    }
}

/// Writes the UTF-8 chunks re-encoded as `enc` (with an optional BOM).
/// Returns the number of characters that could not be represented and were
/// written as `?` (only possible for Windows-1252).
pub(crate) fn encode_stream<C: AsRef<[u8]>, W: Write>(
    chunks: impl Iterator<Item = C>,
    enc: Encoding,
    bom: bool,
    w: &mut W,
    progress: &AtomicU64,
) -> io::Result<u64> {
    if bom {
        w.write_all(enc.bom())?;
    }
    let mut consumed = 0u64;
    let mut unmappable = 0u64;
    if enc == Encoding::Utf8 {
        for c in chunks {
            let c = c.as_ref();
            w.write_all(c)?;
            consumed += c.len() as u64;
            progress.store(consumed, Ordering::Relaxed);
        }
        return Ok(0);
    }
    let mut stream = Utf8Stream {
        carry: Vec::new(),
        staging: Vec::new(),
    };
    let mut out: Vec<u8> = Vec::with_capacity(128 << 10);
    let mut encoder = enc
        .encoding_rs()
        .unwrap_or(encoding_rs::UTF_8)
        .new_encoder();
    let mut utf7 = crate::utf7::Utf7Encoder::new();
    let mut emit = |s: &str| -> io::Result<()> {
        match enc {
            Encoding::Utf7 => {
                utf7.push_str(s, &mut out);
                if out.len() >= 64 << 10 {
                    w.write_all(&out)?;
                    out.clear();
                }
            }
            Encoding::Utf16Le | Encoding::Utf16Be => {
                for u in s.encode_utf16() {
                    let b = if enc == Encoding::Utf16Le {
                        u.to_le_bytes()
                    } else {
                        u.to_be_bytes()
                    };
                    out.extend_from_slice(&b);
                }
                if out.len() >= 64 << 10 {
                    w.write_all(&out)?;
                    out.clear();
                }
            }
            _ => {
                let mut input = s;
                let mut buf = [0u8; 16 << 10];
                loop {
                    let (res, read, written) =
                        encoder.encode_from_utf8_without_replacement(input, &mut buf, false);
                    w.write_all(&buf[..written])?;
                    input = &input[read..];
                    match res {
                        encoding_rs::EncoderResult::InputEmpty => break,
                        encoding_rs::EncoderResult::OutputFull => {}
                        encoding_rs::EncoderResult::Unmappable(_) => {
                            w.write_all(b"?")?;
                            unmappable += 1;
                        }
                    }
                }
            }
        }
        Ok(())
    };
    for c in chunks {
        let c = c.as_ref();
        stream.feed(c, &mut emit)?;
        consumed += c.len() as u64;
        progress.store(consumed, Ordering::Relaxed);
    }
    stream.finish(&mut emit)?;
    drop(emit);
    if enc == Encoding::Utf7 {
        utf7.finish(&mut out);
    }
    w.write_all(&out)?;
    if !matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be | Encoding::Utf7) {
        // Flush stateful encoders (e.g. ISO-2022-JP returns to ASCII).
        let mut buf = [0u8; 64];
        let (_, _, written) = encoder.encode_from_utf8_without_replacement("", &mut buf, true);
        w.write_all(&buf[..written])?;
    }
    Ok(unmappable)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(text: &str, enc: Encoding, bom: bool) {
        let p = AtomicU64::new(0);
        // Split the input at awkward places to exercise the carry logic.
        let bytes = text.as_bytes();
        let chunks: Vec<&[u8]> = bytes.chunks(3).collect();
        let mut encoded = Vec::new();
        let bad = encode_stream(chunks.into_iter(), enc, bom, &mut encoded, &p).unwrap();
        assert_eq!(bad, 0);
        let det = detect(&encoded);
        if bom {
            assert_eq!(
                det,
                Detected {
                    encoding: enc,
                    bom: true,
                    bom_len: enc.bom().len()
                }
            );
        }
        let det = detect_forced(enc, &encoded);
        let mut decoded = Vec::new();
        transcode_to_utf8(&encoded[det.bom_len..], enc, &mut decoded, None, None).unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), text);
    }

    #[test]
    fn roundtrips() {
        let t = "héllo wörld\r\nñandú € — 日本語 🎉\nlast\r";
        roundtrip(t, Encoding::Utf8, false);
        roundtrip(t, Encoding::Utf8, true);
        roundtrip(t, Encoding::Utf16Le, true);
        roundtrip(t, Encoding::Utf16Be, true);
        roundtrip(t, Encoding::Utf16Le, false);
        roundtrip(t, Encoding::Utf16Be, false);
        roundtrip(
            "caf\u{e9} \u{20ac}5 \u{201c}q\u{201d}\r\n",
            Encoding::Windows1252,
            false,
        );
    }

    #[test]
    fn detection() {
        assert_eq!(detect(b"plain ascii").encoding, Encoding::Utf8);
        assert_eq!(detect("ñ".as_bytes()).encoding, Encoding::Utf8);
        assert_eq!(detect(b"caf\xe9 cr\xe8me").encoding, Encoding::Windows1252);
        assert_eq!(detect(b"\xEF\xBB\xBFx").bom_len, 3);
        let le: Vec<u8> = "hello world, utf16"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(detect(&le).encoding, Encoding::Utf16Le);
        let be: Vec<u8> = "hello world, utf16"
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        assert_eq!(detect(&be).encoding, Encoding::Utf16Be);
        // A truncated multibyte sequence at the end of the sniffed sample.
        assert_eq!(detect(&"añ".as_bytes()[..2]).encoding, Encoding::Utf8);
    }

    #[test]
    fn mostly_valid_utf8_with_a_few_bad_bytes_is_utf8() {
        let mut data = "Canción española, niño y árbol. ".repeat(4000).into_bytes();
        data[1000] = 0xff;
        data[50_000] = 0xe9;
        data[100_000] = 0xc3;
        assert!(data.len() < SNIFF_LEN);
        assert_eq!(detect(&data).encoding, Encoding::Utf8);
        // Real Latin-1 / Windows-1252 text stays legacy.
        assert_eq!(
            detect(&b"caf\xe9 cr\xe8me ni\xf1o ".repeat(200)).encoding,
            Encoding::Windows1252
        );
        // Many bad bytes among few valid sequences: not UTF-8.
        let mixed = [b"\xc3\xb1 ".as_slice(), &b"\xe9 ".repeat(50)].concat();
        assert_ne!(detect(&mixed).encoding, Encoding::Utf8);
    }

    #[test]
    fn chardetng_legacy_detection_and_roundtrip() {
        let cases = [
            (encoding_rs::SHIFT_JIS, "日本語のテキストです。これはシフトJISで書かれたファイルの例です。\r\n改行もあります。"),
            (encoding_rs::WINDOWS_1251, "Это пример русского текста в кодировке windows-1251, достаточно длинный.\r\n"),
            (encoding_rs::ISO_2022_JP, "日本語のテキストです。これはISO-2022-JPの例です。"),
        ];
        for (rs, text) in cases {
            let (bytes, _, bad) = rs.encode(text);
            assert!(!bad);
            let det = detect(&bytes);
            if rs == encoding_rs::ISO_2022_JP {
                // 7-bit and therefore valid UTF-8: only usable when forced.
                assert_eq!(det.encoding, Encoding::Utf8);
            } else {
                assert_eq!(det.encoding, Encoding::Other(rs), "{}", rs.name());
            }
            let det = detect_forced(Encoding::Other(rs), &bytes);
            let mut decoded = Vec::new();
            transcode_to_utf8(&bytes, det.encoding, &mut decoded, None, None).unwrap();
            assert_eq!(std::str::from_utf8(&decoded).unwrap(), text);
            let mut out = Vec::new();
            let p = AtomicU64::new(0);
            let unm = encode_stream(decoded.chunks(5), det.encoding, false, &mut out, &p).unwrap();
            assert_eq!((unm, &out[..]), (0, &bytes[..]), "{}", rs.name());
        }
    }

    #[test]
    fn unmappable_and_invalid() {
        let p = AtomicU64::new(0);
        let mut out = Vec::new();
        let bad = encode_stream(
            ["a日b".as_bytes()].into_iter(),
            Encoding::Windows1252,
            false,
            &mut out,
            &p,
        )
        .unwrap();
        assert_eq!((bad, &out[..]), (1, &b"a?b"[..]));
        let mut out = Vec::new();
        encode_stream(
            [&b"a\xffb"[..]].into_iter(),
            Encoding::Utf16Le,
            false,
            &mut out,
            &p,
        )
        .unwrap();
        let s: Vec<u16> = out
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&s).unwrap(), "a\u{FFFD}b");
    }

    #[test]
    fn line_endings() {
        assert_eq!(LineEnding::detect(b"a\nb\nc\r\n"), LineEnding::Lf);
        assert_eq!(LineEnding::detect(b"a\r\nb\r\n"), LineEnding::CrLf);
        assert_eq!(LineEnding::detect(b"a\rb\rc"), LineEnding::Cr);
        assert_eq!(LineEnding::detect(b"none"), LineEnding::CrLf);
    }
}
