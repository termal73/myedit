//! Snippet files in the VS Code JSON format, so existing collections can be
//! reused as they are:
//!
//! ```jsonc
//! {
//!   // comments and trailing commas are allowed
//!   "Bucle for": {
//!     "prefix": ["for", "bucle"],
//!     "body": ["for ${1:i} in ${2:0..n} {", "\t$0", "}"],
//!     "description": "Bucle for",
//!     "scope": "rust,c"            // only in *.code-snippets files
//!   }
//! }
//! ```
//!
//! A file named `<lenguaje>.json` applies to that language id; a
//! `*.code-snippets` file applies to the languages in each entry's `scope`
//! (or to all of them).

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct SnippetDef {
    pub name: String,
    pub prefixes: Vec<String>,
    pub body: String,
    pub description: String,
    /// Language ids (empty: every language).
    pub languages: Vec<String>,
}

impl SnippetDef {
    pub fn applies_to(&self, lang: Option<&str>) -> bool {
        self.languages.is_empty()
            || lang.is_some_and(|l| self.languages.iter().any(|x| x == l || also(x, l)))
    }

    pub fn first_prefix(&self) -> &str {
        self.prefixes.first().map_or("", String::as_str)
    }
}

/// Languages that share snippets (`javascript` ones work in `typescript`...).
fn also(file_lang: &str, doc_lang: &str) -> bool {
    matches!(
        (file_lang, doc_lang),
        (
            "javascript",
            "typescript" | "javascriptreact" | "typescriptreact"
        ) | ("typescript", "typescriptreact")
            | ("c", "cpp")
            | ("json", "jsonc")
    )
}

/// Removes `//` and `/* */` comments and trailing commas (JSONC → JSON).
pub fn strip_jsonc(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut in_str = false;
    let mut last = 0;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' => {
                in_str = true;
                i += 1;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                out.push_str(&src[last..i]);
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                last = i;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                out.push_str(&src[last..i]);
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                last = i;
            }
            _ => i += 1,
        }
    }
    out.push_str(&src[last.min(src.len())..]);
    // Trailing commas: ",  }" / ",\n]" outside strings.
    let b = out.as_bytes();
    let mut res = String::with_capacity(out.len());
    let mut in_str = false;
    let mut i = 0;
    let mut seg = 0;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
        } else if c == b'"' {
            in_str = true;
        } else if c == b',' {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < b.len() && (b[j] == b'}' || b[j] == b']') {
                res.push_str(&out[seg..i]);
                seg = i + 1;
            }
        }
        i += 1;
    }
    res.push_str(&out[seg.min(out.len())..]);
    res
}

