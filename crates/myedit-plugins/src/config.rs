//! Plug-in configuration (`%APPDATA%\MyEdit\plugins\config.json`): whether
//! plug-ins load at all, the folder they load from and which ones are on.
//! The DLLs are never copied: they load in place from the user's own
//! installation folder.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Plug-ins known to work in this version (phases 1-5). All of them start
/// disabled, like any other found in the folder.
pub const SUPPORTED: [&str; 9] = [
    "WordCount",
    "Search",
    "OpenDocuments",
    "Explorer",
    "WebPreview",
    "WordComplete",
    "Snippets",
    "Projects",
    "CommitList",
];

/// Status of each installed plug-in in this version, for the manager.
pub fn support_note(stem: &str) -> &'static str {
    match stem.to_ascii_lowercase().as_str() {
        "wordcount" | "search" | "opendocuments" | "projects" => "Compatible",
        "explorer" => "Compatible (sin ejecutar macros de EmEditor)",
        "webpreview" => "Compatible (necesita Microsoft Edge WebView2)",
        "wordcomplete" => "Compatible",
        "snippets" => "Compatible (los fragmentos de macro no están disponibles)",
        "commitlist" => "Compatible (comparar revisiones aún no disponible)",
        _ => "Desconocido: puede no funcionar",
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginConfig {
    /// Master switch.
    pub enabled: bool,
    /// Plug-in folder; `None` = the EmEditor installation's `PlugIns`.
    pub folder: Option<PathBuf>,
    /// Per-DLL override (`"WordCount.dll": true`); missing entries use the
    /// default: off. Only the user turns a plug-in on (it is code that runs
    /// inside the editor, and a file name proves nothing about it).
    pub plugins: BTreeMap<String, bool>,
    /// Read settings a plug-in has never saved in My Edit from EmEditor's
    /// own registry key (read-only; that key is never written).
    pub import_emeditor_settings: bool,
}

impl Default for PluginConfig {
    fn default() -> Self {
        PluginConfig {
            enabled: true,
            folder: None,
            plugins: BTreeMap::new(),
            import_emeditor_settings: true,
        }
    }
}

impl PluginConfig {
    pub fn load(path: &Path) -> PluginConfig {
        fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(d) = path.parent() {
            fs::create_dir_all(d)?;
        }
        let tmp = path.with_extension("json.tmp");
        fs::write(
            &tmp,
            serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?,
        )?;
        fs::rename(tmp, path)
    }

    /// Whether the DLL `file` (e.g. `WordCount.dll`) should load.
    pub fn is_enabled(&self, file: &str) -> bool {
        let key = self
            .plugins
            .keys()
            .find(|k| k.eq_ignore_ascii_case(file))
            .cloned();
        match key.and_then(|k| self.plugins.get(&k).copied()) {
            Some(on) => on,
            None => false,
        }
    }

    pub fn set_enabled(&mut self, file: &str, on: bool) {
        self.plugins.retain(|k, _| !k.eq_ignore_ascii_case(file));
        self.plugins.insert(file.to_owned(), on);
    }

    /// The folder to scan: the configured one, else the default.
    pub fn plugin_folder(&self) -> Option<PathBuf> {
        self.folder.clone().or_else(default_plugin_folder)
    }
}

/// The EmEditor installation folder, if one is found: the user install
/// (`%LOCALAPPDATA%\Programs\EmEditor`), then `%ProgramFiles%\EmEditor`.
pub fn default_emeditor_root() -> Option<PathBuf> {
    let candidates = [
        std::env::var_os("LOCALAPPDATA")
            .map(|d| PathBuf::from(d).join("Programs").join("EmEditor")),
        std::env::var_os("ProgramFiles").map(|d| PathBuf::from(d).join("EmEditor")),
        std::env::var_os("ProgramW6432").map(|d| PathBuf::from(d).join("EmEditor")),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|p| p.join("PlugIns").is_dir())
}

pub fn default_plugin_folder() -> Option<PathBuf> {
    default_emeditor_root().map(|r| r.join("PlugIns"))
}

/// The EmEditor root that owns a plug-in folder (its parent when the
/// folder is `...\PlugIns` next to the `mui` resources), else the default.
pub fn emeditor_root_for(folder: &Path) -> Option<PathBuf> {
    folder
        .parent()
        .filter(|p| p.join("mui").is_dir())
        .map(Path::to_path_buf)
        .or_else(default_emeditor_root)
}

/// Candidate plug-in DLLs of a folder (not recursive; localisation DLLs
/// `*_loc.dll` excluded), sorted by name.
pub fn discover(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out: Vec<PathBuf> = fs::read_dir(folder)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll"))
                && !p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.to_ascii_lowercase().ends_with("_loc"))
        })
        .collect();
    out.sort_by_key(|p| p.file_name().map(|n| n.to_ascii_lowercase()));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugins_start_disabled() {
        let mut c = PluginConfig::default();
        assert!(!c.is_enabled("WordCount.dll"));
        assert!(!c.is_enabled("search.DLL"));
        assert!(!c.is_enabled("Otro.dll"));
        c.set_enabled("otro.dll", true);
        c.set_enabled("WORDCOUNT.dll", false);
        assert!(c.is_enabled("Otro.dll"));
        assert!(!c.is_enabled("WordCount.dll"));
        let json = serde_json::to_string(&c).unwrap();
        let back: PluginConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, c);
        let partial: PluginConfig = serde_json::from_str(r#"{"enabled":false}"#).unwrap();
        assert!(!partial.enabled && partial.import_emeditor_settings);
    }

    #[test]
    fn discovery_skips_localisation_dlls() {
        let dir = std::env::temp_dir().join(format!("myedit-discover-{}", std::process::id()));
        fs::create_dir_all(dir.join("mui")).unwrap();
        for f in ["B.dll", "a.dll", "A_loc.dll", "notes.txt"] {
            fs::write(dir.join(f), b"x").unwrap();
        }
        let names: Vec<String> = discover(&dir)
            .unwrap()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.dll", "B.dll"]);
        let _ = fs::remove_dir_all(dir);
    }
}
