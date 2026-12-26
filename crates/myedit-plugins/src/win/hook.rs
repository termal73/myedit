//! Thread-local `WH_GETMESSAGE` hook: every keyboard and mouse message the
//! UI thread removes from its queue is offered to the plug-ins as
//! `EP_PRE_TRANSLATE_MSG` (custom bars run `IsDialogMessage` there, so Tab
//! and arrows work inside them). A plug-in returning TRUE eats it.

use std::cell::Cell;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, MSG, PM_REMOVE, WH_GETMESSAGE,
    WM_KEYFIRST, WM_KEYLAST, WM_MOUSEFIRST, WM_MOUSELAST, WM_NULL,
};

use super::host::host;
use crate::sdk::EP_PRE_TRANSLATE_MSG;

thread_local! {
    static HOOK: Cell<HHOOK> = const { Cell::new(std::ptr::null_mut()) };
}

pub fn install() {
    HOOK.with(|h| {
        if h.get().is_null() {
            // SAFETY: hook limited to the current thread (no DLL injection).
            let hk = unsafe {
                SetWindowsHookExW(
                    WH_GETMESSAGE,
                    Some(get_msg_proc),
                    std::ptr::null_mut(),
                    GetCurrentThreadId(),
                )
            };
            h.set(hk);
        }
    });
}

pub fn uninstall() {
    HOOK.with(|h| {
        let hk = h.replace(std::ptr::null_mut());
        if !hk.is_null() {
            // SAFETY: our own hook.
            unsafe { UnhookWindowsHookEx(hk) };
        }
    });
}

unsafe extern "system" fn get_msg_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && wp == PM_REMOVE as usize && lp != 0 {
        let _ = std::panic::catch_unwind(|| {
            let msg = lp as *mut MSG;
            // SAFETY: the system passes a valid MSG for this hook.
            let m = unsafe { (*msg).message };
            let input = (WM_KEYFIRST..=WM_KEYLAST).contains(&m)
                || (WM_MOUSEFIRST..=WM_MOUSELAST).contains(&m);
            if !input {
                return;
            }
            let Some(h) = host() else { return };
            if !h.initialized.get() || h.closing.get() || h.depth.get() > 0 {
                return;
            }
            for i in h.active_indices() {
                if h.plugin_proc(i, EP_PRE_TRANSLATE_MSG, 0, msg as isize) != 0 {
                    // SAFETY: rewriting the message is how this hook eats it.
                    unsafe { (*msg).message = WM_NULL };
                    break;
                }
            }
        });
    }
    // SAFETY: chain to the next hook.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wp, lp) }
}
