//! "Comprobación de caracteres" (EmEditor's Character Check): scans a
//! document for invisible characters, bidirectional controls, special
//! spaces, letters of other scripts that look Latin, control characters and
//! bytes that are not UTF-8 (`myedit_core::warnchars`), and reports how
//! many of each kind there are with the first ones found.
//!
//! The scan reads the document in [`CHUNK`]-byte pieces on a background
//! thread (never the whole text at once) and can be cancelled.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use myedit_core::warnchars::{describe, find_warning, WarnKind};

/// Bytes read per step.
pub const CHUNK: u64 = 1 << 20;
/// Bytes read past a step so a character cut by it is seen whole.
const OVERLAP: u64 = 16;
/// Most occurrences listed (all of them are counted).
pub const MAX_SAMPLES: usize = 500;

/// One character found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sample {
    pub range: Range<u64>,
    pub kind: WarnKind,
    /// `U+200B Carácter invisible…`.
    pub what: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub counts: BTreeMap<WarnKind, u64>,
    pub samples: Vec<Sample>,
    /// Bytes scanned (less than the document when cancelled).
    pub scanned: u64,
    pub cancelled: bool,
    /// HTML / CSS check of an HTML or CSS document (markup_check.rs):
    /// the checker and its problems; `None` problems: too big to check.
    pub syntax: Option<(
        crate::markup_check::Kind,
        Option<Vec<crate::markup_check::Issue>>,
    )>,
}

impl Report {
    pub fn total(&self) -> u64 {
        self.counts.values().sum()
    }

    /// One line for the status bar.
    pub fn summary(&self) -> String {
        let mut s = self.chars_summary();
        if let Some((k, Some(v))) = &self.syntax {
            s.push_str(&format!("; {}: {} problema(s)", k.label(), v.len()));
        }
        s
    }

    fn chars_summary(&self) -> String {
        let n = self.total();
        if n == 0 {
            return "Comprobación de caracteres: no hay caracteres de aviso".into();
        }
        let parts: Vec<String> = self
            .counts
            .iter()
            .map(|(k, c)| format!("{} × {}", crate::format::num(*c), k.label().to_lowercase()))
            .collect();
        format!(
            "Comprobación de caracteres: {} carácter(es) de aviso ({})",
            crate::format::num(n),
            parts.join("; ")
        )
    }
}

/// Scans `len` bytes read with `read`, stopping early when `cancel` is set.
pub fn scan<'a>(
    len: u64,
    read: impl Fn(Range<u64>) -> Cow<'a, [u8]>,
    cancel: &AtomicBool,
) -> Report {
    let mut rep = Report::default();
    let mut pos = 0u64;
    while pos < len {
        if cancel.load(Ordering::Relaxed) {
            rep.cancelled = true;
            break;
        }
        let step_end = (pos + CHUNK).min(len);
        let read_end = (step_end + OVERLAP).min(len);
        let hay = read(pos..read_end);
        let limit = (step_end - pos) as usize;
        let mut at = 0usize;
        // The previous step may have ended inside a character: start at
        // the next character boundary.
        if pos > 0 {
            while at < hay.len() && at < 4 && (hay[at] & 0xC0) == 0x80 {
                at += 1;
            }
        }
        let mut next = step_end;
        while let Some((s, e, k)) = find_warning(&hay, at) {
            if s >= limit {
                break;
            }
            // A sequence cut by the end of what was read is not reported
            // as invalid unless the document really ends there.
            if k == WarnKind::InvalidUtf8 && e == hay.len() && read_end < len {
                break;
            }
            *rep.counts.entry(k).or_default() += 1;
            if rep.samples.len() < MAX_SAMPLES {
                rep.samples.push(Sample {
                    range: pos + s as u64..pos + e as u64,
                    kind: k,
                    what: describe(&hay[s..e], k),
                });
            }
            at = e;
            next = next.max(pos + e as u64);
        }
        pos = next;
    }
    rep.scanned = pos.min(len);
    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(bytes: &[u8]) -> Report {
        let cancel = AtomicBool::new(false);
        scan(
            bytes.len() as u64,
            |r| Cow::Borrowed(&bytes[r.start as usize..r.end as usize]),
            &cancel,
        )
    }

    #[test]
    fn finds_and_counts_each_kind() {
        let text = "hola\u{200B}mundo\u{202E}x pаypal\u{00A0}fin\u{7}";
        let r = run(text.as_bytes());
        assert_eq!(r.counts.get(&WarnKind::Invisible), Some(&1));
        assert_eq!(r.counts.get(&WarnKind::Bidi), Some(&1));
        assert_eq!(r.counts.get(&WarnKind::Confusable), Some(&1));
        assert_eq!(r.counts.get(&WarnKind::Space), Some(&1));
        assert_eq!(r.counts.get(&WarnKind::Control), Some(&1));
        assert_eq!(r.total(), 5);
        assert_eq!(r.samples[0].range, 4..7);
        assert!(
            r.samples[0].what.starts_with("U+200B"),
            "{}",
            r.samples[0].what
        );
        assert!(r.summary().contains("5 carácter"), "{}", r.summary());
        assert_eq!(r.scanned, text.len() as u64);
        let clean = run(b"todo ASCII\n");
        assert_eq!(clean.total(), 0);
        assert!(clean.summary().contains("no hay"));
    }

    /// Characters cut by a step boundary are seen once and whole; invalid
    /// bytes are reported.
    #[test]
    fn step_boundaries_and_invalid_bytes() {
        let mut bytes = vec![b'a'; CHUNK as usize - 1];
        bytes.extend_from_slice("\u{200B}".as_bytes()); // crosses the step
        bytes.extend_from_slice(b"bb\xFFcc");
        let r = run(&bytes);
        assert_eq!(r.counts.get(&WarnKind::Invisible), Some(&1), "{r:?}");
        assert_eq!(r.counts.get(&WarnKind::InvalidUtf8), Some(&1));
        assert_eq!(r.samples[0].range.start, CHUNK - 1);
        assert_eq!(r.total(), 2);
    }

    #[test]
    fn cancel_stops_the_scan() {
        let bytes = vec![b'x'; 3 * CHUNK as usize];
        let cancel = AtomicBool::new(true);
        let r = scan(
            bytes.len() as u64,
            |r| Cow::Borrowed(&bytes[r.start as usize..r.end as usize]),
            &cancel,
        );
        assert!(r.cancelled);
        assert_eq!(r.scanned, 0);
    }
}
