//! Small pieces of desktop integration with the system shell:
//!
//! * opening web and mail addresses with the default program;
//! * the recent documents of the taskbar jump list (Windows: the shell
//!   lists the files passed to `SHAddToRecentDocs` under "Recientes" once
//!   My Edit is registered for them, see `myedit-shell::assoc`);
//! * "Minimizar todas las ventanas": every My Edit window of this user;
//! * whether a saved window position is still on a monitor;
//! * the notification area icon ([`Tray`], Windows).

/// Opens `url` (already checked to be `http(s)` or `mailto`) with the
/// default program.
pub fn open_url(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: NUL-terminated strings that outlive the call.
        let r = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if r as isize > 32 {
            Ok(())
        } else {
            Err(format!("No se pudo abrir {url}"))
        }
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("No se pudo abrir {url}: {e}"))
    }
}

/// Adds `path` to the system's recent documents (Windows jump list).
/// Never from tests or e2e builds: it would write to the real profile.
pub fn add_recent_doc(path: &std::path::Path) {
    #[cfg(all(windows, not(test), not(feature = "e2e")))]
    {
        use windows_sys::Win32::UI::Shell::{SHAddToRecentDocs, SHARD_PATHW};
        let w: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: NUL-terminated path that outlives the call.
        unsafe { SHAddToRecentDocs(SHARD_PATHW as u32, w.as_ptr().cast()) };
    }
    #[cfg(not(all(windows, not(test), not(feature = "e2e"))))]
    let _ = path;
}

/// True when two executable paths are the same program (Windows paths are
/// case-insensitive).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn same_exe(a: &std::path::Path, b: &std::path::Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// Whether the point `p` (logical points of the primary monitor's scale)
/// is on some monitor. Unknown (other systems): true.
pub fn point_visible(p: [f32; 2]) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL};
        use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
        // SAFETY: plain Win32 calls without pointers.
        unsafe {
            let scale = GetDpiForSystem().max(96) as f32 / 96.0;
            let pt = POINT {
                x: (p[0] * scale) as i32,
                y: (p[1] * scale) as i32,
            };
            !MonitorFromPoint(pt, MONITOR_DEFAULTTONULL).is_null()
        }
    }
    #[cfg(not(windows))]
    {
        let _ = p;
        true
    }
}

/// Test windows (e2e builds, or `MYEDIT_TEST_MONITOR=2`): where the window
/// goes, in points, so it opens on the second monitor and not on the
/// main one. `MYEDIT_TEST_MONITOR=1` (or `0`) keeps the normal placement.
/// Only reads monitor geometry. `None` outside tests, or when there is no
/// second monitor (the window then opens where it normally would).
pub fn test_window_position() -> Option<[f32; 2]> {
    let var = std::env::var("MYEDIT_TEST_MONITOR").ok();
    let wanted = match var.as_deref().map(str::trim) {
        Some("2") => true,
        Some(_) => false,
        None => cfg!(feature = "e2e"),
    };
    if !wanted {
        return None;
    }
    secondary_work_area().map(|(x, y, scale)| {
        // A small offset into the work area, in points of that monitor.
        [x / scale + 40.0, y / scale + 40.0]
    })
}

/// The work area of the first monitor that is not the primary one: its
/// top-left corner in physical pixels and its scale (DPI / 96).
#[cfg(windows)]
fn secondary_work_area() -> Option<(f32, f32, f32)> {
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    const MONITORINFOF_PRIMARY: u32 = 1;
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> i32 {
        // SAFETY: `data` is the `Vec` passed by `secondary_work_area`.
        let found = unsafe { &mut *(data as *mut Vec<HMONITOR>) };
        found.push(m);
        1
    }
    let mut monitors: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback only pushes into `monitors`, which outlives the
    // call; MONITORINFO is sized before GetMonitorInfoW reads it.
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(each),
            &mut monitors as *mut Vec<HMONITOR> as LPARAM,
        );
        for m in monitors {
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(m, &mut info) == 0 || info.dwFlags & MONITORINFOF_PRIMARY != 0 {
                continue;
            }
            let (mut dx, mut dy) = (96u32, 96u32);
            if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) != 0 {
                dx = 96;
            }
            let scale = dx.max(96) as f32 / 96.0;
            return Some((info.rcWork.left as f32, info.rcWork.top as f32, scale));
        }
    }
    None
}

#[cfg(not(windows))]
fn secondary_work_area() -> Option<(f32, f32, f32)> {
    None
}

