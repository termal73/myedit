//! "Asistente de expresiones regulares": build and test a regular
//! expression on sample text, with live highlights of the matches, the
//! capture groups of each match and buttons that insert common pieces.
//! The result can be sent to the find bar.

use std::ops::Range;

use eframe::egui::{self, text::LayoutJob, Color32, FontId, RichText, TextEdit, TextFormat, Ui};
use regex::{Regex, RegexBuilder};

/// Matches listed in the groups table at most.
const MAX_LISTED: usize = 200;
/// Matches highlighted at most.
const MAX_HIGHLIGHTS: usize = 5000;
/// Largest sample text (bytes); longer pastes are cut at a character
/// boundary so every frame stays cheap.
pub const MAX_SAMPLE: usize = 1 << 20;

/// Pieces offered as buttons: (inserted text, tooltip).
const PIECES: [(&str, &str); 18] = [
    (".", "Cualquier carácter"),
    ("\\d", "Un dígito"),
    ("\\w", "Un carácter de palabra"),
    ("\\s", "Un espacio en blanco"),
    ("\\b", "Límite de palabra"),
    ("^", "Inicio de línea"),
    ("$", "Fin de línea"),
    ("*", "Cero o más veces"),
    ("+", "Una o más veces"),
    ("?", "Opcional"),
    ("{2,4}", "Entre 2 y 4 veces"),
    ("[a-z]", "Un carácter del conjunto"),
    ("[^ ]", "Un carácter fuera del conjunto"),
    ("( )", "Grupo de captura"),
    ("(?<nombre> )", "Grupo con nombre"),
    ("(?: )", "Grupo sin captura"),
    ("|", "Alternativa"),
    ("\\", "Escapar el siguiente carácter"),
];

/// What the dialog asks the app to do.
pub enum RegexAction {
    /// Put this pattern in the find bar (regex mode; `match_case`).
    UseInFind { pattern: String, match_case: bool },
}

pub struct RegexTester {
    pub open: bool,
    pub pattern: String,
    pub sample: String,
    pub case_insensitive: bool,
    pub dot_all: bool,
    pub ignore_ws: bool,
    /// Compiled pattern of (pattern, flags) or the error.
    compiled: Option<(String, [bool; 3], Result<Regex, String>)>,
    /// Matches of the last (pattern, flags, sample hash, max).
    cached: Option<(MatchKey, Result<Vec<MatchGroups>, String>)>,
}

/// What a cached match list was computed from.
type MatchKey = (String, [bool; 3], u64, usize);

impl Default for RegexTester {
    fn default() -> Self {
        RegexTester {
            open: false,
            pattern: String::from("(?<año>\\d{4})-(?<mes>\\d{2})-(\\d{2})"),
            sample: String::from(
                "Pedido 1532 enviado el 2026-11-30 a las 10:15\nFactura 88 del 2025-02-01\nsin fecha\n",
            ),
            case_insensitive: false,
            dot_all: false,
            ignore_ws: false,
            compiled: None,
            cached: None,
        }
    }
}

/// One match: its range and the groups `(name, range)`.
pub type MatchGroups = (Range<usize>, Vec<(String, Option<Range<usize>>)>);

impl RegexTester {
    /// The pattern with the flags written inline (`(?i)`, `(?s)`, `(?x)`),
    /// as the find bar's regex engine takes it. Multi-line is always on.
    pub fn full_pattern(&self) -> String {
        let mut f = String::new();
        if self.dot_all {
            f.push('s');
        }
        if self.ignore_ws {
            f.push('x');
        }
        if f.is_empty() {
            self.pattern.clone()
        } else {
            format!("(?{f}){}", self.pattern)
        }
    }

