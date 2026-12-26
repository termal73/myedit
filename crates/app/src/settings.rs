//! User settings persisted in `%APPDATA%\MyEdit\settings.json` (Linux:
//! `$XDG_CONFIG_HOME/myedit/settings.json`, default `~/.config/myedit`).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

/// Most recent files kept in the "Abrir recientes" menu.
pub const MAX_RECENT: usize = 12;

/// Commands remembered as "recently used" by the command palette.
pub const MAX_RECENT_COMMANDS: usize = 20;

pub const DEFAULT_FONT_SIZE: f32 = 14.0;
pub const MIN_FONT_SIZE: f32 = 6.0;
pub const MAX_FONT_SIZE: f32 = 72.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

/// How bulk passes (indexing, search, JSON analysis, save) read big files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LargeFileReads {
    /// Unbuffered reads only when the file does not comfortably fit in RAM.
    #[default]
    Auto,
    /// Always through the system cache (repeated searches run from RAM).
    Cached,
    /// Always unbuffered (never fills RAM with the file).
    Uncached,
}

impl LargeFileReads {
    pub fn read_mode(self) -> myedit_core::ReadMode {
        match self {
            LargeFileReads::Auto => myedit_core::ReadMode::Auto,
            LargeFileReads::Cached => myedit_core::ReadMode::Cached,
            LargeFileReads::Uncached => myedit_core::ReadMode::Uncached,
        }
    }
}

/// Window layout preferences: how the last split and the tab groups were
/// arranged (reused by the next split / group) and the hex view options.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewSettings {
    /// Share of the first pane (0.1..0.9).
    #[serde(deserialize_with = "lenient_ratio")]
    pub split_ratio: f32,
    /// Synchronised scrolling of split panes.
    #[serde(deserialize_with = "lenient")]
    pub sync_scroll: bool,
    /// Share of the left tab group.
    #[serde(deserialize_with = "lenient_ratio")]
    pub group_ratio: f32,
    /// Files with NUL bytes open as binary in the hex view.
    #[serde(deserialize_with = "lenient_true")]
    pub hex_for_binary: bool,
    /// Keys this version does not know: kept and written back on save.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
    /// Options of "Comparar" (what differences are ignored).
    pub compare: CompareSettings,
    /// Named window layouts (Ventana › Diseños de ventana).
    #[serde(deserialize_with = "lenient")]
    pub layouts: Vec<WindowLayout>,
    /// How the tab groups share the window.
    #[serde(deserialize_with = "lenient")]
    pub arrangement: GroupArrangement,
}

/// How several tab groups share the central area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupArrangement {
    /// Side by side.
    #[default]
    Columns,
    /// One above the other.
    Rows,
    /// A grid (mosaico).
    Tile,
    /// Stacked: the active group in front, the others as their tab strips
    /// (cascada).
    Cascade,
}

/// A named window layout: tab groups, the split of the active tab and the
/// panels shown (by the id of the command that toggles each one).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowLayout {
    pub name: String,
    /// More than one tab group (layouts of 0.7.0 have only this: two).
    pub groups: bool,
    pub group_ratio: f32,
    /// Number of tab groups (0 in layouts of 0.7.0: 2 if `groups`).
    pub group_count: usize,
    pub arrangement: GroupArrangement,
    /// Split of the active tab: `(vertical, ratio)`.
    pub split: Option<(bool, f32)>,
    /// Panel command id -> shown.
    pub panels: std::collections::BTreeMap<String, bool>,
}

/// Comparison options kept between sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompareSettings {
    pub ignore_case: bool,
    /// "none", "all", "edges" or "amount".
    pub whitespace: CompareWhitespace,
    pub ignore_eol: bool,
    pub ignore_blank_lines: bool,
    /// Line comments (marker of the left document's language) are left
    /// out of the comparison.
    pub ignore_comments: bool,
    /// Moving the caret on one side moves the other side's caret to the
    /// facing line.
    #[serde(default = "yes")]
    pub sync_carets: bool,
    /// Word wrap inside the two compare panes (rows stay aligned).
    pub wrap: bool,
    /// The two documents' encodings (and byte-order marks) do not count
    /// as a difference; off: "identical" texts in different encodings
    /// are reported as different.
    #[serde(default = "yes")]
    pub ignore_encoding: bool,
}

