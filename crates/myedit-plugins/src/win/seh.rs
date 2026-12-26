//! Rust side of the SEH barrier (`seh.c`): every entry point of a plug-in
//! is called through one of these, which turn a structured exception into
//! `Err(exception code)`.

use std::ffi::c_void;

use crate::ffi::{BOOL, HWND};

#[allow(clashing_extern_declarations)]
unsafe extern "C" {
    fn mye_call_oncommand(f: *const c_void, view: HWND, code: *mut u32) -> i32;
    fn mye_call_querystatus(
        f: *const c_void,
        view: HWND,
        checked: *mut BOOL,
        ret: *mut BOOL,
        code: *mut u32,
    ) -> i32;
    fn mye_call_onevents(f: *const c_void, view: HWND, ev: u32, lp: isize, code: *mut u32) -> i32;
    fn mye_call_getid(f: *const c_void, ret: *mut u32, code: *mut u32) -> i32;
    fn mye_call_pluginproc(
        f: *const c_void,
        h: HWND,
        msg: u32,
        wp: usize,
        lp: isize,
        ret: *mut isize,
        code: *mut u32,
    ) -> i32;
    fn mye_call_defsubclass(
        h: HWND,
        msg: u32,
        wp: usize,
        lp: isize,
        ret: *mut isize,
        code: *mut u32,
    ) -> i32;
    fn mye_copy(dst: *mut c_void, src: *const c_void, n: usize, code: *mut u32) -> i32;
    fn mye_wcslen(p: *const u16, max: usize, len: *mut usize, code: *mut u32) -> i32;
    fn mye_strlen(p: *const u8, max: usize, len: *mut usize, code: *mut u32) -> i32;
    fn mye_load_library(
        path: *const u16,
        flags: u32,
        ret: *mut *mut c_void,
        err: *mut u32,
        code: *mut u32,
    ) -> i32;
}

/// Units copied per [`copy`] call when reading plug-in strings.
const STRING_CHUNK: usize = 1 << 20;

/// `Err(code)` when the plug-in raised a structured exception.
pub type SehResult<T> = Result<T, u32>;

fn done<T>(r: i32, v: T, code: u32) -> SehResult<T> {
    if r == 0 {
        Ok(v)
    } else {
        Err(code)
    }
}

/// # Safety
/// `f` must be a plug-in `OnCommand` export.
pub unsafe fn on_command(f: *const c_void, view: HWND) -> SehResult<()> {
    let mut code = 0;
    // SAFETY: caller contract; exceptions are caught by the trampoline.
    let r = unsafe { mye_call_oncommand(f, view, &mut code) };
    done(r, (), code)
}

/// # Safety
/// `f` must be a plug-in `QueryStatus` export. Returns `(enabled, checked)`.
pub unsafe fn query_status(f: *const c_void, view: HWND) -> SehResult<(bool, bool)> {
    let (mut checked, mut ret, mut code) = (0, 0, 0);
    // SAFETY: as above.
    let r = unsafe { mye_call_querystatus(f, view, &mut checked, &mut ret, &mut code) };
    done(r, (ret != 0, checked != 0), code)
}

/// # Safety
/// `f` must be a plug-in `OnEvents` export; `lp` valid for the event.
pub unsafe fn on_events(f: *const c_void, view: HWND, ev: u32, lp: isize) -> SehResult<()> {
    let mut code = 0;
    // SAFETY: as above.
    let r = unsafe { mye_call_onevents(f, view, ev, lp, &mut code) };
    done(r, (), code)
}

/// # Safety
/// `f` must be one of the `Get*ID` exports.
pub unsafe fn get_id(f: *const c_void) -> SehResult<u32> {
    let (mut ret, mut code) = (0, 0);
    // SAFETY: as above.
    let r = unsafe { mye_call_getid(f, &mut ret, &mut code) };
    done(r, ret, code)
}

/// # Safety
/// `f` must be a plug-in `PlugInProc` export; `wp`/`lp` valid for `msg`.
pub unsafe fn plugin_proc(
    f: *const c_void,
    h: HWND,
    msg: u32,
    wp: usize,
    lp: isize,
) -> SehResult<isize> {
    let (mut ret, mut code) = (0, 0);
    // SAFETY: as above.
    let r = unsafe { mye_call_pluginproc(f, h, msg, wp, lp, &mut ret, &mut code) };
    done(r, ret, code)
}

