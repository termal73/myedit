//! Read-only import of a plug-in's settings from EmEditor's own registry
//! key (`HKCU\Software\EmSoft\EmEditorPlugIns\<name>`), used only when the
//! plug-in never saved that value in My Edit. Nothing is ever written
//! there.

use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_ANY};

use crate::text16::wide_nul;

pub fn read_emeditor_value(config: &str, value: &str) -> Option<Vec<u8>> {
    if config.contains(['\\', '/']) {
        return None;
    }
    let key = wide_nul(&format!(r"Software\EmSoft\EmEditorPlugIns\{config}"));
    let val = wide_nul(value);
    let mut size = 0u32;
    // SAFETY: size query with valid strings.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            val.as_ptr(),
            RRF_RT_ANY,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if r != 0 || size > 1 << 20 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    // SAFETY: buffer of `size` bytes.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            val.as_ptr(),
            RRF_RT_ANY,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut size,
        )
    };
    (r == 0).then(|| {
        data.truncate(size as usize);
        data
    })
}
