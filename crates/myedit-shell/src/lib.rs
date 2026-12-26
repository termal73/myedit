//! Desktop integration of My Edit, shared by the app ("Asociar
//! extensiones…", `myedit://` links) and the Windows installer
//! (`myedit-setup`):
//!
//! * [`uri`]: `myedit://` and `file://` links (every platform);
//! * [`lnk`]: Windows shortcut files written without COM;
//! * [`desktop`]: the Linux `.desktop` entry (types and URI scheme);
//! * `assoc` (Windows): per-user associations, context menu, URI scheme
//!   and uninstall entry under `HKEY_CURRENT_USER`.

pub mod desktop;
pub mod lnk;
pub mod uri;

#[cfg(windows)]
pub mod assoc;
#[cfg(windows)]
pub mod reg;

/// Per-user shell folders (Windows).
#[cfg(windows)]
pub mod folders {
    use std::path::PathBuf;

    use windows_sys::core::{GUID, PWSTR};
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Profile,
        FOLDERID_Programs, FOLDERID_SkyDrive, SHGetKnownFolderPath,
    };

    fn known(id: &GUID) -> Option<PathBuf> {
        let mut p: PWSTR = std::ptr::null_mut();
        // SAFETY: out pointer; the buffer is freed with CoTaskMemFree.
        let hr = unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut p) };
        if hr < 0 || p.is_null() {
            return None;
        }
        // SAFETY: NUL-terminated string from the shell.
        let s = unsafe {
            let n = (0..).take_while(|&i| *p.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
        };
        // SAFETY: allocated by SHGetKnownFolderPath.
        unsafe { CoTaskMemFree(p.cast()) };
        Some(PathBuf::from(s))
    }

    /// The user's "Programs" folder of the Start menu.
    pub fn start_menu_programs() -> Option<PathBuf> {
        known(&FOLDERID_Programs)
    }

    /// The user's desktop (follows OneDrive redirection).
    pub fn desktop() -> Option<PathBuf> {
        known(&FOLDERID_Desktop)
    }

    /// The user's own general folders, wherever they are: profile, desktop,
    /// documents, downloads and OneDrive.
    pub fn personal() -> Vec<PathBuf> {
        [
            &FOLDERID_Profile,
            &FOLDERID_Desktop,
            &FOLDERID_Documents,
            &FOLDERID_Downloads,
            &FOLDERID_SkyDrive,
        ]
        .into_iter()
        .filter_map(known)
        .collect()
    }
}