    fn regex(&mut self) -> &Result<Regex, String> {
        let flags = [self.case_insensitive, self.dot_all, self.ignore_ws];
        let fresh = self
            .compiled
            .as_ref()
            .is_some_and(|(p, f, _)| *p == self.pattern && *f == flags);
        if !fresh {
            let r = RegexBuilder::new(&self.pattern)
                .case_insensitive(self.case_insensitive)
                .multi_line(true)
                .dot_matches_new_line(self.dot_all)
                .ignore_whitespace(self.ignore_ws)
                .size_limit(1 << 22)
                .build()
                .map_err(|e| e.to_string());
            self.compiled = Some((self.pattern.clone(), flags, r));
        }
        &self.compiled.as_ref().expect("set above").2
    }

    /// The matches of the pattern in the sample (at most `max`), cached by
    /// (pattern, flags, sample hash) so unchanged frames cost nothing.
    pub fn matches(&mut self, max: usize) -> Result<Vec<MatchGroups>, String> {
        cap_sample(&mut self.sample);
        let flags = [self.case_insensitive, self.dot_all, self.ignore_ws];
        let key: MatchKey = (self.pattern.clone(), flags, hash_of(&self.sample), max);
        if let Some((k, v)) = &self.cached {
            if *k == key {
                return v.clone();
            }
        }
        let sample = std::mem::take(&mut self.sample);
        let r = self.compute(&sample, max);
        self.sample = sample;
        self.cached = Some((key, r.clone()));
        r
    }

    fn compute(&mut self, sample: &str, max: usize) -> Result<Vec<MatchGroups>, String> {
        let re = self.regex().as_ref().map_err(Clone::clone)?;
        let names: Vec<String> = re
            .capture_names()
            .enumerate()
            .map(|(i, n)| n.map_or_else(|| i.to_string(), str::to_owned))
            .collect();
        Ok(re
            .captures_iter(sample)
            .take(max)
            .map(|c| {
                let whole = c.get(0).map_or(0..0, |m| m.range());
                let groups = (1..c.len())
                    .map(|i| {
                        let name = names.get(i).cloned().unwrap_or_else(|| i.to_string());
                        (name, c.get(i).map(|m| m.range()))
                    })
                    .collect();
                (whole, groups)
            })
            .collect())
    }

    /// The dialog window.
    pub fn show(&mut self, ctx: &egui::Context) -> Option<RegexAction> {
        if !self.open {
            return None;
        }
        let mut open = self.open;
        let mut action = None;
        egui::Window::new(crate::i18n::tr("Asistente de expresiones regulares"))
            .open(&mut open)
            .default_width(620.0)
            .default_height(520.0)
            .resizable(true)
            .show(ctx, |ui| action = self.contents(ui));
        self.open = open;
        action
    }

