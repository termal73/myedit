//! Import-table shims applied only to loaded plug-in modules (no global
//! hooks): `GetFocus`, `SetFocus` and `WindowFromPoint` see our hidden
//! `EmEditorView` window as the editor while the egui text area has the
//! keyboard focus, which is what plug-ins built on the SDK framework check.

use std::ffi::{c_void, CStr};

use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_READWRITE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowRect, WindowFromPoint};

use super::host::host;

unsafe extern "system" fn shim_get_focus() -> HWND {
    // SAFETY: plain Win32 call.
    let real = unsafe { GetFocus() };
    std::panic::catch_unwind(|| match host() {
        Some(h) if real == h.frame && h.editor_focused.get() => h.view,
        _ => real,
    })
    .unwrap_or(real)
}

unsafe extern "system" fn shim_set_focus(hwnd: HWND) -> HWND {
    let target = std::panic::catch_unwind(|| match host() {
        Some(h) if hwnd == h.view => {
            h.editor_focused.set(true);
            h.frame
        }
        _ => hwnd,
    })
    .unwrap_or(hwnd);
    // SAFETY: plain Win32 call.
    let prev = unsafe { SetFocus(target) };
    std::panic::catch_unwind(|| match host() {
        Some(h) if prev == h.frame && h.editor_focused.get() => h.view,
        _ => prev,
    })
    .unwrap_or(prev)
}

unsafe extern "system" fn shim_window_from_point(pt: POINT) -> HWND {
    // SAFETY: plain Win32 call.
    let real = unsafe { WindowFromPoint(pt) };
    std::panic::catch_unwind(|| {
        let Some(h) = host() else { return real };
        if real != h.frame {
            return real;
        }
        let mut rc: RECT = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: our view window.
        unsafe { GetWindowRect(h.view, &mut rc) };
        if pt.x >= rc.left && pt.x < rc.right && pt.y >= rc.top && pt.y < rc.bottom {
            h.view
        } else {
            real
        }
    })
    .unwrap_or(real)
}

fn shim_for(name: &[u8]) -> Option<*const c_void> {
    Some(match name {
        b"GetFocus" => shim_get_focus as *const c_void,
        b"SetFocus" => shim_set_focus as *const c_void,
        b"WindowFromPoint" => shim_window_from_point as *const c_void,
        _ => return None,
    })
}

unsafe fn rd<T: Copy>(base: usize, off: usize) -> T {
    // SAFETY: caller keeps `off` inside the mapped image.
    unsafe { std::ptr::read_unaligned((base + off) as *const T) }
}

/// Patches the `USER32` imports of a loaded module. Best effort: any
/// unexpected layout leaves the module untouched.
pub fn patch_module(module: isize) -> usize {
    let base = module as usize;
    if base == 0 {
        return 0;
    }
    let mut patched = 0;
    // SAFETY: `module` is a mapped image loaded by us (headers validated by
    // the PE pre-check); offsets come from its own directories.
    unsafe {
        if rd::<u16>(base, 0) != 0x5A4D {
            return 0;
        }
        let nt = rd::<u32>(base, 0x3C) as usize;
        if rd::<u32>(base, nt) != 0x4550 {
            return 0;
        }
        let opt = nt + 24;
        if rd::<u16>(base, opt) != 0x20B {
            return 0;
        }
        // Import directory: data directory entry 1 at opt + 112 + 8.
        let imp_rva = rd::<u32>(base, opt + 120) as usize;
        if imp_rva == 0 {
            return 0;
        }
        let mut desc = base + imp_rva;
        loop {
            let int_rva = rd::<u32>(desc, 0) as usize;
            let name_rva = rd::<u32>(desc, 12) as usize;
            let iat_rva = rd::<u32>(desc, 16) as usize;
            if name_rva == 0 && iat_rva == 0 {
                break;
            }
            let dll = CStr::from_ptr((base + name_rva) as *const i8).to_bytes();
            if dll.eq_ignore_ascii_case(b"user32.dll") && int_rva != 0 {
                let mut k = 0;
                loop {
                    let thunk = rd::<u64>(base + int_rva, k * 8);
                    if thunk == 0 {
                        break;
                    }
                    if thunk & (1 << 63) == 0 {
                        let name =
                            CStr::from_ptr((base + thunk as usize + 2) as *const i8).to_bytes();
                        if let Some(shim) = shim_for(name) {
                            let slot = (base + iat_rva + k * 8) as *mut usize;
                            let mut old = 0;
                            if VirtualProtect(slot.cast(), 8, PAGE_READWRITE, &mut old) != 0 {
                                std::ptr::write_volatile(slot, shim as usize);
                                VirtualProtect(slot.cast(), 8, old, &mut old);
                                patched += 1;
                            }
                        }
                    }
                    k += 1;
                }
            }
            desc += 20;
        }
    }
    patched
}
