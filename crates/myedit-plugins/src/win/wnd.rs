//! Window topology for plug-ins:
//! * the app's top-level window is the plug-ins' *frame*: subclassed to
//!   answer `EE_*` and to run our safe-point queue;
//! * a hidden child of class `EmEditorView` is their *view*
//!   (`GetParent(view) == GetAncestor(view, GA_ROOTOWNER) == frame`);
//! * every custom bar lives in a container child window placed over a
//!   region the egui layout reserves for it.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Once;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::NMHDR;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{host, Bar, Host, Request, RETRY_TIMER, WM_APP_PLUGINS};
use super::{dispatch, seh};
use crate::ffi::{CUSTOM_BAR_CLOSE_INFO, CUSTOM_BAR_INFO, TOOLBAR_INFO};
use crate::sdk::*;
use crate::text16::{read_wstr, wide_nul};
use crate::types::*;

pub const VIEW_CLASS: &str = "EmEditorView";
pub const BAR_CLASS: &str = "MyEditPluginBar";
const FRAME_SUBCLASS_ID: usize = 0x4D45_4652;
const CLIENT_SUBCLASS_ID: usize = 0x4D45_4243;

fn is_ee(msg: u32) -> bool {
    (EE_FIRST..=EE_LAST).contains(&msg)
}

fn register_classes() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for (name, proc_) in [
            (
                VIEW_CLASS,
                view_proc as unsafe extern "system" fn(_, _, _, _) -> _,
            ),
            (BAR_CLASS, bar_proc),
        ] {
            let cls = wide_nul(name);
            // SAFETY: registering a window class of our module.
            unsafe {
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: 0,
                    lpfnWndProc: Some(proc_),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: GetModuleHandleW(std::ptr::null()),
                    hIcon: std::ptr::null_mut(),
                    hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                    hbrBackground: (windows_sys::Win32::Graphics::Gdi::COLOR_BTNFACE + 1) as usize
                        as _,
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: cls.as_ptr(),
                    hIconSm: std::ptr::null_mut(),
                };
                RegisterClassExW(&wc);
            }
        }
    });
}

/// Creates the hidden view and subclasses the frame.
pub fn attach(frame: HWND) -> Result<HWND, String> {
    register_classes();
    let cls = wide_nul(VIEW_CLASS);
    // SAFETY: plain Win32 calls on the app's own window.
    unsafe {
        // Child windows over the GL surface must be clipped out of it.
        let style = GetWindowLongPtrW(frame, GWL_STYLE);
        SetWindowLongPtrW(
            frame,
            GWL_STYLE,
            style | (WS_CLIPCHILDREN | WS_CLIPSIBLINGS) as isize,
        );
        let view = CreateWindowExW(
            0,
            cls.as_ptr(),
            std::ptr::null(),
            WS_CHILD | WS_CLIPSIBLINGS,
            0,
            0,
            1,
            1,
            frame,
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        if view.is_null() {
            return Err(format!(
                "no se pudo crear la ventana de vista: {}",
                std::io::Error::last_os_error()
            ));
        }
        if SetWindowSubclass(frame, Some(frame_proc), FRAME_SUBCLASS_ID, 0) == 0 {
            DestroyWindow(view);
            return Err("no se pudo interceptar la ventana principal".into());
        }
        Ok(view)
    }
}

pub fn detach(frame: HWND) {
    // SAFETY: removing our own subclass.
    unsafe { RemoveWindowSubclass(frame, Some(frame_proc), FRAME_SUBCLASS_ID) };
}

/// Runs `f` catching panics: never unwind across the FFI boundary.
fn guarded(default: LRESULT, f: impl FnOnce() -> LRESULT) -> LRESULT {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        eprintln!("myedit-plugins: pánico en un procedimiento de ventana");
        default
    })
}

