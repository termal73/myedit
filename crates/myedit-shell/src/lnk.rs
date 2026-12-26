//! Windows shortcut (`.lnk`) files, written directly in the Shell Link
//! Binary File Format ([MS-SHLLINK]) so neither COM nor PowerShell is
//! needed: a header, a `LinkInfo` with the target's local path (ANSI and
//! Unicode) and the string data (description, working folder, arguments,
//! icon). The shell resolves such links from their `LinkInfo`.

use std::io;
use std::path::{Path, PathBuf};

/// What a shortcut points to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shortcut {
    pub target: PathBuf,
    pub description: String,
    pub working_dir: Option<PathBuf>,
    pub arguments: String,
    /// Icon file (usually the target) and index.
    pub icon: Option<(PathBuf, i32)>,
    /// The target's shell item ID list ([`id_list`]), which the shell
    /// needs to resolve the link; without it only `LinkInfo` is written.
    pub id_list: Option<Vec<u8>>,
}

/// The shell's ID list of an existing `path` (Windows; `None` elsewhere or
/// when the shell cannot parse it).
pub fn id_list(path: &Path) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
        use windows_sys::Win32::UI::Shell::{ILFree, ILGetSize, SHParseDisplayName};
        let w: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        use windows_sys::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
        };
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        // SAFETY: COM is initialised for this call (balanced below when
        // this call did it); NUL-terminated input, out pointer freed with
        // ILFree.
        let hr = unsafe {
            let init = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            let hr = SHParseDisplayName(
                w.as_ptr(),
                std::ptr::null_mut(),
                &mut pidl,
                0,
                std::ptr::null_mut(),
            );
            if init >= 0 {
                CoUninitialize();
            }
            hr
        };
        if hr < 0 || pidl.is_null() {
            return None;
        }
        // SAFETY: valid PIDL; ILGetSize includes the 2-byte terminator.
        let bytes = unsafe {
            let n = ILGetSize(pidl) as usize;
            let v = std::slice::from_raw_parts(pidl as *const u8, n).to_vec();
            ILFree(pidl);
            v
        };
        (bytes.len() >= 2 && bytes.len() <= u16::MAX as usize).then_some(bytes)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

const CLSID: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];
const HAS_ID_LIST: u32 = 0x01;
const HAS_LINK_INFO: u32 = 0x02;
const HAS_NAME: u32 = 0x04;
const HAS_WORKING_DIR: u32 = 0x10;
const HAS_ARGUMENTS: u32 = 0x20;
const HAS_ICON_LOCATION: u32 = 0x40;
const IS_UNICODE: u32 = 0x80;
const HAS_EXP_STRING: u32 = 0x200;

