//! What the plug-in host needs from the editor, in My Edit's own terms
//! (document ids, UTF-8 byte offsets, `myedit_core::Document`). The `EE_*`
//! dispatcher does all pointer, UTF-16 and struct work on top of it, so an
//! implementation is plain safe Rust: `MyEditApp` in the app, a fake editor
//! in the headless tests.

use std::ops::Range;
use std::path::{Path, PathBuf};

use myedit_core::Document;

use crate::sdk::*;

/// A document (tab). Exposed to plug-ins as `HEEDOC`: non-zero, stable for
/// the session and never reused.
pub type DocId = u64;

/// Editor commands reachable from plug-ins through `EE_EXEC_COMMAND` /
/// `EE_QUERY_STATUS` (`EEID_*` ids). With the 0.4 command registry each one
/// maps to a registry id ([`HostCommand::registry_id`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostCommand {
    /// `EEID_ACTIVE_PANE`: give the keyboard focus back to the text.
    FocusEditor,
    New,
    Open,
    Save,
    SaveAs,
    SaveAll,
    Reload,
    Close,
    CloseOthers,
    Exit,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    Delete,
    SelectAll,
    SelectWord,
    Find,
    Replace,
    GoToLine,
    NextTab,
    PrevTab,
    /// `EEID_READ_ONLY`: My Edit has no user read-only toggle; reports the
    /// lock state, cannot be toggled.
    ReadOnly,
    /// `EEID_WINDOW_COMBINE_ON`: tabs are always combined (no-op).
    CombineWindows,
    /// `EEID_COMPARE_DIRECT` / `_OPTIONS`: compare with the other tab.
    Compare,
    CompareRescan,
    CompareReset,
    CompareNext,
    ComparePrev,
    CompareNextLine,
    ComparePrevLine,
    CompareNextChar,
    ComparePrevChar,
    CompareJumpToOther,
    CompareBookmark,
    CompareReport,
}

impl HostCommand {
    /// The `EEID_*` command id -> editor command table.
    pub fn from_eeid(id: u32) -> Option<HostCommand> {
        use HostCommand::*;
        Some(match id {
            EEID_ACTIVE_PANE => FocusEditor,
            EEID_FILE_NEW => New,
            EEID_FILE_OPEN => Open,
            EEID_FILE_SAVE => Save,
            EEID_FILE_SAVE_AS => SaveAs,
            EEID_FILE_SAVE_ALL => SaveAll,
            EEID_FILE_RELOAD => Reload,
            EEID_CLOSE_TAB => Close,
            EEID_CLOSE_ALL_OTHERS | EEID_GROUP_CLOSE_OTHERS => CloseOthers,
            EEID_APP_EXIT | EEID_EXIT_ALL | EEID_APP_QUIT => Exit,
            EEID_EDIT_UNDO => Undo,
            EEID_EDIT_REDO => Redo,
            EEID_EDIT_CUT => Cut,
            EEID_EDIT_COPY => Copy,
            EEID_EDIT_PASTE => Paste,
            EEID_DELETE => Delete,
            EEID_EDIT_SELECT_ALL => SelectAll,
            EEID_SELECT_WORD => SelectWord,
            EEID_EDIT_FIND => Find,
            EEID_EDIT_REPLACE => Replace,
            EEID_JUMP => GoToLine,
            EEID_NEXT_WINDOW | EEID_RIGHT_DOC => NextTab,
            EEID_PREV_WINDOW | EEID_LEFT_DOC => PrevTab,
            EEID_READ_ONLY => ReadOnly,
            EEID_WINDOW_COMBINE_ON => CombineWindows,
            EEID_COMPARE_DIRECT | EEID_COMPARE_OPTIONS => Compare,
            EEID_COMPARE_RESCAN => CompareRescan,
            EEID_COMPARE_RESET => CompareReset,
            EEID_COMPARE_NEXT => CompareNext,
            EEID_COMPARE_PREV => ComparePrev,
            EEID_COMPARE_NEXT_LINE => CompareNextLine,
            EEID_COMPARE_PREV_LINE => ComparePrevLine,
            EEID_COMPARE_NEXT_CHAR => CompareNextChar,
            EEID_COMPARE_PREV_CHAR => ComparePrevChar,
            EEID_COMPARE_JUMP_TO_OTHER => CompareJumpToOther,
            EEID_COMPARE_BOOKMARK => CompareBookmark,
            EEID_COMPARE_GENERATE_REPORT => CompareReport,
            _ => return None,
        })
    }