/// `DefSubclassProc` inside the barrier (runs the plug-in's window
/// procedure of a subclassed plug-in window).
///
/// # Safety
/// Must be called from a subclass procedure of `h`.
pub unsafe fn def_subclass(h: HWND, msg: u32, wp: usize, lp: isize) -> SehResult<isize> {
    let (mut ret, mut code) = (0, 0);
    // SAFETY: as above.
    let r = unsafe { mye_call_defsubclass(h, msg, wp, lp, &mut ret, &mut code) };
    done(r, ret, code)
}

/// Copies `n` bytes of plug-in memory inside the barrier.
///
/// # Safety
/// `dst` must be writable for `n` bytes; `src` is plug-in memory that may
/// be invalid (a fault is reported, not raised).
pub unsafe fn copy(dst: *mut c_void, src: *const c_void, n: usize) -> SehResult<()> {
    let mut code = 0;
    // SAFETY: as above.
    let r = unsafe { mye_copy(dst, src, n, &mut code) };
    done(r, (), code)
}

/// Reads a `T` from a plug-in pointer inside the barrier.
///
/// # Safety
/// `T` must be plain old data (any bit pattern valid).
pub unsafe fn read<T: Copy>(src: *const T) -> SehResult<T> {
    if src.is_null() {
        return Err(0xC000_0005);
    }
    let mut v = std::mem::MaybeUninit::<T>::uninit();
    // SAFETY: `v` is writable for size_of::<T>(); POD per the caller.
    unsafe {
        copy(v.as_mut_ptr().cast(), src.cast(), std::mem::size_of::<T>())?;
        Ok(v.assume_init())
    }
}

/// Writes a `T` to a plug-in pointer inside the barrier.
///
/// # Safety
/// `dst` is plug-in memory that should hold a `T`.
pub unsafe fn write<T: Copy>(dst: *mut T, v: T) -> SehResult<()> {
    if dst.is_null() {
        return Err(0xC000_0005);
    }
    // SAFETY: copying from a local into the plug-in buffer.
    unsafe {
        copy(
            dst.cast(),
            (&v as *const T).cast(),
            std::mem::size_of::<T>(),
        )
    }
}

/// Length of the NUL-terminated wide string at `p` (at most `max` units),
/// measured inside the barrier.
///
/// # Safety
/// `p` is plug-in memory that may be invalid (a fault is reported).
pub unsafe fn wcslen(p: *const u16, max: usize) -> SehResult<usize> {
    if p.is_null() {
        return Err(0xC000_0005);
    }
    let (mut len, mut code) = (0, 0);
    // SAFETY: faults are caught by the trampoline.
    let r = unsafe { mye_wcslen(p, max, &mut len, &mut code) };
    done(r, len, code)
}

/// Length of the NUL-terminated byte string at `p` (at most `max` bytes).
///
/// # Safety
/// As [`wcslen`].
pub unsafe fn strlen(p: *const u8, max: usize) -> SehResult<usize> {
    if p.is_null() {
        return Err(0xC000_0005);
    }
    let (mut len, mut code) = (0, 0);
    // SAFETY: faults are caught by the trampoline.
    let r = unsafe { mye_strlen(p, max, &mut len, &mut code) };
    done(r, len, code)
}

/// Copies `n` elements of plug-in memory at `p` into a new vector, in
/// bounded chunks, every one inside the barrier.
///
/// # Safety
/// `T` must be plain old data; `p` is plug-in memory that may be invalid.
unsafe fn copy_vec<T: Copy + Default>(p: *const T, n: usize) -> SehResult<Vec<T>> {
    let mut out = vec![T::default(); n];
    let mut at = 0;
    while at < n {
        let k = (n - at).min(STRING_CHUNK);
        // SAFETY: `out` has room for `k` elements at `at`; `p + at` is
        // plug-in memory, faults are reported.
        unsafe {
            copy(
                out.as_mut_ptr().add(at).cast(),
                p.add(at).cast(),
                k * std::mem::size_of::<T>(),
            )?;
        }
        at += k;
    }
    Ok(out)
}