fn u16s(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn string_data(out: &mut Vec<u8>, s: &str) {
    let w = u16s(s);
    out.extend_from_slice(&(w.len().min(u16::MAX as usize) as u16).to_le_bytes());
    for c in w.iter().take(u16::MAX as usize) {
        out.extend_from_slice(&c.to_le_bytes());
    }
}

/// The bytes of a `.lnk` file.
pub fn build(s: &Shortcut) -> Vec<u8> {
    let target = s.target.to_string_lossy().into_owned();
    // The environment-variable block (HasExpString) carries the target
    // too: IShellLink resolves links without an ID list from it.
    let mut flags = HAS_LINK_INFO | IS_UNICODE | HAS_EXP_STRING;
    if !s.description.is_empty() {
        flags |= HAS_NAME;
    }
    if s.working_dir.is_some() {
        flags |= HAS_WORKING_DIR;
    }
    if !s.arguments.is_empty() {
        flags |= HAS_ARGUMENTS;
    }
    if s.icon.is_some() {
        flags |= HAS_ICON_LOCATION;
    }
    if s.id_list.is_some() {
        flags |= HAS_ID_LIST;
    }
    let mut out = Vec::new();
    // ShellLinkHeader (76 bytes).
    out.extend_from_slice(&0x4Cu32.to_le_bytes());
    out.extend_from_slice(&CLSID);
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&0x20u32.to_le_bytes()); // FILE_ATTRIBUTE_ARCHIVE
    out.extend_from_slice(&[0u8; 24]); // creation / access / write times
    out.extend_from_slice(&0u32.to_le_bytes()); // file size
    out.extend_from_slice(&s.icon.as_ref().map_or(0, |i| i.1).to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // SW_SHOWNORMAL
    out.extend_from_slice(&[0u8; 2 + 2 + 4 + 4]); // hotkey, reserved

    if let Some(ids) = &s.id_list {
        out.extend_from_slice(&(ids.len() as u16).to_le_bytes());
        out.extend_from_slice(ids);
    }

    // LinkInfo with the Unicode offsets (header size 0x24).
    let ansi: Vec<u8> = target
        .chars()
        .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
        .chain([0])
        .collect();
    let volume: Vec<u8> = {
        let mut v = Vec::new();
        v.extend_from_slice(&0x11u32.to_le_bytes()); // size
        v.extend_from_slice(&3u32.to_le_bytes()); // DRIVE_FIXED
        v.extend_from_slice(&0u32.to_le_bytes()); // serial
        v.extend_from_slice(&0x10u32.to_le_bytes()); // label offset
        v.push(0); // empty label
        v
    };
    let header = 0x24u32;
    let volume_off = header;
    let base_off = volume_off + volume.len() as u32;
    let suffix_off = base_off + ansi.len() as u32;
    let base_u_off = suffix_off + 1;
    let wide: Vec<u16> = u16s(&target).into_iter().chain([0]).collect();
    let suffix_u_off = base_u_off + 2 * wide.len() as u32;
    let total = suffix_u_off + 2;
    for v in [
        total,
        header,
        1, // VolumeIDAndLocalBasePath
        volume_off,
        base_off,
        0, // no network link
        suffix_off,
        base_u_off,
        suffix_u_off,
    ] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&volume);
    out.extend_from_slice(&ansi);
    out.push(0); // common path suffix ""
    for c in wide {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());

    // StringData, in the order of the specification.
    if !s.description.is_empty() {
        string_data(&mut out, &s.description);
    }
    if let Some(d) = &s.working_dir {
        string_data(&mut out, &d.to_string_lossy());
    }
    if !s.arguments.is_empty() {
        string_data(&mut out, &s.arguments);
    }
    if let Some((p, _)) = &s.icon {
        string_data(&mut out, &p.to_string_lossy());
    }
    // EnvironmentVariableDataBlock: 260 ANSI bytes + 260 UTF-16 units.
    out.extend_from_slice(&0x314u32.to_le_bytes());
    out.extend_from_slice(&0xA000_0001u32.to_le_bytes());
    let mut a = [0u8; 260];
    for (d, c) in a.iter_mut().zip(ansi.iter().take(259)) {
        *d = *c;
    }
    a[259] = 0;
    out.extend_from_slice(&a);
    let mut w = [0u16; 260];
    for (d, c) in w.iter_mut().zip(u16s(&target).into_iter().take(259)) {
        *d = c;
    }
    for c in w {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.extend_from_slice(&0u32.to_le_bytes()); // terminal block
    out
}

/// Writes the shortcut (replacing an existing file).
pub fn write(path: &Path, s: &Shortcut) -> io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, build(s))
}

fn rd32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The target path of a `.lnk` written by [`build`] (or any link with a
/// Unicode local base path in its `LinkInfo`). Used to check that a
/// shortcut is ours before deleting it.
pub fn read_target(bytes: &[u8]) -> Option<PathBuf> {
    if rd32(bytes, 0)? != 0x4C || bytes.get(4..20)? != CLSID {
        return None;
    }
    let flags = rd32(bytes, 20)?;
    let mut at = 0x4C;
    if flags & 0x01 != 0 {
        // LinkTargetIDList: skip it.
        let n = u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as usize;
        at += 2 + n;
    }
    if flags & HAS_LINK_INFO == 0 {
        return None;
    }
    let info = at;
    let header = rd32(bytes, info + 4)?;
    if header >= 0x24 {
        let off = info + rd32(bytes, info + 28)? as usize;
        let mut w = Vec::new();
        let mut i = off;
        loop {
            let c = u16::from_le_bytes(bytes.get(i..i + 2)?.try_into().ok()?);
            if c == 0 {
                break;
            }
            w.push(c);
            i += 2;
        }
        return Some(PathBuf::from(String::from_utf16(&w).ok()?));
    }
    let off = info + rd32(bytes, info + 16)? as usize;
    let end = bytes.get(off..)?.iter().position(|b| *b == 0)? + off;
    Some(PathBuf::from(
        String::from_utf8_lossy(&bytes[off..end]).into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_of_the_target() {
        let s = Shortcut {
            target: PathBuf::from(r"C:\Users\Año\AppData\Local\Programs\MyEdit\myedit.exe"),
            description: "Editor de texto para archivos enormes".into(),
            working_dir: Some(PathBuf::from(r"C:\Users\Año")),
            arguments: String::new(),
            icon: Some((
                PathBuf::from(r"C:\Users\Año\AppData\Local\Programs\MyEdit\myedit.exe"),
                0,
            )),
            id_list: Some(vec![4, 0, 0xAA, 0xBB, 0, 0]),
        };
        let b = build(&s);
        assert_eq!(&b[..4], &[0x4C, 0, 0, 0]);
        assert_eq!(read_target(&b), Some(s.target.clone()));
        // LinkInfoSize matches the bytes written for it.
        let total = rd32(&b, 0x4C + 8).unwrap() as usize;
        let suffix_u = rd32(&b, 0x4C + 8 + 32).unwrap() as usize;
        assert_eq!(total, suffix_u + 2);
        assert!(read_target(b"not a link").is_none());
    }
}
