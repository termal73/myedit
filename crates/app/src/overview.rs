//! Editor side of hidden lines and marks: gutter marks (bookmarks, fold
//! markers), the folded-region ellipsis, scrollbar marks (search hits,
//! bookmarks, changed lines, caret), the minimap, and the fold / narrowing
//! commands.
//!
//! Child module of `editor` (private access to [`Editor`]).

use std::collections::HashMap;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Shape, Stroke,
    Ui, Visuals,
};
use myedit_core::Document;

use super::multisel::Sel;
use super::{Editor, ViewConfig};
use crate::folding::{self, FoldPass};
use crate::lineview::FoldIntent;
use crate::scroll::RowPos;

/// Gutter columns (in character widths) for the bookmark and fold marks.
pub const BOOKMARK_COL: f32 = 1.4;
pub const FOLD_COL: f32 = 1.4;
pub const MARK_COLS: f32 = BOOKMARK_COL + FOLD_COL;
/// Minimap width, pixels.
pub const MINIMAP_W: f32 = 96.0;
/// Bigger documents show a density overview instead of minimap text.
pub const MINIMAP_TEXT_LIMIT: u64 = 256 << 20;
/// Minimap row height, pixels.
const MINI_ROW: f32 = 2.0;
/// Columns of text the minimap shows.
const MINI_COLS: f32 = 120.0;

pub const BOOKMARK_COLOR: Color32 = Color32::from_rgb(52, 120, 246);
const HIT_COLOR: Color32 = Color32::from_rgb(255, 160, 0);
const CHANGE_COLOR: Color32 = Color32::from_rgb(90, 180, 90);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GutterCol {
    Bookmark,
    Fold,
}

/// The gutter mark column under `p`, if any.
pub fn gutter_column(gutter: Rect, p: Pos2, char_w: f32) -> Option<GutterCol> {
    if !gutter.contains(p) {
        return None;
    }
    if p.x < gutter.left() + BOOKMARK_COL * char_w {
        Some(GutterCol::Bookmark)
    } else if p.x >= gutter.right() - FOLD_COL * char_w {
        Some(GutterCol::Fold)
    } else {
        None
    }
}

/// A fold marker of a visible line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FoldMark {
    pub line: u64,
    pub folded: bool,
    /// Lines hidden when folded.
    pub hidden: u64,
}

