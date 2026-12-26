//! Spell checking with Hunspell-format dictionaries (`.aff` + `.dic`),
//! through the pure-Rust `spellbook` crate.
//!
//! Spanish (es_ES) and English (en_US) dictionaries from LibreOffice's
//! dictionary project are bundled (see `dict/LICENSE-*` and `dict/README-*`:
//! tri-licensed GPL/LGPL/MPL and SCOWL respectively). More languages are
//! loaded from a user folder holding `<code>.aff` / `<code>.dic` pairs.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use spellbook::Dictionary;

struct Bundled {
    code: &'static str,
    name: &'static str,
    aff: &'static str,
    dic: &'static str,
}

static BUNDLED: [Bundled; 2] = [
    Bundled {
        code: "es_ES",
        name: "Español (España)",
        aff: include_str!("../dict/es_ES.aff"),
        dic: include_str!("../dict/es_ES.dic"),
    },
    Bundled {
        code: "en_US",
        name: "Inglés (EE. UU.)",
        aff: include_str!("../dict/en_US.aff"),
        dic: include_str!("../dict/en_US.dic"),
    },
];

/// A language available for checking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Language {
    pub code: String,
    pub name: String,
    /// Loaded from the user folder rather than bundled.
    pub user: bool,
}

/// Bundled languages plus the `<code>.aff`/`<code>.dic` pairs found in
/// `user_dir`.
pub fn languages(user_dir: Option<&Path>) -> Vec<Language> {
    let mut v: Vec<Language> = BUNDLED
        .iter()
        .map(|b| Language {
            code: b.code.into(),
            name: b.name.into(),
            user: false,
        })
        .collect();
    if let Some(dir) = user_dir {
        if let Ok(rd) = fs::read_dir(dir) {
            let mut found: Vec<String> = rd
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    if p.extension()?.to_str()? != "dic" {
                        return None;
                    }
                    let stem = p.file_stem()?.to_str()?.to_string();
                    p.with_extension("aff").is_file().then_some(stem)
                })
                .collect();
            found.sort();
            for code in found {
                if let Some(existing) = v.iter_mut().find(|l| l.code == code) {
                    existing.user = true; // the user's files override
                } else {
                    v.push(Language {
                        name: code.clone(),
                        code,
                        user: true,
                    });
                }
            }
        }
    }
    v
}

/// A loaded dictionary plus the user's own words and the words ignored in
/// this session.
pub struct Speller {
    code: String,
    dict: Dictionary,
    user_words: BTreeSet<String>,
    ignored: HashSet<String>,
    user_path: Option<PathBuf>,
}