unsafe extern "system" fn frame_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if is_ee(msg) {
        return guarded(0, || dispatch::dispatch(hwnd, msg, wp, lp));
    }
    match msg {
        WM_APP_PLUGINS => guarded(0, || {
            if let Some(h) = host() {
                h.run_queue();
            }
            0
        }),
        WM_TIMER if wp == RETRY_TIMER => guarded(0, || {
            if let Some(h) = host() {
                h.run_queue();
            }
            0
        }),
        WM_NOTIFY | WM_COMMAND | WM_DRAWITEM | WM_MEASUREITEM => {
            match reflect(msg, wp, lp) {
                Some(r) => r,
                // SAFETY: forwarding to the next procedure in the chain.
                None => unsafe { DefSubclassProc(hwnd, msg, wp, lp) },
            }
        }
        WM_DESTROY => {
            guarded(0, || {
                if let Some(h) = host() {
                    if h.frame == hwnd {
                        h.shutdown();
                    }
                }
                0
            });
            // SAFETY: forwarding to the next procedure in the chain.
            unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
        }
        WM_NCDESTROY => {
            detach(hwnd);
            // SAFETY: as above.
            unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
        }
        // SAFETY: as above.
        _ => unsafe { DefSubclassProc(hwnd, msg, wp, lp) },
    }
}

/// Whether `h` is a docked bar or toolbar client.
fn is_client(h: HWND) -> bool {
    !h.is_null() && host().is_some_and(|host| host.bars.borrow().iter().any(|b| b.client == h))
}

/// Notifications of a docked control go back to the control itself as
/// `OCM_*` (`0x2000 + message`, the reflection convention): plug-ins
/// subclass their client and handle them there, e.g. `OCM_NOTIFY` with
/// `LVN_GETDISPINFOW` (interop fact from OpenDocuments).
fn reflect(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    const OCM_BASE: u32 = 0x2000;
    let from: HWND = match msg {
        // SAFETY: NMHDR of a notification.
        WM_NOTIFY if lp != 0 => unsafe { (*(lp as *const NMHDR)).hwndFrom },
        WM_COMMAND => lp as HWND,
        // SAFETY: DRAWITEMSTRUCT / MEASUREITEMSTRUCT start with CtlType,
        // CtlID; the item window follows (draw only).
        WM_DRAWITEM if lp != 0 => unsafe { *((lp as *const u8).add(24) as *const HWND) },
        _ => return None,
    };
    if !is_client(from) {
        return None;
    }
    // SAFETY: a window of our process.
    Some(unsafe { SendMessageW(from, OCM_BASE + msg, wp, lp) })
}

unsafe extern "system" fn view_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if is_ee(msg) {
        return guarded(0, || dispatch::dispatch(hwnd, msg, wp, lp));
    }
    // SAFETY: default processing.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Container of a custom bar: keeps the client filling it and forwards
/// `EE_*` (some plug-ins send to their parent).
unsafe extern "system" fn bar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if is_ee(msg) {
        return guarded(0, || dispatch::dispatch(hwnd, msg, wp, lp));
    }
    if msg == WM_SIZE {
        // SAFETY: our container and its client child.
        unsafe {
            let child = GetWindow(hwnd, GW_CHILD);
            if !child.is_null() {
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                MoveWindow(child, 0, 0, rc.right, rc.bottom, 1);
            }
        }
        return 0;
    }
    if matches!(msg, WM_NOTIFY | WM_COMMAND | WM_DRAWITEM) {
        if let Some(r) = reflect(msg, wp, lp) {
            return r;
        }
    }
    if msg == WM_SETFOCUS {
        // SAFETY: as above.
        unsafe {
            let child = GetWindow(hwnd, GW_CHILD);
            if !child.is_null() {
                windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(child);
            }
        }
        return 0;
    }
    // SAFETY: default processing.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// SEH guard around a bar client's own window procedure: a fault inside
/// the plug-in's dialog procedure turns the plug-in off instead of
/// crashing the editor.
unsafe extern "system" fn client_guard_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    plugin: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        // SAFETY: removing our own subclass before the window goes.
        unsafe {
            RemoveWindowSubclass(hwnd, Some(client_guard_proc), CLIENT_SUBCLASS_ID);
            return DefSubclassProc(hwnd, msg, wp, lp);
        }
    }
    let faulted = host().is_some_and(|h| {
        h.entries
            .borrow()
            .get(plugin)
            .is_none_or(|e| matches!(e.info.state, PluginState::Faulted(_)))
    });
    if faulted {
        // SAFETY: default processing without the plug-in's procedure.
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    // SAFETY: called from the subclass chain of `hwnd`.
    match unsafe { seh::def_subclass(hwnd, msg, wp, lp) } {
        Ok(r) => r,
        Err(code) => {
            if let Some(h) = host() {
                h.fault(plugin, code);
            }
            0
        }
    }
}

