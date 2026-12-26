//! Scanning one file: binary sniffing, encoding detection and matching.
//!
//! Files up to [`SMALL_FILE`] are read whole into a per-thread buffer (and
//! transcoded to UTF-8 when they are UTF-16 / legacy encodings), which is the
//! fastest way to go through thousands of small files. Bigger files are
//! opened as a [`Document`] and searched with the editor's own parallel
//! "find all", so they use exactly the same I/O strategy as the editor
//! (memory map, or unbuffered reads when they do not fit in RAM) and their
//! memory use stays bounded.

use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use myedit_core::{
    detect_encoding, Document, Encoding, LoadState, Matcher, OpenOptions, ReadMode, Transcoder,
};

use crate::Hit;

/// Files up to this size are read whole; larger ones go through [`Document`].
pub const SMALL_FILE: u64 = 16 << 20;
/// Bytes inspected to decide whether a file is binary.
pub const SNIFF: usize = 8192;
/// Bytes of a line kept before the match in a preview.
const PREVIEW_BEFORE: usize = 60;
/// Maximum preview length in bytes.
const PREVIEW_BYTES: usize = 200;

/// Reusable per-thread buffers.
#[derive(Default)]
pub struct Scratch {
    raw: Vec<u8>,
    text: Vec<u8>,
}