    /// The command id in My Edit's command registry (0.4), for routing
    /// through `Registry::run` once it is merged.
    pub fn registry_id(self) -> &'static str {
        use HostCommand::*;
        match self {
            FocusEditor => "edit.focus",
            New => "file.new",
            Open => "file.open",
            Save => "file.save",
            SaveAs => "file.save_as",
            SaveAll => "file.save_all",
            Reload => "file.reload",
            Close => "file.close_tab",
            CloseOthers => "file.close_others",
            Exit => "file.exit",
            Undo => "edit.undo",
            Redo => "edit.redo",
            Cut => "edit.cut",
            Copy => "edit.copy",
            Paste => "edit.paste",
            Delete => "edit.delete",
            SelectAll => "edit.select_all",
            SelectWord => "edit.select_word",
            Find => "search.find",
            Replace => "search.replace",
            GoToLine => "search.goto_line",
            NextTab => "window.next_tab",
            PrevTab => "window.prev_tab",
            ReadOnly => "file.read_only",
            CombineWindows => "window.combine",
            Compare => "compare.with_tab",
            CompareRescan => "compare.rescan",
            CompareReset => "compare.reset",
            CompareNext => "compare.next",
            ComparePrev => "compare.prev",
            CompareNextLine => "compare.next_line",
            ComparePrevLine => "compare.prev_line",
            CompareNextChar => "compare.next_char",
            ComparePrevChar => "compare.prev_char",
            CompareJumpToOther => "compare.jump_to_other",
            CompareBookmark => "compare.bookmark_changes",
            CompareReport => "compare.report_html",
        }
    }
}

/// Geometry of the text view in window client pixels, published by the
/// editor every frame (`EE_VIEW_TO_DEV`, `EE_DEV_TO_VIEW`, caret popups).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ViewMetrics {
    /// Left edge of the text (after the gutter), client px.
    pub text_left: f32,
    /// Top edge of the text area, client px.
    pub text_top: f32,
    pub text_width: f32,
    pub text_height: f32,
    /// Left edge of the whole view (gutter included), client px.
    pub view_left: f32,
    pub line_height: f32,
    /// Advance of one monospace cell.
    pub char_width: f32,
    /// First visible logical line and pixels of it scrolled out.
    pub top_line: u64,
    pub top_offset: f32,
    /// Horizontal scroll in px.
    pub scroll_x: f32,
    /// Text inset from `text_left`, px.
    pub pad: f32,
    pub tab_width: u32,
    pub wrap: bool,
}

/// Colours of the editor theme (`0x00BBGGRR` COLORREFs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditorColors {
    pub text: u32,
    pub back: u32,
    pub sel_text: u32,
    pub sel_back: u32,
    pub dark: bool,
}

impl Default for EditorColors {
    fn default() -> Self {
        EditorColors {
            text: 0x000000,
            back: 0xFFFFFF,
            sel_text: 0xFFFFFF,
            sel_back: 0xD77800,
            dark: false,
        }
    }
}

/// Status-bar severity of `EE_SET_STATUSW`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Message,
    Warning,
    Error,
}

