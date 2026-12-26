//! The macro list ("Mis macros"): the user folder (default
//! `%APPDATA%\MyEdit\Macros`, Linux `~/.config/myedit/Macros`), optionally
//! EmEditor's `Macros` folder, and the macro settings in `macros.json`
//! next to `settings.json` (folders, timeout, undo, the macros run when a
//! document is opened or saved).
//!
//! Each macro becomes a dynamic command of the registry (`macro.user.<name>`
//! / `macro.emeditor.<name>`), so it shows in the palette and can get a
//! shortcut in "Atajos de teclado".

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

/// File of the macro settings, in the config folder.
pub const CONFIG_FILE: &str = "macros.json";
/// The recorder writes here (in the user folder); it becomes the current
/// macro.
pub const RECORDED_FILE: &str = "Grabada.jsee";

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroConfig {
    /// User folder (`None`: the default one).
    #[serde(default)]
    pub folder: Option<PathBuf>,
    /// EmEditor's `Macros` folder, listed after the user's macros.
    #[serde(default)]
    pub emeditor_folder: Option<PathBuf>,
    /// Seconds before a macro is stopped (0 = no limit).
    #[serde(default)]
    pub timeout_secs: u64,
    /// The edits of a run are one undo step per document.
    #[serde(default = "yes")]
    pub one_undo: bool,
    /// Macros (full paths) run after a document is opened.
    #[serde(default)]
    pub on_open: Vec<PathBuf>,
    /// Macros (full paths) run after a document is saved.
    #[serde(default)]
    pub on_save: Vec<PathBuf>,
    /// The current macro ("Ejecutar").
    #[serde(default)]
    pub current: Option<PathBuf>,
}

impl Default for MacroConfig {
    fn default() -> Self {
        MacroConfig {
            folder: None,
            emeditor_folder: None,
            timeout_secs: 0,
            one_undo: true,
            on_open: Vec::new(),
            on_save: Vec::new(),
            current: None,
        }
    }
}

fn config_path() -> Option<PathBuf> {
    crate::settings::config_dir().map(|d| d.join(CONFIG_FILE))
}

impl MacroConfig {
    pub fn load() -> MacroConfig {
        config_path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let p = config_path().ok_or("No hay carpeta de configuración")?;
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let json = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, json)
            .and_then(|_| std::fs::rename(&tmp, &p))
            .map_err(|e| format!("No se pudo guardar {}: {e}", p.display()))
    }

    /// The user folder actually used.
    pub fn user_folder(&self) -> Option<PathBuf> {
        self.folder
            .clone()
            .or_else(|| crate::settings::config_dir().map(|d| d.join("Macros")))
    }
}

/// EmEditor's `Macros` folder if it is installed (for "Usar la carpeta de
/// EmEditor").
pub fn detect_emeditor_folder() -> Option<PathBuf> {
    let mut cands = Vec::new();
    if let Some(l) = std::env::var_os("LOCALAPPDATA") {
        cands.push(
            PathBuf::from(l)
                .join("Programs")
                .join("EmEditor")
                .join("Macros"),
        );
    }
    for v in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(p) = std::env::var_os(v) {
            cands.push(PathBuf::from(p).join("EmEditor").join("Macros"));
        }
    }
    cands.into_iter().find(|p| p.is_dir())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    User,
    EmEditor,
}

/// One macro of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Command id (`macro.user.suma`).
    pub id: &'static str,
    /// Palette / menu name (`Macro: Suma`).
    pub name: &'static str,
    pub path: PathBuf,
    pub origin: Origin,
}

impl Entry {
    pub fn label(&self) -> String {
        let stem = self
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        match self.origin {
            Origin::User => stem,
            Origin::EmEditor => format!("{stem} (EmEditor)"),
        }
    }
}