/// Per-frame caches.
#[derive(Default)]
pub struct Caches {
    /// Fold headers of visible lines, for one document version.
    headers: Option<(u64, HashMap<u64, bool>)>,
    /// Scrollbar marks and their key.
    bar: Option<(BarKey, Vec<BarMark>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BarKey {
    doc: u64,
    proj: u64,
    bookmarks: u64,
    changes: u64,
    hits: (u64, u64),
    height: u32,
    rows: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BarMark {
    bookmark: bool,
    change: bool,
    hit: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn paint_gutter_marks(
    p: &Painter,
    vis: &Visuals,
    gutter: Rect,
    y: f32,
    row_h: f32,
    char_w: f32,
    bookmarked: bool,
    fold: Option<&FoldMark>,
) {
    if bookmarked {
        let r = Rect::from_min_size(
            pos2(gutter.left() + 2.0, y + row_h * 0.2),
            vec2(BOOKMARK_COL * char_w - 4.0, row_h * 0.6),
        );
        p.rect_filled(r, CornerRadius::same(3), BOOKMARK_COLOR);
    }
    if let Some(f) = fold {
        let c = pos2(
            gutter.right() - FOLD_COL * char_w / 2.0 - 1.0,
            y + row_h / 2.0,
        );
        let s = (char_w * 0.42).max(3.0);
        let col = if f.folded {
            vis.text_color()
        } else {
            vis.weak_text_color()
        };
        let pts = if f.folded {
            // ▸
            vec![
                pos2(c.x - s * 0.5, c.y - s),
                pos2(c.x + s * 0.7, c.y),
                pos2(c.x - s * 0.5, c.y + s),
            ]
        } else {
            // ▾
            vec![
                pos2(c.x - s, c.y - s * 0.5),
                pos2(c.x + s, c.y - s * 0.5),
                pos2(c.x, c.y + s * 0.7),
            ]
        };
        p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
    }
}

/// The box drawn after a folded header: "⋯ N líneas".
pub fn paint_fold_ellipsis(
    p: &Painter,
    vis: &Visuals,
    at: Pos2,
    row_h: f32,
    font: &FontId,
    hidden: u64,
) {
    let text = format!("⋯ {}", crate::format::num(hidden));
    let small = FontId::monospace(font.size * 0.85);
    let gal = p.layout_no_wrap(text, small, vis.weak_text_color());
    let r = Rect::from_min_size(
        pos2(at.x, at.y + 1.0),
        vec2(gal.size().x + 8.0, row_h - 2.0),
    );
    p.rect_filled(r, CornerRadius::same(3), vis.faint_bg_color);
    p.rect_stroke(
        r,
        CornerRadius::same(3),
        Stroke::new(1.0, vis.widgets.noninteractive.bg_stroke.color),
        egui::StrokeKind::Inside,
    );
    let gy = r.center().y - gal.size().y / 2.0;
    p.galley(pos2(r.left() + 4.0, gy), gal, vis.weak_text_color());
}

impl Editor {
    /// Fold markers of the visible rows (headers detected lazily, cached
    /// per document version).
    pub(super) fn fold_marks(&mut self, doc: &Document, rows: &[super::VisRow]) -> Vec<FoldMark> {
        let kind = self.lines.kind(doc);
        let v = doc.version();
        if self.over.headers.as_ref().is_none_or(|(hv, _)| *hv != v) {
            self.over.headers = Some((v, HashMap::new()));
        }
        let mut out = Vec::new();
        for r in rows.iter().filter(|r| r.pos.seg == 0 && r.pos.sub == 0) {
            let line = r.pos.line;
            let folded = self.lines.is_folded(line);
            let cache = &mut self.over.headers.as_mut().expect("set above").1;
            if cache.len() > 4096 {
                cache.clear();
            }
            let header = folded
                || *cache
                    .entry(line)
                    .or_insert_with(|| folding::is_header(doc, line, kind));
            if header {
                let hidden = self
                    .lines
                    .folded_in(line..line + 1)
                    .next()
                    .map_or(0, |(h, e)| e - h);
                out.push(FoldMark {
                    line,
                    folded,
                    hidden,
                });
            }
        }
        out
    }

    /// Integrates a finished whole-document fold pass.
    pub fn poll_fold_pass(&mut self, doc: &Document) -> Option<String> {
        let (pass, intent) = self.lines.pass.as_ref()?;
        let res = pass.poll()?;
        let (version, intent) = (pass.version, *intent);
        self.lines.pass = None;
        let Some((all, truncated)) = res else {
            return Some("Cálculo de bloques cancelado".into());
        };
        if version != doc.version() {
            return Some(
                "El documento cambió mientras se calculaban los bloques; vuelve a intentarlo"
                    .into(),
            );
        }
        self.lines.set_all_regions(version, all);
        let mut msg = self.apply_fold_intent(doc, intent);
        if truncated {
            msg += &format!(
                " (solo los primeros {} bloques)",
                crate::format::num(folding::MAX_REGIONS as u64)
            );
        }
        Some(msg)
    }

    fn apply_fold_intent(&mut self, doc: &Document, intent: FoldIntent) -> String {
        let msg = match intent {
            FoldIntent::All => {
                let n = self.lines.fold_regions(None);
                format!("{} bloques plegados", crate::format::num(n as u64))
            }
            FoldIntent::Level(l) => {
                let n = self.lines.fold_regions(Some(l));
                format!(
                    "{} bloques de nivel {l} plegados",
                    crate::format::num(n as u64)
                )
            }
            FoldIntent::Outline => {
                let n = self.lines.all_regions(doc).map_or(0, |a| a.len());
                format!("Esquema: {} bloques", crate::format::num(n as u64))
            }
            FoldIntent::Header(line) => {
                let end = self
                    .lines
                    .all_regions(doc)
                    .and_then(|a| a.iter().find(|r| r.start == line).map(|r| r.end));
                match end {
                    Some(e) => {
                        self.lines.fold(line, e);
                        format!("Plegadas {} líneas", crate::format::num(e - line))
                    }
                    None => NO_BLOCK.into(),
                }
            }
        };
        self.lines.sync(doc);
        self.after_hiding(doc);
        msg
    }

    /// Starts the background pass that finds every region of a big
    /// document, then does `intent`.
    fn start_fold_pass(
        &mut self,
        ctx: &egui::Context,
        doc: &mut Document,
        intent: FoldIntent,
    ) -> String {
        if self.lines.pass.is_some() {
            return "Ya se están calculando los bloques del documento…".into();
        }
        let kind = self.lines.kind(doc);
        let pass = FoldPass::spawn(ctx, doc.snapshot(), kind);
        self.lines.pass = Some((pass, intent));
        "Calculando los bloques del documento en segundo plano…".into()
    }

    /// Starts computing the regions for the outline panel (big documents).
    pub fn compute_outline(&mut self, ctx: &egui::Context, doc: &mut Document) -> String {
        if self.lines.all_regions(doc).is_some() {
            return "El esquema ya está calculado".into();
        }
        self.start_fold_pass(ctx, doc, FoldIntent::Outline)
    }

    /// Progress of the fold pass, if running.
    pub fn fold_pass_progress(&self) -> Option<f32> {
        self.lines.pass.as_ref().map(|(p, _)| p.progress())
    }

    /// Folds or unfolds the region headed by `line`.
    pub fn toggle_fold_at_line(
        &mut self,
        ctx: &egui::Context,
        doc: &mut Document,
        line: u64,
    ) -> String {
        if self.lines.unfold(line) {
            self.lines.sync(doc);
            return "Bloque desplegado".into();
        }
        let kind = self.lines.kind(doc);
        let known = self
            .lines
            .all_regions(doc)
            .map(|a| a.iter().find(|r| r.start == line).map(|r| r.end));
        let end = match known {
            Some(e) => Ok(e),
            None => folding::region_end(doc, line, kind, folding::SYNC_END_SCAN),
        };
        match end {
            Ok(Some(e)) => {
                self.lines.fold(line, e);
                self.lines.sync(doc);
                self.after_hiding(doc);
                format!("Plegadas {} líneas", crate::format::num(e - line))
            }
            Ok(None) => NO_BLOCK.into(),
            Err(()) => self.start_fold_pass(ctx, doc, FoldIntent::Header(line)),
        }
    }

    /// The region header for the caret: its own line, else the innermost
    /// folded or detected header above it containing it.
    fn header_for_caret(&mut self, doc: &Document) -> Option<u64> {
        let line = doc.line_of_offset(self.caret())?;
        let kind = self.lines.kind(doc);
        if self.lines.is_folded(line) || folding::is_header(doc, line, kind) {
            return Some(line);
        }
        if let Some(all) = self.lines.all_regions(doc) {
            return folding::containing(all, line).last().map(|r| r.start);
        }
        // Look up a little for a header whose region contains the line.
        let mut l = line;
        for _ in 0..2000 {
            l = l.checked_sub(1)?;
            if folding::is_header(doc, l, kind) {
                if let Ok(Some(e)) = folding::region_end(doc, l, kind, 1 << 20) {
                    if e >= line {
                        return Some(l);
                    }
                }
            }
        }
        None
    }

    /// "Plegar o desplegar" at the caret.
    pub fn toggle_fold_at_caret(&mut self, ctx: &egui::Context, doc: &mut Document) -> String {
        match self.header_for_caret(doc) {
            Some(h) => {
                let msg = self.toggle_fold_at_line(ctx, doc, h);
                if self.lines.is_folded(h) {
                    if let Some(off) = doc.offset_of_line(h) {
                        self.set_caret(doc, off, false);
                    }
                }
                msg
            }
            None => NO_BLOCK.into(),
        }
    }

    /// Folds every region (`level` None) or those of one nesting level.
    pub fn fold_all(
        &mut self,
        ctx: &egui::Context,
        doc: &mut Document,
        level: Option<u16>,
    ) -> String {
        let intent = level.map_or(FoldIntent::All, FoldIntent::Level);
        if self.lines.ensure_all_sync(doc) {
            self.apply_fold_intent(doc, intent)
        } else {
            self.start_fold_pass(ctx, doc, intent)
        }
    }

    pub fn unfold_all(&mut self, doc: &Document) -> String {
        let n = self.lines.unfold_all();
        self.lines.sync(doc);
        self.reveal = true;
        if n == 0 {
            "No hay bloques plegados".into()
        } else {
            format!("{} bloques desplegados", crate::format::num(n as u64))
        }
    }

    /// Alt+AvPág / Alt+RePág: next / previous region header.
    pub fn goto_fold_node(&mut self, doc: &mut Document, forward: bool) -> String {
        let Some(line) = doc.line_of_offset(self.caret()) else {
            return "La línea aún no está indexada".into();
        };
        let kind = self.lines.kind(doc);
        let target = if let Some(all) = self.lines.all_regions(doc) {
            if forward {
                let i = all.partition_point(|r| r.start <= line);
                all[i..]
                    .iter()
                    .find(|r| self.lines.proj.is_visible(r.start))
                    .map(|r| r.start)
            } else {
                let i = all.partition_point(|r| r.start < line);
                all[..i]
                    .iter()
                    .rev()
                    .find(|r| self.lines.proj.is_visible(r.start))
                    .map(|r| r.start)
            }
        } else {
            let lines = doc.line_count().known;
            let proj = &self.lines.proj;
            let mut l = line;
            let mut found = None;
            for _ in 0..200_000 {
                let next = if forward {
                    proj.next_visible(l + 1).filter(|&x| x < lines)
                } else {
                    l.checked_sub(1).and_then(|x| proj.prev_visible(x))
                };
                let Some(n) = next else { break };
                l = n;
                if folding::is_header(doc, l, kind) {
                    found = Some(l);
                    break;
                }
            }
            found
        };
        match target.and_then(|l| doc.offset_of_line(l).map(|o| (l, o))) {
            Some((l, off)) => {
                self.set_caret(doc, off, false);
                format!("Bloque en la línea {}", crate::format::num(l + 1))
            }
            None => "No hay más bloques".into(),
        }
    }

    /// Byte ranges of the lines on screen (merged when consecutive), for
    /// highlighting only what is visible. Long lines are cut to the
    /// displayed segments.
    pub fn visible_byte_ranges(&self, doc: &Document) -> Vec<std::ops::Range<u64>> {
        let lines = doc.line_count().known;
        let seg = myedit_core::DISPLAY_SEGMENT_BYTES;
        let mut out: Vec<std::ops::Range<u64>> = Vec::new();
        let mut prev: Option<u64> = None;
        let mut line = Some(self.top.line);
        for _ in 0..=self.page_rows + 1 {
            let Some(l) = line.filter(|&l| l < lines) else {
                break;
            };
            let Some(r) = doc.line_range(l) else { break };
            let start = if l == self.top.line {
                (r.start + self.top.seg * seg).min(r.end)
            } else {
                r.start
            };
            let end = r.end.min(start + 4 * seg);
            match out.last_mut() {
                Some(last) if prev == Some(l.wrapping_sub(1)) && end >= last.end => {
                    last.end = end;
                }
                _ => out.push(start..end),
            }
            prev = Some(l);
            line = self.lines.proj.next_visible(l + 1);
        }
        out
    }

    /// Last line of the node headed by region `r`: its closing line for
    /// brackets and markup, its last indented line otherwise.
    fn node_end(&self, r: &folding::FoldRange, lines: u64) -> u64 {
        if self.lines.kind == Some(folding::FoldKind::Indent) {
            r.end
        } else {
            (r.end + 1).min(lines.saturating_sub(1))
        }
    }

    /// "Mover el bloque arriba / abajo" (outline): swaps the block at the
    /// caret with its previous / next sibling, one undo step.
    pub fn move_outline_node(&mut self, doc: &mut Document, up: bool) -> String {
        if self.locked.is_some() || doc.editable_range().is_some() {
            return self
                .locked
                .clone()
                .unwrap_or_else(|| super::NARROW_LOCKED.into());
        }
        if !self.lines.ensure_all_sync(doc) {
            return "Calcula primero el esquema (Ver › Esquema) en este documento grande".into();
        }
        let Some(header) = self.header_for_caret(doc) else {
            return NO_BLOCK.into();
        };
        let lines = doc.line_count().known;
        let all = self.lines.all_regions(doc).unwrap_or_default().to_vec();
        let Some(cur) = all.iter().find(|r| r.start == header).copied() else {
            return NO_BLOCK.into();
        };
        let lvl = cur.level;
        let cur_end = self.node_end(&cur, lines);
        // A sibling: same level, nothing of a lower level in between.
        let parent_between = |a: u64, b: u64| {
            all.iter()
                .any(|r| r.level < lvl && r.start > a && r.start <= b)
        };
        let other = if up {
            all.iter()
                .filter(|r| r.level == lvl && r.start < header && self.node_end(r, lines) < header)
                .max_by_key(|r| r.start)
                .filter(|r| !parent_between(r.start, header))
        } else {
            all.iter()
                .filter(|r| r.level == lvl && r.start > cur_end)
                .min_by_key(|r| r.start)
                .filter(|r| !parent_between(header, r.start))
        }
        .copied();
        let Some(other) = other else {
            return if up {
                "No hay un bloque hermano antes".into()
            } else {
                "No hay un bloque hermano después".into()
            };
        };
        let (a, b) = if up { (other, cur) } else { (cur, other) };
        let (a0, a1, b0, b1) = (
            a.start,
            self.node_end(&a, lines),
            b.start,
            self.node_end(&b, lines),
        );
        let off = |l: u64| doc.offset_of_line(l);
        let len = doc.byte_len();
        let (Some(sa), Some(ea), Some(sb)) = (off(a0), off(a1 + 1), off(b0)) else {
            return "Las líneas aún no están indexadas".into();
        };
        let eb = off(b1 + 1).unwrap_or(len);
        if eb - sa > 64 << 20 {
            return "Los bloques son demasiado grandes para moverlos".into();
        }
        let mut ta = doc.text(sa..ea).into_owned();
        let gap = doc.text(ea..sb).into_owned();
        let mut tb = doc.text(sb..eb).into_owned();
        // The last block of the document may lack a line break.
        if !tb.ends_with(['\n', '\r']) {
            tb.push_str(doc.newline());
            let trimmed = ta.trim_end_matches(['\n', '\r']).len();
            ta.truncate(trimmed);
        }
        let new = format!("{tb}{gap}{ta}");
        for h in (a0..=b1)
            .filter(|&h| self.lines.is_folded(h))
            .collect::<Vec<_>>()
        {
            self.lines.unfold(h);
        }
        if let Err(e) = doc.replace(sa..eb, &new) {
            return super::edit_error_text(e);
        }
        doc.break_undo_coalescing();
        // The moved block's header now.
        let moved_header = if up {
            a0
        } else {
            a0 + (b1 - b0 + 1) + (b0 - a1 - 1)
        };
        self.lines.sync(doc);
        if let Some(o) = doc.offset_of_line(moved_header) {
            self.set_caret(doc, o, false);
        }
        if up {
            "Bloque movido arriba".into()
        } else {
            "Bloque movido abajo".into()
        }
    }

    /// Shows only the lines of the selection (narrowing).
    pub fn narrow_to_selection(&mut self, doc: &mut Document) -> String {
        let sel = self.selection();
        if sel.is_empty() {
            return "Selecciona las líneas que quieres estrechar".into();
        }
        let (Some(a), Some(mut b)) = (doc.line_of_offset(sel.start), doc.line_of_offset(sel.end))
        else {
            return "Las líneas aún no están indexadas".into();
        };
        // A selection ending at the start of a line does not include it.
        if b > a && doc.offset_of_line(b) == Some(sel.end) {
            b -= 1;
        }
        let (Some(s), Some(e)) = (doc.offset_of_line(a), doc.line_range(b).map(|r| r.end)) else {
            return "Las líneas aún no están indexadas".into();
        };
        // The document holds the narrowing (every pane, every edit path).
        doc.set_editable_range(Some(s..e));
        self.lines.sync(doc);
        self.set_caret(doc, sel.start, false);
        format!(
            "Estrechado a las líneas {}–{}; el resto está oculto y bloqueado",
            crate::format::num(a + 1),
            crate::format::num(b + 1)
        )
    }

    pub fn widen(&mut self, doc: &mut Document) -> String {
        if doc.editable_range().is_none() {
            return "No hay zona estrechada".into();
        }
        doc.set_editable_range(None);
        self.lines.sync(doc);
        self.reveal = true;
        "Se vuelve a ver todo el documento".into()
    }

    /// The narrowed byte range, if narrowed: the document's editable range
    /// (shared by every pane of the tab).
    pub fn narrowed_bytes(&self, doc: &Document) -> Option<std::ops::Range<u64>> {
        doc.editable_range()
    }

    /// The narrowed lines, if narrowed, read from the document now (never a
    /// stale copy).
    pub fn narrowed_lines(&self, doc: &Document) -> Option<std::ops::Range<u64>> {
        crate::lineview::narrowed_lines(doc)
    }

    /// The UI's narrowing check, for a friendly message before trying an
    /// edit: `Err` when replacing `r` would touch text outside the narrowed
    /// region (the terminator of the last narrowed line included). The
    /// authority is the document itself
    /// ([`Document::check_editable_range`]): every mutating call refuses
    /// such an edit whatever path it comes from. Callers in `app` go
    /// through `Tab::check_edit_range`, which adds the tab locks.
    pub fn check_narrowed(
        &self,
        doc: &Document,
        r: &std::ops::Range<u64>,
    ) -> Result<(), &'static str> {
        doc.check_editable_range(r)
            .map_err(|_| super::NARROW_LOCKED)
    }

    /// After hiding lines: carets inside hidden lines move to the header.
    pub fn after_hiding(&mut self, doc: &Document) {
        let Some(line) = doc.line_of_offset(self.caret()) else {
            return;
        };
        if !self.lines.proj.is_visible(line) && !self.caret_line_pending(doc) {
            let l = self.lines.proj.nearest_visible(line);
            if let Some(off) = doc.offset_of_line(l) {
                self.set_single(Sel::caret(off));
            }
        }
        self.reveal = true;
    }

    /// Whether the caret's line is hidden only because a running filter has
    /// not decided it yet: the projection shows the lines filtered so far,
    /// so moving the caret or scrolling to it now would use partial results.
    pub(super) fn caret_line_pending(&self, doc: &Document) -> bool {
        let Some(f) = self.lines.filter.as_ref().filter(|f| !f.done) else {
            return false;
        };
        doc.line_of_offset(self.caret())
            .is_some_and(|l| l >= f.visible.len() && !self.lines.proj.is_visible(l))
    }

    /// The caret jumped to a hidden line (find, go to line, undo...):
    /// unfold what hides it, or move it to the nearest visible line when the
    /// filter or the narrowing hides it.
    pub(super) fn show_caret_line(&mut self, doc: &Document) -> Option<String> {
        let line = doc.line_of_offset(self.caret())?;
        if self.lines.proj.is_visible(line) {
            return None;
        }
        if self.lines.reveal(line) {
            self.lines.sync(doc);
        }
        if self.lines.proj.is_visible(line) {
            return None;
        }
        let l = self.lines.proj.nearest_visible(line);
        let off = doc.offset_of_line(l)?;
        self.set_single(Sel::caret(off));
        if self.lines.filter.as_ref().is_some_and(|f| !f.done) {
            return None;
        }
        Some(format!(
            "La línea {} está oculta por el filtro o la zona estrechada",
            crate::format::num(line + 1)
        ))
    }

    /// Scrollbar marks, recomputed when something they show changes.
    pub(super) fn paint_scroll_marks(
        &mut self,
        ui: &Ui,
        doc: &Document,
        cfg: &ViewConfig,
        bar: Rect,
        total: u64,
    ) {
        let marks = self.bar_marks(doc, cfg, bar.height(), total);
        let p = ui.painter_at(bar);
        let h = marks.len().max(1) as f32;
        let step = bar.height() / h;
        for (y, m) in marks.iter().enumerate() {
            let y0 = bar.top() + y as f32 * step;
            let row = |x0: f32, x1: f32, c: Color32| {
                p.rect_filled(
                    Rect::from_min_max(pos2(x0, y0), pos2(x1, y0 + step.max(2.0))),
                    0.0,
                    c,
                )
            };
            if m.change {
                row(bar.left(), bar.left() + 3.0, CHANGE_COLOR);
            }
            if m.bookmark {
                row(bar.left() + 3.0, bar.left() + 8.0, BOOKMARK_COLOR);
            }
            if m.hit {
                row(bar.right() - 5.0, bar.right(), HIT_COLOR);
            }
        }
        // Caret.
        if let Some(line) = doc.line_of_offset(self.caret()) {
            let rows = self.lines.proj.visible_lines(total) as f32;
            let r = self.lines.proj.row_of_line(line) as f32;
            let y = bar.top() + bar.height() * (r / rows.max(1.0));
            p.hline(
                bar.x_range(),
                y.clamp(bar.top(), bar.bottom() - 1.0),
                Stroke::new(2.0, ui.visuals().text_color().gamma_multiply(0.7)),
            );
        }
    }

    fn bar_marks(
        &mut self,
        doc: &Document,
        cfg: &ViewConfig,
        height: f32,
        total: u64,
    ) -> Vec<BarMark> {
        let proj = &self.lines.proj;
        let rows = proj.visible_lines(total);
        let hits = cfg
            .hits
            .filter(|fa| fa.doc_version() == doc.version() && !fa.is_empty());
        let key = BarKey {
            doc: doc.version(),
            proj: proj.version(),
            bookmarks: cfg.bookmarks.map_or(u64::MAX, |b| b.version()),
            changes: self.display.changes.version(),
            hits: hits.map_or((0, 0), |fa| (fa.len(), fa.found())),
            height: height as u32,
            rows,
        };
        if let Some((k, m)) = &self.over.bar {
            if *k == key {
                return m.clone();
            }
        }
        let n = (height as usize / 2).clamp(1, 2000);
        let lines = doc.line_count().known;
        let mut out = vec![BarMark::default(); n];
        let any = cfg.bookmarks.is_some_and(|b| !b.is_empty())
            || (cfg.display.change_marks && !self.display.changes.is_empty())
            || hits.is_some();
        if any {
            for (y, m) in out.iter_mut().enumerate() {
                let r0 = (y as u128 * rows as u128 / n as u128) as u64;
                let r1 = (((y + 1) as u128 * rows as u128 / n as u128) as u64).max(r0 + 1);
                let Some(l0) = proj.line_of_row(r0).filter(|&l| l < lines) else {
                    break;
                };
                let l1 = proj.line_of_row(r1).unwrap_or(lines).min(lines).max(l0 + 1);
                m.bookmark = cfg.bookmarks.is_some_and(|b| b.any_in(l0..l1));
                let o0 = doc.offset_of_line(l0).unwrap_or(0);
                let o1 = doc.offset_of_line(l1).unwrap_or_else(|| doc.byte_len());
                m.change = cfg.display.change_marks && self.display.changes.any_in(o0..o1);
                if let Some(fa) = hits {
                    let i = fa.index_at_or_after(o0);
                    m.hit = fa.hit(i).is_some_and(|h| h.start < o1.max(o0 + 1));
                }
            }
        }
        self.over.bar = Some((key, out.clone()));
        out
    }

    /// First visible row the minimap shows, and how many rows fit.
    fn minimap_window(&self, rect: Rect, vis_total: u64) -> (u64, u64) {
        let n = (rect.height() / MINI_ROW).floor().max(1.0) as u64;
        let top_row = self.lines.proj.row_of_line(self.top.line);
        let page = self.page_rows as u64;
        let start = top_row
            .saturating_sub(n.saturating_sub(page) / 2)
            .min(vis_total.saturating_sub(n));
        (start, n)
    }

    /// Click or drag at `y` in the minimap.
    pub(super) fn minimap_scroll(
        &mut self,
        doc: &Document,
        y: f32,
        rect: Rect,
        total: u64,
        lines: u64,
    ) {
        let vis_total = self.lines.proj.visible_lines(total);
        if doc.byte_len() > MINIMAP_TEXT_LIMIT {
            let f = ((y - rect.top()) / rect.height()).clamp(0.0, 1.0) as f64;
            self.set_top_fraction(doc, f, total, lines);
            return;
        }
        let (start, _) = self.minimap_window(rect, vis_total);
        let row = start + ((y - rect.top()) / MINI_ROW).max(0.0) as u64;
        let row = row.saturating_sub(self.page_rows as u64 / 2);
        if let Some(line) = self.lines.proj.line_of_row(row).filter(|&l| l < lines) {
            self.top = RowPos {
                line,
                seg: 0,
                sub: 0,
            };
            self.top_px = 0.0;
        }
    }

    /// The minimap: a downsampled picture of the text around the view
    /// (density marks only for very big documents).
    pub(super) fn paint_minimap(
        &mut self,
        ui: &Ui,
        doc: &Document,
        cfg: &ViewConfig,
        rect: Rect,
        total: u64,
        lines: u64,
    ) {
        let vis = ui.visuals();
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 0.0, vis.panel_fill);
        p.vline(
            rect.left() + 0.5,
            rect.y_range(),
            Stroke::new(1.0, vis.widgets.noninteractive.bg_stroke.color),
        );
        let proj_total = self.lines.proj.visible_lines(total);
        let view_col = vis.text_color().gamma_multiply(0.12);
        if doc.byte_len() > MINIMAP_TEXT_LIMIT {
            let marks = self.bar_marks(doc, cfg, rect.height(), total);
            let step = rect.height() / marks.len().max(1) as f32;
            let w = rect.width();
            for (i, m) in marks.iter().enumerate() {
                let y0 = rect.top() + i as f32 * step;
                let mut x = rect.left() + 4.0;
                for (on, c) in [
                    (m.hit, HIT_COLOR),
                    (m.bookmark, BOOKMARK_COLOR),
                    (m.change, CHANGE_COLOR),
                ] {
                    if on {
                        p.rect_filled(
                            Rect::from_min_size(pos2(x, y0), vec2(w / 3.0 - 6.0, step.max(2.0))),
                            1.0,
                            c,
                        );
                    }
                    x += w / 3.0;
                }
            }
            let rows = proj_total as f32;
            let r = self.lines.proj.row_of_line(self.top.line) as f32;
            let y0 = rect.top() + rect.height() * r / rows.max(1.0);
            let hh = (rect.height() * self.page_rows as f32 / rows.max(1.0)).max(4.0);
            p.rect_filled(
                Rect::from_min_size(pos2(rect.left(), y0), vec2(rect.width(), hh)),
                0.0,
                view_col,
            );
            p.text(
                pos2(rect.center().x, rect.bottom() - 4.0),
                Align2::CENTER_BOTTOM,
                "densidad",
                FontId::proportional(10.0),
                vis.weak_text_color(),
            );
            return;
        }
        let (start, n) = self.minimap_window(rect, proj_total);
        let cw = (rect.width() - 6.0) / MINI_COLS;
        let ink = vis.text_color().gamma_multiply(0.45);
        let top_row = self.lines.proj.row_of_line(self.top.line);
        for k in 0..n {
            let row = start + k;
            let Some(line) = self.lines.proj.line_of_row(row).filter(|&l| l < lines) else {
                break;
            };
            let y = rect.top() + k as f32 * MINI_ROW;
            if cfg.bookmarks.is_some_and(|b| b.contains(line)) {
                p.rect_filled(
                    Rect::from_min_size(pos2(rect.left() + 1.0, y), vec2(3.0, MINI_ROW)),
                    0.0,
                    BOOKMARK_COLOR,
                );
            }
            let Some(t) = doc.line_slice(line, 0, MINI_COLS as u64 * 2) else {
                continue;
            };
            let mut col = 0f32;
            let mut run: Option<f32> = None;
            for ch in t.chars().chain(std::iter::once(' ')) {
                let blank = ch == ' ' || ch == '\t';
                match (blank, run) {
                    (false, None) => run = Some(col),
                    (true, Some(s)) => {
                        p.rect_filled(
                            Rect::from_min_max(
                                pos2(rect.left() + 5.0 + s * cw, y),
                                pos2(rect.left() + 5.0 + col * cw, y + MINI_ROW * 0.7),
                            ),
                            0.0,
                            ink,
                        );
                        run = None;
                    }
                    _ => {}
                }
                col += if ch == '\t' { 4.0 - col % 4.0 } else { 1.0 };
                if col > MINI_COLS {
                    break;
                }
            }
        }
        let vy = rect.top() + top_row.saturating_sub(start) as f32 * MINI_ROW;
        p.rect_filled(
            Rect::from_min_size(
                pos2(rect.left(), vy),
                vec2(rect.width(), self.page_rows as f32 * MINI_ROW),
            ),
            0.0,
            view_col,
        );
    }
}

const NO_BLOCK: &str = "No hay ningún bloque que plegar en esta línea";
