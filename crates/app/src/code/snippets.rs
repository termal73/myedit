//! Snippet insertion at every caret and the tab-stop session that follows
//! it (Tab / Shift+Tab move between stops; mirrors are edited together
//! because all their ranges are selected at once).

use std::ops::Range;

use myedit_core::Document;
use myedit_lsp::snippet::{self, Node};

use crate::editor::code_edit::{DecoKind, Decoration};
use crate::editor::{Editor, EditorOutput};

/// An active snippet: tab stops in document offsets.
#[derive(Clone, Debug)]
pub struct Session {
    pub tab: u64,
    /// In navigation order; the last one is `$0`.
    stops: Vec<(u32, Vec<Range<u64>>)>,
    current: usize,
    doc_version: u64,
    doc_len: u64,
}

/// Leading whitespace of the line containing `off`, up to `off`.
fn indent_at(doc: &Document, off: u64) -> String {
    let Some(r) = doc.line_of_offset(off).and_then(|l| doc.line_range(l)) else {
        return String::new();
    };
    let end = off.min(r.end).min(r.start + 256);
    doc.text(r.start..end)
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

/// Inserts `body` replacing each of `ranges` (one per caret). Returns the
/// session when the snippet has tab stops to visit.
#[allow(clippy::too_many_arguments)]
pub fn insert(
    ed: &mut Editor,
    doc: &mut Document,
    tab: u64,
    ranges: &[Range<u64>],
    body: &str,
    vars: &dyn Fn(&str) -> Option<String>,
    extra_edits: Vec<(Range<u64>, String)>,
    out: &mut EditorOutput,
) -> Option<Session> {
    let nodes: Vec<Node> = snippet::parse(body);
    let nl = doc.newline();
    let mut ranges: Vec<Range<u64>> = ranges.to_vec();
    ranges.sort_by_key(|r| r.start);
    ranges.dedup_by(|b, a| b.start < a.end || b == a);
    let mut edits: Vec<(Range<u64>, String)> = Vec::new();
    let mut stops: Vec<(u32, Vec<Range<u64>>)> = Vec::new();
    // Offsets shift by the extra edits (auto-imports) placed before.
    let mut extra = extra_edits;
    extra.retain(|(r, _)| !ranges.iter().any(|x| r.start < x.end && x.start < r.end));
    let mut all: Vec<(Range<u64>, Option<snippet::Expansion>, String)> = Vec::new();
    for r in &ranges {
        let e = snippet::expand(&nodes, vars, &indent_at(doc, r.start), nl);
        all.push((r.clone(), Some(e), String::new()));
    }
    for (r, t) in extra {
        all.push((r, None, t));
    }
    all.sort_by_key(|x| x.0.start);
    let mut delta: i64 = 0;
    for (r, e, t) in all {
        let text = match &e {
            Some(e) => e.text.clone(),
            None => t,
        };
        let at = (r.start as i64 + delta) as u64;
        if let Some(e) = &e {
            for (i, rs) in e.shifted(at as usize) {
                let rs: Vec<Range<u64>> = rs
                    .into_iter()
                    .map(|x| x.start as u64..x.end as u64)
                    .collect();
                match stops.iter_mut().find(|s| s.0 == i) {
                    Some(s) => s.1.extend(rs),
                    None => stops.push((i, rs)),
                }
            }
        }
        delta += text.len() as i64 - (r.end - r.start) as i64;
        edits.push((r, text));
    }
    stops.sort_by_key(|s| if s.0 == 0 { u32::MAX } else { s.0 });
    for s in &mut stops {
        s.1.sort_by_key(|r| r.start);
    }
    let (_, primary) = ed.carets();
    let first = stops.first().cloned()?;
    let p = primary.min(first.1.len().saturating_sub(1));
    let sel: Vec<Range<u64>> = first.1.clone();
    if !ed.apply_code_edits(doc, edits, Some((sel, p)), out) {
        return None;
    }
    if stops.len() <= 1 {
        return None;
    }
    Some(Session {
        tab,
        stops,
        current: 0,
        doc_version: doc.version(),
        doc_len: doc.byte_len(),
    })
}

impl Session {
    /// Placeholder boxes for the stops still ahead (and the current one).
    pub fn decorations(&self) -> Vec<Decoration> {
        let mut v = Vec::new();
        for (i, (idx, rs)) in self.stops.iter().enumerate() {
            if i < self.current || *idx == 0 {
                continue;
            }
            for r in rs {
                v.push(Decoration {
                    range: r.clone(),
                    kind: DecoKind::Placeholder,
                });
            }
        }
        v
    }

    /// Follows the edits made at the current stop. Returns false when the
    /// session must end (the caret left the placeholders, undo...).
    pub fn update(&mut self, doc: &Document, ed: &Editor) -> bool {
        let cur = self.stops[self.current].1.clone();
        let k = cur.len() as i64;
        if doc.version() != self.doc_version {
            let total = doc.byte_len() as i64 - self.doc_len as i64;
            if k == 0 || total % k != 0 || ed.selection_count() as i64 != k {
                return false;
            }
            let d = total / k;
            let new_cur: Vec<Range<u64>> = cur
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let s = r.start as i64 + i as i64 * d;
                    let e = r.end as i64 + (i as i64 + 1) * d;
                    s.max(0) as u64..e.max(s).max(0) as u64
                })
                .collect();
            for (si, (_, rs)) in self.stops.iter_mut().enumerate() {
                if si == self.current {
                    continue;
                }
                rs.retain(|r| {
                    !cur.iter().any(|c| {
                        c.start <= r.start && r.end <= c.end && *c != *r && !(r.start == c.end)
                    })
                });
                for r in rs.iter_mut() {
                    let before = cur.iter().filter(|c| c.end <= r.start && *c != r).count() as i64;
                    let inside = cur
                        .iter()
                        .filter(|c| r.start <= c.start && c.end <= r.end && **c != *r)
                        .count() as i64;
                    let s = r.start as i64 + before * d;
                    let e = r.end as i64 + (before + inside) * d;
                    *r = s.max(0) as u64..e.max(s).max(0) as u64;
                }
            }
            self.stops[self.current].1 = new_cur;
            self.doc_version = doc.version();
            self.doc_len = doc.byte_len();
        }
        // Every caret must still be inside one of the current ranges.
        let (carets, _) = ed.carets();
        let cur = &self.stops[self.current].1;
        carets
            .iter()
            .all(|c| cur.iter().any(|r| r.start <= *c && *c <= r.end))
    }

    /// Tab (`forward`) / Shift+Tab: selects the next / previous stop.
    /// Returns false when the session ended (reached `$0`).
    pub fn step(&mut self, ed: &mut Editor, doc: &mut Document, forward: bool) -> bool {
        if forward {
            self.current += 1;
        } else if self.current > 0 {
            self.current -= 1;
        }
        let n = self.stops.len();
        self.current = self.current.min(n - 1);
        let (_, primary) = ed.carets();
        let rs = self.stops[self.current].1.clone();
        if rs.is_empty() {
            return self.current + 1 < n && self.step(ed, doc, forward);
        }
        let p = primary.min(rs.len() - 1);
        ed.set_selection_ranges(doc, &rs, p);
        self.doc_version = doc.version();
        self.doc_len = doc.byte_len();
        self.current + 1 < n
    }
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;
    use myedit_core::LoadState;

    fn doc(t: &str) -> Document {
        let mut d = Document::from_text(t);
        while !matches!(d.load_state(), LoadState::Ready) {
            d.poll();
        }
        d
    }

    fn all(d: &Document) -> String {
        d.text(0..d.byte_len()).into_owned()
    }

    fn type_text(ed: &mut Editor, d: &mut Document, t: &str) {
        // Like typing: replace every selection with `t`.
        let (r, p) = ed.selection_ranges();
        let edits: Vec<(Range<u64>, String)> = r
            .iter()
            .map(|x| (x.start.min(x.end)..x.start.max(x.end), t.to_string()))
            .collect();
        let mut sel = Vec::new();
        let mut delta = 0i64;
        let mut sorted = edits.clone();
        sorted.sort_by_key(|e| e.0.start);
        for (rr, tt) in &sorted {
            let end = (rr.start as i64 + delta) as u64 + tt.len() as u64;
            sel.push(end..end);
            delta += tt.len() as i64 - (rr.end - rr.start) as i64;
        }
        let mut out = EditorOutput::default();
        assert!(ed.apply_code_edits(d, edits, Some((sel, p)), &mut out));
    }

    #[test]
    fn expansion_at_several_carets_with_mirrors() {
        let mut d = doc("  a\n  b\n");
        let mut ed = Editor::default();
        // Carets after "a" and "b"; the snippet replaces those words.
        ed.set_selection_ranges(&mut d, &[2..3, 6..7], 0);
        let mut out = EditorOutput::default();
        let mut s = insert(
            &mut ed,
            &mut d,
            1,
            &[2..3, 6..7],
            "let ${1:x} = $1;\n$0",
            &|_| None,
            Vec::new(),
            &mut out,
        )
        .expect("session");
        assert_eq!(all(&d), "  let x = x;\n  \n  let x = x;\n  \n");
        // Stop 1 selected at both carets, mirrors included: 4 ranges.
        assert_eq!(ed.selection_count(), 4);
        assert!(s.update(&d, &ed));
        // Typing over all of them edits the mirrors too.
        type_text(&mut ed, &mut d, "valor");
        assert!(s.update(&d, &ed));
        assert_eq!(
            all(&d),
            "  let valor = valor;\n  \n  let valor = valor;\n  \n"
        );
        // Tab goes to $0 (end of the session) at both carets.
        assert!(!s.step(&mut ed, &mut d, true));
        let (c, _) = ed.carets();
        assert_eq!(c, vec![23, 47]);
        type_text(&mut ed, &mut d, "fin");
        assert_eq!(
            all(&d),
            "  let valor = valor;\n  fin\n  let valor = valor;\n  fin\n"
        );
    }

    #[test]
    fn stops_shift_and_shift_tab_goes_back() {
        let mut d = doc("");
        let mut ed = Editor::default();
        let mut out = EditorOutput::default();
        let mut s = insert(
            &mut ed,
            &mut d,
            1,
            &[0..0],
            "f(${1:a}, ${2:b}) $0",
            &|_| None,
            Vec::new(),
            &mut out,
        )
        .unwrap();
        type_text(&mut ed, &mut d, "uno");
        assert!(s.update(&d, &ed));
        assert!(s.step(&mut ed, &mut d, true));
        assert_eq!(ed.selection(), 7..8, "stop 2 moved by the longer stop 1");
        type_text(&mut ed, &mut d, "dos");
        assert!(s.update(&d, &ed));
        assert!(s.step(&mut ed, &mut d, false));
        assert_eq!(ed.selection(), 2..5);
        assert_eq!(all(&d), "f(uno, dos) ");
        // Moving the caret away ends the session.
        ed.set_caret(&mut d, 0, false);
        assert!(!s.update(&d, &ed));
    }

    #[test]
    fn indentation_and_extra_edits() {
        let mut d = doc("use x;\n    \n");
        let mut ed = Editor::default();
        let mut out = EditorOutput::default();
        let s = insert(
            &mut ed,
            &mut d,
            1,
            &[11..11],
            "if a {\n\t$0\n}",
            &|_| None,
            vec![(0..0, "use y;\n".to_string())],
            &mut out,
        );
        assert!(s.is_none(), "only $0: no session");
        assert_eq!(all(&d), "use y;\nuse x;\n    if a {\n    \t\n    }\n");
        assert_eq!(
            ed.caret(),
            "use y;\nuse x;\n    if a {\n    \t".len() as u64
        );
    }
}