/// Interns strings for `&'static str` command ids and names (each distinct
/// string leaks once, whatever the number of rescans).
fn intern(s: String) -> &'static str {
    static POOL: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let mut pool = POOL.get_or_init(Default::default).lock().unwrap();
    if let Some(v) = pool.get(&s) {
        return v;
    }
    let v: &'static str = Box::leak(s.clone().into_boxed_str());
    pool.insert(s, v);
    v
}

/// `Suma de columna.jsee` -> `suma_de_columna`.
pub fn slug(stem: &str) -> String {
    let mut out = String::new();
    for c in stem.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() {
        "macro".into()
    } else {
        out
    }
}

fn is_macro(p: &Path) -> bool {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|e| e == "jsee" || e == "js")
}

/// Lists the macros of the folders (sorted by name, ids unique).
pub fn scan(user: Option<&Path>, emeditor: Option<&Path>) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for (dir, origin) in [(user, Origin::User), (emeditor, Origin::EmEditor)] {
        let Some(dir) = dir else { continue };
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && is_macro(p))
            .collect();
        files.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
        for path in files {
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let prefix = match origin {
                Origin::User => "macro.user.",
                Origin::EmEditor => "macro.emeditor.",
            };
            let base = format!("{prefix}{}", slug(&stem));
            let mut id = base.clone();
            let mut n = 2;
            while out.iter().any(|e| e.id == id) {
                id = format!("{base}_{n}");
                n += 1;
            }
            let mut e = Entry {
                id: intern(id),
                name: "",
                path,
                origin,
            };
            e.name = intern(format!("Macro: {}", e.label()));
            out.push(e);
        }
    }
    out
}

fn list() -> &'static Mutex<Option<Vec<Entry>>> {
    static LIST: OnceLock<Mutex<Option<Vec<Entry>>>> = OnceLock::new();
    LIST.get_or_init(|| Mutex::new(None))
}

/// The macro list (scanned on first use; empty in unit tests so the
/// registry, and docs/keymap.md, do not depend on the machine).
pub fn entries() -> Vec<Entry> {
    let mut l = list().lock().unwrap();
    if l.is_none() {
        *l = Some(if cfg!(test) {
            Vec::new()
        } else {
            let c = MacroConfig::load();
            scan(c.user_folder().as_deref(), c.emeditor_folder.as_deref())
        });
    }
    l.clone().unwrap_or_default()
}

/// Scans the folders again (the registry must be rebuilt afterwards).
pub fn rescan(c: &MacroConfig) -> Vec<Entry> {
    let v = scan(c.user_folder().as_deref(), c.emeditor_folder.as_deref());
    *list().lock().unwrap() = Some(v.clone());
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_listed_with_unique_ids() {
        let dir = std::env::temp_dir().join(format!("myedit-macros-lib-{}", std::process::id()));
        let u = dir.join("u");
        let e = dir.join("e");
        std::fs::create_dir_all(&u).unwrap();
        std::fs::create_dir_all(&e).unwrap();
        std::fs::write(u.join("Suma de columna.jsee"), "").unwrap();
        std::fs::write(u.join("suma de columna.js"), "").unwrap();
        std::fs::write(u.join("nota.txt"), "").unwrap();
        std::fs::write(e.join("Sum.jsee"), "").unwrap();
        let l = scan(Some(&u), Some(&e));
        let ids: Vec<&str> = l.iter().map(|e| e.id).collect();
        assert_eq!(
            ids,
            [
                "macro.user.suma_de_columna",
                "macro.user.suma_de_columna_2",
                "macro.emeditor.sum"
            ]
        );
        assert_eq!(l[2].name, "Macro: Sum (EmEditor)");
        assert!(std::ptr::eq(intern("x.y".into()), intern("x.y".into())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_defaults() {
        let c: MacroConfig = serde_json::from_str("{}").unwrap();
        assert!(c.one_undo);
        assert_eq!(c.timeout_secs, 0);
        assert_eq!(slug("¡Hola, Mundo!"), "hola_mundo");
    }
}
