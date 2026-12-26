//! Shared pieces: progress/cancel, errors, encoding helpers.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use myedit_core::encoding_rs;
use myedit_core::{detect_encoding, Encoding, Transcoder};

/// Progress and cancellation shared between a worker and the UI.
#[derive(Debug, Default)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
}

impl Progress {
    pub fn new() -> Arc<Progress> {
        Arc::new(Progress::default())
    }

    pub fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
    }

    pub fn set_done(&self, done: u64) {
        self.done.store(done, Ordering::Relaxed);
    }

    pub fn add_done(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// 0.0..=1.0 (0 while the total is unknown).
    pub fn fraction(&self) -> f32 {
        let t = self.total();
        if t == 0 {
            0.0
        } else {
            (self.done() as f64 / t as f64).clamp(0.0, 1.0) as f32
        }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub(crate) fn check(&self) -> ToolResult<()> {
        if self.is_cancelled() {
            Err(ToolError::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug)]
pub enum ToolError {
    Cancelled,
    Io(io::Error),
    Msg(String),
}

pub type ToolResult<T> = Result<T, ToolError>;

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolError::Cancelled => write!(f, "Operación cancelada"),
            ToolError::Io(e) => write!(f, "{e}"),
            ToolError::Msg(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ToolError {}

impl From<io::Error> for ToolError {
    fn from(e: io::Error) -> Self {
        ToolError::Io(e)
    }
}

pub(crate) fn msg<T>(m: impl Into<String>) -> ToolResult<T> {
    Err(ToolError::Msg(m.into()))
}

/// What the head of a file tells about its text encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sniffed {
    pub encoding: Encoding,
    pub bom: bool,
    pub bom_len: usize,
}

/// Detects the encoding of the file at `path` from its first 512 KiB.
pub fn sniff(path: &Path) -> io::Result<Sniffed> {
    let mut head = Vec::new();
    File::open(path)?.take(512 << 10).read_to_end(&mut head)?;
    let (encoding, bom, bom_len) = detect_encoding(&head);
    Ok(Sniffed {
        encoding,
        bom,
        bom_len,
    })
}

/// Encoding for a name typed or stored by the user ("utf-8", "windows-1252",
/// "utf-16le"...).
pub fn encoding_by_name(name: &str) -> Option<Encoding> {
    let n = name.trim().to_ascii_lowercase().replace('_', "-");
    Some(match n.as_str() {
        "utf-8" | "utf8" => Encoding::Utf8,
        "utf-16le" | "utf-16 le" | "utf16le" => Encoding::Utf16Le,
        "utf-16be" | "utf-16 be" | "utf16be" => Encoding::Utf16Be,
        "windows-1252" | "cp1252" => Encoding::Windows1252,
        "utf-7" | "utf7" => Encoding::Utf7,
        _ => Encoding::Other(encoding_rs::Encoding::for_label(n.as_bytes())?),
    })
}

/// Encodes `s` (no BOM) into `enc`. Characters the encoding cannot
/// represent become `?`.
pub fn encode_str(enc: Encoding, s: &str, out: &mut Vec<u8>) {
    match enc {
        Encoding::Utf8 => out.extend_from_slice(s.as_bytes()),
        Encoding::Utf16Le => {
            for u in s.encode_utf16() {
                out.extend_from_slice(&u.to_le_bytes());
            }
        }
        Encoding::Utf16Be => {
            for u in s.encode_utf16() {
                out.extend_from_slice(&u.to_be_bytes());
            }
        }
        Encoding::Windows1252 => encode_rs(encoding_rs::WINDOWS_1252, s, out),
        // Each piece is a complete UTF-7 run (closed with `-`).
        Encoding::Utf7 => out.extend_from_slice(&myedit_core::utf7::encode(s)),
        Encoding::Other(e) => encode_rs(e, s, out),
    }
}

fn encode_rs(e: &'static encoding_rs::Encoding, s: &str, out: &mut Vec<u8>) {
    // Characters the encoding cannot represent become `?` (not numeric
    // references).
    let mut enc = e.new_encoder();
    let mut buf = vec![0u8; 1 << 14];
    let mut rest = s;
    loop {
        let (res, read, written) = enc.encode_from_utf8_without_replacement(rest, &mut buf, true);
        out.extend_from_slice(&buf[..written]);
        rest = &rest[read..];
        match res {
            encoding_rs::EncoderResult::InputEmpty => return,
            encoding_rs::EncoderResult::OutputFull => {}
            encoding_rs::EncoderResult::Unmappable(_) => out.push(b'?'),
        }
    }
}

/// The bytes of a line ending (`"\n"` or `"\r\n"`) in `enc`.
pub fn newline_bytes(enc: Encoding, crlf: bool) -> Vec<u8> {
    let mut v = Vec::new();
    encode_str(enc, if crlf { "\r\n" } else { "\n" }, &mut v);
    v
}

/// Decodes a whole (small) buffer without BOM from `enc` into UTF-8.
pub fn decode_to_utf8_vec(enc: Encoding, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut t = Transcoder::new(enc);
    // Writing to a Vec cannot fail.
    let _ = t.feed(bytes, true, &mut out);
    out
}

/// Parses a size typed by the user: `4096`, `100 MB`, `1.5GiB`, `2k`...
/// Units are binary (1 KB = 1024 bytes). `None` when not understood.
pub fn parse_size(s: &str) -> Option<u64> {
    let t: String = s
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_')
        .collect::<String>()
        .to_lowercase();
    if t.is_empty() {
        return None;
    }
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ','))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let mult: u64 = match unit {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return None,
    };
    let num = num.replace(',', ".");
    if let Ok(n) = num.parse::<u64>() {
        return n.checked_mul(mult);
    }
    let f: f64 = num.parse().ok()?;
    if !f.is_finite() || f < 0.0 {
        return None;
    }
    let v = f * mult as f64;
    (v < u64::MAX as f64).then_some(v as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size(" 100 MB "), Some(100 << 20));
        assert_eq!(parse_size("1.5GiB"), Some(3 << 29));
        assert_eq!(parse_size("2k"), Some(2048));
        assert_eq!(parse_size("1_000"), Some(1000));
        assert_eq!(parse_size("abc"), None);
        assert_eq!(parse_size("5 xb"), None);
        assert_eq!(parse_size(""), None);
    }

    #[test]
    fn encodings_by_name() {
        assert_eq!(encoding_by_name("UTF-8"), Some(Encoding::Utf8));
        assert_eq!(encoding_by_name("utf-16le"), Some(Encoding::Utf16Le));
        assert!(encoding_by_name("shift_jis").is_some());
        assert!(encoding_by_name("nope").is_none());
    }

    #[test]
    fn unmappable_become_question_marks() {
        let mut v = Vec::new();
        encode_str(Encoding::Windows1252, "a€é日b", &mut v);
        assert_eq!(v, vec![b'a', 0x80, 0xE9, b'?', b'b']);
    }
}