impl Speller {
    /// Loads language `code`; `user_dir` is searched first (it may override
    /// a bundled language). `user_words_path` is the personal dictionary
    /// file (one word per line).
    pub fn load(
        code: &str,
        user_dir: Option<&Path>,
        user_words_path: Option<PathBuf>,
    ) -> Result<Speller, String> {
        let from_user = user_dir.and_then(|d| {
            let aff = fs::read_to_string(d.join(format!("{code}.aff"))).ok()?;
            let dic = fs::read_to_string(d.join(format!("{code}.dic"))).ok()?;
            Some((aff, dic))
        });
        let dict = match from_user {
            Some((aff, dic)) => Dictionary::new(&aff, &dic),
            None => {
                let b = BUNDLED
                    .iter()
                    .find(|b| b.code == code)
                    .ok_or_else(|| format!("No hay diccionario para «{code}»"))?;
                Dictionary::new(b.aff, b.dic)
            }
        }
        .map_err(|e| format!("Diccionario «{code}» no válido: {e}"))?;
        let user_words = user_words_path
            .as_deref()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|t| {
                t.lines()
                    .map(|l| l.trim().to_lowercase())
                    .filter(|l| !l.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Ok(Speller {
            code: code.into(),
            dict,
            user_words,
            ignored: HashSet::new(),
            user_path: user_words_path,
        })
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn is_correct(&self, word: &str) -> bool {
        let w = word.replace('\u{2019}', "'");
        self.dict.check(&w)
            || self.user_words.contains(&w.to_lowercase())
            || self.ignored.contains(&w.to_lowercase())
    }

    pub fn suggest(&self, word: &str) -> Vec<String> {
        let mut out = Vec::new();
        self.dict.suggest(&word.replace('\u{2019}', "'"), &mut out);
        out.truncate(8);
        out
    }

    /// Adds `word` to the personal dictionary (saved to disk).
    pub fn add_user_word(&mut self, word: &str) -> std::io::Result<()> {
        self.user_words.insert(word.to_lowercase());
        if let Some(p) = &self.user_path {
            if let Some(dir) = p.parent() {
                fs::create_dir_all(dir)?;
            }
            let mut text = String::new();
            for w in &self.user_words {
                text.push_str(w);
                text.push('\n');
            }
            fs::write(p, text)?;
        }
        Ok(())
    }

    /// Ignores `word` until the program closes.
    pub fn ignore(&mut self, word: &str) {
        self.ignored.insert(word.to_lowercase());
    }

    pub fn user_word_count(&self) -> usize {
        self.user_words.len()
    }
}

// ----------------------------------------------------------------------
// Tokenising and regions
// ----------------------------------------------------------------------

/// Words of `text` worth checking, as byte ranges.
pub fn words(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        let (start, c) = chars[i];
        if !(c.is_alphanumeric() || c == '_') {
            i += 1;
            continue;
        }
        // Token = run of alphanumerics, `_`, and apostrophes between letters.
        let mut j = i;
        while j < n {
            let cj = chars[j].1;
            let inner_apostrophe = (cj == '\'' || cj == '\u{2019}')
                && j > i
                && j + 1 < n
                && chars[j + 1].1.is_alphabetic()
                && chars[j - 1].1.is_alphabetic();
            if cj.is_alphanumeric() || cj == '_' || inner_apostrophe {
                j += 1;
            } else {
                break;
            }
        }
        let end = if j < n { chars[j].0 } else { text.len() };
        let tok = &text[start..end];
        let prev = if i > 0 { Some(chars[i - 1].1) } else { None };
        let next = chars.get(j).map(|x| x.1);
        let next2 = chars.get(j + 1).map(|x| x.1);
        let prev2 = if i > 1 { Some(chars[i - 2].1) } else { None };
        if worth_checking(tok, (prev2, prev), next, next2) {
            out.push(start..end);
        }
        i = j.max(i + 1);
    }
    out
}

fn worth_checking(
    tok: &str,
    (prev2, prev): (Option<char>, Option<char>),
    next: Option<char>,
    next2: Option<char>,
) -> bool {
    if tok.chars().count() < 2 {
        return false;
    }
    if tok.chars().any(|c| c.is_ascii_digit() || c == '_') {
        return false;
    }
    if !tok.chars().any(|c| c.is_alphabetic()) {
        return false;
    }
    // Acronyms (all capitals).
    if tok.chars().all(|c| !c.is_lowercase()) {
        return false;
    }
    // camelCase / PascalCase identifiers (a capital after a lowercase).
    let mut prev_lower = false;
    for c in tok.chars() {
        if c.is_uppercase() && prev_lower {
            return false;
        }
        prev_lower = c.is_lowercase();
    }
    // Paths, addresses and file names.
    if matches!(prev, Some('@' | '/' | '\\' | '#' | '$' | '%' | '~')) {
        return false;
    }
    if prev == Some('.') && prev2.is_some_and(|c| c.is_alphanumeric()) {
        return false;
    }
    if next == Some(':') && next2 == Some('/') {
        return false;
    }
    if matches!(next, Some('@' | '/' | '\\'))
        || (next == Some('.') && next2.is_some_and(|c| c.is_alphanumeric()))
    {
        return false;
    }
    true
}

/// Kinds of source files whose comments and strings are checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeKind {
    line_comment: &'static [&'static str],
    block: Option<(&'static str, &'static str)>,
    single_quote_strings: bool,
    comments: bool,
}

