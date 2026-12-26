//! Duplicate lines with options ("Duplicados avanzado"): which occurrence
//! is kept (first or last), adjacent runs or the whole text, case and
//! surrounding whitespace ignored or not. The same finder deletes them
//! (one pass to find, one to delete: [`super::commands::Stream::TwoPass`])
//! or reports their line numbers to set bookmarks.
//!
//! Memory: a 128-bit hash and a line number per distinct line (global
//! mode) plus one bit per line; lines themselves are never stored.

use std::collections::HashMap;

use super::sort::hash128;
use super::{Ctx, Lines};
use crate::LineEdit;

/// Options of the advanced de-duplication.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DupOptions {
    /// Keep the last occurrence instead of the first.
    pub keep_last: bool,
    /// Only runs of consecutive equal lines (else anywhere in the text).
    pub adjacent: bool,
    pub ignore_case: bool,
    /// Compare the lines without leading and trailing whitespace.
    pub trim: bool,
    /// Report every line that has a duplicate, the kept one too
    /// (bookmarks; deleting uses the repeats only).
    pub all_occurrences: bool,
}

/// A growable bit set of line indices.
#[derive(Clone, Debug, Default)]
pub struct LineBits {
    words: Vec<u64>,
    count: u64,
}

impl LineBits {
    pub fn set(&mut self, i: u64) {
        let w = (i / 64) as usize;
        if w >= self.words.len() {
            self.words.resize(w + 1, 0);
        }
        let b = 1u64 << (i % 64);
        if self.words[w] & b == 0 {
            self.words[w] |= b;
            self.count += 1;
        }
    }
    pub fn get(&self, i: u64) -> bool {
        self.words
            .get((i / 64) as usize)
            .is_some_and(|w| w & (1 << (i % 64)) != 0)
    }
    /// Number of lines set.
    pub fn count(&self) -> u64 {
        self.count
    }
    /// The lines set, ascending.
    pub fn lines(&self) -> Vec<u64> {
        let mut out = Vec::with_capacity(self.count as usize);
        for (w, &word) in self.words.iter().enumerate() {
            let mut x = word;
            while x != 0 {
                out.push(w as u64 * 64 + u64::from(x.trailing_zeros()));
                x &= x - 1;
            }
        }
        out
    }
}

/// Finds the duplicate lines of a text fed line by line ([`push`](Self::push)).
pub struct DupFinder {
    opts: DupOptions,
    /// Global: key hash → (line kept so far, already reported as having
    /// duplicates).
    seen: HashMap<u128, (u64, bool)>,
    prev: Option<(u128, u64)>,
    line: u64,
    marks: LineBits,
}

impl DupFinder {
    pub fn new(opts: DupOptions) -> DupFinder {
        DupFinder {
            opts,
            seen: HashMap::new(),
            prev: None,
            line: 0,
            marks: LineBits::default(),
        }
    }

    fn key(&self, line: &str) -> u128 {
        let l = if self.opts.trim { line.trim() } else { line };
        if self.opts.ignore_case {
            hash128(&l.to_lowercase())
        } else {
            hash128(l)
        }
    }

    /// Next line (without its terminator).
    pub fn push(&mut self, line: &str) {
        let k = self.key(line);
        let i = self.line;
        self.line += 1;
        let all = self.opts.all_occurrences;
        if self.opts.adjacent {
            if let Some((pk, pi)) = self.prev {
                if pk == k {
                    if all {
                        self.marks.set(pi);
                        self.marks.set(i);
                    } else if self.opts.keep_last {
                        self.marks.set(pi);
                    } else {
                        self.marks.set(i);
                    }
                }
            }
            self.prev = Some((k, i));
            return;
        }
        match self.seen.get_mut(&k) {
            None => {
                self.seen.insert(k, (i, false));
            }
            Some((kept, reported)) => {
                if all {
                    if !*reported {
                        self.marks.set(*kept);
                        *reported = true;
                    }
                    self.marks.set(i);
                } else if self.opts.keep_last {
                    self.marks.set(*kept);
                    *kept = i;
                } else {
                    self.marks.set(i);
                }
            }
        }
    }

    /// Lines pushed so far.
    pub fn lines_seen(&self) -> u64 {
        self.line
    }

    /// The duplicate lines (0-based indices of the pushed lines).
    pub fn finish(self) -> LineBits {
        self.marks
    }
}

