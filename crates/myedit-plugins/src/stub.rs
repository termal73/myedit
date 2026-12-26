//! Non-Windows builds: EmEditor-compatible plug-ins are Windows DLLs, so
//! the host is a no-op with the same API.

use std::rc::Rc;

use crate::editor::EditorAccess;
use crate::types::*;

pub fn install(
    _frame: isize,
    _editor: Rc<dyn EditorAccess>,
    _opts: HostOptions,
) -> Result<(), String> {
    Err("los plug-ins compatibles con EmEditor solo funcionan en Windows".into())
}
pub fn is_installed() -> bool {
    false
}
pub fn shutdown() {}
pub fn plugins() -> Vec<PluginInfo> {
    Vec::new()
}
pub fn is_ready() -> bool {
    false
}
pub fn run_command(_index: usize) {}
pub fn show_properties(_index: usize) {}
pub fn notify(_state: EditorState) {}
pub fn bars() -> Vec<BarInfo> {
    Vec::new()
}
pub fn set_bar_rect(_id: u32, _rect: Option<PxRect>) {}
pub fn close_bar(_id: u32) {}
pub fn take_top_requests() -> Vec<u32> {
    Vec::new()
}
pub fn set_editor_rect(_rect: PxRect) {}
pub fn take_notices() -> Vec<Notice> {
    Vec::new()
}
pub fn coverage() -> Vec<(String, String, u64)> {
    Vec::new()
}
pub fn busy_hits() -> u64 {
    0
}
pub fn bar_windows() -> Vec<(u32, isize, isize)> {
    Vec::new()
}
pub fn view_window() -> isize {
    0
}
#[cfg(any(test, feature = "e2e"))]
pub fn run_pending() {}
pub fn faults_seen() -> Vec<(String, u32)> {
    Vec::new()
}
pub fn defer(_f: Box<dyn FnOnce()>) {}
#[cfg(any(test, feature = "e2e"))]
pub fn push_typed(_text: &str) {}
pub fn output_text() -> String {
    String::new()
}
pub fn output_open() -> bool {
    false
}
pub fn set_output_open(_open: bool) {}
pub fn clear_output() {}
pub fn intercept_save(_doc: u64) -> bool {
    false
}
pub fn offer_dropped(_files: &[std::path::PathBuf]) -> bool {
    false
}
#[cfg(any(test, feature = "e2e"))]
pub fn describe_window(_hwnd: isize) -> Vec<String> {
    Vec::new()
}
#[cfg(any(test, feature = "e2e"))]
pub fn find_control(_hwnd: isize, _class: &str, _text: &str) -> isize {
    0
}
