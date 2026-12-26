//! Vertical position in the document as display rows, and the mapping between
//! that position and a scrollbar fraction. Line numbers are `u64` and the
//! mapping goes through `f64`, so documents with billions of lines scroll
//! precisely (only the final pixel coordinate is `f32`).

use myedit_core::Document;

use crate::projection::Projection;

use crate::text::{seg_count_for_len, seg_of_offset, SegLayout};

/// A display row: segment `seg` of `line`, wrapped row `sub` of the segment.
/// Ordered by document position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct RowPos {
    pub line: u64,
    pub seg: u64,
    pub sub: u32,
}

/// Number of display segments of `line` (1 if unknown).
pub fn seg_count(doc: &Document, line: u64) -> u64 {
    doc.line_len(line).map_or(1, seg_count_for_len)
}

/// Number of wrapped rows of a segment (1 without wrapping).
fn rows_in(doc: &Document, line: u64, seg: u64, wrap: Option<u32>) -> u32 {
    match wrap {
        None => 1,
        Some(_) => SegLayout::build(doc, line, seg, wrap).map_or(1, |l| l.row_count()),
    }
}

/// Row after `p`, or `None` at the end of the known lines. Hidden lines
/// (folds, filters) are skipped.
pub fn next_row(
    doc: &Document,
    proj: &Projection,
    p: RowPos,
    lines: u64,
    wrap: Option<u32>,
) -> Option<RowPos> {
    if p.sub + 1 < rows_in(doc, p.line, p.seg, wrap) {
        return Some(RowPos {
            sub: p.sub + 1,
            ..p
        });
    }
    if p.seg + 1 < seg_count(doc, p.line) {
        return Some(RowPos {
            line: p.line,
            seg: p.seg + 1,
            sub: 0,
        });
    }
    let line = proj.next_visible(p.line + 1).filter(|&l| l < lines)?;
    Some(RowPos {
        line,
        seg: 0,
        sub: 0,
    })
}

/// Row before `p`, or `None` at the top. Hidden lines are skipped.
pub fn prev_row(doc: &Document, proj: &Projection, p: RowPos, wrap: Option<u32>) -> Option<RowPos> {
    if p.sub > 0 {
        return Some(RowPos {
            sub: p.sub - 1,
            ..p
        });
    }
    let (line, seg) = if p.seg > 0 {
        (p.line, p.seg - 1)
    } else if p.line > 0 {
        let l = proj.prev_visible(p.line - 1)?;
        (l, seg_count(doc, l) - 1)
    } else {
        return None;
    };
    Some(RowPos {
        line,
        seg,
        sub: rows_in(doc, line, seg, wrap) - 1,
    })
}

/// Moves `n` rows forward (positive) or backward, stopping at the ends.
pub fn step_rows(
    doc: &Document,
    proj: &Projection,
    mut p: RowPos,
    n: i64,
    lines: u64,
    wrap: Option<u32>,
) -> RowPos {
    if n >= 0 {
        for _ in 0..n {
            match next_row(doc, proj, p, lines, wrap) {
                Some(q) => p = q,
                None => break,
            }
        }
    } else {
        for _ in 0..n.unsigned_abs() {
            match prev_row(doc, proj, p, wrap) {
                Some(q) => p = q,
                None => break,
            }
        }
    }
    p
}

/// Display row containing byte `off`, if its line is already indexed. An
/// offset on a hidden line maps to the first row of the nearest visible
/// line.
pub fn row_of_offset(
    doc: &Document,
    proj: &Projection,
    off: u64,
    wrap: Option<u32>,
) -> Option<RowPos> {
    let line = doc.line_of_offset(off)?;
    if !proj.is_visible(line) {
        return Some(RowPos {
            line: proj.nearest_visible(line),
            seg: 0,
            sub: 0,
        });
    }
    let r = doc.line_range(line)?;
    let seg = seg_of_offset(doc, &r, off.clamp(r.start, r.end));
    let sub = match wrap {
        None => 0,
        Some(_) => SegLayout::build(doc, line, seg, wrap).map_or(0, |l| l.row_of_offset(off)),
    };
    Some(RowPos { line, seg, sub })
}

