//! Line editing (0.7.0, EmEditor parity): copy / cut the caret's line when
//! nothing is selected (and paste it back as a whole line), delete to the
//! end or the start of the line, Tab / Shift+Tab on whole lines, line
//! breaks at the visual wrap points (insert, remove, copy with them), and
//! dead-key accents (Ctrl+' then a letter gives á).
//!
//! Child module of `editor`. Whole-line work reads only the lines of the
//! carets; wrap-point work is limited to [`MAX_WRAP_WORK`] bytes.

use std::cell::RefCell;
use std::ops::Range;

use eframe::egui;
use myedit_core::Document;

use super::multisel::{self, Sel, Selections};
use super::{Editor, EditorOutput, COPY_WARN_BYTES};
use crate::scroll::seg_count;
use crate::text::{normalize_newlines, seg_of_offset, SegLayout};

/// Most bytes the wrap-point commands work on (a selection, or the
/// caret's line).
pub const MAX_WRAP_WORK: u64 = 16 << 20;

thread_local! {
    /// The text of the last copy / cut of whole lines without a selection
    /// (`\n` line breaks): pasting exactly that text inserts it as lines.
    static LINE_CLIP: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Combining marks of the dead-key accents (`insert.accent_*`).
pub const ACCENTS: &[(char, char, &str)] = &[
    ('´', '\u{301}', "agudo"),
    ('`', '\u{300}', "grave"),
    ('^', '\u{302}', "circunflejo"),
    ('¨', '\u{308}', "diéresis"),
    ('~', '\u{303}', "tilde"),
    ('¸', '\u{327}', "cedilla"),
    ('˚', '\u{30A}', "anillo"),
    ('ˇ', '\u{30C}', "carón"),
];

/// `accent` (one of [`ACCENTS`]) applied to the first letter typed: `á`
/// for `a`; the accent itself followed by the text when there is no
/// precomposed letter (space gives the accent alone).
pub fn compose(accent: char, typed: &str) -> String {
    let mut it = typed.chars();
    let Some(c) = it.next() else {
        return accent.to_string();
    };
    let rest: String = it.collect();
    if c == ' ' {
        return format!("{accent}{rest}");
    }
    let mark = ACCENTS
        .iter()
        .find(|a| a.0 == accent)
        .map_or('\u{301}', |a| a.1);
    let nfc = myedit_core::transform::encode::nfc(&format!("{c}{mark}"));
    if nfc.chars().count() == 1 {
        format!("{nfc}{rest}")
    } else {
        format!("{accent}{c}{rest}")
    }
}

/// Byte range of the whole line at `off` (terminator included).
fn line_with_break(doc: &Document, off: u64) -> Option<Range<u64>> {
    let l = doc.line_of_offset(off)?;
    let a = doc.offset_of_line(l)?;
    let b = doc.offset_of_line(l + 1).unwrap_or_else(|| doc.byte_len());
    Some(a..b)
}

/// Offsets where word wrap at `wrap` columns starts a new row inside
/// `range` (the start of every row but the first of each line).
pub fn wrap_points(doc: &Document, range: &Range<u64>, wrap: u32) -> Vec<u64> {
    let mut out = Vec::new();
    let (Some(l0), Some(l1)) = (
        doc.line_of_offset(range.start),
        doc.line_of_offset(range.end),
    ) else {
        return out;
    };
    for line in l0..=l1 {
        // Only the segments the range touches: a multi-GB line is not laid
        // out whole.
        let Some(lr) = doc.line_range(line) else {
            continue;
        };
        let first = seg_of_offset(doc, &lr, range.start.max(lr.start));
        let last = seg_of_offset(doc, &lr, range.end.min(lr.end)).min(seg_count(doc, line) - 1);
        for seg in first..=last {
            let Some(lay) = SegLayout::build(doc, line, seg, Some(wrap)) else {
                continue;
            };
            for row in 0..lay.row_count() {
                if seg == 0 && row == 0 {
                    continue;
                }
                let at = lay.row_start(row);
                if at > range.start && at < range.end {
                    out.push(at);
                }
            }
        }
    }
    out.dedup();
    out
}

/// `bytes` (starting at document offset `start`) with `nl` inserted at the
/// offsets `points` (bytes, so text that is not valid UTF-8 keeps its
/// offsets; points outside `bytes` are ignored).
pub fn break_at(bytes: &[u8], start: u64, points: &[u64], nl: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + points.len() * nl.len());
    let mut last = 0usize;
    for &p in points {
        let Some(i) = p
            .checked_sub(start)
            .map(|i| i as usize)
            .filter(|i| (last..=bytes.len()).contains(i))
        else {
            continue;
        };
        out.extend_from_slice(&bytes[last..i]);
        out.extend_from_slice(nl.as_bytes());
        last = i;
    }
    out.extend_from_slice(&bytes[last..]);
    out
}

