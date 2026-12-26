//! Fault attribution: a vectored exception handler that only *records*
//! which plug-in module raised a hardware exception (access violation,
//! illegal instruction...). Exceptions inside our SEH trampolines are then
//! handled there; faults in plug-in code that runs outside them (their own
//! threads or window procedures reached by `DispatchMessage`) at least
//! leave a log line naming the plug-in before the process goes down.

use std::sync::Mutex;

use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};

/// Loaded plug-in modules: (module handle, file name).
static MODULES: Mutex<Vec<(isize, String)>> = Mutex::new(Vec::new());
/// Faults attributed so far (plug-in, code).
static SEEN: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

pub fn register_module(module: isize, name: &str) {
    if module != 0 {
        if let Ok(mut m) = MODULES.lock() {
            m.push((module, name.to_owned()));
        }
    }
}

pub fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: first-chance handler that only reads the exception record.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(0, Some(handler));
    });
}

/// Faults attributed to plug-ins (diagnostics).
pub fn seen() -> Vec<(String, u32)> {
    SEEN.lock().map(|s| s.clone()).unwrap_or_default()
}

unsafe extern "system" fn handler(ep: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: the system passes valid exception pointers.
    let (code, addr) = unsafe {
        let r = (*ep).ExceptionRecord;
        if r.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        ((*r).ExceptionCode as u32, (*r).ExceptionAddress)
    };
    // Hardware faults only (not C++ / Rust exceptions plug-ins may use).
    let hardware = code == EXCEPTION_ACCESS_VIOLATION as u32
        || code == 0xC000_001D // illegal instruction
        || code == 0xC000_0094 // integer divide by zero
        || code == 0xC000_0096; // privileged instruction
    if !hardware {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let mut module = std::ptr::null_mut();
    // SAFETY: address lookup only.
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            addr as *const u16,
            &mut module,
        )
    };
    if ok == 0 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // try_lock: never block inside an exception handler.
    let name = MODULES.try_lock().ok().and_then(|m| {
        m.iter()
            .find(|(h, _)| *h == module as isize)
            .map(|(_, n)| n.clone())
    });
    if let Some(name) = name {
        if let Ok(mut s) = SEEN.try_lock() {
            if !s.iter().any(|(n, c)| *n == name && *c == code) {
                eprintln!("myedit-plugins: excepción 0x{code:08X} en {name} (dirección {addr:?})");
                s.push((name, code));
            }
        }
    }
    EXCEPTION_CONTINUE_SEARCH
}