/// The editor as seen by the plug-in host. All calls happen on the UI
/// thread, outside the egui frame update.
pub trait EditorHost {
    /// Open documents in tab order.
    fn doc_ids(&self) -> Vec<DocId>;
    fn active_doc(&self) -> DocId;
    /// Switches to the tab; false if it does not exist.
    fn activate_doc(&mut self, id: DocId) -> bool;
    fn document(&self, id: DocId) -> Option<&Document>;
    /// Mutable access for state changes (clean / dirty, undo groups). Text
    /// edits through it must stay inside
    /// [`editable_range`](Self::editable_range), as every edit of
    /// [`ops`](crate::ops) does.
    fn document_mut(&mut self, id: DocId) -> Option<&mut Document>;
    /// `(anchor, caret)` byte offsets.
    fn selection(&self, id: DocId) -> Option<(u64, u64)>;
    /// Sets anchor and caret (byte offsets on char boundaries) and scrolls
    /// the caret into view.
    fn set_selection(&mut self, id: DocId, anchor: u64, caret: u64) -> bool;
    /// Tab title ("informe.txt", "Sin título 2").
    fn title(&self, id: DocId) -> String;
    fn is_untitled(&self, id: DocId) -> bool {
        self.document(id).is_some_and(|d| d.path().is_none())
    }
    /// Why the document cannot be edited right now (saving, replacing...).
    fn read_only(&self, id: DocId) -> bool;
    /// The bytes plug-ins may edit (the narrowed lines), `None` for the
    /// whole document. Every text edit of [`ops`](crate::ops) stays inside
    /// it: edits reaching outside are refused, "replace all" only sees it.
    fn editable_range(&self, _id: DocId) -> Option<Range<u64>> {
        None
    }
    /// Opens (or activates) a file; `None` if it could not be opened.
    fn open_file(&mut self, path: &Path) -> Option<DocId>;
    /// Closes the tab, asking about unsaved changes like the user's own
    /// close. True if it was closed right away.
    fn close_doc(&mut self, id: DocId) -> bool;
    /// Saves (Save As for untitled ones). True if saving started.
    fn save_doc(&mut self, id: DocId) -> bool;
    /// Runs a mapped editor command on the active document.
    fn exec(&mut self, cmd: HostCommand) -> bool;
    /// `(enabled, checked)` of a mapped command.
    fn command_status(&self, cmd: HostCommand) -> (bool, bool);
    /// Any other `EEID_*` id, through the editor's full EmEditor id table
    /// (the one its macros use): runs it; `None` when the id is unknown.
    fn exec_eeid(&mut self, _id: u32) -> Option<bool> {
        None
    }
    /// `(enabled, checked)` of an `EEID_*` id of that table.
    fn eeid_status(&self, _id: u32) -> Option<(bool, bool)> {
        None
    }
    fn set_status(&mut self, text: &str, kind: StatusKind);
    /// Opens a URL with the system browser (`EE_HELP`).
    fn open_url(&mut self, url: &str);
    /// Every selection `(anchor, caret)` sorted by position, and the index
    /// of the primary one (multiple selections / column selection).
    fn selections(&self, id: DocId) -> Option<(Vec<(u64, u64)>, usize)> {
        self.selection(id).map(|s| (vec![s], 0))
    }

    /// Replaces every selection (`EE_SET_MULTI_SEL`).
    fn set_selections(&mut self, id: DocId, list: &[(u64, u64)], primary: usize) -> bool {
        match list.get(primary).or(list.first()) {
            Some(&(a, c)) => self.set_selection(id, a, c),
            None => false,
        }
    }

    /// Save As to `path`, renaming the document (`EE_SAVE_FILEW`,
    /// `bReplace`). True if saving started.
    fn save_as(&mut self, _id: DocId, _path: &Path) -> bool {
        false
    }

    /// A new untitled tab with `text` and a custom title (`EE_EDIT_TEMP`).
    fn new_temp_doc(&mut self, _title: &str, _text: &str) -> Option<DocId> {
        None
    }

    /// Tab title override (`EI_SET_TITLE`, temporary documents); `None`
    /// restores the normal title.
    fn set_title_override(&mut self, _id: DocId, _title: Option<String>) -> bool {
        false
    }