/// Minimizes the other top-level windows of this program (other
/// processes of the same executable). The caller minimizes its own.
/// Returns how many were minimized.
pub fn minimize_other_windows() -> usize {
    #[cfg(windows)]
    {
        win::minimize_others()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

#[cfg(windows)]
mod win {
    use std::path::PathBuf;

    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        ShowWindowAsync, GW_OWNER, SW_MINIMIZE,
    };

    fn exe_of(pid: u32) -> Option<PathBuf> {
        // SAFETY: handle opened and closed here; buffer of `n` units.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = vec![0u16; 32768];
            let mut n = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n);
            CloseHandle(h);
            (ok != 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..n as usize])))
        }
    }

    struct Ctx {
        me: u32,
        exe: PathBuf,
        found: Vec<HWND>,
    }

    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        let c = &mut *(l as *mut Ctx);
        if IsWindowVisible(h) == 0 || IsIconic(h) != 0 || !GetWindow(h, GW_OWNER).is_null() {
            return 1;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &mut pid);
        if pid != c.me && exe_of(pid).is_some_and(|e| super::same_exe(&e, &c.exe)) {
            c.found.push(h);
        }
        1
    }

    pub fn minimize_others() -> usize {
        let Ok(exe) = std::env::current_exe() else {
            return 0;
        };
        let mut c = Ctx {
            // SAFETY: no arguments.
            me: unsafe { GetCurrentProcessId() },
            exe,
            found: Vec::new(),
        };
        // SAFETY: the callback only runs during EnumWindows, while `c`
        // lives.
        unsafe {
            EnumWindows(Some(each), &mut c as *mut Ctx as LPARAM);
            for h in &c.found {
                ShowWindowAsync(*h, SW_MINIMIZE);
            }
        }
        c.found.len()
    }
}

// ----------------------------------------------------------------------
// Notification area icon (Windows)
// ----------------------------------------------------------------------

/// What the tray icon asks the app.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    /// The window was shown again.
    Shown,
    /// "Salir" in the icon's menu (the window is shown first, so the
    /// unsaved-changes questions can be answered).
    Exit,
}

#[cfg(windows)]
pub use tray::Tray;

#[cfg(windows)]
mod tray {
    use std::cell::RefCell;
    use std::sync::mpsc::{channel, Receiver, Sender};