/// `EE_CUSTOM_BAR_OPEN`.
///
/// # Safety
/// `info` comes from the plug-in; it is read through the SEH barrier.
pub unsafe fn open_bar(h: &Host, info: *mut CUSTOM_BAR_INFO) -> LRESULT {
    // SAFETY: barrier-protected read.
    let Ok(cbi) = (unsafe { seh::read(info) }) else {
        return 0;
    };
    if cbi.cbSize < 36 || cbi.hwndClient.is_null() {
        return 0;
    }
    // SAFETY: plain checks on a window handle.
    if unsafe { IsWindow(cbi.hwndClient) } == 0 {
        return 0;
    }
    let plugin = h
        .current_plugin()
        .or_else(|| owner_of_window(h, cbi.hwndClient));
    let Some(plugin) = plugin else {
        return 0;
    };
    // SAFETY: plug-in string, NUL-terminated per the SDK.
    let title = unsafe { read_wstr(cbi.pszTitle) }.unwrap_or_default();
    let pos = BarPos::from_sdk(cbi.iPos);
    // A plug-in has one bar: opening another replaces its previous one.
    // Bars of different plug-ins share a side (the app shows them as tabs).
    let replaced: Vec<u32> = h
        .bars
        .borrow()
        .iter()
        .filter(|b| b.info.plugin == plugin && !b.info.toolbar)
        .map(|b| b.info.id)
        .collect();
    for id in replaced {
        close_bar(h, id, CLOSED_ANOTHER_CUSTOM_BAR);
    }
    let Some(container) = dock(h, cbi.hwndClient, plugin) else {
        return 0;
    };
    let id = h.next_bar.get();
    h.next_bar.set(id + 1);
    // SAFETY: write back the bar window through the barrier.
    unsafe {
        let _ = seh::write(std::ptr::addr_of_mut!((*info).hwndCustomBar), container);
    }
    h.bars.borrow_mut().push(Bar {
        info: BarInfo {
            id,
            title,
            pos,
            plugin,
            toolbar: false,
            min_height: 0,
            hidden: false,
        },
        container,
        client: cbi.hwndClient,
        rect: None,
        applied: None,
        toolbar: None,
    });
    h.editor.request_repaint();
    id as LRESULT
}

/// Creates a container under the frame and re-parents `client` into it
/// (as EmEditor docks custom bars and toolbars).
fn dock(h: &Host, client: HWND, plugin: usize) -> Option<HWND> {
    register_classes();
    let cls = wide_nul(BAR_CLASS);
    // SAFETY: creating our container and re-parenting the plug-in window.
    unsafe {
        let c = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            cls.as_ptr(),
            std::ptr::null(),
            WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            0,
            0,
            1,
            1,
            h.frame,
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        if c.is_null() {
            return None;
        }
        let style = GetWindowLongPtrW(client, GWL_STYLE) as u32;
        let style = (style & !(WS_POPUP | WS_CAPTION | WS_THICKFRAME | WS_SYSMENU)) | WS_CHILD;
        SetWindowLongPtrW(client, GWL_STYLE, style as isize);
        SetParent(client, c);
        SetWindowPos(
            client,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
        );
        SetWindowSubclass(client, Some(client_guard_proc), CLIENT_SUBCLASS_ID, plugin);
        ShowWindow(client, SW_SHOW);
        Some(c)
    }
}

