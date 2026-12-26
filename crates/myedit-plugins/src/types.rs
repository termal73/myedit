//! Types shared by the Windows host and the no-op stub of other platforms.

use std::path::PathBuf;

use crate::config::PluginConfig;

/// Where a plug-in stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginState {
    /// Loaded and running.
    Active,
    /// Turned off in the plug-in manager.
    Disabled,
    /// Could not be loaded (not a compatible plug-in, wrong architecture...).
    Error(String),
    /// Raised an exception: no longer called; the user should save and
    /// restart.
    Faulted(String),
}

/// A toolbar icon (RGBA, straight alpha).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Icon {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// A plug-in as shown in menus and in the plug-in manager.
#[derive(Clone, Debug)]
pub struct PluginInfo {
    pub index: usize,
    pub file: String,
    pub path: PathBuf,
    /// `EP_GET_NAMEW` (falls back to the file name).
    pub name: String,
    /// Menu text (`GetMenuTextID` / `EP_GET_MENU_TEXT`).
    pub menu_text: String,
    /// Tooltip / status-bar text.
    pub tooltip: String,
    pub state: PluginState,
    /// Last `QueryStatus` result.
    pub enabled: bool,
    pub checked: bool,
    pub has_properties: bool,
    pub icon: Option<Icon>,
    /// `EEID_PLUG_IN1 + n`.
    pub cmd_id: u32,
    /// Compatibility note for this version.
    pub note: &'static str,
}

/// Docking position of a custom bar (`CUSTOM_BAR_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BarPos {
    Left,
    Top,
    Right,
    Bottom,
}

impl BarPos {
    pub fn from_sdk(i: i32) -> BarPos {
        match i {
            0 => BarPos::Left,
            1 => BarPos::Top,
            3 => BarPos::Bottom,
            _ => BarPos::Right,
        }
    }

    pub fn to_sdk(self) -> i32 {
        match self {
            BarPos::Left => 0,
            BarPos::Top => 1,
            BarPos::Right => 2,
            BarPos::Bottom => 3,
        }
    }
}

/// A plug-in custom bar docked in the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarInfo {
    pub id: u32,
    pub title: String,
    pub pos: BarPos,
    pub plugin: usize,
    /// A plug-in toolbar (`EE_TOOLBAR_OPEN`): a strip without header.
    pub toolbar: bool,
    /// Height the toolbar asks for (client px), 0 for bars.
    pub min_height: i32,
    /// Hidden by the plug-in (`EE_TOOLBAR_SHOW` FALSE).
    pub hidden: bool,
}

/// Physical-pixel rectangle in the window's client area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PxRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// What the app tells the host after every frame; the host turns changes
/// into `EVENT_*` notifications delivered at the next safe point.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorState {
    /// Open documents in tab order.
    pub docs: Vec<u64>,
    pub active: u64,
    /// `Document::version()` of the active document.
    pub version: u64,
    pub dirty: bool,
    pub anchor: u64,
    pub caret: u64,
    /// Top visible (line, segment).
    pub scroll: (u64, u64),
    /// The window has the keyboard focus.
    pub window_focused: bool,
    /// The text editor has egui's keyboard focus.
    pub editor_focused: bool,
    /// Documents with a file whose content finished loading.
    pub loaded: Vec<u64>,
    /// Characters typed into the editor this frame (UTF-16 units, for
    /// `EVENT_CHAR`).
    pub typed: Vec<u16>,
    /// The editor uses a dark theme.
    pub dark: bool,
}

/// Something the app should show the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// A plug-in raised an exception and was turned off.
    Fault { plugin: String, code: u32 },
    /// Loading problems etc. (shown in the plug-in manager; also logged).
    Error(String),
}

impl Notice {
    /// Spanish text for a dialog.
    pub fn text(&self) -> String {
        match self {
            Notice::Fault { plugin, code } => format!(
                "El plug-in «{plugin}» ha fallado (código 0x{code:08X}) y se ha desactivado.\n\n\
                 Guarda tu trabajo y reinicia My Edit: el estado del programa puede no ser fiable."
            ),
            Notice::Error(e) => e.clone(),
        }
    }
}

/// Options of [`crate::install`].
#[derive(Clone, Debug, Default)]
pub struct HostOptions {
    pub config: PluginConfig,
    /// Folder with the plug-in DLLs (resolved from the config).
    pub folder: Option<PathBuf>,
    /// EmEditor installation (for `mui\<lang>\emedloc.dll`).
    pub emeditor_root: Option<PathBuf>,
    /// `%APPDATA%\MyEdit\plugins`: settings store (`settings.json`).
    pub data_dir: PathBuf,
    /// Preferred UI language (LCID), e.g. 3082 for Spanish.
    pub lcid: u32,
    /// Extra DLLs to load regardless of the folder (tests).
    pub extra: Vec<PathBuf>,
}