    /// Geometry of the text view for pixel conversions.
    fn view_metrics(&self) -> Option<ViewMetrics> {
        None
    }

    /// Scrolls so `line` is the top visible line (`EE_SET_SCROLL_POS`).
    fn scroll_to_line(&mut self, _id: DocId, _line: u64) {}

    /// Theme of the editor for plug-in windows.
    fn colors(&self) -> EditorColors {
        EditorColors::default()
    }

    /// `EE_COMPARE`: compares `left` (the active document when `None`)
    /// with `right` side by side, opening the files that are not open;
    /// with `report`, also writes a report there once the comparison is
    /// done (HTML for `.html` / `.htm`, a unified diff otherwise).
    fn compare_files(
        &mut self,
        _left: Option<&Path>,
        _right: &Path,
        _report: Option<&Path>,
    ) -> bool {
        false
    }

    /// `EE_RUN_MACRO`: runs a My Edit (EmEditor-compatible JavaScript)
    /// macro, from `file` or from the source `text`.
    fn run_macro(&mut self, _file: Option<&Path>, _text: Option<&str>) -> Result<(), String> {
        Err("Las macros no están disponibles".into())
    }

    /// `EE_GET_ACTIVE_STRING`: the active string (link-like text) under
    /// the caret of `doc`.
    fn active_string(&self, _doc: DocId) -> Option<String> {
        None
    }

    /// `EE_GET_CELL`: the value of cell `column` (0-based) of the record
    /// at logical line `line` of `doc` in CSV mode.
    fn cell(&self, _doc: DocId, _line: u64, _column: usize) -> Option<String> {
        None
    }

    /// `EE_SET_CELL`: writes `value` (quoted as needed) into a cell.
    fn set_cell(&mut self, _doc: DocId, _line: u64, _column: usize, _value: &str) -> bool {
        false
    }

    /// `EE_FILTER`: filters the active document's lines to those
    /// containing `text` (in CSV column `column` when given); an empty
    /// text removes the filter. `None` = not available.
    fn filter(
        &mut self,
        _text: &str,
        _column: Option<usize>,
        _match_case: bool,
        _regex: bool,
        _whole_word: bool,
        _negate: bool,
    ) -> Option<()> {
        None
    }

    /// `EE_SHOW_OUTLINE`: shows or hides the outline (Esquema) panel.
    fn show_outline(&mut self, _show: bool) {}

    /// Folder for `EI_GET_CURRENT_FOLDER`.
    fn current_folder(&self) -> PathBuf {
        let active = self.active_doc();
        self.document(active)
            .and_then(|d| d.path())
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default()
    }
}

/// Access to the editor from the host's safe points. The app implements it
/// over `Rc<RefCell<MyEditApp>>` with `try_borrow_mut`: when the editor is
/// busy (a plug-in reached us from inside the egui frame) `with` returns
/// `None` and the message gets its documented failure value.
pub trait EditorAccess {
    fn with(&self, f: &mut dyn FnMut(&mut dyn EditorHost)) -> Option<()>;
    /// Whether `with` would succeed right now.
    fn available(&self) -> bool;
    /// Asks for an egui repaint (after state changed outside the frame).
    fn request_repaint(&self);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eeid_table_covers_what_installed_plugins_send() {
        for id in [
            EEID_ACTIVE_PANE,
            EEID_READ_ONLY,
            EEID_FILE_SAVE,
            EEID_SELECT_WORD,
            EEID_DELETE,
            EEID_WINDOW_COMBINE_ON,
            EEID_APP_EXIT,
            EEID_COMPARE_NEXT,
            EEID_COMPARE_DIRECT,
        ] {
            assert!(HostCommand::from_eeid(id).is_some(), "{id}");
        }
        assert_eq!(HostCommand::from_eeid(1), None);
        assert_eq!(HostCommand::Save.registry_id(), "file.save");
    }
}