/// Keeps `p` inside the document (after edits shrank it) and on a
/// visible line.
pub fn clamp_row(
    doc: &Document,
    proj: &Projection,
    p: RowPos,
    lines: u64,
    wrap: Option<u32>,
) -> RowPos {
    let mut line = p.line.min(lines.saturating_sub(1));
    if !proj.is_visible(line) {
        line = proj
            .prev_visible(line)
            .or_else(|| proj.next_visible(line))
            .unwrap_or(line)
            .min(lines.saturating_sub(1));
    }
    let seg = if line == p.line {
        p.seg.min(seg_count(doc, line) - 1)
    } else {
        0
    };
    let sub = if line == p.line && seg == p.seg {
        p.sub.min(rows_in(doc, line, seg, wrap) - 1)
    } else {
        0
    };
    RowPos { line, seg, sub }
}

/// Scroll fraction (0..=1) of a top position. `segs` is the number of display
/// segments of `line`, so a single multi-GB line still scrolls smoothly.
pub fn to_fraction(line: u64, seg: u64, segs: u64, total_lines: u64) -> f64 {
    let within = if segs > 1 {
        seg as f64 / segs as f64
    } else {
        0.0
    };
    let denom = if total_lines > 1 {
        (total_lines - 1) as f64
    } else {
        1.0
    };
    ((line as f64 + within) / denom).clamp(0.0, 1.0)
}

/// Line for a scroll fraction (inverse of [`to_fraction`] for whole lines)
/// plus the fractional position inside that line.
pub fn from_fraction(f: f64, total_lines: u64) -> (u64, f64) {
    let f = f.clamp(0.0, 1.0);
    if total_lines <= 1 {
        return (0, f);
    }
    let p = f * (total_lines - 1) as f64;
    // Absorb the rounding error of the f64 round trip.
    let eps = 1e-6_f64.max(p * 1e-13);
    let line = ((p + eps).floor() as u64).min(total_lines - 1);
    (line, (p - line as f64).max(0.0))
}

/// Segment for the fractional position inside a line with `segs` segments.
pub fn seg_from_within(within: f64, segs: u64) -> u64 {
    ((within * segs as f64 + 1e-9).floor() as u64).min(segs.saturating_sub(1))
}

/// Scrollbar thumb `(offset from track start, length)` in pixels.
pub fn thumb(track: f32, fraction: f64, visible_rows: f64, total_rows: f64) -> (f32, f32) {
    let ratio = if total_rows > 0.0 {
        (visible_rows / total_rows).min(1.0)
    } else {
        1.0
    };
    let len = ((track as f64) * ratio).max(24.0).min(track as f64) as f32;
    let off = ((track - len) as f64 * fraction.clamp(0.0, 1.0)) as f32;
    (off, len)
}