/// `EE_TOOLBAR_OPEN`: a plug-in toolbar docked in a strip at the top.
///
/// # Safety
/// `info` comes from the plug-in; read through the SEH barrier.
pub unsafe fn open_toolbar(h: &Host, info: *mut TOOLBAR_INFO) -> LRESULT {
    // SAFETY: barrier-protected read.
    let Ok(tb) = (unsafe { seh::read(info) }) else {
        return 0;
    };
    if tb.cbSize < 64 || tb.hwndClient.is_null() {
        return 0;
    }
    // SAFETY: window check.
    if unsafe { IsWindow(tb.hwndClient) } == 0 {
        return 0;
    }
    let Some(plugin) = h
        .current_plugin()
        .or_else(|| owner_of_window(h, tb.hwndClient))
    else {
        return 0;
    };
    // SAFETY: plug-in string.
    let title = unsafe { read_wstr(tb.pszTitle) }.unwrap_or_default();
    let Some(container) = dock(h, tb.hwndClient, plugin) else {
        return 0;
    };
    let id = h.next_bar.get();
    h.next_bar.set(id + 1);
    let mut stored = tb;
    stored.nID = id;
    stored.hwndRebar = container;
    // SAFETY: write back the id and the band window.
    unsafe {
        let _ = seh::write(std::ptr::addr_of_mut!((*info).nID), id);
        let _ = seh::write(std::ptr::addr_of_mut!((*info).hwndRebar), container);
    }
    let height = (tb.cyMinChild as i32).clamp(16, 200);
    h.bars.borrow_mut().push(Bar {
        info: BarInfo {
            id,
            title,
            pos: BarPos::Top,
            plugin,
            toolbar: true,
            min_height: height,
            hidden: false,
        },
        container,
        client: tb.hwndClient,
        rect: None,
        applied: None,
        toolbar: Some(Box::new(stored)),
    });
    h.editor.request_repaint();
    id as LRESULT
}

/// `EE_TOOLBAR_CLOSE`: `EVENT_TOOLBAR_CLOSED`; the client window is given
/// back to the frame hidden, not destroyed (per the SDK).
pub fn close_toolbar(h: &Host, id: u32) -> bool {
    let bar = {
        let mut bars = h.bars.borrow_mut();
        let Some(i) = bars.iter().position(|b| b.info.id == id && b.info.toolbar) else {
            return false;
        };
        bars.remove(i)
    };
    // SAFETY: our container; the plug-in keeps its client window.
    unsafe {
        if IsWindow(bar.client) != 0 {
            ShowWindow(bar.client, SW_HIDE);
            SetParent(bar.client, h.frame);
        }
        if IsWindow(bar.container) != 0 {
            DestroyWindow(bar.container);
        }
    }
    if let Some(tb) = &bar.toolbar {
        h.on_events(
            bar.info.plugin,
            EVENT_TOOLBAR_CLOSED,
            &**tb as *const TOOLBAR_INFO as isize,
        );
    }
    h.editor.request_repaint();
    true
}

/// `EE_TOOLBAR_SHOW`.
pub fn show_toolbar(h: &Host, id: u32, visible: bool) -> bool {
    let (plugin, tb) = {
        let mut bars = h.bars.borrow_mut();
        let Some(b) = bars.iter_mut().find(|b| b.info.id == id && b.info.toolbar) else {
            return false;
        };
        b.info.hidden = !visible;
        b.applied = None;
        (b.info.plugin, b.toolbar.clone())
    };
    if let Some(tb) = tb {
        h.on_events(
            plugin,
            EVENT_TOOLBAR_SHOW,
            &*tb as *const TOOLBAR_INFO as isize,
        );
    }
    h.post(Request::Layout);
    h.editor.request_repaint();
    true
}

/// The plug-in owning a window: the module of its dialog or window
/// procedure.
fn owner_of_window(h: &Host, hwnd: HWND) -> Option<usize> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
        GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };
    // DWLP_DLGPROC = DWLP_MSGRESULT + sizeof(LRESULT) + sizeof(DLGPROC) - 8 = 8 on x64.
    const DWLP_DLGPROC: i32 = 8;
    for idx in [DWLP_DLGPROC, GWLP_WNDPROC] {
        // SAFETY: reading window data of an existing window.
        let addr = unsafe { GetWindowLongPtrW(hwnd, idx) };
        if addr == 0 {
            continue;
        }
        let mut module = std::ptr::null_mut();
        // SAFETY: address lookup only.
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                addr as *const u16,
                &mut module,
            )
        };
        if ok != 0 {
            if let Some(i) = h.index_of_module(module as isize) {
                return Some(i);
            }
        }
    }
    None
}