fn strings(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Parses a snippet file. `language` is the language of a `<lang>.json`
/// file (`None` for `.code-snippets`, where each entry's `scope` decides).
pub fn parse(src: &str, language: Option<&str>) -> Result<Vec<SnippetDef>, String> {
    let v: Value = serde_json::from_str(&strip_jsonc(src.trim_start_matches('\u{feff}')))
        .map_err(|e| format!("JSON no válido: {e}"))?;
    let obj = v
        .as_object()
        .ok_or("el archivo debe ser un objeto JSON con un fragmento por clave")?;
    let mut out = Vec::new();
    for (name, e) in obj {
        let body = match e.get("body") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n"),
            _ => continue,
        };
        let mut prefixes = strings(e.get("prefix"));
        prefixes.retain(|p| !p.is_empty());
        let languages = match language {
            Some(l) => vec![l.to_string()],
            None => e
                .get("scope")
                .and_then(Value::as_str)
                .map(|s| {
                    s.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
        };
        out.push(SnippetDef {
            name: name.clone(),
            prefixes,
            body,
            description: strings(e.get("description")).join("\n"),
            languages,
        });
    }
    Ok(out)
}

/// Serializes snippets of one `<lang>.json` file (bodies as line arrays,
/// like VS Code writes them).
pub fn to_json(defs: &[SnippetDef], with_scope: bool) -> String {
    let mut m = Map::new();
    for d in defs {
        let lines: Vec<&str> = d.body.split('\n').collect();
        let body = if lines.len() == 1 {
            json!(d.body)
        } else {
            json!(lines)
        };
        let prefix = if d.prefixes.len() == 1 {
            json!(d.prefixes[0])
        } else {
            json!(d.prefixes)
        };
        let mut e = Map::new();
        e.insert("prefix".into(), prefix);
        e.insert("body".into(), body);
        if !d.description.is_empty() {
            e.insert("description".into(), json!(d.description));
        }
        if with_scope && !d.languages.is_empty() {
            e.insert("scope".into(), json!(d.languages.join(",")));
        }
        m.insert(d.name.clone(), Value::Object(e));
    }
    serde_json::to_string_pretty(&Value::Object(m)).unwrap_or_else(|_| "{}".into()) + "\n"
}

/// Where a snippet came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Shipped with the editor (read-only).
    BuiltIn,
    /// A user file (editable).
    User(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub def: SnippetDef,
    pub origin: Origin,
}

/// Original snippets shipped with My Edit: (file name, content).
pub const BUILT_IN: &[(&str, &str)] = &[
    (
        "global.code-snippets",
        include_str!("../snippets/global.code-snippets"),
    ),
    ("rust.json", include_str!("../snippets/rust.json")),
    ("python.json", include_str!("../snippets/python.json")),
    (
        "javascript.json",
        include_str!("../snippets/javascript.json"),
    ),
    ("c.json", include_str!("../snippets/c.json")),
    ("html.json", include_str!("../snippets/html.json")),
    ("markdown.json", include_str!("../snippets/markdown.json")),
];

fn language_of_file(name: &str) -> Option<Option<String>> {
    if name.ends_with(".code-snippets") {
        Some(None)
    } else {
        name.strip_suffix(".json")
            .map(|l| Some(l.to_ascii_lowercase()))
    }
}

/// Every snippet: built-in and from the user folder. Problems reading
/// user files are returned as messages (the rest still load).
pub fn load_all(user_dir: Option<&Path>) -> (Vec<Entry>, Vec<String>) {
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for (name, src) in BUILT_IN {
        let lang = language_of_file(name).flatten();
        match parse(src, lang.as_deref()) {
            Ok(v) => out.extend(v.into_iter().map(|def| Entry {
                def,
                origin: Origin::BuiltIn,
            })),
            Err(e) => errors.push(format!("{name} (integrado): {e}")),
        }
    }
    let Some(dir) = user_dir else {
        return (out, errors);
    };
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (out, errors);
    };
    let mut files: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    files.sort();
    for p in files {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(lang) = language_of_file(&name) else {
            continue;
        };
        match std::fs::read_to_string(&p) {
            Ok(src) => match parse(&src, lang.as_deref()) {
                Ok(v) => out.extend(v.into_iter().map(|def| Entry {
                    def,
                    origin: Origin::User(p.clone()),
                })),
                Err(e) => errors.push(format!("{name}: {e}")),
            },
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    (out, errors)
}

/// Saves (adds or replaces by `old_name`) a snippet in the user file for
/// its language (`<lang>.json`, or `usuario.code-snippets` without one).
/// Returns the file written.
pub fn save_user(
    dir: &Path,
    def: &SnippetDef,
    old: Option<(&Path, &str)>,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    if let Some((file, name)) = old {
        remove_user(file, name)?;
    }
    let (file, scoped) = match def.languages.as_slice() {
        [one] => (dir.join(format!("{one}.json")), false),
        _ => (dir.join("usuario.code-snippets"), true),
    };
    let lang = if scoped {
        None
    } else {
        def.languages.first().cloned()
    };
    let mut defs = match std::fs::read_to_string(&file) {
        Ok(s) => parse(&s, lang.as_deref()).map_err(std::io::Error::other)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    defs.retain(|d| d.name != def.name);
    defs.push(def.clone());
    write_atomic(&file, &to_json(&defs, scoped))?;
    Ok(file)
}

/// Removes the snippet `name` from a user file.
pub fn remove_user(file: &Path, name: &str) -> std::io::Result<()> {
    let src = match std::fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let fname = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lang = language_of_file(&fname).flatten();
    let scoped = lang.is_none();
    let mut defs = parse(&src, lang.as_deref()).map_err(std::io::Error::other)?;
    defs.retain(|d| d.name != name);
    write_atomic(file, &to_json(&defs, scoped))
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp-myedit");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonc_comments_and_trailing_commas() {
        let src = "{\n // c\n \"a\": { \"prefix\": \"x\", \"body\": [\"1 // no comment\", \"/* no */\",], /* c */ },\n}";
        let v = parse(src, Some("rust")).unwrap();
        assert_eq!(v[0].body, "1 // no comment\n/* no */");
        assert_eq!(v[0].languages, ["rust"]);
    }

    #[test]
    fn vscode_shapes_and_scopes() {
        let src = r#"{"Log": {"prefix": ["log", "cl"], "body": "console.log($1);", "scope": "javascript, typescript", "description": ["a", "b"]},
                     "Sin cuerpo": {"prefix": "z"}}"#;
        let v = parse(src, None).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].prefixes, ["log", "cl"]);
        assert_eq!(v[0].description, "a\nb");
        assert!(v[0].applies_to(Some("typescript")));
        assert!(!v[0].applies_to(Some("rust")));
        assert!(!v[0].applies_to(None));
        assert!(parse("[1]", None).is_err());
    }

    #[test]
    fn built_ins_parse() {
        let (all, errors) = load_all(None);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(all.len() >= 20);
        for e in &all {
            assert!(!e.def.prefixes.is_empty(), "{}", e.def.name);
        }
        // JavaScript snippets also apply to TypeScript; C ones to C++.
        assert!(all
            .iter()
            .any(|e| e.def.applies_to(Some("typescript")) && !e.def.languages.is_empty()));
        assert!(all
            .iter()
            .any(|e| e.def.applies_to(Some("cpp")) && !e.def.languages.is_empty()));
    }

    #[test]
    fn user_files_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let def = SnippetDef {
            name: "Saludo".into(),
            prefixes: vec!["hola".into()],
            body: "println!(\"hola {}\", ${1:nombre});\n$0".into(),
            description: "Imprime un saludo".into(),
            languages: vec!["rust".into()],
        };
        let f = save_user(d.path(), &def, None).unwrap();
        assert_eq!(f, d.path().join("rust.json"));
        let mut d2 = def.clone();
        d2.name = "Saludo 2".into();
        d2.languages.clear();
        let g = save_user(d.path(), &d2, None).unwrap();
        assert!(g.ends_with("usuario.code-snippets"));
        let (all, errors) = load_all(Some(d.path()));
        assert!(errors.is_empty());
        let mine: Vec<_> = all.iter().filter(|e| e.origin != Origin::BuiltIn).collect();
        assert_eq!(mine.len(), 2);
        assert_eq!(mine[0].def, def);
        // Rename by editing.
        let mut d3 = def.clone();
        d3.name = "Saludo editado".into();
        save_user(d.path(), &d3, Some((&f, "Saludo"))).unwrap();
        let (all, _) = load_all(Some(d.path()));
        assert!(all.iter().any(|e| e.def.name == "Saludo editado"));
        assert!(!all.iter().any(|e| e.def.name == "Saludo"));
        remove_user(&f, "Saludo editado").unwrap();
        let (all, _) = load_all(Some(d.path()));
        assert!(!all.iter().any(|e| e.def.name == "Saludo editado"));
    }
}
