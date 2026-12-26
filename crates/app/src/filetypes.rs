//! File-type configurations (0.8.0): named sets of defaults associated
//! with file extensions or names, kept in `settings.json`
//! (`"file_types"`). A tab whose file matches a type gets its tab width,
//! tab key behaviour and word wrap while it has that file, its
//! highlighting language when it opens (unless the user chose one), and
//! its encoding and line ending as defaults: the encoding for files
//! without a byte-order mark, both for empty files and new documents.
//! Unset fields keep the general settings.

use serde::{Deserialize, Deserializer, Serialize};

/// One file type.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileType {
    pub name: String,
    /// Extensions without the dot, or whole file names (`Makefile`),
    /// separated by spaces, commas or semicolons; `*.` prefixes allowed.
    pub extensions: String,
    #[serde(deserialize_with = "lenient")]
    pub tab_width: Option<u32>,
    #[serde(deserialize_with = "lenient")]
    pub insert_spaces: Option<bool>,
    #[serde(deserialize_with = "lenient")]
    pub wrap: Option<bool>,
    /// Highlighting language id (`"rust"`, `"markdown"`...).
    #[serde(deserialize_with = "lenient")]
    pub syntax: Option<String>,
    /// Encoding name (`"UTF-8"`, `"Windows-1252"`, `"Shift_JIS"`...).
    #[serde(deserialize_with = "lenient")]
    pub encoding: Option<String>,
    /// `"crlf"`, `"lf"` or `"cr"`.
    #[serde(deserialize_with = "lenient")]
    pub eol: Option<String>,
}

fn lenient<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(T::deserialize(v).unwrap_or_default())
}

/// A list of file types, tolerant of bad entries (they are dropped).
pub fn lenient_list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<FileType>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|i| FileType::deserialize(i).ok())
            .collect(),
        _ => Vec::new(),
    })
}

impl FileType {
    /// The extensions / names of the type, lower case, without `*.` or
    /// a leading dot.
    pub fn patterns(&self) -> Vec<String> {
        self.extensions
            .split([' ', ',', ';', '\t'])
            .map(|p| {
                p.trim()
                    .trim_start_matches('*')
                    .trim_start_matches('.')
                    .to_lowercase()
            })
            .filter(|p| !p.is_empty())
            .collect()
    }

    /// True if the file name `name` belongs to this type: its extension
    /// (the last one, or a compound one such as `tar.gz`) or the whole
    /// name is one of the patterns.
    pub fn matches(&self, name: &str) -> bool {
        let lower = name.to_lowercase();
        self.patterns().iter().any(|p| {
            lower == *p || {
                let dotted = format!(".{p}");
                lower.ends_with(&dotted) && lower.len() > dotted.len()
            }
        })
    }

    /// Tab width in range (1-16), if set.
    pub fn tab_width(&self) -> Option<u32> {
        self.tab_width.map(|w| w.clamp(1, 16))
    }

    pub fn line_ending(&self) -> Option<myedit_core::LineEnding> {
        use myedit_core::LineEnding;
        match self.eol.as_deref()?.to_ascii_lowercase().as_str() {
            "crlf" => Some(LineEnding::CrLf),
            "lf" => Some(LineEnding::Lf),
            "cr" => Some(LineEnding::Cr),
            _ => None,
        }
    }

    pub fn encoding(&self) -> Option<myedit_core::Encoding> {
        crate::session::encoding_by_name(self.encoding.as_deref()?)
    }
}

/// Index of the first type of `types` that `path`'s file name matches.
pub fn type_for(types: &[FileType], path: &std::path::Path) -> Option<usize> {
    let name = path.file_name()?.to_string_lossy();
    types.iter().position(|t| t.matches(&name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn ty(name: &str, ext: &str) -> FileType {
        FileType {
            name: name.into(),
            extensions: ext.into(),
            ..Default::default()
        }
    }

    #[test]
    fn extensions_and_names_match() {
        let types = vec![
            ty("Markdown", "md; *.markdown,.MKD"),
            ty("Make", "Makefile mk"),
            ty("Archivos", "tar.gz"),
        ];
        let at = |p: &str| type_for(&types, Path::new(p));
        assert_eq!(at("C:/x/README.md"), Some(0));
        assert_eq!(at("notas.MARKDOWN"), Some(0));
        assert_eq!(at("a.mkd"), Some(0));
        assert_eq!(at("/src/Makefile"), Some(1));
        assert_eq!(at("rules.mk"), Some(1));
        assert_eq!(at("x.tar.gz"), Some(2));
        assert_eq!(at("md"), Some(0), "a whole name");
        assert_eq!(at(".md"), None, "a hidden file named .md has no extension");
        assert_eq!(at("x.txt"), None);
        assert_eq!(at("xmd"), None);
        assert_eq!(types[0].patterns(), ["md", "markdown", "mkd"]);
    }

    #[test]
    fn values_and_lenient_parsing() {
        let t: FileType = serde_json::from_str(
            r#"{"name": "Py", "extensions": "py", "tab_width": 40, "insert_spaces": true,
                "wrap": "x", "syntax": "python", "encoding": "UTF-8", "eol": "LF"}"#,
        )
        .unwrap();
        assert_eq!(t.tab_width(), Some(16));
        assert_eq!(t.wrap, None, "a bad value is unset");
        assert_eq!(t.line_ending(), Some(myedit_core::LineEnding::Lf));
        assert_eq!(t.encoding(), Some(myedit_core::Encoding::Utf8));
        #[derive(Deserialize)]
        struct S {
            #[serde(deserialize_with = "lenient_list")]
            l: Vec<FileType>,
        }
        let s: S = serde_json::from_str(r#"{"l": [{"name": "a"}, 3, {"name": "b"}]}"#).unwrap();
        assert_eq!(s.l.len(), 2);
        let s: S = serde_json::from_str(r#"{"l": "x"}"#).unwrap();
        assert!(s.l.is_empty());
    }
}
