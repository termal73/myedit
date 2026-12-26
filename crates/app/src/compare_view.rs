//! What an editor pane needs to show one side of a comparison: the aligned
//! rows (filler rows facing insertions and deletions, from
//! [`myedit_diff::RowMap`]), the kind of every line, the changed
//! characters of the visible lines and the scroll position shared with the
//! other side. The documents are never modified for any of this: fillers
//! are gaps the editor leaves between its rows.

use std::ops::Range;
use std::sync::Arc;

use eframe::egui::Color32;
use myedit_diff::{Diff, RowMap, Side};

/// Per-frame compare state of one pane (see `ViewConfig::compare`).
pub struct CompareView {
    pub side: Side,
    pub map: Arc<RowMap>,
    pub diff: Arc<Diff>,
    /// Row to put at the top this frame (synchronised scrolling).
    pub top_row: Option<u64>,
    /// Horizontal scroll to take this frame.
    pub scroll_x: Option<f32>,
    /// Changed characters of the lines around the visible rows (sorted
    /// byte ranges of this side's document).
    pub chars: Vec<Range<u64>>,
    /// The block the last navigation landed on (outlined).
    pub current: Option<usize>,
    /// With word wrap: aligned rows the other side showed taller than one
    /// screen row last frame (sorted; see `Editor::compare_heights`).
    pub other_heights: Vec<(u64, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    /// In a block with lines on both sides.
    Changed,
    /// Only on this side (inserted on the right, deleted on the left).
    Only,
}

/// Colours of the compare view.
#[derive(Clone, Copy)]
pub struct CompareColors {
    pub changed: Color32,
    pub added: Color32,
    pub deleted: Color32,
    pub filler: Color32,
    pub hatch: Color32,
    pub chars: Color32,
    pub current: Color32,
}

impl CompareColors {
    pub fn new(dark: bool) -> CompareColors {
        if dark {
            CompareColors {
                changed: Color32::from_rgba_unmultiplied(200, 160, 40, 46),
                added: Color32::from_rgba_unmultiplied(60, 190, 90, 46),
                deleted: Color32::from_rgba_unmultiplied(230, 80, 80, 46),
                filler: Color32::from_rgb(38, 38, 43),
                hatch: Color32::from_rgb(58, 58, 66),
                chars: Color32::from_rgba_unmultiplied(240, 150, 40, 110),
                current: Color32::from_rgb(120, 160, 255),
            }
        } else {
            CompareColors {
                changed: Color32::from_rgba_unmultiplied(250, 205, 60, 70),
                added: Color32::from_rgba_unmultiplied(60, 190, 90, 60),
                deleted: Color32::from_rgba_unmultiplied(230, 70, 70, 55),
                filler: Color32::from_rgb(236, 236, 240),
                hatch: Color32::from_rgb(214, 214, 222),
                chars: Color32::from_rgba_unmultiplied(245, 140, 20, 120),
                current: Color32::from_rgb(40, 90, 220),
            }
        }
    }
}

impl CompareView {
    pub fn line_kind(&self, line: u64) -> Option<(LineKind, usize)> {
        let k = self.diff.hunk_at(self.side, line)?;
        let h = &self.diff.hunks()[k];
        let other = h.side(self.side.other());
        Some((
            if other.is_empty() {
                LineKind::Only
            } else {
                LineKind::Changed
            },
            k,
        ))
    }

    /// Background of `line`, if it is changed.
    pub fn line_color(&self, line: u64, c: &CompareColors) -> Option<Color32> {
        self.line_kind(line).map(|(k, _)| match (k, self.side) {
            (LineKind::Changed, _) => c.changed,
            (LineKind::Only, Side::Left) => c.deleted,
            (LineKind::Only, Side::Right) => c.added,
        })
    }

    /// Overview mark colour of block `k` (scrollbar).
    pub fn hunk_color(&self, k: usize, c: &CompareColors) -> Color32 {
        let h = &self.diff.hunks()[k];
        let col = if h.left.is_empty() {
            c.added
        } else if h.right.is_empty() {
            c.deleted
        } else {
            c.changed
        };
        col.to_opaque()
    }
}