fn yes() -> bool {
    true
}

impl Default for CompareSettings {
    fn default() -> Self {
        CompareSettings {
            ignore_case: false,
            whitespace: CompareWhitespace::None,
            ignore_eol: false,
            ignore_blank_lines: false,
            ignore_comments: false,
            sync_carets: true,
            wrap: false,
            ignore_encoding: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompareWhitespace {
    #[default]
    None,
    All,
    Edges,
    Amount,
}

impl CompareSettings {
    /// The diff options; `comment` is the line-comment marker of the
    /// compared language (used with `ignore_comments`).
    pub fn options(&self, comment: &str) -> myedit_diff::DiffOptions {
        myedit_diff::DiffOptions {
            ignore_comments: if self.ignore_comments {
                myedit_diff::CommentMarker::new(comment)
            } else {
                None
            },
            ignore_case: self.ignore_case,
            whitespace: match self.whitespace {
                CompareWhitespace::None => myedit_diff::Whitespace::Exact,
                CompareWhitespace::All => myedit_diff::Whitespace::All,
                CompareWhitespace::Edges => myedit_diff::Whitespace::LeadingTrailing,
                CompareWhitespace::Amount => myedit_diff::Whitespace::Amount,
            },
            ignore_eol: self.ignore_eol,
            ignore_blank_lines: self.ignore_blank_lines,
        }
    }
}

impl Default for ViewSettings {
    fn default() -> Self {
        ViewSettings {
            split_ratio: 0.5,
            sync_scroll: false,
            group_ratio: 0.5,
            hex_for_binary: true,
            extra: serde_json::Map::new(),
            compare: CompareSettings::default(),
            layouts: Vec::new(),
            arrangement: GroupArrangement::Columns,
        }
    }
}

/// Deserializes a field, falling back to its default when the stored value
/// is not understood (an unknown enum value written by a newer version, a
/// wrong type...), so one bad field never resets the other settings.
fn lenient<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(T::deserialize(v).unwrap_or_default())
}

/// Like [`lenient`] for the recent files: unreadable entries are dropped,
/// the others kept.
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

/// Like [`lenient`] for the active strings: a value that is not a list
/// keeps the predefined ones; unreadable entries are dropped.
fn lenient_active<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Vec<crate::winhelp::ActiveString>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|i| crate::winhelp::ActiveString::deserialize(i).ok())
            .collect(),
        _ => crate::winhelp::default_active_strings(),
    })
}

fn lenient_font_size<'de, D: Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(f32::deserialize(v).unwrap_or(DEFAULT_FONT_SIZE))
}

fn lenient_ratio<'de, D: Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(f32::deserialize(v).unwrap_or(0.5))
}

