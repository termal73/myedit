//! Settings of the file / session / workspace features, stored under the
//! `"workspace"` key of `settings.json` (see `settings.rs`). Every field is
//! lenient: a value this version does not understand falls back to its
//! default without resetting the others, and unknown keys are kept.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

/// Recent folders kept (pinned ones do not count).
pub const MAX_RECENT_FOLDERS: usize = 12;
/// Recently closed tabs remembered for "Reabrir pestaña cerrada".
pub const MAX_CLOSED: usize = 20;
/// Recent workspace files.
pub const MAX_RECENT_WORKSPACES: usize = 8;

fn lenient<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(T::deserialize(v).unwrap_or_default())
}

fn lenient_paths<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<PathBuf>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|i| PathBuf::deserialize(i).ok())
            .collect(),
        _ => Vec::new(),
    })
}

macro_rules! lenient_default {
    ($name:ident, $t:ty, $v:expr) => {
        fn $name<'de, D: Deserializer<'de>>(d: D) -> Result<$t, D::Error> {
            let v = serde_json::Value::deserialize(d)?;
            Ok(<$t>::deserialize(v).unwrap_or($v))
        }
    };
}
lenient_default!(lenient_true, bool, true);
lenient_default!(lenient_autosave, u32, DEFAULT_AUTOSAVE_SECS);
lenient_default!(lenient_clip_max, u32, DEFAULT_CLIP_ENTRIES);
lenient_default!(lenient_autosave_files, u32, DEFAULT_AUTOSAVE_FILES_MIN);
lenient_default!(lenient_date_format, String, DEFAULT_DATE_FORMAT.to_string());

pub const DEFAULT_AUTOSAVE_SECS: u32 = 15;
pub const DEFAULT_AUTOSAVE_FILES_MIN: u32 = 5;
pub const DEFAULT_CLIP_ENTRIES: u32 = 25;
pub const DEFAULT_DATE_FORMAT: &str = "%d/%m/%Y %H:%M";

/// Line ending of new documents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NewEol {
    /// CRLF on Windows, LF elsewhere.
    #[default]
    System,
    CrLf,
    Lf,
}

/// Where "Copias de seguridad" go before a file is overwritten.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackupMode {
    #[default]
    Off,
    /// `nombre.ext.bak` next to the file.
    SameFolder,
    /// `nombre.ext.AAAA-MM-DDTHHMMSS.bak` in [`WorkspaceSettings::backup_dir`].
    Folder,
}