/// Deletes the duplicate lines of `text` under `ctx.dups`
/// (`all_occurrences` is ignored: the kept occurrence stays).
pub fn delete_duplicates(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let opts = DupOptions {
        all_occurrences: false,
        ..ctx.dups.clone()
    };
    let mut f = DupFinder::new(opts);
    for b in &l.bodies {
        f.push(b);
    }
    let marks = f.finish();
    let v: Vec<&str> = l
        .bodies
        .iter()
        .enumerate()
        .filter(|(i, _)| !marks.get(*i as u64))
        .map(|(_, b)| *b)
        .collect();
    l.render(&v)
}

/// A rewrite that first sees every line ([`observe`](TwoPass::observe))
/// and then rewrites them in the same order.
pub trait TwoPass {
    fn observe(&mut self, line: &str);
    fn rewrite(&mut self, line: &str) -> LineEdit;
}

/// [`TwoPass`] deletion of duplicate lines.
pub struct DupDelete {
    finder: Option<DupFinder>,
    marks: LineBits,
    line: u64,
}

impl DupDelete {
    pub fn new(opts: DupOptions) -> DupDelete {
        DupDelete {
            finder: Some(DupFinder::new(DupOptions {
                all_occurrences: false,
                ..opts
            })),
            marks: LineBits::default(),
            line: 0,
        }
    }
}

impl TwoPass for DupDelete {
    fn observe(&mut self, line: &str) {
        if let Some(f) = &mut self.finder {
            f.push(line);
        }
    }
    fn rewrite(&mut self, _line: &str) -> LineEdit {
        if let Some(f) = self.finder.take() {
            self.marks = f.finish();
        }
        let i = self.line;
        self.line += 1;
        if self.marks.get(i) {
            LineEdit::Delete
        } else {
            LineEdit::Keep
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marks(text: &str, opts: DupOptions) -> Vec<u64> {
        let mut f = DupFinder::new(opts);
        for l in text.lines() {
            f.push(l);
        }
        f.finish().lines()
    }

    fn del(text: &str, opts: DupOptions) -> String {
        let ctx = Ctx {
            dups: opts,
            ..Ctx::default()
        };
        delete_duplicates(text, &ctx)
    }

    #[test]
    fn global_first_and_last() {
        let t = "a\nb\na\nc\nb\na\n";
        assert_eq!(marks(t, DupOptions::default()), vec![2, 4, 5]);
        let last = DupOptions {
            keep_last: true,
            ..Default::default()
        };
        assert_eq!(marks(t, last.clone()), vec![0, 1, 2]);
        assert_eq!(del(t, DupOptions::default()), "a\nb\nc\n");
        assert_eq!(del(t, last), "c\nb\na\n");
        let all = DupOptions {
            all_occurrences: true,
            ..Default::default()
        };
        assert_eq!(marks(t, all), vec![0, 1, 2, 4, 5]);
    }

    #[test]
    fn adjacent_runs() {
        let t = "a\na\nb\na\nA\n";
        let adj = DupOptions {
            adjacent: true,
            ..Default::default()
        };
        assert_eq!(marks(t, adj.clone()), vec![1]);
        let ci = DupOptions {
            ignore_case: true,
            ..adj.clone()
        };
        assert_eq!(marks(t, ci.clone()), vec![1, 4]);
        assert_eq!(del(t, ci.clone()), "a\nb\na\n");
        let ci_last = DupOptions {
            keep_last: true,
            ..ci.clone()
        };
        assert_eq!(del(t, ci_last), "a\nb\nA\n");
        let all = DupOptions {
            all_occurrences: true,
            ..ci
        };
        assert_eq!(marks(t, all), vec![0, 1, 3, 4]);
    }

    #[test]
    fn trim_and_crlf() {
        let o = DupOptions {
            trim: true,
            ..Default::default()
        };
        assert_eq!(del("x\r\n  x \r\ny\r\n", o), "x\r\ny\r\n");
    }

    #[test]
    fn two_pass_matches_text_version() {
        let t = "b\na\nb\n\nB\na\n\n";
        for keep_last in [false, true] {
            for adjacent in [false, true] {
                let o = DupOptions {
                    keep_last,
                    adjacent,
                    ignore_case: true,
                    ..Default::default()
                };
                let mut tp = DupDelete::new(o.clone());
                for l in t.lines() {
                    tp.observe(l);
                }
                let mut out = String::new();
                for l in t.lines() {
                    if tp.rewrite(l) == LineEdit::Keep {
                        out.push_str(l);
                        out.push('\n');
                    }
                }
                assert_eq!(out, del(t, o));
            }
        }
    }
}