/// What a scan found in one file.
pub enum Scanned {
    Binary,
    Text {
        encoding: Encoding,
        count: u64,
        hits: Vec<Hit>,
        truncated: bool,
    },
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

/// True when `head` (the start of a file) looks like binary data: it has
/// NUL bytes and is not UTF-16 text.
pub fn looks_binary(head: &[u8]) -> bool {
    if !head.contains(&0) {
        return false;
    }
    !matches!(
        detect_encoding(head).0,
        Encoding::Utf16Le | Encoding::Utf16Be
    )
}

/// Scans `path` (`size` bytes) for `m`, keeping at most `cap` hits.
pub fn scan_file(
    path: &Path,
    size: u64,
    m: &Matcher,
    cap: usize,
    read_mode: ReadMode,
    cancel: &AtomicBool,
    s: &mut Scratch,
) -> io::Result<Scanned> {
    let mut f = File::open(path)?;
    s.raw.clear();
    // Head first: binaries are rejected after reading a few KiB.
    let head_len = (size.min(SMALL_FILE) as usize).clamp(1, SNIFF);
    s.raw.resize(head_len, 0);
    let n = read_full(&mut f, &mut s.raw[..head_len])?;
    s.raw.truncate(n);
    if looks_binary(&s.raw) {
        return Ok(Scanned::Binary);
    }
    if size > SMALL_FILE {
        drop(f);
        return scan_large(path, m, cap, read_mode, cancel);
    }
    // The rest (the file may have grown since the metadata call: capped).
    f.by_ref().take(SMALL_FILE).read_to_end(&mut s.raw)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    let (enc, _bom, bom_len) = detect_encoding(&s.raw);
    let body = &s.raw[bom_len.min(s.raw.len())..];
    let hay: &[u8] = if enc == Encoding::Utf8 {
        body
    } else {
        s.text.clear();
        Transcoder::new(enc).feed(body, true, &mut s.text)?;
        &s.text
    };
    let (hits, count, truncated) = scan_text(hay, m, cap, cancel)?;
    Ok(Scanned::Text {
        encoding: enc,
        count,
        hits,
        truncated,
    })
}

fn read_full(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Large file: the editor's engine (parallel windows, bounded memory).
fn scan_large(
    path: &Path,
    m: &Matcher,
    cap: usize,
    read_mode: ReadMode,
    cancel: &AtomicBool,
) -> io::Result<Scanned> {
    let opts = OpenOptions {
        read_mode,
        ..Default::default()
    };
    let mut doc = Document::open_with(path, &opts)?;
    // Wait for the content (transcoding / copying) and for the line index,
    // so the reported line numbers are exact.
    loop {
        doc.poll();
        match doc.load_state() {
            LoadState::Failed(e) => return Err(io::Error::other(e)),
            LoadState::Ready => break,
            LoadState::Indexing { .. } if doc.line_count().complete => break,
            _ => {}
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        thread::sleep(Duration::from_millis(2));
    }
    let fa = doc.find_all(m, Some(cap as u64));
    while !fa.is_finished() {
        if cancel.load(Ordering::Relaxed) {
            fa.cancel();
            return Err(cancelled());
        }
        thread::sleep(Duration::from_millis(5));
    }
    let count = fa.found();
    let n = fa.len().min(cap as u64);
    let mut hits = Vec::with_capacity(n as usize);
    for i in 0..n {
        let (Some(h), Some(p)) = (fa.hit(i), fa.preview(i)) else {
            break;
        };
        // Column from the bytes before the match (no line index needed).
        let lo = h.start.saturating_sub(1 << 20);
        let before = doc.bytes(lo..h.start);
        let (byte_col, column) = match memchr::memrchr2(b'\n', b'\r', &before) {
            Some(i) => line_col(&before[i + 1..]),
            None if lo == 0 => line_col(&before),
            None => (0, 0),
        };
        hits.push(Hit {
            line: h.line + 1,
            column,
            byte_col: byte_col as u32,
            len: h.len.min(u32::MAX as u64) as u32,
            preview: p.text,
            highlight: p.highlight,
        });
    }
    let truncated = count > hits.len() as u64;
    let encoding = doc.encoding();
    Ok(Scanned::Text {
        encoding,
        count,
        hits,
        truncated,
    })
}

/// Finds the matches of `m` in the UTF-8 text `hay`: at most `cap` hits are
/// built; the third value tells whether there were more (the count is exact).
/// Empty matches (e.g. a regex like `^`) are ignored.
pub fn scan_text(
    hay: &[u8],
    m: &Matcher,
    cap: usize,
    cancel: &AtomicBool,
) -> io::Result<(Vec<Hit>, u64, bool)> {
    // Lines end at LF (CRLF too); old Mac files with only CR end at CR.
    let term = if memchr::memchr(b'\n', hay).is_none() && memchr::memchr(b'\r', hay).is_some() {
        b'\r'
    } else {
        b'\n'
    };
    let mut hits = Vec::new();
    let mut count = 0u64;
    let (mut at, mut line_pos, mut line_no, mut ls) = (0usize, 0usize, 0u64, 0usize);
    while at <= hay.len() {
        let Some((s, e)) = m.find_in(hay, at) else {
            break;
        };
        if e <= s {
            at = s + 1;
            continue;
        }
        count += 1;
        at = e;
        if count & 0x3FF == 0 && cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        if hits.len() >= cap {
            continue;
        }
        let nl = memchr::memchr_iter(term, &hay[line_pos..s]).count();
        if nl > 0 {
            line_no += nl as u64;
            ls = memchr::memrchr(term, &hay[..s]).map_or(0, |i| i + 1);
        }
        line_pos = s;
        hits.push(make_hit(hay, term, ls, line_no, s, e));
    }
    let truncated = count > hits.len() as u64;
    Ok((hits, count, truncated))
}

fn make_hit(hay: &[u8], term: u8, ls: usize, line_no: u64, s: usize, e: usize) -> Hit {
    let column = hay[ls..s].iter().filter(|b| **b & 0xC0 != 0x80).count() as u32 + 1;
    let (text, hl) = preview(hay, term, ls, s, e);
    Hit {
        line: line_no + 1,
        column,
        byte_col: (s - ls).min(u32::MAX as usize) as u32,
        len: (e - s).min(u32::MAX as usize) as u32,
        preview: text,
        highlight: hl,
    }
}

/// Line text around `s..e`, clipped (an ellipsis marks clipped ends) on UTF-8
/// boundaries; the highlight is the match inside the returned text.
fn preview(hay: &[u8], term: u8, ls: usize, s: usize, e: usize) -> (String, Range<usize>) {
    let mut le = memchr::memchr(term, &hay[s..]).map_or(hay.len(), |i| s + i);
    if term == b'\n' && le > ls && hay[le - 1] == b'\r' {
        le -= 1;
    }
    let le = le.max(s);
    let mut a = ls;
    let mut left = false;
    if s - a > PREVIEW_BEFORE {
        a = s - PREVIEW_BEFORE;
        while a < s && hay[a] & 0xC0 == 0x80 {
            a += 1;
        }
        left = true;
    }
    let mut b = le;
    let mut right = false;
    if b - a > PREVIEW_BYTES {
        b = a + PREVIEW_BYTES;
        while b > s && b < hay.len() && hay[b] & 0xC0 == 0x80 {
            b -= 1;
        }
        right = true;
    }
    let he = e.clamp(s, b.max(s));
    let mut text = String::with_capacity(b - a + 8);
    if left {
        text.push('\u{2026}');
    }
    text.push_str(&String::from_utf8_lossy(&hay[a..s]));
    let h0 = text.len();
    text.push_str(&String::from_utf8_lossy(&hay[s..he]));
    let h1 = text.len();
    text.push_str(&String::from_utf8_lossy(&hay[he..b.max(he)]));
    if right {
        text.push('\u{2026}');
    }
    (text, h0..h1)
}

/// Byte offset and 1-based character column of the end of `line_prefix`.
fn line_col(line_prefix: &[u8]) -> (u64, u32) {
    let chars = line_prefix.iter().filter(|b| **b & 0xC0 != 0x80).count();
    (line_prefix.len() as u64, chars as u32 + 1)
}
