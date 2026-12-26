//! Windows implementation of the plug-in host (public API re-exported from
//! the crate root).

mod darkmode;
mod dispatch;
mod ext;
mod fault;
mod hook;
mod host;
mod iat;
#[cfg(any(test, feature = "e2e"))]
mod inspect;
mod loader;
mod registry;
pub mod seh;
mod wnd;

use std::rc::Rc;

use self::host::{host, set_host, Host, Request};
use crate::editor::EditorAccess;
use crate::types::*;

/// Installs the host on `frame` (the app's top-level window, as an
/// integer HWND): creates the hidden view, subclasses the frame, loads the
/// enabled plug-ins and queues their initialisation for the first safe
/// point. Must be called on the UI thread, outside the egui frame.
pub fn install(
    frame: isize,
    editor: Rc<dyn EditorAccess>,
    opts: HostOptions,
) -> Result<(), String> {
    if host().is_some() {
        return Err("el anfitrión de plug-ins ya está instalado".into());
    }
    let frame = frame as windows_sys::Win32::Foundation::HWND;
    let view = wnd::attach(frame)?;
    let h = Rc::new(Host::new(frame, view, editor, &opts));
    // Libraries the plug-ins load later (WebView2Loader, git2) are found in
    // these folders; the app limits the default DLL search at start-up.
    let mut dirs: Vec<&std::path::Path> = Vec::new();
    let enabled = |p: &&std::path::PathBuf| {
        p.file_name()
            .is_some_and(|n| opts.config.is_enabled(&n.to_string_lossy()))
    };
    // Only folders of plug-ins that are enabled.
    let folder = opts.folder.as_deref().filter(|f| {
        crate::config::discover(f)
            .unwrap_or_default()
            .iter()
            .any(|p| enabled(&p))
    });
    dirs.extend(folder);
    dirs.extend(opts.emeditor_root.as_deref());
    dirs.extend(opts.extra.iter().filter(enabled).filter_map(|p| p.parent()));
    loader::add_dll_dirs(&dirs);
    let entries = loader::load_all(
        &opts.config,
        opts.folder.as_deref(),
        opts.emeditor_root.as_deref(),
        &opts.extra,
    );
    for e in &entries {
        if let PluginState::Error(msg) = &e.info.state {
            h.notices
                .borrow_mut()
                .push(Notice::Error(format!("{}: {msg}", e.info.file)));
        }
    }
    *h.entries.borrow_mut() = entries;
    for e in h.entries.borrow().iter() {
        fault::register_module(e.module, &e.info.file);
    }
    fault::install();
    set_host(Some(h.clone()));
    hook::install();
    h.post(Request::Init);
    Ok(())
}

pub fn is_installed() -> bool {
    host().is_some()
}

/// Closes bars, notifies and unloads every plug-in, removes the hooks.
/// Call outside the egui frame (after the app's `on_exit`).
pub fn shutdown() {
    if let Some(h) = host() {
        h.shutdown();
        wnd::detach(h.frame);
        set_host(None);
    }
}

/// Plug-ins found (loaded or not), in command-id order.
pub fn plugins() -> Vec<PluginInfo> {
    host().map_or_else(Vec::new, |h| {
        h.entries.borrow().iter().map(|e| e.info.clone()).collect()
    })
}

/// Whether the plug-ins received their initialisation already.
pub fn is_ready() -> bool {
    host().is_some_and(|h| h.initialized.get())
}

/// Runs a plug-in's command (`OnCommand`) at the next safe point.
pub fn run_command(index: usize) {
    if let Some(h) = host() {
        h.post(Request::Command(index));
    }
}

/// Opens a plug-in's properties dialog at the next safe point.
pub fn show_properties(index: usize) {
    if let Some(h) = host() {
        h.post(Request::Properties(index));
    }
}

/// Feeds the editor state of the frame just drawn (events are derived).
pub fn notify(state: EditorState) {
    if let Some(h) = host() {
        h.notify(state);
    }
}

/// Custom bars to lay out.
pub fn bars() -> Vec<BarInfo> {
    host().map_or_else(Vec::new, |h| {
        h.bars.borrow().iter().map(|b| b.info.clone()).collect()
    })
}

/// Where the layout placed a bar (`None` = hidden), in client pixels.
pub fn set_bar_rect(id: u32, rect: Option<PxRect>) {
    if let Some(h) = host() {
        wnd::set_bar_rect(&h, id, rect);
    }
}

/// Bars plug-ins asked to show on top of their side since the last call.
pub fn take_top_requests() -> Vec<u32> {
    host().map_or_else(Vec::new, |h| {
        std::mem::take(&mut *h.top_requests.borrow_mut())
    })
}

/// The user closed a bar (its ✕ button).
pub fn close_bar(id: u32) {
    if let Some(h) = host() {
        h.post(Request::CloseBar(id));
    }
}

