//! Per-element colours of the text view, customisable for the light and
//! the dark theme ("Colores del tema…"). Stored in `settings.json` under
//! `display.colors` as `"dark.keyword": "#C792EA"` (or `#RRGGBBAA`); a
//! missing entry uses the built-in colour.

use std::collections::BTreeMap;

use eframe::egui::{Color32, Visuals};

use crate::highlight::{colors, Kind};

/// An element whose colour can be changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Elem {
    Background,
    Text,
    CurrentLine,
    LineNumbers,
    Selection,
    ColumnGuide,
    IndentGuide,
    WordHighlight,
    Bracket,
    ChangedUnsaved,
    ChangedSaved,
    Syntax(Kind),
}

/// Every element: settings key and Spanish name, in dialog order.
pub const ELEMENTS: &[(&str, &str, Elem)] = &[
    ("background", "Fondo", Elem::Background),
    ("text", "Texto", Elem::Text),
    ("current_line", "Línea actual", Elem::CurrentLine),
    ("line_numbers", "Números de línea", Elem::LineNumbers),
    ("selection", "Selección", Elem::Selection),
    ("column_guide", "Guías de columna", Elem::ColumnGuide),
    ("indent_guide", "Guías de sangría", Elem::IndentGuide),
    ("word", "Palabra bajo el cursor", Elem::WordHighlight),
    ("bracket", "Paréntesis y etiquetas parejos", Elem::Bracket),
    (
        "changed_unsaved",
        "Líneas cambiadas sin guardar",
        Elem::ChangedUnsaved,
    ),
    (
        "changed_saved",
        "Líneas cambiadas y guardadas",
        Elem::ChangedSaved,
    ),
    ("keyword", "Palabras clave", Elem::Syntax(Kind::Keyword)),
    ("type", "Tipos", Elem::Syntax(Kind::Type)),
    ("constant", "Constantes", Elem::Syntax(Kind::Constant)),
    ("number", "Números", Elem::Syntax(Kind::Number)),
    ("string", "Cadenas", Elem::Syntax(Kind::String)),
    ("escape", "Secuencias de escape", Elem::Syntax(Kind::Escape)),
    ("comment", "Comentarios", Elem::Syntax(Kind::Comment)),
    (
        "preproc",
        "Preprocesador y atributos",
        Elem::Syntax(Kind::Preproc),
    ),
    ("function", "Funciones", Elem::Syntax(Kind::Function)),
    ("variable", "Variables", Elem::Syntax(Kind::Variable)),
    ("tag", "Etiquetas (XML/HTML)", Elem::Syntax(Kind::Tag)),
    ("attr", "Atributos (XML/HTML)", Elem::Syntax(Kind::Attr)),
    ("key", "Claves (JSON, YAML, INI)", Elem::Syntax(Kind::Key)),
    ("section", "Secciones", Elem::Syntax(Kind::Section)),
    ("heading", "Títulos (Markdown)", Elem::Syntax(Kind::Heading)),
    ("emphasis", "Énfasis", Elem::Syntax(Kind::Emphasis)),
    ("strong", "Negrita", Elem::Syntax(Kind::Strong)),
    ("code", "Código en línea", Elem::Syntax(Kind::Code)),
    ("link", "Enlaces", Elem::Syntax(Kind::Link)),
    ("log_error", "Registro: error", Elem::Syntax(Kind::LogError)),
    ("log_warn", "Registro: aviso", Elem::Syntax(Kind::LogWarn)),
    (
        "log_info",
        "Registro: información",
        Elem::Syntax(Kind::LogInfo),
    ),
    (
        "log_debug",
        "Registro: depuración",
        Elem::Syntax(Kind::LogDebug),
    ),
    ("date", "Fechas y horas", Elem::Syntax(Kind::Date)),
    ("column1", "Columna 1 (CSV)", Elem::Syntax(Kind::Column(0))),
    ("column2", "Columna 2 (CSV)", Elem::Syntax(Kind::Column(1))),
    ("column3", "Columna 3 (CSV)", Elem::Syntax(Kind::Column(2))),
    ("column4", "Columna 4 (CSV)", Elem::Syntax(Kind::Column(3))),
    ("column5", "Columna 5 (CSV)", Elem::Syntax(Kind::Column(4))),
    ("column6", "Columna 6 (CSV)", Elem::Syntax(Kind::Column(5))),
    ("column7", "Columna 7 (CSV)", Elem::Syntax(Kind::Column(6))),
    ("column8", "Columna 8 (CSV)", Elem::Syntax(Kind::Column(7))),
];

/// First syntax entry of [`ELEMENTS`].
const SYNTAX0: usize = 11;

fn index(e: Elem) -> usize {
    match e {
        Elem::Syntax(k) => {
            SYNTAX0
                + match k {
                    Kind::Keyword => 0,
                    Kind::Type => 1,
                    Kind::Constant => 2,
                    Kind::Number => 3,
                    Kind::String => 4,
                    Kind::Escape => 5,
                    Kind::Comment => 6,
                    Kind::Preproc => 7,
                    Kind::Function => 8,
                    Kind::Variable => 9,
                    Kind::Tag => 10,
                    Kind::Attr => 11,
                    Kind::Key => 12,
                    Kind::Section => 13,
                    Kind::Heading => 14,
                    Kind::Emphasis => 15,
                    Kind::Strong => 16,
                    Kind::Code => 17,
                    Kind::Link => 18,
                    Kind::LogError => 19,
                    Kind::LogWarn => 20,
                    Kind::LogInfo => 21,
                    Kind::LogDebug => 22,
                    Kind::Date => 23,
                    Kind::Column(i) => 24 + (i as usize % 8),
                }
        }
        _ => ELEMENTS.iter().position(|x| x.2 == e).unwrap_or(0),
    }
}