fn lenient_true<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(bool::deserialize(v).unwrap_or(true))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(deserialize_with = "lenient_paths")]
    pub recent: Vec<PathBuf>,
    #[serde(deserialize_with = "lenient")]
    pub theme: Theme,
    #[serde(deserialize_with = "lenient")]
    pub word_wrap: bool,
    #[serde(deserialize_with = "lenient")]
    pub show_whitespace: bool,
    #[serde(deserialize_with = "lenient_font_size")]
    pub font_size: f32,
    /// Look for a new version at startup and every few hours.
    #[serde(deserialize_with = "lenient_true")]
    pub check_updates: bool,
    /// Draw with the graphics card (OpenGL) instead of the processor.
    #[serde(deserialize_with = "lenient")]
    pub graphics_card: bool,
    /// "Lectura de archivos grandes" (applies to files opened afterwards).
    #[serde(deserialize_with = "lenient")]
    pub large_file_reads: LargeFileReads,
    /// Minimap next to the vertical scrollbar.
    #[serde(deserialize_with = "lenient")]
    pub minimap: bool,
    /// Marks (search hits, bookmarks, changes, caret) on the scrollbar.
    #[serde(deserialize_with = "lenient_true")]
    pub scroll_marks: bool,
    /// Commands run from the palette, most recent first.
    #[serde(deserialize_with = "lenient")]
    pub recent_commands: Vec<String>,
    /// View options of the text: highlighting, guides, marks, wrap
    /// modes, tabs, font (`display.rs`).
    #[serde(deserialize_with = "lenient")]
    pub display: crate::display::DisplaySettings,
    /// Split window, tab groups and hex view preferences.
    #[serde(deserialize_with = "lenient")]
    pub views: ViewSettings,
    /// Sessions, recent folders, clipboard history, backups... (ws_settings.rs).
    #[serde(deserialize_with = "lenient")]
    pub workspace: crate::ws_settings::WorkspaceSettings,
    /// Preview, open documents, tail, smooth scroll, memory limits...
    /// (panel_settings.rs).
    #[serde(deserialize_with = "lenient")]
    pub panels: crate::panel_settings::PanelSettings,
    /// Re-read and compare the file after every save (filetools.rs).
    #[serde(deserialize_with = "lenient")]
    pub verify_after_save: bool,
    /// Spell checking of the visible text (filetools.rs).
    #[serde(deserialize_with = "lenient")]
    pub spell_enabled: bool,
    /// Dictionary code used by default ("es_ES", "en_US"...).
    #[serde(deserialize_with = "lenient")]
    pub spell_lang: String,
    /// Code intelligence: language servers, completion, snippets.
    #[serde(deserialize_with = "lenient")]
    pub codigo: crate::code::CodeSettings,
    /// CSV mode: automatic mode, user-defined formats (csv_ui.rs).
    #[serde(deserialize_with = "lenient")]
    pub csv: crate::app::CsvSettings,
    /// Print options: header, footer, line numbers, colours (print.rs).
    #[serde(deserialize_with = "lenient")]
    pub print: crate::print::PrintSettings,
    /// Window geometry, start window, tray, favorites bar (winhelp.rs).
    #[serde(deserialize_with = "lenient")]
    pub window: crate::winhelp::WindowSettings,
    /// Favorite files (Archivo › Favoritos, favorites bar).
    #[serde(deserialize_with = "lenient_paths")]
    pub favorites: Vec<PathBuf>,
    /// Text that works as a link (Editar › Abrir la cadena activa).
    #[serde(deserialize_with = "lenient_active")]
    pub active_strings: Vec<crate::winhelp::ActiveString>,
    /// Interface: language, toolbars, context menu, user menus (0.8.0).
    #[serde(deserialize_with = "lenient")]
    pub ui: crate::uicfg::UiSettings,
    /// File-type configurations by extension (filetypes.rs, 0.8.0).
    #[serde(deserialize_with = "crate::filetypes::lenient_list")]
    pub file_types: Vec<crate::filetypes::FileType>,
    /// Settings synchronisation with a folder (sync.rs, 0.8.0).
    #[serde(deserialize_with = "lenient")]
    pub sync: crate::sync::SyncSettings,
    /// Keys this version does not know (written by a newer one): kept and
    /// written back on save.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            recent: Vec::new(),
            theme: Theme::System,
            word_wrap: false,
            show_whitespace: false,
            font_size: DEFAULT_FONT_SIZE,
            check_updates: true,
            graphics_card: cfg!(not(windows)),
            minimap: false,
            scroll_marks: true,
            large_file_reads: LargeFileReads::Auto,
            recent_commands: Vec::new(),
            display: crate::display::DisplaySettings::default(),
            views: ViewSettings::default(),
            workspace: Default::default(),
            panels: Default::default(),
            verify_after_save: false,
            spell_enabled: false,
            spell_lang: String::new(),
            codigo: Default::default(),
            csv: Default::default(),
            print: Default::default(),
            window: Default::default(),
            favorites: Vec::new(),
            active_strings: crate::winhelp::default_active_strings(),
            ui: Default::default(),
            file_types: Vec::new(),
            sync: Default::default(),
            extra: serde_json::Map::new(),
        }
    }
}