    fn contents(&mut self, ui: &mut Ui) -> Option<RegexAction> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label("Expresión:");
            ui.add(
                TextEdit::singleline(&mut self.pattern)
                    .id_salt("regex-pattern")
                    .font(egui::TextStyle::Monospace)
                    .desired_width(f32::INFINITY),
            );
        });
        ui.horizontal_wrapped(|ui| {
            for (piece, tip) in PIECES {
                if ui
                    .small_button(RichText::new(piece).monospace())
                    .on_hover_text(tip)
                    .clicked()
                {
                    self.pattern.push_str(piece);
                }
            }
        });
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.case_insensitive, "Sin distinguir mayúsculas (i)");
            ui.checkbox(&mut self.dot_all, "El punto incluye saltos de línea (s)");
            ui.checkbox(&mut self.ignore_ws, "Ignorar espacios del patrón (x)");
        });
        // Highlights for the sample as it is now; the edit box may change
        // it this frame, so the matches are recomputed after drawing it and
        // every range is checked against the text it is used on.
        let before = self.matches(MAX_HIGHLIGHTS);
        let ranges: Vec<Range<usize>> = before
            .as_ref()
            .map(|m| m.iter().map(|(r, _)| r.clone()).collect())
            .unwrap_or_default();
        let dark = ui.visuals().dark_mode;
        let fg = ui.visuals().text_color();
        let mut layouter = |ui: &Ui, buf: &dyn egui::TextBuffer, wrap: f32| {
            let mut job = highlight_job(buf.as_str(), &ranges, dark, fg);
            job.wrap.max_width = wrap;
            ui.fonts_mut(|f| f.layout_job(job))
        };
        ui.label("Texto de prueba:");
        let mut changed = false;
        egui::ScrollArea::vertical()
            .id_salt("regex-sample")
            .max_height(180.0)
            .show(ui, |ui| {
                changed = ui
                    .add(
                        TextEdit::multiline(&mut self.sample)
                            .id_salt("regex-sample-text")
                            .desired_width(f32::INFINITY)
                            .desired_rows(6)
                            .layouter(&mut layouter),
                    )
                    .changed();
            });
        if changed {
            // The highlights drawn were for the previous text.
            ui.ctx().request_repaint();
        }
        let found = self.matches(MAX_HIGHLIGHTS);
        match &found {
            Ok(m) => {
                let more = if m.len() >= MAX_HIGHLIGHTS { "+" } else { "" };
                ui.label(format!(
                    "{}{more} coincidencias en el texto de prueba",
                    m.len()
                ));
            }
            Err(e) => {
                ui.label(
                    RichText::new(format!("Expresión no válida: {e}"))
                        .color(ui.visuals().error_fg_color),
                );
            }
        }
        ui.label(RichText::new("Grupos de captura").strong());
        egui::ScrollArea::vertical()
            .id_salt("regex-groups")
            .max_height(160.0)
            .show(ui, |ui| {
                if let Ok(m) = &found {
                    egui::Grid::new("regex-groups-grid")
                        .striped(true)
                        .show(ui, |ui| {
                            ui.label(RichText::new("#").weak());
                            ui.label(RichText::new("Grupo").weak());
                            ui.label(RichText::new("Texto").weak());
                            ui.end_row();
                            for (i, (whole, groups)) in m.iter().take(MAX_LISTED).enumerate() {
                                ui.label((i + 1).to_string());
                                ui.label("0");
                                ui.label(RichText::new(slice(&self.sample, whole)).monospace());
                                ui.end_row();
                                for (name, g) in groups {
                                    ui.label("");
                                    ui.label(name);
                                    match g {
                                        Some(r) => ui.label(
                                            RichText::new(slice(&self.sample, r)).monospace(),
                                        ),
                                        None => {
                                            ui.label(RichText::new("(sin coincidencia)").weak())
                                        }
                                    };
                                    ui.end_row();
                                }
                            }
                        });
                }
            });
        ui.separator();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(found.is_ok(), egui::Button::new("Usar en Buscar"))
                .on_hover_text("Pone la expresión en la barra de búsqueda (modo expresión regular)")
                .clicked()
            {
                action = Some(RegexAction::UseInFind {
                    pattern: self.full_pattern(),
                    match_case: !self.case_insensitive,
                });
            }
            ui.label(RichText::new(self.full_pattern()).monospace().weak());
        });
        action
    }
}

/// The sample text with the matches on alternating backgrounds.
fn highlight_job(text: &str, ranges: &[Range<usize>], dark: bool, fg: Color32) -> LayoutJob {
    let font = FontId::monospace(13.0);
    let plain = TextFormat::simple(font.clone(), fg);
    let cols = if dark {
        [
            Color32::from_rgb(110, 80, 0),
            Color32::from_rgb(20, 80, 120),
        ]
    } else {
        [
            Color32::from_rgb(255, 225, 120),
            Color32::from_rgb(170, 215, 255),
        ]
    };
    let mut job = LayoutJob::default();
    let mut at = 0;
    for (i, r) in ranges.iter().enumerate() {
        // Ranges may be stale (computed for an earlier text): skip any that
        // does not fall on character boundaries of this one.
        let (Some(before), Some(hit)) = (text.get(at..r.start), text.get(r.clone())) else {
            continue;
        };
        job.append(before, 0.0, plain.clone());
        let mut f = plain.clone();
        f.background = cols[i % 2];
        job.append(hit, 0.0, f);
        at = r.end;
    }
    job.append(text.get(at..).unwrap_or_default(), 0.0, plain);
    job
}

