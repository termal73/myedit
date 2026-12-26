//! Include / exclude glob lists.

use std::path::Path;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

/// A list of globs: patterns without `/` match a file or folder name,
/// the others the path relative to the root (with `/` separators).
pub struct Globs {
    names: GlobSet,
    paths: GlobSet,
    empty: bool,
}

fn build(pats: &[String]) -> Result<GlobSet, String> {
    let mut b = GlobSetBuilder::new();
    for p in pats {
        let g = GlobBuilder::new(p)
            .case_insensitive(cfg!(windows))
            .literal_separator(false)
            .build()
            .map_err(|e| format!("Patrón no válido «{p}»: {e}"))?;
        b.add(g);
    }
    b.build().map_err(|e| e.to_string())
}

impl Globs {
    pub fn parse(list: &str) -> Result<Globs, String> {
        let (mut names, mut paths) = (Vec::new(), Vec::new());
        for raw in list.split([';', ',', '\n', '\r']) {
            let p = raw.trim().replace('\\', "/");
            let p = p.trim_end_matches('/');
            if p.is_empty() {
                continue;
            }
            if p.contains('/') {
                let p = p.trim_start_matches("./").trim_start_matches('/');
                paths.push(p.to_string());
                paths.push(format!("{p}/**"));
            } else {
                names.push(p.to_string());
            }
        }
        Ok(Globs {
            empty: names.is_empty() && paths.is_empty(),
            names: build(&names)?,
            paths: build(&paths)?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// Whether `name` (last component) or `rel` (relative path) matches.
    pub fn matches(&self, name: &str, rel: &Path) -> bool {
        if self.empty {
            return false;
        }
        if self.names.is_match(name) {
            return true;
        }
        let rel = rel.to_string_lossy().replace('\\', "/");
        self.paths.is_match(rel.as_str())
    }
}
