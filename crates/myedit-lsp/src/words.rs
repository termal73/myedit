//! Word completion without a language server: words of the open documents.
//!
//! Two sources, both bounded so huge files never cost more than a few MB:
//! the neighbourhood of the caret (scanned on demand, nearest words first)
//! and a background index of every open document built from at most
//! [`INDEX_BYTES_PER_DOC`] of each (unique words, capped at
//! [`MAX_INDEX_WORDS`]).

use std::collections::HashMap;

/// Bytes of each document fed to the background index.
pub const INDEX_BYTES_PER_DOC: usize = 4 << 20;
/// Unique words kept per document index.
pub const MAX_INDEX_WORDS: usize = 200_000;
/// Words shorter than this are not offered.
pub const MIN_WORD_CHARS: usize = 3;
/// Longest word kept (minified data is not useful to complete).
pub const MAX_WORD_BYTES: usize = 80;

pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Words of `text` with their byte offsets.
pub fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut it = text.char_indices().peekable();
    std::iter::from_fn(move || loop {
        let (s, c) = it.next()?;
        if !is_word_char(c) {
            continue;
        }
        let mut e = s + c.len_utf8();
        while let Some(&(i, c)) = it.peek() {
            if !is_word_char(c) {
                break;
            }
            e = i + c.len_utf8();
            it.next();
        }
        let w = &text[s..e];
        if w.chars().count() >= MIN_WORD_CHARS
            && w.len() <= MAX_WORD_BYTES
            && !w.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            return Some((s, w));
        }
    })
}

/// Word counts of a text (truncated to the index budget).
pub fn index(text: &str) -> HashMap<String, u32> {
    let mut end = text.len().min(INDEX_BYTES_PER_DOC);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut m: HashMap<String, u32> = HashMap::new();
    for (_, w) in words(&text[..end]) {
        if let Some(n) = m.get_mut(w) {
            *n += 1;
        } else if m.len() < MAX_INDEX_WORDS {
            m.insert(w.to_string(), 1);
        }
    }
    m
}

/// Case-insensitive prefix test (the candidate must be longer).
pub fn matches_prefix(word: &str, prefix: &str) -> bool {
    if word.len() <= prefix.len() && word.chars().count() <= prefix.chars().count() {
        return false;
    }
    let mut w = word.chars().flat_map(char::to_lowercase);
    prefix
        .chars()
        .flat_map(char::to_lowercase)
        .all(|p| w.next() == Some(p))
}

/// Completion candidates for `prefix`: words of `near` (text around the
/// caret, `caret` its offset in it) ordered by distance to the caret, then
/// indexed words by frequency. The word being typed (at the caret) is
/// skipped. At most `limit`.
pub fn complete<'a>(
    prefix: &str,
    near: &str,
    caret: usize,
    indexes: impl IntoIterator<Item = &'a HashMap<String, u32>>,
    limit: usize,
) -> Vec<String> {
    if prefix.is_empty() {
        return Vec::new();
    }
    let mut near_words: HashMap<&str, usize> = HashMap::new();
    for (off, w) in words(near) {
        if off <= caret && caret <= off + w.len() {
            continue;
        }
        if matches_prefix(w, prefix) {
            let d = off.abs_diff(caret);
            near_words
                .entry(w)
                .and_modify(|x| *x = (*x).min(d))
                .or_insert(d);
        }
    }
    let mut a: Vec<(&str, usize)> = near_words.into_iter().collect();
    a.sort_by(|x, y| x.1.cmp(&y.1).then(x.0.cmp(y.0)));
    let mut out: Vec<String> = a.into_iter().map(|(w, _)| w.to_string()).collect();
    let mut seen: std::collections::HashSet<String> = out.iter().cloned().collect();
    let mut far: HashMap<&str, u32> = HashMap::new();
    for idx in indexes {
        for (w, n) in idx {
            if !seen.contains(w.as_str()) && matches_prefix(w, prefix) {
                *far.entry(w.as_str()).or_default() += n;
            }
        }
    }
    let mut b: Vec<(&str, u32)> = far.into_iter().collect();
    b.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(y.0)));
    for (w, _) in b {
        if out.len() >= limit {
            break;
        }
        if seen.insert(w.to_string()) {
            out.push(w.to_string());
        }
    }
    out.truncate(limit);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_unicode_words() {
        let v: Vec<&str> = words("año_2026 = 12 + ñandú.función(x, 9ab); 漢字漢字")
            .map(|w| w.1)
            .collect();
        assert_eq!(v, ["año_2026", "ñandú", "función", "漢字漢字"]);
    }

    #[test]
    fn nearest_first_then_frequency() {
        let near = "contador_total = 1\nconta|\ncontenido = contador";
        let caret = near.find('|').unwrap();
        let mut other = HashMap::new();
        other.insert("contexto".to_string(), 9);
        other.insert("contador".to_string(), 1);
        other.insert("Contabilidad".to_string(), 2);
        let c = complete("conta", near, caret, [&other], 10);
        assert_eq!(c[..2], ["contador", "contador_total"]);
        assert!(c.contains(&"contador".to_string()));
        assert!(c.contains(&"Contabilidad".to_string()), "{c:?}");
        assert!(!c.contains(&"contexto".to_string()));
        assert!(!c.contains(&"conta".to_string()), "the word being typed");
        assert_eq!(complete("", near, 0, [&other], 10), Vec::<String>::new());
        assert_eq!(
            complete("CONTADOR_", near, caret, [&other], 1),
            ["contador_total"]
        );
    }

    #[test]
    fn index_is_bounded() {
        let big = "palabra ".repeat(1 << 20); // 8 MB
        let m = index(&big);
        assert_eq!(m["palabra"], (INDEX_BYTES_PER_DOC / 8) as u32);
    }
}