/// Fraction for a thumb dragged so that its start is `thumb_start` pixels
/// from the track start.
pub fn fraction_for_thumb(track: f32, len: f32, thumb_start: f32) -> f64 {
    let room = (track - len) as f64;
    if room <= 0.0 {
        0.0
    } else {
        (thumb_start as f64 / room).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::LineSet;

    #[test]
    fn rows_skip_hidden_lines() {
        let doc = Document::from_text("0\n1\n2\n3\n4\n5");
        let lines = doc.line_count().known;
        let mut set = LineSet::new(lines, true);
        set.set_range(1..4, false);
        let p = Projection::from_visible(set, true);
        let r0 = RowPos::default();
        let r1 = next_row(&doc, &p, r0, lines, None).unwrap();
        assert_eq!(r1.line, 4);
        assert_eq!(prev_row(&doc, &p, r1, None).unwrap().line, 0);
        assert_eq!(step_rows(&doc, &p, r0, 2, lines, None).line, 5);
        assert_eq!(row_of_offset(&doc, &p, 4, None).unwrap().line, 0);
        let c = clamp_row(
            &doc,
            &p,
            RowPos {
                line: 2,
                seg: 0,
                sub: 0,
            },
            lines,
            None,
        );
        assert_eq!(c.line, 0);
    }

    #[test]
    fn fraction_round_trip_for_billions_of_lines() {
        let total = 5_000_000_000u64; // > 2^32
        for line in [
            0,
            1,
            2,
            1 << 31,
            (1 << 31) + 1,
            3_000_000_001,
            total - 2,
            total - 1,
        ] {
            let f = to_fraction(line, 0, 1, total);
            assert_eq!(from_fraction(f, total).0, line, "line {line}");
        }
        assert_eq!(from_fraction(1.0, total).0, total - 1);
        assert_eq!(from_fraction(-1.0, total).0, 0);
        assert_eq!(from_fraction(0.5, 1), (0, 0.5));
    }

    #[test]
    fn fraction_inside_a_huge_line() {
        // A single 2 GB line has 65 536 segments.
        let segs = 65_536;
        let f = to_fraction(0, 32_768, segs, 1);
        assert!((f - 0.5).abs() < 1e-12);
        let (line, within) = from_fraction(f, 1);
        assert_eq!(line, 0);
        assert_eq!(seg_from_within(within, segs), 32_768);
        assert_eq!(seg_from_within(1.0, segs), segs - 1);
    }

    #[test]
    fn thumb_geometry() {
        let (off, len) = thumb(500.0, 0.0, 40.0, 4e9);
        assert_eq!((off, len), (0.0, 24.0));
        let (off, len) = thumb(500.0, 1.0, 40.0, 4e9);
        assert_eq!(off + len, 500.0);
        let (_, len) = thumb(500.0, 0.0, 40.0, 10.0);
        assert_eq!(len, 500.0);
        assert_eq!(fraction_for_thumb(500.0, 24.0, 238.0), 0.5);
        assert_eq!(fraction_for_thumb(500.0, 500.0, 10.0), 0.0);
        assert_eq!(fraction_for_thumb(500.0, 24.0, 9999.0), 1.0);
    }

    #[test]
    fn row_stepping_with_wrap_and_segments() {
        let doc = Document::from_text("aaaa bbbb cccc\nx\n");
        let id = Projection::identity();
        let lines = doc.line_count().known;
        assert_eq!(lines, 3);
        let wrap = Some(5);
        let p = RowPos::default();
        let p1 = next_row(&doc, &id, p, lines, wrap).unwrap();
        assert_eq!(
            p1,
            RowPos {
                line: 0,
                seg: 0,
                sub: 1
            }
        );
        let p3 = step_rows(&doc, &id, p, 3, lines, wrap);
        assert_eq!(
            p3,
            RowPos {
                line: 1,
                seg: 0,
                sub: 0
            }
        );
        assert_eq!(
            step_rows(&doc, &id, p3, 100, lines, wrap),
            RowPos {
                line: 2,
                seg: 0,
                sub: 0
            }
        );
        assert_eq!(
            prev_row(&doc, &id, p3, wrap),
            Some(RowPos {
                line: 0,
                seg: 0,
                sub: 2
            })
        );
        assert_eq!(step_rows(&doc, &id, p3, -100, lines, wrap), p);
        assert_eq!(
            row_of_offset(&doc, &id, 11, wrap),
            Some(RowPos {
                line: 0,
                seg: 0,
                sub: 2
            })
        );
        assert_eq!(
            row_of_offset(&doc, &id, 15, None),
            Some(RowPos {
                line: 1,
                seg: 0,
                sub: 0
            })
        );
        assert_eq!(
            clamp_row(
                &doc,
                &id,
                RowPos {
                    line: 9,
                    seg: 3,
                    sub: 2
                },
                lines,
                wrap
            ),
            RowPos {
                line: 2,
                seg: 0,
                sub: 0
            }
        );
    }

    #[test]
    fn rows_of_a_line_longer_than_a_segment() {
        let n = myedit_core::DISPLAY_SEGMENT_BYTES as usize;
        let doc = Document::from_text(&format!("{}\nz", "q".repeat(n * 2 + 10)));
        let id = Projection::identity();
        let lines = doc.line_count().known;
        assert_eq!(seg_count(&doc, 0), 3);
        let p = step_rows(&doc, &id, RowPos::default(), 3, lines, None);
        assert_eq!(
            p,
            RowPos {
                line: 1,
                seg: 0,
                sub: 0
            }
        );
        assert_eq!(
            prev_row(&doc, &id, p, None),
            Some(RowPos {
                line: 0,
                seg: 2,
                sub: 0
            })
        );
        assert_eq!(
            row_of_offset(&doc, &id, n as u64 + 3, None),
            Some(RowPos {
                line: 0,
                seg: 1,
                sub: 0
            })
        );
    }
}