/// Folder of `settings.json` and `keybindings.json`.
#[cfg(all(windows, not(test)))]
pub fn config_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("MyEdit"))
}

/// Folder of `settings.json` and `keybindings.json`.
#[cfg(all(not(windows), not(test)))]
pub fn config_dir() -> Option<PathBuf> {
    crate::paths::config_dir()
}

/// Unit tests never touch the user's settings (see
/// [`crate::session::test_root`]).
#[cfg(test)]
pub fn config_dir() -> Option<PathBuf> {
    Some(crate::session::test_root().join("config"))
}

thread_local! {
    /// Settings are frozen (an AI command without approval is running or
    /// settling) and how many writes were refused meanwhile.
    static FROZEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REFUSED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Freezes (or thaws) the settings of this thread's window: while frozen,
/// saving them, marking them for saving and adding recent files are
/// refused and counted. The AI's commands without approval run frozen, so
/// none of them can persist a setting whatever path its code takes.
pub fn freeze(on: bool) {
    FROZEN.with(|f| f.set(on));
}

/// Whether a settings write must be refused now (and counts it).
pub fn refused_now() -> bool {
    let frozen = FROZEN.with(|f| f.get());
    if frozen {
        REFUSED.with(|r| r.set(r.get() + 1));
    }
    frozen
}

/// Settings writes refused while frozen (and reverted changes), since the
/// last call; resets the count.
#[cfg(test)]
pub fn take_refused() -> u32 {
    REFUSED.with(|r| r.replace(0))
}

/// Counts a change of the settings found and undone after a frozen run.
pub fn count_refused() {
    REFUSED.with(|r| r.set(r.get() + 1));
}

pub(crate) fn settings_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("settings.json"))
}

/// Most numbered `.bad` names tried before a timestamped one.
const MAX_BAD: u32 = 100;

/// Moves `path` to the first free `<name>.bad`, `<name>.bad2`... (then a
/// timestamped name), never replacing an existing file. The new name.
fn set_aside(path: &Path) -> std::io::Result<PathBuf> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".into());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let candidates = (1..=MAX_BAD)
        .map(|i| match i {
            1 => format!("{name}.bad"),
            i => format!("{name}.bad{i}"),
        })
        .chain(std::iter::once(format!("{name}.bad-{stamp}")));
    for c in candidates {
        let bad = path.with_file_name(c);
        if fs::symlink_metadata(&bad).is_ok() {
            continue;
        }
        // A hard link fails if the name exists (no overwrite, even when
        // something takes it meanwhile); the original then goes away.
        match fs::hard_link(path, &bad) {
            Ok(()) => {
                let _ = fs::remove_file(path);
                return Ok(bad);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            // No hard links here (FAT, some shares): rename to the name
            // just checked free.
            Err(_) => {
                fs::rename(path, &bad)?;
                return Ok(bad);
            }
        }
    }
    Err(std::io::Error::other(
        "no free name for the bad settings file",
    ))
}

impl Settings {
    pub fn load() -> Settings {
        settings_path()
            .map(|p| Settings::load_from(&p))
            .unwrap_or_default()
    }