/// Byte ranges of the line breaks in `b` (`\r\n`, `\n` or `\r`).
pub fn line_breaks(b: &[u8]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\r' if b.get(i + 1) == Some(&b'\n') => {
                out.push(i..i + 2);
                i += 2;
                continue;
            }
            b'\r' | b'\n' => out.push(i..i + 1),
            _ => {}
        }
        i += 1;
    }
    out
}

impl Editor {
    /// True when a selection spans more than one line (Tab indents then).
    pub(super) fn selects_lines(&self, doc: &Document) -> bool {
        self.sels.as_slice().iter().any(|s| {
            !s.is_empty()
                && matches!(
                    (doc.line_of_offset(s.start()), doc.line_of_offset(s.end())),
                    (Some(a), Some(b)) if a != b
                )
        })
    }

    /// Copy / cut with nothing selected: the whole lines of the carets
    /// (each once, with its line break). Very long lines are selected and
    /// left to the size confirmation, like a big selection.
    pub(super) fn copy_lines(
        &mut self,
        ctx: &egui::Context,
        doc: &mut Document,
        cut: bool,
        out: &mut EditorOutput,
    ) {
        if cut && self.blocked(out) {
            return;
        }
        let mut ranges: Vec<Range<u64>> = Vec::new();
        for s in self.sels.as_slice() {
            if let Some(r) = line_with_break(doc, s.head) {
                if ranges.last() != Some(&r) {
                    ranges.push(r);
                }
            }
        }
        if ranges.is_empty() || ranges.iter().all(|r| r.is_empty()) {
            return;
        }
        let total: u64 = ranges.iter().map(|r| r.end - r.start).sum();
        let primary = self.sels.primary_index().min(ranges.len() - 1);
        let as_sels = |rs: &[Range<u64>]| rs.iter().map(|r| Sel::new(r.start, r.end)).collect();
        if total > COPY_WARN_BYTES {
            self.sels = Selections::from_vec(as_sels(&ranges), primary);
            self.boxsel = None;
            out.big_copy = Some((total, cut));
            return;
        }
        let nl = doc.newline();
        let mut text = String::new();
        for r in &ranges {
            text.push_str(&doc.text(r.clone()));
            if !text.ends_with('\n') && !text.ends_with('\r') {
                text.push_str(nl);
            }
        }
        LINE_CLIP.with(|c| *c.borrow_mut() = Some(normalize_newlines(&text, "\n")));
        ctx.copy_text(text);
        if cut {
            let keep = self.sels.clone();
            self.sels = Selections::from_vec(as_sels(&ranges), primary);
            self.boxsel = None;
            if !self.edit_each(doc, out, |_, s, _| (s.range(), String::new())) {
                self.sels = keep;
            }
        }
        out.message = Some(format!(
            "{} {} {}",
            if cut { "Cortada" } else { "Copiada" },
            if ranges.len() == 1 {
                "la línea".to_string()
            } else {
                format!("{} líneas", ranges.len())
            },
            "(no había selección)"
        ));
    }

    /// Paste of what [`copy_lines`](Self::copy_lines) copied, with only
    /// carets: inserted as whole lines above each caret's line. False when
    /// `text` is not such a copy.
    pub(super) fn paste_lines(
        &mut self,
        doc: &mut Document,
        text: &str,
        out: &mut EditorOutput,
    ) -> bool {
        let same = LINE_CLIP.with(|c| {
            c.borrow()
                .as_deref()
                .is_some_and(|l| l == normalize_newlines(text, "\n"))
        });
        if !same || self.selected_bytes() > 0 {
            return false;
        }
        let t = normalize_newlines(text, doc.newline());
        let parts = multisel::distribute(&t, self.sels.len());
        let nl = doc.newline().to_string();
        doc.break_undo_coalescing();
        self.edit_each(doc, out, |doc, s, i| {
            let at = line_with_break(doc, s.head).map_or(s.head, |r| r.start);
            let mut p = parts.as_ref().map_or(t.as_str(), |p| p[i]).to_string();
            if !p.ends_with('\n') && !p.ends_with('\r') {
                p.push_str(&nl);
            }
            (at..at, p)
        });
        doc.break_undo_coalescing();
        true
    }