/// Comment and string syntax of a file extension; `None` for plain text
/// (checked entirely).
pub fn code_kind(ext: &str) -> Option<CodeKind> {
    let ext = ext.to_ascii_lowercase();
    let slash = |single: bool| CodeKind {
        line_comment: &["//"],
        block: Some(("/*", "*/")),
        single_quote_strings: single,
        comments: true,
    };
    Some(match ext.as_str() {
        "rs" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "cs" | "java" | "kt" | "swift"
        | "scala" | "dart" | "go" => slash(false),
        "js" | "mjs" | "cjs" | "ts" | "jsx" | "tsx" | "php" => slash(true),
        "py" | "sh" | "bash" | "zsh" | "rb" | "pl" | "r" | "toml" | "yaml" | "yml" | "conf"
        | "cfg" | "ps1" | "psm1" | "mk" | "dockerfile" => CodeKind {
            line_comment: &["#"],
            block: None,
            single_quote_strings: true,
            comments: true,
        },
        "sql" | "lua" | "hs" => CodeKind {
            line_comment: &["--"],
            block: Some(("/*", "*/")),
            single_quote_strings: true,
            comments: true,
        },
        "ini" | "properties" => CodeKind {
            line_comment: &[";", "#"],
            block: None,
            single_quote_strings: false,
            comments: true,
        },
        "html" | "htm" | "xml" | "svg" | "xaml" | "csproj" => CodeKind {
            line_comment: &[],
            block: Some(("<!--", "-->")),
            single_quote_strings: false,
            comments: true,
        },
        "css" | "scss" | "less" => CodeKind {
            line_comment: &["//"],
            block: Some(("/*", "*/")),
            single_quote_strings: true,
            comments: true,
        },
        "json" | "jsonc" | "jsonl" | "ndjson" => CodeKind {
            line_comment: &["//"],
            block: Some(("/*", "*/")),
            single_quote_strings: false,
            comments: true,
        },
        _ => return None,
    })
}

/// Hook to replace the built-in region finder, e.g. with a syntax
/// highlighter's comment/string scopes: given the file path (if any) and
/// the text to check, returns the byte ranges (within `text`) that should
/// be spell checked, or `None` to use the built-in behaviour.
pub type RegionHook = fn(Option<&Path>, &str) -> Option<Vec<Range<usize>>>;

static HOOK: OnceLock<RegionHook> = OnceLock::new();

/// Installs the region hook (only the first call has effect).
pub fn set_region_hook(h: RegionHook) {
    let _ = HOOK.set(h);
}