    /// The settings in `path`. A file that cannot be parsed is set aside
    /// as `settings.json.bad` (`.bad2`, `.bad3`... when that exists: an
    /// earlier one is never overwritten), kept for the user and out of the
    /// way of the next save, and the defaults are used. A UTF-8 BOM is
    /// accepted.
    pub fn load_from(path: &Path) -> Settings {
        let parsed = match fs::read(path) {
            Ok(b) => {
                let b = b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b);
                match serde_json::from_slice::<Settings>(b) {
                    Ok(s) => Some(s),
                    Err(_) => {
                        let _ = set_aside(path);
                        None
                    }
                }
            }
            Err(_) => None,
        };
        let mut s = parsed.unwrap_or_default();
        s.font_size = s.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        s.recent.truncate(MAX_RECENT);
        s.favorites.truncate(crate::winhelp::MAX_FAVORITES);
        s.recent_commands.truncate(MAX_RECENT_COMMANDS);
        s
    }

    /// Writes the settings; failures are ignored (settings are a convenience).
    /// Refused (and counted) while an AI command runs without approval
    /// (see [`freeze`]).
    pub fn save(&self) {
        if refused_now() {
            return;
        }
        let Some(p) = settings_path() else { return };
        if let Some(dir) = p.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let tmp = p.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &p);
            }
        }
    }

    /// Moves command `id` to the top of the palette's recently used list.
    pub fn add_recent_command(&mut self, id: &str) {
        self.recent_commands.retain(|c| c != id);
        self.recent_commands.insert(0, id.to_string());
        self.recent_commands.truncate(MAX_RECENT_COMMANDS);
    }

    /// Moves `path` to the top of the recent files list.
    pub fn add_recent(&mut self, path: &Path) {
        if refused_now() {
            return;
        }
        self.recent.retain(|p| p != path);
        if self.workspace.pinned_files.iter().any(|p| p == path) {
            return; // pinned files stay in their own list
        }
        self.recent.insert(0, path.to_path_buf());
        self.recent.truncate(MAX_RECENT);
    }

    /// Path of `settings.json` (import / export).
    pub fn file_path() -> Option<PathBuf> {
        settings_path()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_list_is_deduplicated_and_capped() {
        let mut s = Settings::default();
        for i in 0..20 {
            s.add_recent(Path::new(&format!("dir/f{i}.txt")));
        }
        s.add_recent(Path::new("dir/f5.txt"));
        assert_eq!(s.recent.len(), MAX_RECENT);
        assert_eq!(s.recent[0], Path::new("dir/f5.txt"));
        assert_eq!(s.recent.iter().filter(|p| p.ends_with("f5.txt")).count(), 1);
    }

    #[test]
    fn missing_fields_use_defaults() {
        let s: Settings = serde_json::from_str(r#"{"word_wrap": true}"#).unwrap();
        assert!(s.word_wrap);
        assert_eq!(s.font_size, DEFAULT_FONT_SIZE);
        assert_eq!(s.theme, Theme::System);
        assert!(s.check_updates);
        let off: Settings = serde_json::from_str(r#"{"check_updates": false}"#).unwrap();
        assert!(!off.check_updates);
        assert_eq!(s.large_file_reads, LargeFileReads::Auto);
        let u: Settings = serde_json::from_str(r#"{"large_file_reads": "Uncached"}"#).unwrap();
        assert_eq!(u.large_file_reads, LargeFileReads::Uncached);
        let json = serde_json::to_string(&u).unwrap();
        assert!(json.contains(r#""large_file_reads":"Uncached""#), "{json}");
    }

    #[test]
    fn unknown_values_keep_the_other_settings() {
        let json = r#"{
            "recent": ["C:\\a.txt", 7, "D:\\b.log"],
            "theme": "Solarized",
            "word_wrap": true,
            "font_size": "big",
            "check_updates": "maybe",
            "large_file_reads": "Turbo",
            "future_setting": {"x": 1}
        }"#;
        let s: Settings = serde_json::from_str(json).unwrap();
        assert_eq!(
            s.recent,
            [PathBuf::from("C:\\a.txt"), PathBuf::from("D:\\b.log")]
        );
        assert!(s.word_wrap);
        assert_eq!(s.theme, Theme::System);
        assert_eq!(s.large_file_reads, LargeFileReads::Auto);
        assert_eq!(s.font_size, DEFAULT_FONT_SIZE);
        assert!(s.check_updates);
        // Known values still parse.
        let s: Settings =
            serde_json::from_str(r#"{"theme": "Dark", "large_file_reads": "Cached"}"#).unwrap();
        assert_eq!(s.theme, Theme::Dark);
        assert_eq!(s.large_file_reads, LargeFileReads::Cached);
    }

    #[test]
    fn unknown_keys_survive_a_save() {
        let json = r#"{
            "word_wrap": true,
            "future_setting": {"x": 1, "y": [true, null]},
            "another": "kept"
        }"#;
        let mut s: Settings = serde_json::from_str(json).unwrap();
        s.font_size = 20.0;
        let out: serde_json::Value = serde_json::to_value(&s).unwrap();
        assert_eq!(
            out["future_setting"],
            serde_json::json!({"x": 1, "y": [true, null]})
        );
        assert_eq!(out["another"], "kept");
        assert_eq!(out["word_wrap"], true);
        assert_eq!(out["font_size"], 20.0);
        // Round trip: known keys are not duplicated into the extras.
        let back: Settings = serde_json::from_value(out).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.extra.len(), 2);
    }

    /// Unknown keys inside "views" and "display" survive too, and a bad
    /// wrap column / tab width / ratio keeps the rest (finding L1).
    #[test]
    fn nested_unknown_keys_and_bad_numbers_are_kept() {
        let json = r#"{
            "views": {"split_ratio": "x", "sync_scroll": true, "future_view": [1, 2]},
            "display": {"wrap_column": "wide", "tab_width": -3, "ruler": true,
                        "future_display": {"a": 1}}
        }"#;
        let s: Settings = serde_json::from_str(json).unwrap();
        assert!(s.views.sync_scroll);
        assert_eq!(s.views.split_ratio, 0.5);
        assert!(s.display.ruler);
        assert_eq!(s.display.wrap_column, 80);
        assert_eq!(s.display.tab_width, crate::text::TAB_WIDTH);
        let out = serde_json::to_value(&s).unwrap();
        assert_eq!(out["views"]["future_view"], serde_json::json!([1, 2]));
        assert_eq!(
            out["display"]["future_display"],
            serde_json::json!({"a": 1})
        );
        let back: Settings = serde_json::from_value(out).unwrap();
        assert_eq!(back, s);
    }

    /// A malformed settings.json is moved to settings.json.bad instead of
    /// being silently overwritten by the next save (finding L1).
    #[test]
    fn malformed_file_is_kept_as_bad() {
        let dir = std::env::temp_dir().join(format!("myedit-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");
        std::fs::write(&p, b"{\"word_wrap\": true,,,").unwrap();
        let s = Settings::load_from(&p);
        assert_eq!(s, Settings::default());
        assert!(!p.exists());
        assert_eq!(
            std::fs::read(dir.join("settings.json.bad")).unwrap(),
            b"{\"word_wrap\": true,,,"
        );
        // A BOM is fine; a missing file is just the defaults.
        std::fs::write(&p, b"\xEF\xBB\xBF{\"word_wrap\": true}").unwrap();
        assert!(Settings::load_from(&p).word_wrap);
        assert!(p.exists());
        std::fs::remove_file(&p).unwrap();
        assert_eq!(Settings::load_from(&p), Settings::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A second (third...) corrupt settings.json never overwrites the one
    /// set aside before.
    #[test]
    fn earlier_bad_files_are_never_overwritten() {
        let dir = std::env::temp_dir().join(format!(
            "myedit-settings-bad-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");
        for i in 0..3 {
            std::fs::write(&p, format!("roto {i}")).unwrap();
            assert_eq!(Settings::load_from(&p), Settings::default());
            assert!(!p.exists());
        }
        let read = |n: &str| std::fs::read_to_string(dir.join(n)).unwrap();
        assert_eq!(read("settings.json.bad"), "roto 0");
        assert_eq!(read("settings.json.bad2"), "roto 1");
        assert_eq!(read("settings.json.bad3"), "roto 2");
        // All numbered names taken: a timestamped one.
        for i in 4..=MAX_BAD {
            std::fs::write(dir.join(format!("settings.json.bad{i}")), "x").unwrap();
        }
        std::fs::write(&p, "roto final").unwrap();
        let bad = set_aside(&p).unwrap();
        assert!(bad
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("settings.json.bad-"));
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "roto final");
        assert_eq!(read("settings.json.bad"), "roto 0");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