/// Closes a bar: `EVENT_CUSTOM_BAR_CLOSING`, destroy the client and the
/// container, `EVENT_CUSTOM_BAR_CLOSED`.
pub fn close_bar(h: &Host, id: u32, flags: u32) -> bool {
    if h.bars
        .borrow()
        .iter()
        .any(|b| b.info.id == id && b.info.toolbar)
    {
        return close_toolbar(h, id);
    }
    let bar = {
        let mut bars = h.bars.borrow_mut();
        let Some(i) = bars.iter().position(|b| b.info.id == id) else {
            return false;
        };
        bars.remove(i)
    };
    let info = CUSTOM_BAR_CLOSE_INFO {
        nID: id,
        iPos: bar.info.pos.to_sdk(),
        dwFlags: flags,
    };
    // Some plug-ins wait for their (visible) bar while closing: a hidden
    // tab is shown first, as the bar being closed would be in EmEditor.
    // SAFETY: our own container window.
    unsafe {
        if IsWindow(bar.container) != 0 && IsWindowVisible(bar.container) == 0 {
            ShowWindow(bar.container, SW_SHOWNOACTIVATE);
        }
    }
    let trace = |what: &str| {
        if std::env::var_os("MYEDIT_PLUGINS_TRACE").is_some() {
            eprintln!("[plug-ins] barra {id}: {what}");
        }
    };
    trace("EVENT_CUSTOM_BAR_CLOSING");
    h.bar_event(bar.info.plugin, EVENT_CUSTOM_BAR_CLOSING, &info);
    trace("DestroyWindow");
    // SAFETY: windows we docked; the client belongs to the plug-in, which
    // was just told it is closing (as EmEditor does).
    unsafe {
        if IsWindow(bar.client) != 0 {
            DestroyWindow(bar.client);
        }
        if IsWindow(bar.container) != 0 {
            DestroyWindow(bar.container);
        }
    }
    trace("EVENT_CUSTOM_BAR_CLOSED");
    h.bar_event(bar.info.plugin, EVENT_CUSTOM_BAR_CLOSED, &info);
    trace("cerrada");
    h.editor.request_repaint();
    true
}

/// `EI_BRING_CUSTOM_BAR_TOP`: the position of the bar showing `client`.
pub fn bar_pos_of_client(h: &Host, client: HWND) -> i32 {
    let found = h
        .bars
        .borrow()
        .iter()
        .find(|b| b.client == client)
        .map(|b| (b.info.id, b.info.pos.to_sdk()));
    match found {
        Some((id, pos)) => {
            h.top_requests.borrow_mut().push(id);
            h.editor.request_repaint();
            pos
        }
        None => -1,
    }
}

/// Moves containers to the rectangles the egui layout reserved (and the
/// view over the text area). Runs at a safe point: plug-ins get `WM_SIZE`.
pub fn apply_layout(h: &Host) {
    let work: Vec<(HWND, Option<PxRect>)> = {
        let mut bars = h.bars.borrow_mut();
        bars.iter_mut()
            .filter(|b| b.rect != b.applied)
            .map(|b| {
                b.applied = b.rect;
                (b.container, if b.info.hidden { None } else { b.rect })
            })
            .collect()
    };
    for (c, r) in work {
        // SAFETY: our own container windows.
        unsafe {
            match r {
                Some(r) if r.right > r.left && r.bottom > r.top => {
                    SetWindowPos(
                        c,
                        HWND_TOP,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                _ => {
                    ShowWindow(c, SW_HIDE);
                }
            }
        }
    }
    let er = h.editor_rect.get();
    if h.view_rect_applied.replace(er) != er {
        // SAFETY: our hidden view window (never shown).
        unsafe {
            SetWindowPos(
                h.view,
                std::ptr::null_mut(),
                er.left,
                er.top,
                (er.right - er.left).max(1),
                (er.bottom - er.top).max(1),
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOREDRAW,
            );
        }
    }
}

/// Records the egui rectangle of a bar; layout happens at the next safe
/// point.
pub fn set_bar_rect(h: &Host, id: u32, rect: Option<PxRect>) {
    let changed = {
        let mut bars = h.bars.borrow_mut();
        match bars.iter_mut().find(|b| b.info.id == id) {
            Some(b) if b.rect != rect => {
                b.rect = rect;
                true
            }
            _ => false,
        }
    };
    if changed {
        h.post(Request::Layout);
    }
}
