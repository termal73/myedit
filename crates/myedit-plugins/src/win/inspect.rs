//! In-process inspection of plug-in windows (diagnostics and the e2e
//! tests): the text of every control under a window, including list-view
//! rows. Only our own process's windows are read.

use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::Controls::{
    HDM_GETITEMCOUNT, LVITEMW, LVM_GETHEADER, LVM_GETITEMCOUNT, LVM_GETITEMTEXTW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetClassNameW, GetWindowTextW, IsWindowVisible, SendMessageW,
};

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: buffer of the stated size.
    let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn text_of(h: HWND) -> String {
    let mut buf = vec![0u16; 1024];
    // SAFETY: buffer of the stated size.
    let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn list_rows(h: HWND) -> Vec<Vec<String>> {
    // SAFETY: list-view messages to a control of our own process; the
    // text buffer lives in this process.
    unsafe {
        let rows = SendMessageW(h, LVM_GETITEMCOUNT, 0, 0).max(0) as usize;
        let header = SendMessageW(h, LVM_GETHEADER, 0, 0) as HWND;
        let cols = if header.is_null() {
            1
        } else {
            SendMessageW(header, HDM_GETITEMCOUNT, 0, 0).max(1) as usize
        };
        let mut out = Vec::new();
        for r in 0..rows.min(500) {
            let mut row = Vec::new();
            for c in 0..cols.min(16) {
                let mut buf = vec![0u16; 512];
                let mut it: LVITEMW = std::mem::zeroed();
                it.iSubItem = c as i32;
                it.pszText = buf.as_mut_ptr();
                it.cchTextMax = buf.len() as i32;
                let n = SendMessageW(h, LVM_GETITEMTEXTW, r, &mut it as *mut _ as LPARAM);
                row.push(String::from_utf16_lossy(&buf[..n.max(0) as usize]));
            }
            out.push(row);
        }
        out
    }
}

unsafe extern "system" fn collect(h: HWND, lp: LPARAM) -> i32 {
    // SAFETY: `lp` is the Vec passed by `describe`.
    let out = unsafe { &mut *(lp as *mut Vec<String>) };
    let cls = class_of(h);
    // SAFETY: window query.
    let vis = if unsafe { IsWindowVisible(h) } != 0 {
        ""
    } else {
        " (oculta)"
    };
    if cls.eq_ignore_ascii_case("SysListView32") {
        out.push(format!("{cls}{vis}:"));
        for row in list_rows(h) {
            out.push(format!("  | {}", row.join(" | ")));
        }
    } else {
        out.push(format!("{cls}{vis}: {}", text_of(h)));
    }
    1
}

/// One line per descendant control: `class: text`, list views as rows.
pub fn describe(hwnd: isize) -> Vec<String> {
    let mut out = Vec::new();
    // SAFETY: the callback only reads; `out` outlives the calls.
    unsafe { collect(hwnd as HWND, &mut out as *mut _ as LPARAM) };
    // SAFETY: enumeration with a callback that only reads.
    unsafe { EnumChildWindows(hwnd as HWND, Some(collect), &mut out as *mut _ as LPARAM) };
    out
}

struct Find {
    class: String,
    text: String,
    found: HWND,
}

unsafe extern "system" fn find_cb(h: HWND, lp: LPARAM) -> i32 {
    // SAFETY: `lp` is the `Find` passed by `find_control`.
    let f = unsafe { &mut *(lp as *mut Find) };
    if class_of(h).eq_ignore_ascii_case(&f.class)
        && text_of(h).replace('&', "").to_lowercase().contains(&f.text)
    {
        f.found = h;
        return 0;
    }
    1
}

/// First descendant control of `class` whose text (without `&`) contains
/// `text` (case-insensitive); 0 if none.
pub fn find_control(hwnd: isize, class: &str, text: &str) -> isize {
    let mut f = Find {
        class: class.to_owned(),
        text: text.to_lowercase(),
        found: std::ptr::null_mut(),
    };
    // SAFETY: enumeration with a read-only callback.
    unsafe { EnumChildWindows(hwnd as HWND, Some(find_cb), &mut f as *mut _ as LPARAM) };
    f.found as isize
}
