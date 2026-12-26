//! Interface language: Spanish (the source text of every string) or
//! English. The English catalogue (`i18n/en.tsv`, one `español<TAB>English`
//! pair per line, `#` comments) is keyed by the Spanish text itself, so a
//! string is translated by passing it through [`tr`]; text without an
//! entry stays in Spanish. The language can change at run time
//! (Herramientas › Idioma de la interfaz).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

use crate::uicfg::Language;

// Thread-local in tests, so a test that switches to English never changes
// the Spanish text other tests running in parallel expect.
#[cfg(not(test))]
static LANG: AtomicU8 = AtomicU8::new(0);
#[cfg(test)]
thread_local! {
    static LANG: AtomicU8 = const { AtomicU8::new(0) };
}

fn lang_raw() -> u8 {
    #[cfg(not(test))]
    return LANG.load(Ordering::Relaxed);
    #[cfg(test)]
    LANG.with(|l| l.load(Ordering::Relaxed))
}

fn set_raw(v: u8) {
    #[cfg(not(test))]
    LANG.store(v, Ordering::Relaxed);
    #[cfg(test)]
    LANG.with(|l| l.store(v, Ordering::Relaxed));
}

const CATALOG: &str = include_str!("i18n/en.tsv");

fn catalog() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| parse(CATALOG))
}

fn parse(text: &'static str) -> HashMap<&'static str, &'static str> {
    text.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('\t'))
        .map(|(es, en)| (es, en.trim_end_matches('\r')))
        .collect()
}

pub fn set_language(l: Language) {
    set_raw(matches!(l, Language::En) as u8);
}

#[cfg(test)]
pub fn language() -> Language {
    if lang_raw() == 1 {
        Language::En
    } else {
        Language::Es
    }
}

/// `s` in the interface language (Spanish text without an English entry
/// is returned as is).
pub fn tr(s: &str) -> &str {
    if lang_raw() == 0 {
        return s;
    }
    catalog().get(s).copied().unwrap_or(s)
}

/// [`tr`] for a template with `{}` placeholders, filled in order.
pub fn trf(template: &str, args: &[&dyn std::fmt::Display]) -> String {
    let t = tr(template);
    let mut out = String::with_capacity(t.len() + 16);
    let mut it = args.iter();
    let mut rest = t;
    while let Some(i) = rest.find("{}") {
        out.push_str(&rest[..i]);
        match it.next() {
            Some(a) => out.push_str(&a.to_string()),
            None => out.push_str("{}"),
        }
        rest = &rest[i + 2..];
    }
    out.push_str(rest);
    out
}

/// The English text of `s`, if the catalogue has it (tests).
#[cfg(test)]
pub fn english(s: &str) -> Option<&'static str> {
    catalog().get(s).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_is_well_formed() {
        let mut seen = std::collections::HashSet::new();
        for (n, l) in CATALOG.lines().enumerate() {
            if l.trim().is_empty() || l.starts_with('#') {
                continue;
            }
            let (es, en) = l
                .split_once('\t')
                .unwrap_or_else(|| panic!("línea {}: falta el tabulador: {l}", n + 1));
            assert!(!es.is_empty() && !en.trim().is_empty(), "línea {}", n + 1);
            assert!(!en.contains('\t'), "línea {}: dos tabuladores", n + 1);
            assert!(seen.insert(es), "línea {}: «{es}» repetido", n + 1);
            assert_eq!(
                es.matches("{}").count(),
                en.matches("{}").count(),
                "línea {}: marcadores distintos",
                n + 1
            );
        }
    }

    #[test]
    fn switching_languages() {
        // The same thread-safe switch the menu uses; Spanish is the default.
        set_language(Language::En);
        assert_eq!(language(), Language::En);
        assert_eq!(tr("Archivo"), "File");
        // Not a `tr("…")` literal, so the catalogue test does not ask for it.
        let untranslated = "texto sin traducir";
        assert_eq!(tr(untranslated), untranslated);
        assert_eq!(
            trf("Diseño «{}» aplicado", &[&"x"]),
            tr("Diseño «{}» aplicado").replace("{}", "x")
        );
        set_language(Language::Es);
        assert_eq!(tr("Archivo"), "Archivo");
        assert_eq!(trf("a {} b {}", &[&1, &"c"]), "a 1 b c");
    }
}