/// An external tool (Herramientas › Herramientas externas).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalTool {
    pub name: String,
    /// Program to run.
    pub command: String,
    /// Arguments; `$(Path)`, `$(Dir)`, `$(FileName)`, `$(SelText)`,
    /// `$(Line)`, `$(Col)` are replaced. Quotes group words.
    pub args: String,
    /// Working folder (empty: the document's folder).
    pub cwd: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceSettings {
    /// Reopen the tabs of the last session at startup.
    #[serde(deserialize_with = "lenient_true")]
    pub restore_session: bool,
    /// Closing the window keeps unsaved changes for the next start instead
    /// of asking to save them ("salida rápida").
    #[serde(deserialize_with = "lenient_true")]
    pub hot_exit: bool,
    /// Seconds between recovery saves of unsaved changes (0: never).
    #[serde(deserialize_with = "lenient_autosave")]
    pub autosave_secs: u32,
    /// Save modified files with a name to disk automatically.
    #[serde(deserialize_with = "lenient")]
    pub autosave_files: bool,
    /// Minutes between automatic saves of files.
    #[serde(deserialize_with = "lenient_autosave_files")]
    pub autosave_files_min: u32,
    #[serde(deserialize_with = "lenient_paths")]
    pub pinned_files: Vec<PathBuf>,
    #[serde(deserialize_with = "lenient_paths")]
    pub recent_folders: Vec<PathBuf>,
    #[serde(deserialize_with = "lenient_paths")]
    pub pinned_folders: Vec<PathBuf>,
    #[serde(deserialize_with = "lenient_paths")]
    pub recent_workspaces: Vec<PathBuf>,
    /// Entries of the clipboard history.
    #[serde(deserialize_with = "lenient_clip_max")]
    pub clipboard_entries: u32,
    /// Copy the selection to the clipboard as soon as it is made.
    #[serde(deserialize_with = "lenient")]
    pub auto_copy: bool,
    /// `strftime`-like format of "Insertar fecha y hora".
    #[serde(deserialize_with = "lenient_date_format")]
    pub date_format: String,
    #[serde(deserialize_with = "lenient")]
    pub new_eol: NewEol,
    /// Encoding names offered by reopen / convert / save as (empty: the
    /// built-in list).
    #[serde(deserialize_with = "lenient")]
    pub encodings: Vec<String>,
    #[serde(deserialize_with = "lenient")]
    pub backup: BackupMode,
    #[serde(deserialize_with = "lenient")]
    pub backup_dir: Option<PathBuf>,
    /// Reload files changed on disk when they have no unsaved changes.
    #[serde(deserialize_with = "lenient")]
    pub auto_reload: bool,
    /// Warn on open about NUL bytes, invalid UTF-8 and mixed line endings.
    #[serde(deserialize_with = "lenient_true")]
    pub open_warnings: bool,
    /// Show how long saves and indexing took in the status bar.
    #[serde(deserialize_with = "lenient")]
    pub show_durations: bool,
    /// Forward files opened while My Edit is running to that window.
    #[serde(deserialize_with = "lenient_true")]
    pub single_instance: bool,
    #[serde(deserialize_with = "lenient")]
    pub tools: Vec<ExternalTool>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for WorkspaceSettings {
    fn default() -> Self {
        WorkspaceSettings {
            restore_session: true,
            hot_exit: true,
            autosave_secs: DEFAULT_AUTOSAVE_SECS,
            autosave_files: false,
            autosave_files_min: DEFAULT_AUTOSAVE_FILES_MIN,
            pinned_files: Vec::new(),
            recent_folders: Vec::new(),
            pinned_folders: Vec::new(),
            recent_workspaces: Vec::new(),
            clipboard_entries: DEFAULT_CLIP_ENTRIES,
            auto_copy: false,
            date_format: DEFAULT_DATE_FORMAT.to_string(),
            new_eol: NewEol::System,
            encodings: Vec::new(),
            backup: BackupMode::Off,
            backup_dir: None,
            auto_reload: false,
            open_warnings: true,
            show_durations: false,
            single_instance: true,
            tools: Vec::new(),
            extra: serde_json::Map::new(),
        }
    }
}

/// Moves `p` to the top of `list` (capped at `max`, `pinned` entries are
/// not stored there).
pub fn push_recent(list: &mut Vec<PathBuf>, pinned: &[PathBuf], p: &Path, max: usize) {
    list.retain(|x| x != p);
    if pinned.iter().any(|x| x == p) {
        return;
    }
    list.insert(0, p.to_path_buf());
    list.truncate(max);
}

/// Pins or unpins `p`: pinned entries leave `recent` and stay at the top
/// of the menu until unpinned (then they become the most recent entry).
pub fn toggle_pin(recent: &mut Vec<PathBuf>, pinned: &mut Vec<PathBuf>, p: &Path, max: usize) {
    if let Some(i) = pinned.iter().position(|x| x == p) {
        pinned.remove(i);
        push_recent(recent, pinned, p, max);
    } else {
        recent.retain(|x| x != p);
        pinned.push(p.to_path_buf());
    }
}

impl WorkspaceSettings {
    pub fn add_recent_folder(&mut self, dir: &Path) {
        push_recent(
            &mut self.recent_folders,
            &self.pinned_folders,
            dir,
            MAX_RECENT_FOLDERS,
        );
    }

    pub fn add_recent_workspace(&mut self, p: &Path) {
        let no_pins: [PathBuf; 0] = [];
        push_recent(
            &mut self.recent_workspaces,
            &no_pins,
            p,
            MAX_RECENT_WORKSPACES,
        );
    }

    pub fn new_line_ending(&self) -> myedit_core::LineEnding {
        match self.new_eol {
            NewEol::CrLf => myedit_core::LineEnding::CrLf,
            NewEol::Lf => myedit_core::LineEnding::Lf,
            NewEol::System if cfg!(windows) => myedit_core::LineEnding::CrLf,
            NewEol::System => myedit_core::LineEnding::Lf,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_fields_and_unknown_keys() {
        let w: WorkspaceSettings = serde_json::from_str(
            r#"{"hot_exit": "si", "autosave_secs": 3, "backup": "Nube", "futuro": [1]}"#,
        )
        .unwrap();
        assert!(w.hot_exit);
        assert_eq!(w.autosave_secs, 3);
        assert_eq!(w.backup, BackupMode::Off);
        assert_eq!(w.clipboard_entries, DEFAULT_CLIP_ENTRIES);
        let out = serde_json::to_value(&w).unwrap();
        assert_eq!(out["futuro"], serde_json::json!([1]));
    }

    #[test]
    fn pins_leave_and_rejoin_the_recent_list() {
        let mut recent = Vec::new();
        let mut pinned = Vec::new();
        for i in 0..5 {
            push_recent(&mut recent, &pinned, Path::new(&format!("d{i}")), 3);
        }
        assert_eq!(recent, [PathBuf::from("d4"), "d3".into(), "d2".into()]);
        toggle_pin(&mut recent, &mut pinned, Path::new("d3"), 3);
        assert_eq!(pinned, [PathBuf::from("d3")]);
        assert!(!recent.contains(&PathBuf::from("d3")));
        // Opening a pinned entry does not duplicate it in the recent list.
        push_recent(&mut recent, &pinned, Path::new("d3"), 3);
        assert!(!recent.contains(&PathBuf::from("d3")));
        toggle_pin(&mut recent, &mut pinned, Path::new("d3"), 3);
        assert!(pinned.is_empty());
        assert_eq!(recent[0], PathBuf::from("d3"));
    }
}
