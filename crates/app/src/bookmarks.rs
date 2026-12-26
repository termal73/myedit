//! Line bookmarks and changed-line marks of a document.
//!
//! Bookmarks are a sorted `Vec<u64>` of line numbers (8 bytes each, so
//! millions of them are fine) kept on their text across edits and
//! undo/redo by replaying [`Document::line_changes_since`]; a line removed
//! by an edit loses its bookmark. Changed lines are sorted, merged ranges
//! updated the same way.

use std::ops::Range;

use myedit_core::{Document, LineDelta};
use serde::{Deserialize, Serialize};

/// Most bookmarks "Invertir marcadores" creates.
pub const MAX_INVERT: u64 = 20_000_000;

/// Characters of the line kept as a saved bookmark's anchor.
pub const ANCHOR_CHARS: usize = 80;
/// Lines searched above and below the saved line for a moved anchor.
pub const RELOCATE_WINDOW: u64 = 500;

/// A bookmark as stored by sessions: the line and the start of its text,
/// so it can be put back on the same text if the file changed meanwhile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedBookmark {
    pub line: u64,
    pub anchor: String,
}

/// What [`Bookmarks::restore`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// On their saved line.
    pub placed: usize,
    /// Found a few lines away (the file changed).
    pub moved: usize,
    /// Their text is gone.
    pub lost: usize,
}

fn anchor_of(doc: &Document, line: u64) -> Option<String> {
    let t = doc.line_slice(line, 0, (ANCHOR_CHARS * 4) as u64)?;
    Some(t.trim_end().chars().take(ANCHOR_CHARS).collect())
}

#[derive(Default)]
pub struct Bookmarks {
    lines: Vec<u64>,
    /// Bumped on every change (scrollbar caches key on it).
    version: u64,
    seen: Option<u64>,
}

/// Applies `d` to the sorted `lines`, dropping removed ones.
fn map_sorted(lines: &mut Vec<u64>, d: &LineDelta) -> bool {
    if d.line == d.old_end && d.line == d.new_end {
        return false;
    }
    let first = lines.partition_point(|&l| l < d.line);
    if first == lines.len() {
        return false;
    }
    let mut out = first;
    for i in first..lines.len() {
        if let Some(n) = d.map_line(lines[i]) {
            if out == first || lines[out - 1] != n {
                lines[out] = n;
                out += 1;
            }
        }
    }
    lines.truncate(out);
    true
}

impl Bookmarks {
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn lines(&self) -> &[u64] {
        &self.lines
    }

    pub fn contains(&self, line: u64) -> bool {
        self.lines.binary_search(&line).is_ok()
    }

    /// Any bookmark in `r`.
    pub fn any_in(&self, r: Range<u64>) -> bool {
        let i = self.lines.partition_point(|&l| l < r.start);
        self.lines.get(i).is_some_and(|&l| l < r.end)
    }

    fn touch(&mut self) {
        self.version += 1;
    }

    /// Adds or removes the bookmark of `line`; true when added.
    pub fn toggle(&mut self, line: u64) -> bool {
        self.touch();
        match self.lines.binary_search(&line) {
            Ok(i) => {
                self.lines.remove(i);
                false
            }
            Err(i) => {
                self.lines.insert(i, line);
                true
            }
        }
    }

    /// Adds bookmarks (any order); returns how many were new.
    pub fn add_many(&mut self, mut lines: Vec<u64>) -> usize {
        let before = self.lines.len();
        self.lines.append(&mut lines);
        self.lines.sort_unstable();
        self.lines.dedup();
        self.touch();
        self.lines.len() - before
    }

    pub fn clear(&mut self) -> usize {
        let n = self.lines.len();
        self.lines = Vec::new();
        self.touch();
        n
    }

