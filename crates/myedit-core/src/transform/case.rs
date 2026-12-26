//! Case conversions: UPPER, lower, Title, iNVERT and identifier styles.

use super::map_lines;

pub fn upper(text: &str) -> String {
    text.to_uppercase()
}

pub fn lower(text: &str) -> String {
    text.to_lowercase()
}

/// Capitalizes the first letter of every word and lowercases the rest.
/// Apostrophes inside a word do not start a new one.
pub fn title(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    let mut prev2: Option<char> = None;
    for c in text.chars() {
        let continues = match prev {
            Some(p) if p.is_alphanumeric() => true,
            Some('\'') | Some('\u{2019}') => prev2.is_some_and(|q| q.is_alphabetic()),
            _ => false,
        };
        if c.is_alphabetic() && !continues {
            out.extend(c.to_uppercase());
        } else {
            out.extend(c.to_lowercase());
        }
        prev2 = prev;
        prev = Some(c);
    }
    out
}

/// Swaps the case of every letter.
pub fn invert(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_uppercase() {
            out.extend(c.to_lowercase());
        } else if c.is_lowercase() {
            out.extend(c.to_uppercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Naming style of [`convert_identifiers`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// `snake_case`
    Snake,
    /// `camelCase`
    Camel,
    /// `PascalCase`
    Pascal,
    /// `kebab-case`
    Kebab,
    /// `SCREAMING_SNAKE_CASE`
    Constant,
}

/// Splits an identifier or phrase into words: separators (anything that is
/// not alphanumeric) are dropped; `fooBar`, `foo2Bar` and `HTTPServer` split
/// at the case change.
pub fn words(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if !cur.is_empty() && c.is_uppercase() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower) {
                out.push(std::mem::take(&mut cur));
            }
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn capitalize(w: &str) -> String {
    let mut it = w.chars();
    match it.next() {
        Some(f) => f
            .to_uppercase()
            .chain(it.flat_map(|c| c.to_lowercase()))
            .collect(),
        None => String::new(),
    }
}

/// Joins `words` in `style`.
pub fn join_words(words: &[String], style: Style) -> String {
    let lower = || words.iter().map(|w| w.to_lowercase());
    match style {
        Style::Snake => lower().collect::<Vec<_>>().join("_"),
        Style::Kebab => lower().collect::<Vec<_>>().join("-"),
        Style::Constant => words
            .iter()
            .map(|w| w.to_uppercase())
            .collect::<Vec<_>>()
            .join("_"),
        Style::Pascal => words.iter().map(|w| capitalize(w)).collect(),
        Style::Camel => words
            .iter()
            .enumerate()
            .map(|(i, w)| {
                if i == 0 {
                    w.to_lowercase()
                } else {
                    capitalize(w)
                }
            })
            .collect(),
    }
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// Converts one identifier token, keeping leading / trailing `_`.
fn convert_token(tok: &str, style: Style) -> String {
    let lead = tok.len() - tok.trim_start_matches('_').len();
    let trail = tok.len() - tok.trim_end_matches('_').len();
    if lead + trail >= tok.len() {
        return tok.to_string();
    }
    let core = &tok[lead..tok.len() - trail];
    let w = words(core);
    if w.is_empty() {
        return tok.to_string();
    }
    format!(
        "{}{}{}",
        &tok[..lead],
        join_words(&w, style),
        &tok[tok.len() - trail..]
    )
}

/// Converts every line to `style`. A line made only of identifier characters
/// and spaces is treated as one phrase (`hello world` -> `hello_world`);
/// otherwise each identifier-like token is converted in place and the rest of
/// the line (punctuation, spaces) is untouched.
pub fn convert_identifiers(text: &str, style: Style) -> String {
    map_lines(text, |line| convert_line(line, style))
}

fn convert_line(line: &str, style: Style) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return line.to_string();
    }
    if trimmed.chars().all(|c| is_ident_char(c) || c == ' ') {
        let lead_len = line.len() - line.trim_start().len();
        let end = lead_len + trimmed.len();
        let parts: Vec<&str> = trimmed.split(' ').filter(|s| !s.is_empty()).collect();
        let joined = if parts.len() == 1 {
            convert_token(parts[0], style)
        } else {
            let all: Vec<String> = parts.iter().flat_map(|w| words(w)).collect();
            join_words(&all, style)
        };
        return format!("{}{}{}", &line[..lead_len], joined, &line[end..]);
    }
    let mut out = String::with_capacity(line.len());
    let mut tok = String::new();
    for c in line.chars() {
        if is_ident_char(c) {
            tok.push(c);
        } else {
            flush_token(&mut tok, &mut out, style);
            out.push(c);
        }
    }
    flush_token(&mut tok, &mut out, style);
    out
}

fn flush_token(tok: &mut String, out: &mut String, style: Style) {
    if tok.is_empty() {
        return;
    }
    if tok.chars().any(|c| c.is_alphanumeric()) {
        out.push_str(&convert_token(tok, style));
    } else {
        out.push_str(tok);
    }
    tok.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_cases() {
        assert_eq!(upper("hello ñandú ß"), "HELLO ÑANDÚ SS");
        assert_eq!(lower("HeLLo ÑANDÚ"), "hello ñandú");
        assert_eq!(invert("Hello Ñu 1!"), "hELLO ñU 1!");
        assert_eq!(upper(""), "");
        assert_eq!(upper("a\r\nb\n"), "A\r\nB\n");
    }

    #[test]
    fn title_case() {
        assert_eq!(title("hello wORLD"), "Hello World");
        assert_eq!(title("don't stop-me now"), "Don't Stop-Me Now");
        assert_eq!(title("3rd place\nñandú árbol"), "3rd Place\nÑandú Árbol");
        assert_eq!(title(""), "");
        assert_eq!(title("o'neil's"), "O'neil's");
    }

    #[test]
    fn splitting_words() {
        assert_eq!(words("fooBar"), ["foo", "Bar"]);
        assert_eq!(words("HTTPServer2Go"), ["HTTP", "Server2", "Go"]);
        assert_eq!(
            words("snake_case-kebab case"),
            ["snake", "case", "kebab", "case"]
        );
        assert_eq!(words("__"), Vec::<String>::new());
    }

    #[test]
    fn styles() {
        assert_eq!(
            convert_identifiers("fooBarBaz", Style::Snake),
            "foo_bar_baz"
        );
        assert_eq!(
            convert_identifiers("foo_bar_baz", Style::Camel),
            "fooBarBaz"
        );
        assert_eq!(
            convert_identifiers("foo_bar_baz", Style::Pascal),
            "FooBarBaz"
        );
        assert_eq!(
            convert_identifiers("fooBarBaz", Style::Kebab),
            "foo-bar-baz"
        );
        assert_eq!(
            convert_identifiers("fooBarBaz", Style::Constant),
            "FOO_BAR_BAZ"
        );
        assert_eq!(
            convert_identifiers("Hello big World", Style::Snake),
            "hello_big_world"
        );
        assert_eq!(
            convert_identifiers("  hello world  \r\n", Style::Camel),
            "  helloWorld  \r\n"
        );
        assert_eq!(
            convert_identifiers("_privateVar", Style::Snake),
            "_private_var"
        );
        assert_eq!(
            convert_identifiers("let myVar = other_thing;", Style::Snake),
            "let my_var = other_thing;"
        );
        assert_eq!(
            convert_identifiers("let myVar = 5;", Style::Kebab),
            "let my-var = 5;"
        );
        assert_eq!(convert_identifiers("a + b", Style::Snake), "a + b");
        assert_eq!(convert_identifiers("ñandúCafé", Style::Snake), "ñandú_café");
        assert_eq!(convert_identifiers("", Style::Snake), "");
    }
}
