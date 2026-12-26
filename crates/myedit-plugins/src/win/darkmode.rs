//! Dark theme for plug-in dialogs (`EI_IS_VERY_DARK`, `EI_WM_INITDIALOG`,
//! `EI_WM_CTLCOLOR`, `EI_WM_THEMECHANGED`, `EI_INIT_LISTVIEW`): the
//! documented Windows mechanisms (dark title bar, `DarkMode_Explorer`
//! control theme, dark brush and colours).

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, SetBkColor, SetTextColor, HDC};
use windows_sys::Win32::UI::Controls::SetWindowTheme;
use windows_sys::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GetClassNameW, SendMessageW};

use crate::text16::wide_nul;

/// Background and text of dark plug-in windows (COLORREF).
pub const BACK: u32 = 0x0020_2020;
pub const TEXT: u32 = 0x00E0_E0E0;
const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;

static BRUSH: AtomicIsize = AtomicIsize::new(0);

fn brush() -> isize {
    let b = BRUSH.load(Ordering::Relaxed);
    if b != 0 {
        return b;
    }
    // SAFETY: a solid brush kept for the life of the process.
    let nb = unsafe { CreateSolidBrush(BACK) } as isize;
    BRUSH.store(nb, Ordering::Relaxed);
    nb
}

unsafe extern "system" fn theme_child(h: HWND, _: LPARAM) -> i32 {
    let mut buf = [0u16; 64];
    // SAFETY: buffer of the stated size.
    let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), 64) };
    let cls = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    let theme = wide_nul(
        if cls.eq_ignore_ascii_case("Edit") || cls.eq_ignore_ascii_case("ComboBox") {
            "DarkMode_CFD"
        } else {
            "DarkMode_Explorer"
        },
    );
    // SAFETY: theming a control of our process.
    unsafe { SetWindowTheme(h, theme.as_ptr(), std::ptr::null()) };
    if cls.eq_ignore_ascii_case("SysListView32") {
        list_view(h);
    }
    1
}

thread_local! {
    static THEMING: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` unless it is already running. `SetWindowTheme` sends
/// `WM_THEMECHANGED`, and plug-ins answer it by asking for the theme again.
fn once(f: impl FnOnce()) {
    if !THEMING.replace(true) {
        f();
        THEMING.set(false);
    }
}

/// Dark title bar and dark control themes for a dialog and its children.
pub fn apply(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    let on: i32 = 1;
    // SAFETY: attribute of a window of our process; children enumerated.
    once(|| unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as _,
            (&on as *const i32).cast(),
            4,
        );
        let theme = wide_nul("DarkMode_Explorer");
        SetWindowTheme(hwnd, theme.as_ptr(), std::ptr::null());
        EnumChildWindows(hwnd, Some(theme_child), 0);
    });
}

/// `WM_CTLCOLOR*`: dark colours on the HDC and the dark brush.
pub fn ctl_color(hdc: *mut c_void) -> isize {
    if hdc.is_null() {
        return 0;
    }
    // SAFETY: the HDC the plug-in got with its WM_CTLCOLOR* message.
    unsafe {
        SetTextColor(hdc as HDC, TEXT);
        SetBkColor(hdc as HDC, BACK);
    }
    brush()
}

/// Dark colours of a list view.
pub fn list_view(hwnd: HWND) {
    const LVM_SETBKCOLOR: u32 = 0x1001;
    const LVM_SETTEXTCOLOR: u32 = 0x1024;
    const LVM_SETTEXTBKCOLOR: u32 = 0x1026;
    if hwnd.is_null() {
        return;
    }
    // SAFETY: messages to a list view of our process.
    once(|| unsafe {
        SendMessageW(hwnd, LVM_SETBKCOLOR, 0, BACK as isize);
        SendMessageW(hwnd, LVM_SETTEXTBKCOLOR, 0, BACK as isize);
        SendMessageW(hwnd, LVM_SETTEXTCOLOR, 0, TEXT as isize);
        let theme = wide_nul("DarkMode_Explorer");
        SetWindowTheme(hwnd, theme.as_ptr(), std::ptr::null());
    });
}