    /// "Borrar hasta el final / el principio de la línea" at every caret
    /// (a selection is deleted instead).
    pub fn delete_to_line_edge(&mut self, doc: &mut Document, end: bool, out: &mut EditorOutput) {
        self.sel_mode = None;
        self.delete_each(doc, out, |doc, c| {
            let Some(r) = doc.line_of_offset(c).and_then(|l| doc.line_range(l)) else {
                return c..c;
            };
            if end {
                c..r.end.max(c)
            } else {
                r.start.min(c)..c
            }
        });
    }

    /// The selection, or the caret's line, for the wrap-point commands.
    fn wrap_target(&self, doc: &Document) -> Result<Range<u64>, String> {
        if self.sels.len() > 1 {
            return Err("Esta acción trabaja con una sola selección".into());
        }
        let s = self.selection();
        let r = if s.is_empty() {
            doc.line_of_offset(s.start)
                .and_then(|l| doc.line_range(l))
                .ok_or("La línea aún se está indexando")?
        } else {
            s
        };
        if r.end - r.start > MAX_WRAP_WORK {
            return Err(format!(
                "La selección es demasiado grande para esta acción (máximo {})",
                crate::format::size(MAX_WRAP_WORK)
            ));
        }
        Ok(r)
    }

    fn wrap_width(&self) -> Result<u32, String> {
        self.wrap_cols.ok_or_else(|| {
            "Activa el ajuste de línea (Ver › Ajuste de línea) para usar sus puntos de ajuste"
                .into()
        })
    }