    /// Bookmarks every unmarked line of `0..total` and unmarks the marked.
    pub fn invert(&mut self, total: u64) -> Result<(), String> {
        let n = total - self.lines.iter().filter(|&&l| l < total).count() as u64;
        if n > MAX_INVERT {
            return Err(format!(
                "Invertir dejaría {n} marcadores (máximo {MAX_INVERT})"
            ));
        }
        let mut out = Vec::with_capacity(n as usize);
        let mut it = self.lines.iter().peekable();
        for l in 0..total {
            while it.peek().is_some_and(|&&m| m < l) {
                it.next();
            }
            if it.peek() != Some(&&l) {
                out.push(l);
            }
        }
        self.lines = out;
        self.touch();
        Ok(())
    }

    /// The bookmarks with their anchors, for saving in a session.
    pub fn save(&self, doc: &Document) -> Vec<SavedBookmark> {
        self.lines
            .iter()
            .map(|&line| SavedBookmark {
                line,
                anchor: anchor_of(doc, line).unwrap_or_default(),
            })
            .collect()
    }

    /// Puts saved bookmarks back: on their line when its text still starts
    /// with the anchor, else on the nearest line within
    /// [`RELOCATE_WINDOW`] that does. Existing bookmarks are kept.
    pub fn restore(&mut self, doc: &Document, saved: &[SavedBookmark]) -> RestoreReport {
        let n = doc.line_count().known;
        let mut rep = RestoreReport::default();
        let mut add = Vec::with_capacity(saved.len());
        for s in saved {
            let at = |l: u64| l < n && anchor_of(doc, l).as_deref() == Some(s.anchor.as_str());
            if at(s.line) {
                add.push(s.line);
                rep.placed += 1;
                continue;
            }
            let found = (1..=RELOCATE_WINDOW).find_map(|d| {
                [s.line.checked_sub(d), s.line.checked_add(d)]
                    .into_iter()
                    .flatten()
                    .find(|&l| at(l))
            });
            match found {
                Some(l) => {
                    add.push(l);
                    rep.moved += 1;
                }
                None => rep.lost += 1,
            }
        }
        self.add_many(add);
        rep
    }

    /// First bookmark after `line` without wrapping.
    pub fn after(&self, line: u64) -> Option<u64> {
        let i = self.lines.partition_point(|&l| l <= line);
        self.lines.get(i).copied()
    }

    /// Last bookmark before `line` without wrapping.
    pub fn before(&self, line: u64) -> Option<u64> {
        let i = self.lines.partition_point(|&l| l < line);
        i.checked_sub(1).map(|i| self.lines[i])
    }

    /// First bookmark after `line` (wrapping to the first one).
    pub fn next(&self, line: u64) -> Option<(u64, bool)> {
        let i = self.lines.partition_point(|&l| l <= line);
        match self.lines.get(i) {
            Some(&l) => Some((l, false)),
            None => self.lines.first().map(|&l| (l, true)),
        }
    }

    /// Last bookmark before `line` (wrapping to the last one).
    pub fn prev(&self, line: u64) -> Option<(u64, bool)> {
        let i = self.lines.partition_point(|&l| l < line);
        match i.checked_sub(1) {
            Some(i) => Some((self.lines[i], false)),
            None => self.lines.last().map(|&l| (l, true)),
        }
    }