/// Byte ranges of `text` to check for a file of kind `kind` (comments and
/// strings), looking at each line on its own plus block comments that
/// start and end within `text`.
pub fn code_regions(text: &str, kind: &CodeKind) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    let b = text.as_bytes();
    let mut i = 0;
    let n = b.len();
    let starts = |i: usize, pat: &str| b[i..].starts_with(pat.as_bytes());
    while i < n {
        if let Some((open, close)) = kind.block {
            if starts(i, open) {
                let body = i + open.len();
                let end = text[body..].find(close).map_or(n, |e| body + e);
                out.push(body..end);
                i = (end + close.len()).min(n);
                continue;
            }
        }
        if let Some(lc) = kind.line_comment.iter().find(|lc| starts(i, lc)) {
            let body = i + lc.len();
            let end = text[body..].find('\n').map_or(n, |e| body + e);
            out.push(body..end);
            i = end;
            continue;
        }
        let c = b[i];
        if c == b'"' || (c == b'\'' && kind.single_quote_strings) {
            let mut j = i + 1;
            while j < n && b[j] != c && b[j] != b'\n' {
                if b[j] == b'\\' {
                    j += 1;
                }
                j += 1;
            }
            let j = j.min(n);
            if j < n && b[j] == c {
                out.push(i + 1..j);
                i = j + 1;
            } else {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    // Keep ranges on character boundaries.
    out.retain(|r| {
        r.start <= r.end && text.is_char_boundary(r.start) && text.is_char_boundary(r.end)
    });
    out
}

/// Misspelled words of `text` as byte ranges. `path` selects code mode by
/// extension (comments and strings only); plain text is checked entirely.
pub fn find_misspellings(sp: &Speller, text: &str, path: Option<&Path>) -> Vec<Range<usize>> {
    let regions: Option<Vec<Range<usize>>> = HOOK.get().and_then(|h| h(path, text)).or_else(|| {
        let kind = code_kind(path?.extension()?.to_str()?)?;
        kind.comments.then(|| code_regions(text, &kind))
    });
    let mut out = Vec::new();
    let mut check = |range: Range<usize>| {
        for w in words(&text[range.clone()]) {
            let (a, b) = (range.start + w.start, range.start + w.end);
            if !sp.is_correct(&text[a..b]) {
                out.push(a..b);
            }
        }
    };
    match regions {
        Some(rs) => {
            for r in rs {
                check(r);
            }
        }
        None => check(0..text.len()),
    }
    out.sort_by_key(|r| r.start);
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speller(code: &str) -> Speller {
        Speller::load(code, None, None).unwrap()
    }

    #[test]
    fn english_and_spanish_dictionaries_work() {
        let en = speller("en_US");
        assert!(en.is_correct("house"));
        assert!(en.is_correct("don't"));
        assert!(!en.is_correct("hoose"));
        assert!(en.suggest("hoose").iter().any(|s| s == "house"));
        let es = speller("es_ES");
        assert!(es.is_correct("casa"));
        assert!(es.is_correct("Ñandú") || es.is_correct("ñandú"));
        assert!(!es.is_correct("kasa"));
        assert!(es.suggest("kasa").iter().any(|s| s == "casa"));
    }

    #[test]
    fn finds_misspellings_in_text() {
        let es = speller("es_ES");
        let text = "Esto es una prueba con una palabr mal escrita y bien.";
        let m = find_misspellings(&es, text, None);
        let bad: Vec<&str> = m.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(bad, vec!["palabr"]);
    }

    #[test]
    fn skips_identifiers_urls_and_acronyms() {
        let en = speller("en_US");
        let text = "camelCase snake_case HTTP see https://example.com/xyzzy user@exampl.com file.txt abc123 plainwrong";
        let m = find_misspellings(&en, text, None);
        let bad: Vec<&str> = m.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(bad, vec!["plainwrong"], "{bad:?}");
    }

    #[test]
    fn code_files_check_comments_and_strings_only() {
        let en = speller("en_US");
        let text = "let wrongvar = 1; // a commnt here\nlet s = \"strng value\"; /* blokc */\nfn qwzx() {}\n";
        let m = find_misspellings(&en, text, Some(Path::new("a.rs")));
        let bad: Vec<&str> = m.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(bad, vec!["commnt", "strng", "blokc"], "{bad:?}");
        // Plain text file: everything.
        let m = find_misspellings(&en, text, Some(Path::new("a.txt")));
        assert!(m.len() > 3);
    }

    #[test]
    fn user_dictionary_and_ignore() {
        let dir = std::env::temp_dir().join(format!("myedit-ft-spell-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let p = dir.join("en_US.txt");
        let mut en = Speller::load("en_US", None, Some(p.clone())).unwrap();
        assert!(!en.is_correct("myeditzz"));
        en.add_user_word("MyEditzz").unwrap();
        assert!(en.is_correct("myeditzz") && en.is_correct("MyEditzz"));
        let again = Speller::load("en_US", None, Some(p)).unwrap();
        assert!(again.is_correct("myeditzz"), "personal words persist");
        assert!(!en.is_correct("qqqwww"));
        en.ignore("qqqwww");
        assert!(en.is_correct("qqqwww"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_folder_languages() {
        let dir = std::env::temp_dir().join(format!("myedit-ft-lang-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("xx_TEST.aff"), "SET UTF-8\n").unwrap();
        fs::write(dir.join("xx_TEST.dic"), "2\nfoo\nbar\n").unwrap();
        let langs = languages(Some(&dir));
        assert!(langs.iter().any(|l| l.code == "xx_TEST" && l.user));
        assert!(langs.iter().any(|l| l.code == "es_ES" && !l.user));
        let sp = Speller::load("xx_TEST", Some(&dir), None).unwrap();
        assert!(sp.is_correct("foo") && !sp.is_correct("baz"));
        let _ = fs::remove_dir_all(&dir);
    }
}