/// Settings key of element `i` for a theme.
pub fn key(i: usize, dark: bool) -> String {
    format!("{}.{}", if dark { "dark" } else { "light" }, ELEMENTS[i].0)
}

/// `#RRGGBB` / `#RRGGBBAA`.
pub fn parse_hex(s: &str) -> Option<Color32> {
    let h = s.trim().strip_prefix('#')?;
    let n = |i: usize| u8::from_str_radix(h.get(i..i + 2)?, 16).ok();
    match h.len() {
        6 => Some(Color32::from_rgb(n(0)?, n(2)?, n(4)?)),
        8 => Some(Color32::from_rgba_unmultiplied(n(0)?, n(2)?, n(4)?, n(6)?)),
        _ => None,
    }
}

pub fn to_hex(c: Color32) -> String {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    if a == 255 {
        format!("#{r:02X}{g:02X}{b:02X}")
    } else {
        format!("#{r:02X}{g:02X}{b:02X}{a:02X}")
    }
}

/// Built-in colour of an element for the given visuals.
pub fn default_color(e: Elem, v: &Visuals) -> Color32 {
    let dark = v.dark_mode;
    let a = |r, g, b, a| Color32::from_rgba_unmultiplied(r, g, b, a);
    match e {
        Elem::Background => v.extreme_bg_color,
        Elem::Text => v.text_color(),
        Elem::CurrentLine => {
            if dark {
                Color32::from_white_alpha(10)
            } else {
                Color32::from_black_alpha(12)
            }
        }
        Elem::LineNumbers => v.weak_text_color(),
        Elem::Selection => v.selection.bg_fill,
        Elem::ColumnGuide => {
            if dark {
                a(255, 255, 255, 34)
            } else {
                a(0, 0, 0, 40)
            }
        }
        Elem::IndentGuide => {
            if dark {
                a(255, 255, 255, 22)
            } else {
                a(0, 0, 0, 24)
            }
        }
        Elem::WordHighlight => {
            if dark {
                a(120, 170, 255, 45)
            } else {
                a(40, 110, 230, 40)
            }
        }
        Elem::Bracket => {
            if dark {
                a(120, 170, 255, 40)
            } else {
                a(40, 110, 230, 35)
            }
        }
        Elem::ChangedUnsaved => Color32::from_rgb(232, 150, 40),
        Elem::ChangedSaved => Color32::from_rgb(70, 170, 90),
        Elem::Syntax(k) => colors::color(k, dark),
    }
}

/// The user's colours, parsed (for both themes).
#[derive(Clone, Debug, Default)]
pub struct ThemeColors {
    dark: Vec<Option<Color32>>,
    light: Vec<Option<Color32>>,
}

impl ThemeColors {
    pub fn new(map: &BTreeMap<String, String>) -> ThemeColors {
        let get = |dark| {
            (0..ELEMENTS.len())
                .map(|i| map.get(&key(i, dark)).and_then(|s| parse_hex(s)))
                .collect()
        };
        ThemeColors {
            dark: get(true),
            light: get(false),
        }
    }

    /// Colour of `e`: the user's for this theme, or the built-in one.
    pub fn get(&self, e: Elem, v: &Visuals) -> Color32 {
        let list = if v.dark_mode { &self.dark } else { &self.light };
        list.get(index(e))
            .copied()
            .flatten()
            .unwrap_or_else(|| default_color(e, v))
    }

    /// Syntax colour (fast path for the painter).
    pub fn syntax(&self, k: Kind, dark: bool) -> Color32 {
        let list = if dark { &self.dark } else { &self.light };
        match list.get(index(Elem::Syntax(k))).copied().flatten() {
            Some(c) => c,
            None => colors::color(k, dark),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip_and_overrides() {
        assert_eq!(
            parse_hex("#C792EA"),
            Some(Color32::from_rgb(0xC7, 0x92, 0xEA))
        );
        assert_eq!(
            parse_hex(" #FF000080 ").map(to_hex),
            Some("#FF000080".into())
        );
        assert_eq!(parse_hex("C792EA"), None);
        assert_eq!(parse_hex("#12345"), None);
        let mut m = BTreeMap::new();
        m.insert("dark.keyword".to_string(), "#FF0000".to_string());
        m.insert("light.background".to_string(), "#FFFFF0".to_string());
        m.insert("dark.nope".to_string(), "#000000".to_string());
        let t = ThemeColors::new(&m);
        let (d, l) = (Visuals::dark(), Visuals::light());
        assert_eq!(t.syntax(Kind::Keyword, true), Color32::RED);
        assert_eq!(
            t.syntax(Kind::Keyword, false),
            colors::color(Kind::Keyword, false)
        );
        assert_eq!(
            t.get(Elem::Background, &l),
            Color32::from_rgb(255, 255, 240)
        );
        assert_eq!(t.get(Elem::Background, &d), d.extreme_bg_color);
        let keys: std::collections::HashSet<_> = ELEMENTS.iter().map(|e| e.0).collect();
        assert_eq!(keys.len(), ELEMENTS.len(), "unique keys");
        for (i, e) in ELEMENTS.iter().enumerate() {
            assert_eq!(index(e.2), i, "{}", e.0);
        }
    }
}
