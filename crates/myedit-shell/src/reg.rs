//! Minimal access to `HKEY_CURRENT_USER` (strings and DWORDs, key trees).

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteKeyValueW, RegDeleteTreeW, RegEnumKeyExW, RegEnumValueW, RegGetValueW,
    RegOpenKeyExW, RegSetKeyValueW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, REG_SZ,
    RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn check(e: WIN32_ERROR) -> io::Result<()> {
    if e == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(e as i32))
    }
}

/// Sets a string value (`None` = the key's default value), creating the
/// key path as needed.
pub fn set_str(key: &str, name: Option<&str>, value: &str) -> io::Result<()> {
    let k = wide(key);
    let n = name.map(wide);
    let v = wide(value);
    // SAFETY: valid NUL-terminated buffers that outlive the call.
    check(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            n.as_ref().map_or(null(), |n| n.as_ptr()),
            REG_SZ,
            v.as_ptr().cast(),
            (v.len() * 2) as u32,
        )
    })
}

pub fn set_dword(key: &str, name: &str, value: u32) -> io::Result<()> {
    let k = wide(key);
    let n = wide(name);
    // SAFETY: as above.
    check(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            n.as_ptr(),
            REG_DWORD,
            (&value as *const u32).cast(),
            4,
        )
    })
}

/// A string value (`None` when the key or value does not exist).
pub fn get_str(key: &str, name: Option<&str>) -> Option<String> {
    let k = wide(key);
    let n = name.map(wide);
    let np = n.as_ref().map_or(null(), |n| n.as_ptr());
    let mut len: u32 = 0;
    // SAFETY: size query with a null buffer.
    let e = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            np,
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut len,
        )
    };
    if e != ERROR_SUCCESS {
        return None;
    }
    let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` has `len` bytes.
    let e = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            np,
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if e != ERROR_SUCCESS {
        return None;
    }
    let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]))
}

pub fn get_dword(key: &str, name: &str) -> Option<u32> {
    let k = wide(key);
    let n = wide(name);
    let mut v: u32 = 0;
    let mut len: u32 = 4;
    // SAFETY: 4-byte output buffer.
    let e = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            n.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut v as *mut u32).cast(),
            &mut len,
        )
    };
    (e == ERROR_SUCCESS).then_some(v)
}

/// Deletes a value (no error when it does not exist).
pub fn delete_value(key: &str, name: Option<&str>) -> io::Result<()> {
    let k = wide(key);
    let n = name.map(wide);
    // SAFETY: valid buffers.
    let e = unsafe {
        RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            n.as_ref().map_or(null(), |n| n.as_ptr()),
        )
    };
    if e == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    check(e)
}

/// Deletes a key with all its subkeys and values (no error when it does
/// not exist).
pub fn delete_tree(key: &str) -> io::Result<()> {
    if !exists(key) {
        return Ok(());
    }
    let k = wide(key);
    // SAFETY: valid buffer. RegDeleteTreeW with a subkey deletes the key
    // itself too.
    let e = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, k.as_ptr()) };
    if e == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    check(e)
}

fn open(key: &str) -> Option<HKEY> {
    let k = wide(key);
    let mut h: HKEY = null_mut();
    // SAFETY: valid buffer and out pointer.
    let e = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, k.as_ptr(), 0, KEY_READ, &mut h) };
    (e == ERROR_SUCCESS).then_some(h)
}

pub fn exists(key: &str) -> bool {
    match open(key) {
        Some(h) => {
            // SAFETY: handle from RegOpenKeyExW.
            unsafe { RegCloseKey(h) };
            true
        }
        None => false,
    }
}

/// Names of the subkeys of `key`.
pub fn subkeys(key: &str) -> Vec<String> {
    let Some(h) = open(key) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut buf = [0u16; 512];
    for i in 0.. {
        let mut len = buf.len() as u32;
        // SAFETY: `buf` holds `len` characters.
        let e = unsafe {
            RegEnumKeyExW(
                h,
                i,
                buf.as_mut_ptr(),
                &mut len,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if e != ERROR_SUCCESS {
            break;
        }
        out.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    // SAFETY: handle from RegOpenKeyExW.
    unsafe { RegCloseKey(h) };
    out
}

/// Names of the values of `key` (the default value is `""`).
pub fn value_names(key: &str) -> Vec<String> {
    let Some(h) = open(key) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut buf = [0u16; 512];
    for i in 0.. {
        let mut len = buf.len() as u32;
        // SAFETY: `buf` holds `len` characters.
        let e = unsafe {
            RegEnumValueW(
                h,
                i,
                buf.as_mut_ptr(),
                &mut len,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if e != ERROR_SUCCESS {
            break;
        }
        out.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    // SAFETY: handle from RegOpenKeyExW.
    unsafe { RegCloseKey(h) };
    out
}

/// Deletes `key` when it has no values and no subkeys left.
pub fn delete_if_empty(key: &str) -> io::Result<()> {
    if exists(key) && subkeys(key).is_empty() && value_names(key).is_empty() {
        delete_tree(key)?;
    }
    Ok(())
}