    /// Follows the edits since the last call (drops lines past the end
    /// after unknown changes).
    pub fn sync(&mut self, doc: &Document) {
        let v = doc.version();
        let Some(s) = self.seen.replace(v) else {
            return;
        };
        if s == v || self.lines.is_empty() {
            return;
        }
        let mut changed = false;
        match doc.line_changes_since(s) {
            Some(ds) => {
                for d in &ds {
                    changed |= map_sorted(&mut self.lines, d);
                }
            }
            None => {
                let n = doc.line_count().known;
                let k = self.lines.partition_point(|&l| l < n);
                changed = k != self.lines.len();
                self.lines.truncate(k);
            }
        }
        if changed {
            self.touch();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bm(doc: &Document, lines: &[u64]) -> Bookmarks {
        let mut b = Bookmarks::default();
        b.sync(doc);
        b.add_many(lines.to_vec());
        b
    }

    #[test]
    fn toggle_next_prev_wrap_and_invert() {
        let doc = Document::from_text("a\nb\nc\nd\ne");
        let mut b = bm(&doc, &[3, 1]);
        assert_eq!(b.lines(), &[1, 3]);
        assert_eq!(b.next(1), Some((3, false)));
        assert_eq!(b.next(3), Some((1, true)));
        assert_eq!(b.prev(1), Some((3, true)));
        assert_eq!(b.prev(2), Some((1, false)));
        assert!(!b.toggle(3));
        assert!(b.toggle(4));
        assert_eq!(b.lines(), &[1, 4]);
        b.invert(5).unwrap();
        assert_eq!(b.lines(), &[0, 2, 3]);
        assert!(b.any_in(1..3));
        assert!(!b.any_in(4..9));
        assert_eq!(b.clear(), 3);
    }

    #[test]
    fn bookmarks_survive_edits_and_undo() {
        let mut doc = Document::from_text("l0\nl1\nl2\nl3\nl4\nl5\n");
        let mut b = bm(&doc, &[2, 4]);
        // Insert two lines above line 2.
        doc.insert(3, "n1\nn2\n").unwrap();
        b.sync(&doc);
        assert_eq!(b.lines(), &[4, 6]);
        // Typing inside a bookmarked line keeps it.
        let off = doc.offset_of_line(4).unwrap();
        doc.insert(off + 1, "xx").unwrap();
        b.sync(&doc);
        assert_eq!(b.lines(), &[4, 6]);
        // Delete the bookmarked line 4 with its terminator.
        let r = doc.line_range(4).unwrap();
        doc.delete(r.start..r.end + 1).unwrap();
        b.sync(&doc);
        assert_eq!(b.lines(), &[5]);
        // Undo everything: the surviving bookmark goes back to line 4.
        doc.undo();
        doc.undo();
        doc.undo();
        b.sync(&doc);
        assert_eq!(b.lines(), &[4]);
        assert_eq!(doc.line(4).as_deref(), Some("l4"));
        doc.redo();
        b.sync(&doc);
        assert_eq!(b.lines(), &[6]);
    }

    #[test]
    fn a_million_bookmarks_follow_an_edit_quickly() {
        let n = 1_000_000u64;
        let text = "x\n".repeat(n as usize);
        let mut doc = Document::from_text(&text);
        let mut b = Bookmarks::default();
        b.sync(&doc);
        b.add_many((0..n).step_by(2).collect());
        let t = std::time::Instant::now();
        doc.insert(0, "nueva\n").unwrap();
        b.sync(&doc);
        let el = t.elapsed();
        assert_eq!(b.len(), n as usize / 2);
        assert_eq!(b.lines()[0], 1);
        assert_eq!(*b.lines().last().unwrap(), n - 2 + 1);
        eprintln!("1M bookmarks shifted in {el:?}");
    }

    #[test]
    fn saved_bookmarks_round_trip_and_relocate() {
        let doc = Document::from_text("cabecera\nalfa\nbeta\ngamma\n");
        let mut b = bm(&doc, &[1, 3]);
        let saved = b.save(&doc);
        assert_eq!(saved[0].anchor, "alfa");
        let json = serde_json::to_string(&saved).unwrap();
        let back: Vec<SavedBookmark> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, saved);
        // The file changed: two lines inserted before, "beta" removed.
        let doc2 = Document::from_text("nueva\notra\ncabecera\nalfa\ngamma\n");
        b.clear();
        let rep = b.restore(&doc2, &back);
        assert_eq!(
            rep,
            RestoreReport {
                placed: 0,
                moved: 2,
                lost: 0
            }
        );
        assert_eq!(b.lines(), &[3, 4]);
        let mut c = Bookmarks::default();
        let rep = c.restore(
            &doc,
            &[SavedBookmark {
                line: 2,
                anchor: "zeta".into(),
            }],
        );
        assert_eq!(rep.lost, 1);
        assert_eq!(b.after(3), Some(4));
        assert_eq!(b.after(4), None);
        assert_eq!(b.before(3), None);
    }
}