    use eframe::egui::Context;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, PostMessageW, PostQuitMessage,
        RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, ShowWindow, TrackPopupMenu,
        TranslateMessage, HWND_MESSAGE, MF_STRING, MSG, SW_RESTORE, SW_SHOW, TPM_NONOTIFY,
        TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
        WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
    };

    const WM_TRAY: u32 = WM_APP + 1;
    const CMD_SHOW: usize = 1;
    const CMD_EXIT: usize = 2;

    struct State {
        main: HWND,
        tx: Sender<super::TrayEvent>,
        ctx: Context,
        taskbar_created: u32,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// SAFETY: `h` is the tray's message window.
    unsafe fn icon_data(h: HWND) -> NOTIFYICONDATAW {
        let mut d: NOTIFYICONDATAW = std::mem::zeroed();
        d.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        d.hWnd = h;
        d.uID = 1;
        d
    }

    /// SAFETY: `h` is the tray's message window.
    unsafe fn add_icon(h: HWND) {
        let mut d = icon_data(h);
        d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        d.uCallbackMessage = WM_TRAY;
        // Icon resource 1 of myedit.exe (build.rs).
        d.hIcon = LoadIconW(GetModuleHandleW(std::ptr::null()), 1 as _);
        for (i, u) in "My Edit".encode_utf16().enumerate() {
            d.szTip[i] = u;
        }
        Shell_NotifyIconW(NIM_ADD, &d);
    }

    fn send(ev: super::TrayEvent) {
        STATE.with(|s| {
            if let Some(s) = s.borrow().as_ref() {
                // SAFETY: the main window outlives the tray (dropped first).
                unsafe {
                    ShowWindow(s.main, SW_SHOW);
                    ShowWindow(s.main, SW_RESTORE);
                    SetForegroundWindow(s.main);
                }
                let _ = s.tx.send(ev);
                s.ctx.request_repaint();
            }
        });
    }

    unsafe extern "system" fn proc_(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        let created = STATE.with(|s| s.borrow().as_ref().map_or(0, |s| s.taskbar_created));
        match msg {
            WM_TRAY => match (l & 0xFFFF) as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => send(super::TrayEvent::Shown),
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    let m = CreatePopupMenu();
                    let show = wide("Mostrar My Edit");
                    let exit = wide("Salir");
                    AppendMenuW(m, MF_STRING, CMD_SHOW, show.as_ptr());
                    AppendMenuW(m, MF_STRING, CMD_EXIT, exit.as_ptr());
                    let mut p = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut p);
                    // Required for the menu to close when clicking elsewhere.
                    SetForegroundWindow(h);
                    let cmd = TrackPopupMenu(
                        m,
                        TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                        p.x,
                        p.y,
                        0,
                        h,
                        std::ptr::null(),
                    ) as usize;
                    DestroyMenu(m);
                    match cmd {
                        CMD_SHOW => send(super::TrayEvent::Shown),
                        CMD_EXIT => send(super::TrayEvent::Exit),
                        _ => {}
                    }
                }
                _ => {}
            },
            WM_CLOSE => {
                Shell_NotifyIconW(NIM_DELETE, &icon_data(h));
                DestroyWindow(h);
            }
            WM_DESTROY => PostQuitMessage(0),
            // Explorer restarted: the icon must be added again.
            m if m != 0 && m == created => add_icon(h),
            _ => return DefWindowProcW(h, msg, w, l),
        }
        0
    }

    /// The icon in the notification area, on its own thread with a
    /// message-only window. Dropping it removes the icon.
    pub struct Tray {
        window: isize,
        rx: Receiver<super::TrayEvent>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Tray {
        /// Adds the icon for the main window `main` (HWND).
        pub fn start(main: isize, ctx: Context) -> Option<Tray> {
            let (tx, rx) = channel();
            let (wtx, wrx) = channel::<isize>();
            let thread = std::thread::Builder::new()
                .name("myedit-tray".into())
                .spawn(move || {
                    let class = wide("MyEditTray");
                    // SAFETY: class and window of this thread; the message
                    // loop ends with WM_CLOSE -> WM_DESTROY.
                    unsafe {
                        let inst = GetModuleHandleW(std::ptr::null());
                        let wc = WNDCLASSW {
                            lpfnWndProc: Some(proc_),
                            hInstance: inst,
                            lpszClassName: class.as_ptr(),
                            ..std::mem::zeroed()
                        };
                        RegisterClassW(&wc);
                        let h = CreateWindowExW(
                            0,
                            class.as_ptr(),
                            class.as_ptr(),
                            0,
                            0,
                            0,
                            0,
                            0,
                            HWND_MESSAGE,
                            std::ptr::null_mut(),
                            inst,
                            std::ptr::null(),
                        );
                        if h.is_null() {
                            let _ = wtx.send(0);
                            return;
                        }
                        let tc = wide("TaskbarCreated");
                        STATE.with(|s| {
                            *s.borrow_mut() = Some(State {
                                main: main as HWND,
                                tx,
                                ctx,
                                taskbar_created: RegisterWindowMessageW(tc.as_ptr()),
                            })
                        });
                        add_icon(h);
                        let _ = wtx.send(h as isize);
                        let mut msg: MSG = std::mem::zeroed();
                        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        STATE.with(|s| s.borrow_mut().take());
                    }
                })
                .ok()?;
            let window = wrx.recv().unwrap_or(0);
            if window == 0 {
                let _ = thread.join();
                return None;
            }
            Some(Tray {
                window,
                rx,
                thread: Some(thread),
            })
        }

        pub fn try_recv(&self) -> Option<super::TrayEvent> {
            self.rx.try_recv().ok()
        }
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            // SAFETY: posting to the tray's own window (it may be gone).
            unsafe { PostMessageW(self.window as HWND, WM_CLOSE, 0, 0) };
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// Hides the main window (minimized to the tray).
    pub fn hide(main: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
        // SAFETY: our own main window.
        unsafe { ShowWindow(main as HWND, SW_HIDE) };
    }
}

#[cfg(windows)]
pub use tray::hide as hide_window;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn same_exe_follows_the_platform() {
        assert!(same_exe(Path::new("/a/myedit"), Path::new("/a/myedit")));
        assert_eq!(
            same_exe(Path::new(r"C:\A\MyEdit.exe"), Path::new(r"c:\a\myedit.EXE")),
            cfg!(windows)
        );
        assert!(!same_exe(Path::new("/a/myedit"), Path::new("/b/myedit")));
    }

    #[test]
    fn primary_monitor_origin_is_visible() {
        assert!(point_visible([10.0, 10.0]));
        if cfg!(windows) {
            assert!(!point_visible([-100000.0, -100000.0]));
        }
    }

    #[cfg(windows)]
    #[test]
    fn no_other_windows_of_the_test_binary() {
        // The test harness has no windows: nothing to minimize.
        assert_eq!(minimize_other_windows(), 0);
    }
}