/// The text area in client pixels (the view window follows it).
pub fn set_editor_rect(rect: PxRect) {
    if let Some(h) = host() {
        h.set_editor_rect(rect);
    }
}

/// Notices for the user (faults, load errors) since the last call.
pub fn take_notices() -> Vec<Notice> {
    host().map_or_else(Vec::new, |h| std::mem::take(&mut *h.notices.borrow_mut()))
}

/// Unimplemented messages seen: (plug-in, message, count).
pub fn coverage() -> Vec<(String, String, u64)> {
    host().map_or_else(Vec::new, |h| {
        h.coverage
            .borrow()
            .iter()
            .map(|((p, m), n)| (p.clone(), m.clone(), *n))
            .collect()
    })
}

/// Times a plug-in reached the editor while it was busy (diagnostics).
pub fn busy_hits() -> u64 {
    host().map_or(0, |h| h.busy_hits.get())
}

/// Window handles of the bars (container, client) for in-process e2e
/// inspection.
pub fn bar_windows() -> Vec<(u32, isize, isize)> {
    host().map_or_else(Vec::new, |h| {
        h.bars
            .borrow()
            .iter()
            .map(|b| (b.info.id, b.container as isize, b.client as isize))
            .collect()
    })
}

/// Text of every control under a window of this process (list views
/// as rows), for diagnostics and the e2e tests.
#[cfg(any(test, feature = "e2e"))]
pub fn describe_window(hwnd: isize) -> Vec<String> {
    inspect::describe(hwnd)
}

/// A control under `hwnd` by class and text (diagnostics / e2e).
#[cfg(any(test, feature = "e2e"))]
pub fn find_control(hwnd: isize, class: &str, text: &str) -> isize {
    inspect::find_control(hwnd, class, text)
}

/// Text of the Output panel (`EE_OUTPUT_STRING`, `EE_OUTPUT_PROCESS`).
pub fn output_text() -> String {
    host().map_or_else(String::new, |h| h.ext.output.borrow().clone())
}

/// Whether plug-ins asked to show the Output panel.
pub fn output_open() -> bool {
    host().is_some_and(|h| h.ext.output_open.get())
}

pub fn set_output_open(open: bool) {
    if let Some(h) = host() {
        h.ext.output_open.set(open);
    }
}

pub fn clear_output() {
    if let Some(h) = host() {
        h.ext.output.borrow_mut().clear();
    }
}

/// The user saves `doc`: true if it is a plug-in's temporary document
/// (`EE_EDIT_TEMP`), whose owner saves it (`EVENT_TEMP_SAVING`) instead of
/// a file save.
pub fn intercept_save(doc: u64) -> bool {
    let Some(h) = host() else { return false };
    if !h.ext.temps.borrow().iter().any(|t| t.doc == doc) {
        return false;
    }
    h.ext.temp_saves.borrow_mut().push(doc);
    h.post(Request::Flush);
    true
}

/// Files dropped on the window: offered to plug-ins that use them
/// (`EP_USE_DROPPED_FILES`, `EVENT_DROPPED`, `EE_GET_DROPPED_FILE`).
pub fn offer_dropped(files: &[std::path::PathBuf]) -> bool {
    let Some(h) = host() else { return false };
    let wanted = h
        .entries
        .borrow()
        .iter()
        .any(|e| e.uses_dropped && e.callable().is_some());
    if !wanted || files.is_empty() {
        return false;
    }
    *h.ext.dropped.borrow_mut() = files.to_vec();
    h.events.set(h.events.get() | crate::sdk::EVENT_DROPPED);
    h.post(Request::Flush);
    true
}

/// Runs `f` at the next safe point, outside the egui frame (diagnostics
/// and e2e: inspecting plug-in windows makes them call back).
pub fn defer(f: Box<dyn FnOnce()>) {
    if let Some(h) = host() {
        h.deferred.borrow_mut().push(f);
        h.post(Request::Flush);
    }
}

/// Feeds characters as if typed in the editor (`EVENT_CHAR`; e2e).
#[cfg(any(test, feature = "e2e"))]
pub fn push_typed(text: &str) {
    if let Some(h) = host() {
        h.ext.typed.borrow_mut().extend(text.encode_utf16());
        h.post(Request::Flush);
    }
}

/// Hardware faults attributed to plug-in modules: (plug-in, code).
pub fn faults_seen() -> Vec<(String, u32)> {
    fault::seen()
}

/// The hidden view window (tests).
pub fn view_window() -> isize {
    host().map_or(0, |h| h.view as isize)
}

/// Processes the queue right now (tests and headless hosts that pump
/// their own messages).
#[cfg(any(test, feature = "e2e"))]
pub fn run_pending() {
    if let Some(h) = host() {
        h.run_queue();
    }
}
