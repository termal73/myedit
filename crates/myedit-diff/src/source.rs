//! Text sources and parallel line hashing.
//!
//! A [`Source`] hands out its bytes in borrowed chunks (a document snapshot
//! walks its pieces over the memory-mapped file without copying). A block
//! of a source is split at line starts into one part per thread; every
//! thread hashes its lines with the comparison options applied (see
//! `hash.rs`), and the parts are concatenated in order.
//!
//! Lines end at `\n`, `\r\n` or a lone `\r`, exactly like
//! [`myedit_core::Document`] numbers them, and the text after the last
//! terminator (possibly empty) is always the last line: a source with `n`
//! terminators has `n + 1` lines.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::hash::LineHash;
use crate::DiffOptions;

/// Read access to the bytes of one side of a comparison.
pub trait Source: Sync {
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Calls `f` with the bytes of `range` in order, in one or more
    /// borrowed chunks; stops early when `f` returns false.
    fn chunks(&self, range: Range<u64>, f: &mut dyn FnMut(&[u8]) -> bool);
}

impl Source for &[u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn chunks(&self, range: Range<u64>, f: &mut dyn FnMut(&[u8]) -> bool) {
        let e = (range.end as usize).min(<[u8]>::len(self));
        let s = (range.start as usize).min(e);
        f(&self[s..e]);
    }
}

impl Source for myedit_core::Snapshot {
    fn len(&self) -> u64 {
        myedit_core::Snapshot::len(self)
    }
    fn chunks(&self, range: Range<u64>, f: &mut dyn FnMut(&[u8]) -> bool) {
        for c in myedit_core::Snapshot::chunks(self, range) {
            if !f(c) {
                break;
            }
        }
    }
}

/// Cancellation and progress of a running comparison.
#[derive(Default)]
pub struct Control {
    pub cancel: AtomicBool,
    /// Bytes hashed so far (both sides).
    pub done: AtomicU64,
}