    /// Text of the selection (or the caret's line) with a line break at
    /// every visual wrap point ("Copiar con saltos de ajuste").
    pub fn text_with_wrap_breaks(&self, doc: &Document) -> Result<String, String> {
        let wrap = self.wrap_width()?;
        let r = self.wrap_target(doc)?;
        let pts = wrap_points(doc, &r, wrap);
        let out = break_at(&doc.bytes(r.clone()), r.start, &pts, doc.newline());
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// "Insertar saltos de línea en los puntos de ajuste": real line breaks
    /// where word wrap breaks the rows, in the selection or the caret's
    /// line (one undo step). The result stays selected.
    pub fn insert_wrap_breaks(&mut self, doc: &mut Document, out: &mut EditorOutput) {
        let r = match self
            .wrap_width()
            .and_then(|w| Ok((w, self.wrap_target(doc)?)))
        {
            Ok((w, r)) => {
                let pts = wrap_points(doc, &r, w);
                if pts.is_empty() {
                    out.message = Some("No hay puntos de ajuste en el texto".into());
                    return;
                }
                (r, pts)
            }
            Err(e) => {
                out.message = Some(e);
                return;
            }
        };
        let (r, pts) = r;
        let nl = doc.newline().to_string();
        let edits: Vec<(Range<u64>, String)> = pts.iter().map(|&p| (p..p, nl.clone())).collect();
        let added = (edits.len() * nl.len()) as u64;
        self.apply_line_edits(doc, edits, r.start..r.end + added, out);
    }

    /// "Quitar los saltos de línea de la selección": joins the selected
    /// lines with nothing in between (undoes the breaks inserted at the
    /// wrap points); a break that ends the selection stays.
    pub fn remove_line_breaks(&mut self, doc: &mut Document, out: &mut EditorOutput) {
        let s = self.selection();
        if s.is_empty() || self.sels.len() > 1 {
            out.message = Some("Selecciona las líneas cuyos saltos quieres quitar".into());
            return;
        }
        if s.end - s.start > MAX_WRAP_WORK {
            out.message = Some(format!(
                "La selección es demasiado grande para esta acción (máximo {})",
                crate::format::size(MAX_WRAP_WORK)
            ));
            return;
        }
        // Bytes, not text: offsets stay exact with invalid UTF-8.
        let text = doc.bytes(s.clone()).into_owned();
        let mut breaks = line_breaks(&text);
        if breaks.last().is_some_and(|b| b.end == text.len()) {
            breaks.pop();
        }
        if breaks.is_empty() {
            out.message = Some("La selección no tiene saltos de línea".into());
            return;
        }
        let removed: u64 = breaks.iter().map(|b| (b.end - b.start) as u64).sum();
        let edits = breaks
            .iter()
            .map(|b| {
                (
                    s.start + b.start as u64..s.start + b.end as u64,
                    String::new(),
                )
            })
            .collect();
        self.apply_line_edits(doc, edits, s.start..s.end - removed, out);
    }

    /// Applies sorted edits as one undo step (through the narrowing and
    /// lock checks) and selects `after`.
    fn apply_line_edits(
        &mut self,
        doc: &mut Document,
        edits: Vec<(Range<u64>, String)>,
        after: Range<u64>,
        out: &mut EditorOutput,
    ) {
        if self.blocked(out) {
            return;
        }
        if edits
            .iter()
            .any(|(r, _)| self.check_narrowed(doc, r).is_err())
        {
            out.message = Some(super::NARROW_LOCKED.into());
            return;
        }
        doc.break_undo_coalescing();
        let res = doc.apply_edits(&edits);
        doc.break_undo_coalescing();
        match res {
            Ok(()) => {
                let len = doc.byte_len();
                self.set_single(Sel::new(after.start.min(len), after.end.min(len)));
                self.reveal = true;
                out.edited = true;
            }
            Err(e) => out.message = Some(Self::batch_error(e)),
        }
    }

    /// Dead-key accent: the next letter typed gets it (`None` cancels).
    pub fn set_accent(&mut self, accent: Option<char>) {
        self.accent = accent;
    }

    /// The accent waiting for a letter.
    pub fn accent(&self) -> Option<char> {
        self.accent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed_at(doc: &mut Document, r: Range<u64>) -> Editor {
        let mut ed = Editor::default();
        ed.set_selection_ranges(doc, std::slice::from_ref(&r), 0);
        ed
    }

    #[test]
    fn dead_key_accents() {
        assert_eq!(compose('´', "a"), "á");
        assert_eq!(compose('´', "E"), "É");
        assert_eq!(compose('¨', "u"), "ü");
        assert_eq!(compose('~', "n"), "ñ");
        assert_eq!(compose('`', "a"), "à");
        assert_eq!(compose('¸', "c"), "ç");
        assert_eq!(compose('´', " "), "´");
        assert_eq!(compose('´', "x"), "´x", "no precomposed letter");
        let mut doc = Document::from_text("");
        let mut ed = Editor::default();
        ed.set_accent(Some('´'));
        let mut out = EditorOutput::default();
        ed.type_text(&mut doc, "a", 0.0, &mut out);
        ed.type_text(&mut doc, "e", 0.0, &mut out);
        assert_eq!(doc.text(0..doc.byte_len()), "áe", "only the next letter");
        assert_eq!(ed.accent(), None);
    }

    #[test]
    fn copy_and_paste_whole_lines_without_selection() {
        let ctx = egui::Context::default();
        let mut doc = Document::from_text("uno\ndos\ntres");
        let mut ed = ed_at(&mut doc, 5..5);
        let mut out = EditorOutput::default();
        ed.copy_or_warn(&ctx, &mut doc, false, &mut out);
        assert_eq!(ed.caret(), 5, "copying leaves the caret");
        assert!(out.message.unwrap().contains("Copiada la línea"));
        // Pasting that copy on another line inserts it above that line.
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(9..9)), 0);
        let mut out = EditorOutput::default();
        assert!(ed.paste_lines(&mut doc, "dos\n", &mut out));
        assert_eq!(doc.text(0..doc.byte_len()), "uno\ndos\ndos\ntres");
        assert!(!ed.paste_lines(&mut doc, "otra cosa", &mut out));
        // Cut of the last line (no line break): copied with one.
        let mut ed = ed_at(&mut doc, 14..14);
        let mut out = EditorOutput::default();
        ed.copy_or_warn(&ctx, &mut doc, true, &mut out);
        assert!(out.edited);
        assert_eq!(doc.text(0..doc.byte_len()), "uno\ndos\ndos\n");
        // Two carets on one line: copied once.
        let mut ed = Editor::default();
        ed.set_selection_ranges(&mut doc, &[0..0, 2..2], 0);
        let mut out = EditorOutput::default();
        ed.copy_or_warn(&ctx, &mut doc, true, &mut out);
        assert_eq!(doc.text(0..doc.byte_len()), "dos\ndos\n");
    }

