//! Word markers: up to eight strings highlighted in the editor, each in
//! its own colour, with a match count per document.
//!
//! Highlights are computed for the visible part of the editor only (a few
//! KB of text per frame); counts run in the background with the parallel
//! "find all" counting past a zero result cap, so even a 37 M-line file
//! never stores its matches.

use std::ops::Range;

use eframe::egui::Color32;
use myedit_core::{Document, FindAll, Matcher, SearchQuery};

pub const MAX_MARKERS: usize = 8;

/// The marker palette (light theme, dark theme).
type Rgb = (u8, u8, u8);

const COLORS: [(Rgb, Rgb); MAX_MARKERS] = [
    ((255, 235, 59), (160, 140, 20)),
    ((129, 212, 250), (30, 110, 160)),
    ((165, 214, 167), (40, 120, 50)),
    ((255, 171, 145), (170, 70, 40)),
    ((206, 147, 216), (120, 50, 140)),
    ((255, 204, 128), (170, 110, 20)),
    ((128, 203, 196), (20, 120, 110)),
    ((244, 143, 177), (160, 40, 90)),
];

pub fn color(slot: usize, dark: bool) -> Color32 {
    let (l, d) = COLORS[slot % MAX_MARKERS];
    let (r, g, b) = if dark { d } else { l };
    Color32::from_rgba_unmultiplied(r, g, b, if dark { 150 } else { 170 })
}

pub struct Marker {
    pub text: String,
    pub slot: usize,
    m: Matcher,
    /// Background count for (tab id, document version).
    count: Option<(u64, u64, FindAll)>,
}

impl Marker {
    fn new(text: String, match_case: bool, whole_word: bool, slot: usize) -> Option<Marker> {
        let q = SearchQuery::plain(text.clone());
        let q = if match_case { q } else { q.case_insensitive() };
        let q = if whole_word { q.whole_word() } else { q };
        let m = q.compile().ok()?;
        Some(Marker {
            text,
            slot,
            m,
            count: None,
        })
    }

    /// Matches in the document (counting while the scan runs).
    pub fn count(&self) -> Option<(u64, bool)> {
        self.count
            .as_ref()
            .map(|(_, _, fa)| (fa.found(), fa.is_finished()))
    }
}

#[derive(Default)]
pub struct WordMarkers {
    pub items: Vec<Marker>,
}

impl WordMarkers {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Adds `text` as a marker, or removes it if it is one. Returns a
    /// message for the status bar.
    pub fn toggle(&mut self, text: &str, match_case: bool, whole_word: bool) -> String {
        if text.is_empty() {
            return "Selecciona una palabra (o pon el cursor en ella) para marcarla".into();
        }
        if let Some(i) = self.items.iter().position(|m| m.text == text) {
            self.items.remove(i);
            return format!("Marcador «{text}» quitado");
        }
        if self.items.len() >= MAX_MARKERS {
            return format!("Ya hay {MAX_MARKERS} marcadores de palabras; quita alguno primero");
        }
        let used: Vec<usize> = self.items.iter().map(|m| m.slot).collect();
        let slot = (0..MAX_MARKERS).find(|s| !used.contains(s)).unwrap_or(0);
        match Marker::new(text.to_string(), match_case, whole_word, slot) {
            Some(m) => {
                self.items.push(m);
                format!("Marcador «{text}» añadido")
            }
            None => "No se puede marcar ese texto".into(),
        }
    }

    pub fn remove(&mut self, i: usize) {
        if i < self.items.len() {
            self.items.remove(i);
        }
    }

    pub fn clear(&mut self) -> usize {
        let n = self.items.len();
        self.items.clear();
        n
    }

    /// Starts (or restarts after edits) the counts for document `tab`.
    pub fn update_counts(&mut self, tab: u64, doc: &mut Document) -> bool {
        let v = doc.version();
        let mut busy = false;
        for m in &mut self.items {
            let fresh = m
                .count
                .as_ref()
                .is_some_and(|(t, ver, _)| *t == tab && *ver == v);
            if !fresh {
                let fa = doc.find_all(&m.m, Some(0));
                m.count = Some((tab, v, fa));
            }
            busy |= m.count.as_ref().is_some_and(|c| !c.2.is_finished());
        }
        busy
    }

    /// Highlights of the markers in the byte range `r` (the visible text),
    /// sorted by start; at most `max`.
    pub fn highlights(
        &self,
        doc: &Document,
        r: Range<u64>,
        dark: bool,
        max: usize,
    ) -> Vec<(Range<u64>, Color32)> {
        let mut out = Vec::new();
        if self.items.is_empty() || r.is_empty() {
            return out;
        }
        let text = doc.bytes(r.clone());
        for m in &self.items {
            let col = color(m.slot, dark);
            find_each(&m.m, &text, r.start, max, |a| out.push((a, col)));
        }
        out.sort_by_key(|(a, _)| a.start);
        out.truncate(max);
        out
    }
}

/// Every match of `m` in `hay` (which starts at document offset `base`).
pub fn find_each(m: &Matcher, hay: &[u8], base: u64, max: usize, mut f: impl FnMut(Range<u64>)) {
    let mut at = 0;
    let mut n = 0;
    while at <= hay.len() && n < max {
        let Some((s, e)) = m.find_in(hay, at) else {
            break;
        };
        f(base + s as u64..base + e as u64);
        n += 1;
        at = if e > s { e } else { e + 1 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_highlight_and_count() {
        let mut doc = Document::from_text("uno dos uno\ntres uno dos\n");
        let mut w = WordMarkers::default();
        w.toggle("uno", false, true);
        w.toggle("dos", false, true);
        assert_eq!(w.items.len(), 2);
        let len = doc.byte_len();
        let h = w.highlights(&doc, 0..len, false, 100);
        assert_eq!(h.len(), 5);
        assert!(h.windows(2).all(|p| p[0].0.start <= p[1].0.start));
        assert_ne!(h[0].1, h[1].1, "distinct colours");
        while w.update_counts(1, &mut doc) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(w.items[0].count(), Some((3, true)));
        assert_eq!(w.items[1].count(), Some((2, true)));
        w.toggle("uno", false, true);
        assert_eq!(w.items.len(), 1);
        for i in 0..10 {
            w.toggle(&format!("p{i}"), true, false);
        }
        assert_eq!(w.items.len(), MAX_MARKERS);
        let slots: std::collections::HashSet<usize> = w.items.iter().map(|m| m.slot).collect();
        assert_eq!(slots.len(), MAX_MARKERS);
    }
}