impl Control {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// Bytes between cancellation / progress checks.
const STEP: usize = 1 << 20;

/// The first line start at or after `from` (the byte after the next `\n`),
/// or the end of the source. `from == 0` is a line start.
pub(crate) fn line_start_after(src: &dyn Source, from: u64) -> u64 {
    if from == 0 {
        return 0;
    }
    let len = src.len();
    if from >= len {
        return len;
    }
    let mut pos = from;
    let mut found = None;
    src.chunks(from..len, &mut |c| {
        if let Some(i) = memchr::memchr(b'\n', c) {
            found = Some(pos + i as u64 + 1);
            return false;
        }
        pos += c.len() as u64;
        true
    });
    found.unwrap_or(len)
}

/// Hashes of the lines of `range` (which starts at a line start and ends at
/// one, or at the end of the source when `last`). With `last`, the text
/// after the final terminator counts as a line even when empty.
pub(crate) struct Hashed {
    pub hashes: Vec<u64>,
    /// Blank-line flags, only with `ignore_blank_lines`.
    pub blank: Vec<bool>,
}

pub(crate) fn hash_range(
    src: &dyn Source,
    range: Range<u64>,
    last: bool,
    opts: &DiffOptions,
    ctl: &Control,
) -> Option<Hashed> {
    let want_blank = opts.ignore_blank_lines;
    let mut out = Hashed {
        hashes: Vec::new(),
        blank: Vec::new(),
    };
    let mut lh = LineHash::new(opts);
    let mut pending_cr = false;
    let push = |out: &mut Hashed, (h, b): (u64, bool)| {
        out.hashes.push(h);
        if want_blank {
            out.blank.push(b);
        }
    };
    let mut ok = true;
    src.chunks(range, &mut |chunk| {
        for piece in chunk.chunks(STEP) {
            if ctl.cancelled() {
                ok = false;
                return false;
            }
            let mut i = 0;
            if pending_cr {
                pending_cr = false;
                if piece[0] == b'\n' {
                    push(&mut out, lh.end(b"\r\n"));
                    i = 1;
                } else {
                    push(&mut out, lh.end(b"\r"));
                }
            }
            while i < piece.len() {
                match memchr::memchr2(b'\n', b'\r', &piece[i..]) {
                    Some(j) => {
                        let t = i + j;
                        lh.content(&piece[i..t]);
                        if piece[t] == b'\n' {
                            push(&mut out, lh.end(b"\n"));
                            i = t + 1;
                        } else if t + 1 < piece.len() {
                            if piece[t + 1] == b'\n' {
                                push(&mut out, lh.end(b"\r\n"));
                                i = t + 2;
                            } else {
                                push(&mut out, lh.end(b"\r"));
                                i = t + 1;
                            }
                        } else {
                            pending_cr = true;
                            i = piece.len();
                        }
                    }
                    None => {
                        lh.content(&piece[i..]);
                        i = piece.len();
                    }
                }
            }
            ctl.done.fetch_add(piece.len() as u64, Ordering::Relaxed);
        }
        true
    });
    if !ok {
        return None;
    }
    if pending_cr {
        push(&mut out, lh.end(b"\r"));
    }
    if last {
        push(&mut out, lh.end(b""));
    }
    Some(out)
}

/// [`hash_range`] split over `threads` threads at line starts.
pub(crate) fn hash_range_par(
    src: &dyn Source,
    range: Range<u64>,
    last: bool,
    opts: &DiffOptions,
    ctl: &Control,
    threads: usize,
) -> Option<Hashed> {
    let len = range.end - range.start;
    let threads = threads.max(1);
    if threads == 1 || len < (1 << 20) {
        return hash_range(src, range, last, opts, ctl);
    }
    let mut cuts = vec![range.start];
    for k in 1..threads as u64 {
        let p = line_start_after(src, range.start + len * k / threads as u64).min(range.end);
        if p > *cuts.last().unwrap() && p < range.end {
            cuts.push(p);
        }
    }
    cuts.push(range.end);
    let parts: Vec<Option<Hashed>> = std::thread::scope(|s| {
        let hs: Vec<_> = cuts
            .windows(2)
            .enumerate()
            .map(|(i, w)| {
                let is_last = last && i + 2 == cuts.len();
                let r = w[0]..w[1];
                s.spawn(move || hash_range(src, r, is_last, opts, ctl))
            })
            .collect();
        hs.into_iter().map(|h| h.join().ok().flatten()).collect()
    });
    let mut out = Hashed {
        hashes: Vec::new(),
        blank: Vec::new(),
    };
    for p in parts {
        let p = p?;
        out.hashes.extend_from_slice(&p.hashes);
        out.blank.extend_from_slice(&p.blank);
    }
    Some(out)
}

/// Splits `text` into lines with their terminators, as [`Source`]s number
/// them (the last line, possibly empty, has no terminator).
pub fn split_lines(text: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut s = 0;
    let mut i = 0;
    while let Some(j) = memchr::memchr2(b'\n', b'\r', &text[i..]) {
        let t = i + j;
        let e = if text[t] == b'\r' && text.get(t + 1) == Some(&b'\n') {
            t + 2
        } else {
            t + 1
        };
        out.push(&text[s..e]);
        s = e;
        i = e;
    }
    out.push(&text[s..]);
    out
}

/// A line without its terminator.
pub fn strip_eol(l: &[u8]) -> &[u8] {
    let mut e = l.len();
    if e > 0 && l[e - 1] == b'\n' {
        e -= 1;
    }
    if e > 0 && l[e - 1] == b'\r' {
        e -= 1;
    }
    &l[..e]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_line;

    #[test]
    fn hashing_matches_split_lines_for_any_split() {
        let text = b"a\r\nb\rc\n\nlast";
        let o = DiffOptions::default();
        let ctl = Control::default();
        let expect: Vec<u64> = split_lines(text)
            .iter()
            .map(|l| {
                let c = strip_eol(l);
                hash_line(&o, c, &l[c.len()..]).0
            })
            .collect();
        assert_eq!(expect.len(), 5);
        let src: &dyn Source = &&text[..];
        let all = hash_range(src, 0..text.len() as u64, true, &o, &ctl).unwrap();
        assert_eq!(all.hashes, expect);
        // Split at every line start.
        for (k, cut) in [0u64, 3, 5, 7, 8].iter().enumerate() {
            let a = hash_range(src, 0..*cut, false, &o, &ctl).unwrap();
            let b = hash_range(src, *cut..text.len() as u64, true, &o, &ctl).unwrap();
            let mut v = a.hashes;
            v.extend(b.hashes);
            assert_eq!(v, expect, "cut {k}");
        }
        assert_eq!(split_lines(b"").len(), 1);
        assert_eq!(split_lines(b"x\n").len(), 2);
        assert_eq!(line_start_after(src, 1), 3);
    }

    #[test]
    fn matches_document_line_count() {
        for t in ["", "a", "a\n", "a\r\nb\r", "\r\r\n\n"] {
            let d = myedit_core::Document::from_text(t);
            assert_eq!(
                split_lines(t.as_bytes()).len() as u64,
                d.line_count().known.max(1),
                "{t:?}"
            );
        }
    }
}
