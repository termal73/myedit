//! The My Edit icon, drawn procedurally: a blue rounded square with a white
//! sheet of paper (folded corner), a few lines of "text" and an orange caret.
//!
//! Shared by `build.rs` (which writes the multi-size `.ico` embedded in the
//! executable) and the app (window icon), so there is no binary asset.

/// Renders the icon at `size`×`size` pixels as straight (non-premultiplied)
/// RGBA, with 4×4 supersampling for anti-aliasing.
pub fn render(size: u32) -> Vec<u8> {
    const SS: u32 = 4;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    let s = size as f32;
    for py in 0..size {
        for px in 0..size {
            let mut acc = [0.0f32; 4];
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) / s;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) / s;
                    let [r, g, b, a] = sample(x, y);
                    acc[0] += r * a;
                    acc[1] += g * a;
                    acc[2] += b * a;
                    acc[3] += a;
                }
            }
            let n = (SS * SS) as f32;
            let a = acc[3] / n;
            let (r, g, b) = if acc[3] > 0.0 {
                (acc[0] / acc[3], acc[1] / acc[3], acc[2] / acc[3])
            } else {
                (0.0, 0.0, 0.0)
            };
            out.extend_from_slice(&[to_u8(r), to_u8(g), to_u8(b), to_u8(a)]);
        }
    }
    out
}

fn to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn in_rounded_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> bool {
    if x < x0 || x > x1 || y < y0 || y > y1 {
        return false;
    }
    let cx = x.clamp(x0 + r, x1 - r);
    let cy = y.clamp(y0 + r, y1 - r);
    let (dx, dy) = (x - cx, y - cy);
    dx * dx + dy * dy <= r * r
}

/// Colour of the icon at normalised coordinates (0..1), RGBA in 0..1.
fn sample(x: f32, y: f32) -> [f32; 4] {
    // Background: rounded square with a diagonal blue gradient.
    if !in_rounded_rect(x, y, 0.03, 0.03, 0.97, 0.97, 0.2) {
        return [0.0; 4];
    }
    let t = ((x + y) * 0.5).clamp(0.0, 1.0);
    let bg = [
        0.16 + (0.09 - 0.16) * t,
        0.47 + (0.24 - 0.47) * t,
        0.86 + (0.62 - 0.86) * t,
        1.0,
    ];

    // Sheet of paper with the top-right corner folded.
    let (px0, py0, px1, py1, fold) = (0.24, 0.14, 0.76, 0.86, 0.17);
    let on_page = in_rounded_rect(x, y, px0, py0, px1, py1, 0.04)
        && !(x - (px1 - fold) > y - py0 && x > px1 - fold);
    let on_fold =
        x > px1 - fold && y < py0 + fold && x - (px1 - fold) <= y - py0 && x <= px1 && y >= py0;
    if on_fold {
        return [0.80, 0.86, 0.95, 1.0];
    }
    if !on_page {
        // Soft shadow to the bottom-right of the page.
        if in_rounded_rect(x, y, px0 + 0.03, py0 + 0.03, px1 + 0.03, py1 + 0.03, 0.05) {
            return [bg[0] * 0.7, bg[1] * 0.7, bg[2] * 0.75, 1.0];
        }
        return bg;
    }
    // Text lines on the page.
    let lines = [(0.36, 0.50), (0.46, 0.62), (0.56, 0.56), (0.66, 0.44)];
    for (i, (ly, len)) in lines.iter().enumerate() {
        if (y - ly).abs() < 0.028
            && x > 0.32
            && x < 0.32 + len - 0.12 + if i == 1 { 0.06 } else { 0.0 }
        {
            return [0.36, 0.45, 0.60, 1.0];
        }
    }
    // Orange caret after the last line.
    if x > 0.57 && x < 0.62 && y > 0.58 && y < 0.76 {
        return [0.98, 0.55, 0.12, 1.0];
    }
    [0.98, 0.99, 1.0, 1.0]
}
