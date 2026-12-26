//! Fuzzy matching for the command palette: every whitespace-separated word
//! of the query must appear, in order, as a subsequence of the text. Case
//! and Spanish accents are ignored ("busqueda" finds "búsqueda"). Matches at
//! word starts and runs of consecutive characters score higher.

/// Lowercase without accents, one char per input char.
fn fold(c: char) -> char {
    let c = c.to_lowercase().next().unwrap_or(c);
    match c {
        'á' | 'à' | 'ä' | 'â' => 'a',
        'é' | 'è' | 'ë' | 'ê' => 'e',
        'í' | 'ì' | 'ï' | 'î' => 'i',
        'ó' | 'ò' | 'ö' | 'ô' => 'o',
        'ú' | 'ù' | 'ü' | 'û' => 'u',
        'ñ' => 'n',
        'ç' => 'c',
        c => c,
    }
}

fn is_separator(c: char) -> bool {
    !c.is_alphanumeric()
}

const MATCH: i32 = 16;
const WORD_START: i32 = 12;
const CONSECUTIVE: i32 = 10;
const TEXT_START: i32 = 8;
const GAP: i32 = 1;
const MAX_GAP_PENALTY: i32 = 12;

/// Best score of `word` (already folded) as a subsequence of `text`
/// (already folded), or `None` if it does not match.
fn score_word(word: &[char], text: &[char]) -> Option<i32> {
    let (n, m) = (word.len(), text.len());
    if n == 0 {
        return Some(0);
    }
    if n > m {
        return None;
    }
    let bonus = |j: usize| -> i32 {
        let mut b = MATCH;
        if j == 0 {
            b += TEXT_START + WORD_START;
        } else if is_separator(text[j - 1]) && !is_separator(text[j]) {
            b += WORD_START;
        }
        b
    };
    // prev[j]: best score with the previous word char matched at text[j].
    // O(n·m²), fine for command names (tens of chars).
    const NONE: i32 = i32::MIN / 2;
    let mut prev: Vec<i32> = (0..m)
        .map(|j| if text[j] == word[0] { bonus(j) } else { NONE })
        .collect();
    for &w in &word[1..] {
        let mut cur = vec![NONE; m];
        for j in 1..m {
            if text[j] != w {
                continue;
            }
            let mut best = NONE;
            for (k, &p) in prev[..j].iter().enumerate() {
                if p == NONE {
                    continue;
                }
                let s = if k + 1 == j {
                    p + CONSECUTIVE
                } else {
                    p - (GAP * (j - k - 1) as i32).min(MAX_GAP_PENALTY)
                };
                best = best.max(s);
            }
            if best > NONE {
                cur[j] = best + bonus(j);
            }
        }
        prev = cur;
    }
    prev.into_iter().filter(|s| *s > NONE).max()
}

/// Prepared text to match against (folded once).
pub struct Haystack {
    chars: Vec<char>,
}

impl Haystack {
    pub fn new(s: &str) -> Haystack {
        Haystack {
            chars: s.chars().map(fold).collect(),
        }
    }
}

/// Score of `query` against several fields of one item (e.g. name and
/// id): every query word must match some field; the score is the sum of
/// each word's best field score. `None` = no match. An empty query
/// matches everything with score 0.
pub fn score(query: &str, fields: &[&Haystack]) -> Option<i32> {
    let mut total = 0;
    for word in query.split_whitespace() {
        let w: Vec<char> = word.chars().map(fold).collect();
        let best = fields
            .iter()
            .filter_map(|f| score_word(&w, &f.chars))
            .max()?;
        total += best;
    }
    Some(total)
}

/// Convenience for a single text.
pub fn score_str(query: &str, text: &str) -> Option<i32> {
    score(query, &[&Haystack::new(text)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsequences_match_and_others_do_not() {
        assert!(score_str("gdc", "Guardar como…").is_some());
        assert!(score_str("guardar", "Guardar").is_some());
        assert!(score_str("xyz", "Guardar").is_none());
        assert!(score_str("gdr", "Guardar").is_some());
        assert!(score_str("gg", "Guardar").is_none());
        assert_eq!(score_str("", "lo que sea"), Some(0));
        assert_eq!(score_str("   ", "lo que sea"), Some(0));
    }

    #[test]
    fn case_and_accents_are_ignored() {
        assert!(score_str("BUSQUEDA", "Resultados de búsqueda").is_some());
        assert!(score_str("línea", "Ir a la linea").is_some());
        assert!(score_str("ano", "Año").is_some());
    }

    #[test]
    fn words_match_anywhere_in_any_field() {
        let name = Haystack::new("Acercar");
        let id = Haystack::new("view.zoom_in");
        assert!(score("zoom", &[&name, &id]).is_some());
        assert!(score("acercar zoom", &[&name, &id]).is_some());
        assert!(score("zoom alejar", &[&name, &id]).is_none());
    }

    #[test]
    fn better_matches_score_higher() {
        // Prefix / word starts beat scattered letters.
        let s = |q, t| score_str(q, t).unwrap();
        assert!(s("bus", "Buscar") > s("bus", "Abrir usuarios"));
        assert!(s("il", "Ir a la línea") > s("il", "Abril"));
        assert!(s("rec", "Recargar") > s("rec", "Borrar la lista de recientes"));
        // Consecutive beats gapped.
        assert!(s("ab", "ab xx") > s("ab", "a xx b"));
        // A far but strong prefix still wins over a long gap.
        assert!(s("bs", "Buscar siguiente") > 0);
    }
}