/// `text[r]`, or "" when `r` does not fit `text` (a stale range).
fn slice<'a>(text: &'a str, r: &Range<usize>) -> &'a str {
    text.get(r.clone()).unwrap_or_default()
}

/// `s` cut to [`MAX_SAMPLE`] bytes at a character boundary.
fn cap_sample(s: &mut String) {
    if s.len() > MAX_SAMPLE {
        let mut n = MAX_SAMPLE;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s.truncate(n);
    }
}

fn hash_of(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_groups_and_flags() {
        let mut t = RegexTester::default();
        let m = t.matches(10).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(&t.sample[m[0].0.clone()], "2026-11-30");
        assert_eq!(m[0].1[0].0, "año");
        assert_eq!(m[0].1[2].0, "3");
        assert_eq!(
            m[1].1[1].1.clone().map(|r| t.sample[r].to_string()),
            Some("02".into())
        );
        t.pattern = "(".into();
        assert!(t.matches(10).is_err());
        t.pattern = "PEDIDO".into();
        assert_eq!(t.matches(10).unwrap().len(), 0);
        t.case_insensitive = true;
        assert_eq!(t.matches(10).unwrap().len(), 1);
        t.dot_all = true;
        assert_eq!(t.full_pattern(), "(?s)PEDIDO");
        // The inline flags are understood by the editor's search.
        let q = myedit_core::SearchQuery::regex(t.full_pattern()).case_insensitive();
        assert!(q.compile().is_ok());
        let job = highlight_job("abc abc", &[0..3, 4..7], false, Color32::BLACK);
        assert_eq!(job.text, "abc abc");
        assert!(job.sections.len() >= 3);
    }

    /// Ranges computed for an earlier sample (the user edited it in the
    /// same frame) never slice inside a character or past the end
    /// (finding H1: the regex assistant panicked).
    #[test]
    fn stale_ranges_after_sample_edit_do_not_panic() {
        let stale = [Range { start: 0, end: 1 }];
        let job = highlight_job("é", &stale, false, Color32::WHITE);
        assert_eq!(job.text, "é");
        let job = highlight_job("ab", &[0..3, 1..2], false, Color32::WHITE);
        assert_eq!(job.text, "ab");
        let mut t = RegexTester {
            pattern: "abc".into(),
            sample: "abc".into(),
            ..RegexTester::default()
        };
        let m = t.matches(10).unwrap();
        t.sample = "ab".into(); // Backspace in the edit box, same frame
        assert_eq!(slice(&t.sample, &m[0].0), "");
        assert!(
            t.matches(10).unwrap().is_empty(),
            "recomputed for the new text"
        );
        t.sample = "añb".into();
        assert_eq!(slice(&t.sample, &(0..2)), "");
    }

    /// The sample is capped at 1 MB on a character boundary and the
    /// matches are cached by (pattern, flags, sample) (finding L4).
    #[test]
    fn sample_is_capped_and_matches_cached() {
        let mut t = RegexTester {
            pattern: "é".into(),
            sample: "é".repeat(MAX_SAMPLE), // 2 MB
            ..RegexTester::default()
        };
        let m = t.matches(usize::MAX).unwrap();
        assert!(t.sample.len() <= MAX_SAMPLE && t.sample.len() > MAX_SAMPLE - 4);
        assert_eq!(m.len(), t.sample.len() / 2);
        let key = t.cached.as_ref().unwrap().0.clone();
        assert_eq!(t.matches(usize::MAX).unwrap().len(), m.len());
        assert_eq!(t.cached.as_ref().unwrap().0, key);
        t.case_insensitive = true;
        t.matches(usize::MAX).unwrap();
        assert_ne!(
            t.cached.as_ref().unwrap().0,
            key,
            "flags are part of the key"
        );
        t.sample = "x".into();
        assert!(t.matches(10).unwrap().is_empty());
    }
}
