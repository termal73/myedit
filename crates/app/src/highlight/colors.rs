//! Highlight colours for light and dark backgrounds. The three themes of the
//! app (system, light, dark) resolve to one of these through egui's
//! `Visuals::dark_mode`.

use eframe::egui::Color32;

use super::Kind;

const fn rgb(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// Column colours (CSV/TSV) on a dark background.
const COLUMNS_DARK: [Color32; 8] = [
    rgb(0xE6E6E6),
    rgb(0x7FB4FF),
    rgb(0xF2B866),
    rgb(0x8BD49C),
    rgb(0xE08FD8),
    rgb(0x6FD3D3),
    rgb(0xF28B82),
    rgb(0xC6C68A),
];

/// Column colours on a light background.
const COLUMNS_LIGHT: [Color32; 8] = [
    rgb(0x202020),
    rgb(0x1452B8),
    rgb(0xA35200),
    rgb(0x1E7B34),
    rgb(0x9C2A8E),
    rgb(0x00727A),
    rgb(0xB3261E),
    rgb(0x6B6B00),
];

/// Colour of `kind` on a dark (`dark = true`) or light background.
pub fn color(kind: Kind, dark: bool) -> Color32 {
    if dark {
        match kind {
            Kind::Keyword => rgb(0xC792EA),
            Kind::Type => rgb(0x4EC9B0),
            Kind::Constant => rgb(0x79B8FF),
            Kind::Number => rgb(0xB5CEA8),
            Kind::String => rgb(0xE5A673),
            Kind::Escape => rgb(0xE8C46A),
            Kind::Comment => rgb(0x7CA668),
            Kind::Preproc => rgb(0xD0A060),
            Kind::Function => rgb(0xDCDCAA),
            Kind::Variable => rgb(0x9CDCFE),
            Kind::Tag => rgb(0x6CA8E8),
            Kind::Attr => rgb(0x9CDCFE),
            Kind::Key => rgb(0x8FC8F0),
            Kind::Section => rgb(0xC792EA),
            Kind::Heading => rgb(0x6CB2FF),
            Kind::Emphasis => rgb(0xD7A6E8),
            Kind::Strong => rgb(0xF0C674),
            Kind::Code => rgb(0xE5A673),
            Kind::Link => rgb(0x4FC1FF),
            Kind::LogError => rgb(0xFF6B6B),
            Kind::LogWarn => rgb(0xF0C05A),
            Kind::LogInfo => rgb(0x6CB6FF),
            Kind::LogDebug => rgb(0x8A8A8A),
            Kind::Date => rgb(0x56C2C6),
            Kind::Column(i) => COLUMNS_DARK[i as usize % COLUMNS_DARK.len()],
        }
    } else {
        match kind {
            Kind::Keyword => rgb(0x8E00B8),
            Kind::Type => rgb(0x1F7A8C),
            Kind::Constant => rgb(0x0451A5),
            Kind::Number => rgb(0x0A7D50),
            Kind::String => rgb(0xA8361A),
            Kind::Escape => rgb(0xB35C00),
            Kind::Comment => rgb(0x3C7A2E),
            Kind::Preproc => rgb(0x8A5A00),
            Kind::Function => rgb(0x6A4B00),
            Kind::Variable => rgb(0x0B3D91),
            Kind::Tag => rgb(0x8A1C1C),
            Kind::Attr => rgb(0x1A5FB4),
            Kind::Key => rgb(0x0B4F9E),
            Kind::Section => rgb(0x8E00B8),
            Kind::Heading => rgb(0x0B3FA8),
            Kind::Emphasis => rgb(0x7A3E9D),
            Kind::Strong => rgb(0x9A3E00),
            Kind::Code => rgb(0xA8361A),
            Kind::Link => rgb(0x0060C0),
            Kind::LogError => rgb(0xC81E1E),
            Kind::LogWarn => rgb(0x9A6200),
            Kind::LogInfo => rgb(0x0057AE),
            Kind::LogDebug => rgb(0x767676),
            Kind::Date => rgb(0x00787F),
            Kind::Column(i) => COLUMNS_LIGHT[i as usize % COLUMNS_LIGHT.len()],
        }
    }
}

/// WCAG relative luminance contrast ratio between two colours.
#[cfg(test)]
pub fn contrast(a: Color32, b: Color32) -> f32 {
    fn lum(c: Color32) -> f32 {
        let ch = |v: u8| {
            let v = v as f32 / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.0722 * ch(c.b())
    }
    let (x, y) = (lum(a), lum(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}