    #[test]
    fn cut_line_respects_read_only() {
        let ctx = egui::Context::default();
        let mut doc = Document::from_text("a\nb\n");
        let mut ed = ed_at(&mut doc, 0..0);
        ed.set_read_only(Some("solo lectura"));
        let mut out = EditorOutput::default();
        ed.copy_or_warn(&ctx, &mut doc, true, &mut out);
        assert_eq!(out.message.as_deref(), Some("solo lectura"));
        assert_eq!(doc.text(0..doc.byte_len()), "a\nb\n");
    }

    #[test]
    fn delete_to_line_edges() {
        let mut doc = Document::from_text("hola mundo\nadiós\n");
        let mut ed = ed_at(&mut doc, 4..4);
        let mut out = EditorOutput::default();
        ed.delete_to_line_edge(&mut doc, true, &mut out);
        assert_eq!(doc.text(0..doc.byte_len()), "hola\nadiós\n");
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(8..8)), 0);
        ed.delete_to_line_edge(&mut doc, false, &mut out);
        assert_eq!(doc.text(0..doc.byte_len()), "hola\nós\n");
        assert_eq!(ed.caret(), 5);
    }

    #[test]
    fn wrap_points_insert_and_remove() {
        let mut doc = Document::from_text("abcdefghijklmnopqrstuvwxy\nz\n");
        let r = 0..25;
        assert_eq!(wrap_points(&doc, &r, 10), vec![10, 20]);
        let mut ed = ed_at(&mut doc, 3..3);
        ed.wrap_cols = Some(10);
        assert_eq!(
            ed.text_with_wrap_breaks(&doc).unwrap(),
            "abcdefghij\nklmnopqrst\nuvwxy"
        );
        let mut out = EditorOutput::default();
        ed.insert_wrap_breaks(&mut doc, &mut out);
        assert!(out.edited);
        assert_eq!(
            doc.text(0..doc.byte_len()),
            "abcdefghij\nklmnopqrst\nuvwxy\nz\n"
        );
        assert_eq!(ed.selection(), 0..27, "result selected");
        let mut out = EditorOutput::default();
        ed.remove_line_breaks(&mut doc, &mut out);
        assert_eq!(
            doc.text(0..doc.byte_len()),
            "abcdefghijklmnopqrstuvwxy\nz\n"
        );
        assert_eq!(ed.selection(), 0..25);
        // Without word wrap: a message, nothing changes.
        ed.wrap_cols = None;
        let mut out = EditorOutput::default();
        ed.insert_wrap_breaks(&mut doc, &mut out);
        assert!(out.message.unwrap().contains("ajuste de línea"));
        assert_eq!(line_breaks(b"a\r\nb\rc\n"), vec![1..3, 4..5, 6..7]);
        // Offsets are bytes: invalid UTF-8 and stray points never panic.
        assert_eq!(
            break_at(b"ab\xFFcd", 10, &[12, 13, 99, 5], "\n"),
            b"ab\n\xFF\ncd"
        );
    }

    /// Removing breaks in text with invalid UTF-8 removes exactly the
    /// breaks (offsets used to come from the lossy text).
    #[test]
    fn remove_breaks_with_invalid_utf8() {
        let mut doc = Document::from_text("");
        doc.replace_bytes(0..0, b"\xFF\xFEa\nb\xFF\nc").unwrap();
        let len = doc.byte_len();
        let mut ed = ed_at(&mut doc, 0..len);
        let mut out = EditorOutput::default();
        ed.remove_line_breaks(&mut doc, &mut out);
        assert_eq!(&doc.bytes(0..doc.byte_len())[..], b"\xFF\xFEab\xFFc");
    }

    /// Wrap points of a selection inside a long single line come only from
    /// the segments it touches.
    #[test]
    fn wrap_points_of_a_long_line_stay_local() {
        let line = "x".repeat(3 * myedit_core::DISPLAY_SEGMENT_BYTES as usize);
        let doc = Document::from_text(&line);
        let at = 2 * myedit_core::DISPLAY_SEGMENT_BYTES + 100;
        let pts = wrap_points(&doc, &(at..at + 50), 10);
        assert!(!pts.is_empty());
        assert!(pts.iter().all(|p| (at + 1..at + 50).contains(p)), "{pts:?}");
    }
}