/// The units of the NUL-terminated wide string at `p` (at most `max`),
/// length and copy both inside the barrier.
///
/// # Safety
/// `p` is plug-in memory that may be invalid (a fault is reported).
pub unsafe fn read_wide(p: *const u16, max: usize) -> SehResult<Vec<u16>> {
    // SAFETY: forwarded; both steps are barrier-protected.
    unsafe {
        let n = wcslen(p, max)?;
        copy_vec(p, n)
    }
}

/// The bytes of the NUL-terminated string at `p` (at most `max`).
///
/// # Safety
/// As [`read_wide`].
pub unsafe fn read_narrow(p: *const u8, max: usize) -> SehResult<Vec<u8>> {
    // SAFETY: forwarded; both steps are barrier-protected.
    unsafe {
        let n = strlen(p, max)?;
        copy_vec(p, n)
    }
}

/// `LoadLibraryExW(path, NULL, flags)` inside the barrier: `Ok((module,
/// GetLastError()))`, or `Err(code)` when loading (the DLL's own DllMain or
/// TLS callbacks) raised a structured exception.
///
/// # Safety
/// `path` must be NUL-terminated. Loading a DLL runs its code.
pub unsafe fn load_library(path: &[u16], flags: u32) -> SehResult<(isize, u32)> {
    let (mut m, mut err, mut code) = (std::ptr::null_mut(), 0, 0);
    // SAFETY: NUL-terminated path; faults are caught by the trampoline.
    let r = unsafe { mye_load_library(path.as_ptr(), flags, &mut m, &mut err, &mut code) };
    done(r, (m as isize, err), code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS,
        PAGE_READWRITE,
    };

    /// A committed page followed by an inaccessible one.
    struct Guarded(*mut u8);

    impl Guarded {
        fn new() -> Guarded {
            // SAFETY: plain allocation; the second page stays no-access.
            unsafe {
                let p = VirtualAlloc(std::ptr::null(), 8192, MEM_RESERVE, PAGE_NOACCESS) as *mut u8;
                assert!(!p.is_null());
                let c = VirtualAlloc(p.cast(), 4096, MEM_COMMIT, PAGE_READWRITE);
                assert!(!c.is_null());
                Guarded(p)
            }
        }
    }

    impl Drop for Guarded {
        fn drop(&mut self) {
            // SAFETY: allocated by `new`.
            unsafe { VirtualFree(self.0.cast(), 0, MEM_RELEASE) };
        }
    }

    /// Plug-in strings without a terminator before unmapped memory, or bogus
    /// pointers, fault inside the barrier instead of in Rust (finding M3:
    /// `wcslen` / `read_astr` / the `EE_REPLACEA` loop read them raw).
    #[test]
    fn string_reads_fault_inside_the_barrier() {
        let g = Guarded::new();
        // SAFETY: the first page is ours; strings run into the second one.
        unsafe {
            std::ptr::write_bytes(g.0, b'a', 4096);
            assert!(strlen(g.0, usize::MAX).is_err());
            assert!(read_narrow(g.0, usize::MAX).is_err());
            assert!(read_wide(g.0.cast(), usize::MAX).is_err());
            assert!(crate::text16::read_wstr(g.0.cast()).is_none());
            assert!(super::super::dispatch::read_astr_n(g.0).is_none());
            // Bounded by `max` inside the page.
            assert_eq!(read_narrow(g.0, 10).unwrap(), vec![b'a'; 10]);
            // Terminated strings read whole; the length is returned.
            *g.0.add(4095) = 0;
            assert_eq!(strlen(g.0, usize::MAX), Ok(4095));
            let (s, n) = super::super::dispatch::read_astr_n(g.0).unwrap();
            assert_eq!((s.len(), n), (4095, 4095));
            let w: Vec<u16> = "hola".encode_utf16().chain([0]).collect();
            std::ptr::copy_nonoverlapping(w.as_ptr(), g.0.cast::<u16>(), w.len());
            assert_eq!(
                crate::text16::read_wstr(g.0.cast()).as_deref(),
                Some("hola")
            );
            assert!(read_wide(8 as *const u16, 10).is_err());
            assert!(crate::text16::read_wstr(std::ptr::null()).is_none());
        }
    }
}
