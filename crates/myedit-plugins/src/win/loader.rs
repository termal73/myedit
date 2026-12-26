//! Discovery, pre-checks and loading of plug-in DLLs, plus their metadata
//! (menu text, name, tooltip, icon) and the localisation DLLs of the
//! user's EmEditor installation (loaded as resource-only data files, in
//! place; never copied or redistributed).

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE,
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LOAD_LIBRARY_SEARCH_USER_DIRS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    LoadImageW, LoadStringW, IMAGE_BITMAP, LR_CREATEDIBSECTION,
};

use super::host::{Entry, Fns, Host};
use super::iat;
use crate::config::{self, PluginConfig};
use crate::pe;
use crate::sdk::*;
use crate::types::*;

fn wide_path(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn blank_info(index: usize, path: &Path, state: PluginState) -> PluginInfo {
    let file = file_name(path);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    PluginInfo {
        index,
        note: config::support_note(&stem),
        file,
        path: path.to_path_buf(),
        name: stem.clone(),
        menu_text: stem,
        tooltip: String::new(),
        state,
        enabled: true,
        checked: false,
        has_properties: false,
        icon: None,
        cmd_id: EEID_PLUG_IN1 + index as u32,
    }
}

/// Resolves the exports of a loaded module.
fn exports(module: isize) -> Option<Fns> {
    let get = |name: &[u8]| -> *const c_void {
        // SAFETY: valid module handle and NUL-terminated name.
        match unsafe { GetProcAddress(module as _, name.as_ptr()) } {
            Some(f) => f as *const c_void,
            None => std::ptr::null(),
        }
    };
    let fns = Fns {
        on_command: get(b"OnCommand\0"),
        query_status: get(b"QueryStatus\0"),
        on_events: get(b"OnEvents\0"),
        get_menu_text_id: get(b"GetMenuTextID\0"),
        get_status_message_id: get(b"GetStatusMessageID\0"),
        get_bitmap_id: get(b"GetBitmapID\0"),
        plugin_proc: get(b"PlugInProc\0"),
    };
    (!fns.on_command.is_null() && !fns.on_events.is_null() && !fns.plugin_proc.is_null())
        .then_some(fns)
}

/// Checks and loads one DLL.
fn load_one(index: usize, path: &Path, root: Option<&Path>) -> Entry {
    let err = |msg: String| Entry {
        info: blank_info(index, path, PluginState::Error(msg)),
        module: 0,
        fns: None,
        created: false,
        uses_dropped: false,
    };
    match pe::check_file(path) {
        Err(e) => return err(format!("No se pudo leer: {e}")),
        Ok(Err(e)) => return err(e.to_string()),
        Ok(Ok(_)) => {}
    }
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let abs = PathBuf::from(abs.to_string_lossy().trim_start_matches(r"\\?\"));
    let w = wide_path(&abs);
    // SAFETY: absolute NUL-terminated path; the flags restrict dependency
    // search to the DLL's folder, the system directories and the folders
    // added with AddDllDirectory (`add_dll_dirs`). The load runs inside the
    // SEH barrier: a DllMain that crashes leaves the plug-in disabled.
    let loaded = unsafe {
        super::seh::load_library(
            &w,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
                | LOAD_LIBRARY_SEARCH_USER_DIRS,
        )
    };
    // A dependency missing next to the plug-in (CommitList needs git2.dll)
    // may live in the EmEditor installation: retry with that folder added
    // to the search path for this load only.
    let loaded = match (loaded, root) {
        (Ok((0, _)), Some(root)) => load_with_dir(&w, root),
        (r, _) => r,
    };
    let module = match loaded {
        Ok((0, code)) => {
            let e = std::io::Error::from_raw_os_error(code as i32);
            return err(format!("Windows no pudo cargarlo: {e}"));
        }
        Ok((m, _)) => m,
        Err(code) => {
            return err(format!(
                "se bloqueó al cargarse (excepción 0x{code:08X}); no se usará"
            ))
        }
    };
    let Some(fns) = exports(module) else {
        return err("no exporta las funciones de un plug-in".into());
    };
    iat::patch_module(module);
    Entry {
        info: blank_info(index, path, PluginState::Active),
        module,
        fns: Some(fns),
        created: false,
        uses_dropped: false,
    }
}

/// `LoadLibraryExW` (inside the SEH barrier) with `dir` added to the DLL
/// search path for this call: `Ok((module, last error))` or the code of
/// the exception raised while loading.
fn load_with_dir(wide: &[u16], dir: &Path) -> super::seh::SehResult<(isize, u32)> {
    use windows_sys::Win32::System::LibraryLoader::{AddDllDirectory, RemoveDllDirectory};
    let d = wide_path(dir);
    // SAFETY: absolute paths; the directory cookie is removed right after.
    unsafe {
        let cookie = AddDllDirectory(d.as_ptr());
        if cookie.is_null() {
            return Ok((0, windows_sys::Win32::Foundation::GetLastError()));
        }
        let r = super::seh::load_library(
            wide,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
                | LOAD_LIBRARY_SEARCH_USER_DIRS,
        );
        RemoveDllDirectory(cookie);
        r
    }
}

/// Adds the plug-in folder, the EmEditor installation and the folders of
/// extra plug-ins to the process DLL search path (`AddDllDirectory`), for
/// the libraries plug-ins load themselves after start-up (WebView2Loader,
/// git2): the app restricts the default search with
/// `SetDefaultDllDirectories(DEFAULT_DIRS | USER_DIRS)`, which leaves out
/// the current directory and PATH. Kept for the life of the process.
pub fn add_dll_dirs(dirs: &[&Path]) {
    use windows_sys::Win32::System::LibraryLoader::AddDllDirectory;
    let mut seen: Vec<PathBuf> = Vec::new();
    for d in dirs {
        let Ok(abs) = std::fs::canonicalize(d) else {
            continue;
        };
        let abs = PathBuf::from(abs.to_string_lossy().trim_start_matches(r"\\?\"));
        if !abs.is_dir() || seen.contains(&abs) {
            continue;
        }
        let w = wide_path(&abs);
        // SAFETY: absolute NUL-terminated path; failure only means the
        // folder is not searched.
        let _ = unsafe { AddDllDirectory(w.as_ptr()) };
        seen.push(abs);
    }
}

/// Builds the plug-in table: every DLL of the folder plus `extra`;
/// disabled ones are listed but not loaded.
pub fn load_all(
    cfg: &PluginConfig,
    folder: Option<&Path>,
    root: Option<&Path>,
    extra: &[PathBuf],
) -> Vec<Entry> {
    let mut paths: Vec<PathBuf> = match folder {
        Some(f) => config::discover(f).unwrap_or_default(),
        None => Vec::new(),
    };
    paths.extend(extra.iter().cloned());
    let mut out = Vec::new();
    for p in paths.into_iter().take(256) {
        let i = out.len();
        let file = file_name(&p);
        if !cfg.enabled || !cfg.is_enabled(&file) {
            out.push(Entry {
                info: blank_info(i, &p, PluginState::Disabled),
                module: 0,
                fns: None,
                created: false,
                uses_dropped: false,
            });
            continue;
        }
        out.push(load_one(i, &p, root));
    }
    out
}

/// A string resource of a module (`LoadStringW`).
pub fn load_string(module: isize, id: u32) -> Option<String> {
    let mut buf = [0u16; 1024];
    // SAFETY: buffer of the stated size.
    let n = unsafe { LoadStringW(module as _, id, buf.as_mut_ptr(), buf.len() as i32) };
    (n > 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
}

/// The text after the first `\n` (`"name\nmenu text"` resources).
fn after_newline(s: &str) -> String {
    s.split_once('\n').map_or(s, |(_, t)| t).to_owned()
}

fn ep_string(host: &Host, idx: usize, msg: u32) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    let n = host.plugin_proc(idx, msg, buf.len(), buf.as_mut_ptr() as isize);
    if n <= 1 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
    (len > 0).then(|| String::from_utf16_lossy(&buf[..len]))
}

/// Reads name, menu text, tooltip, properties flag and icon of plug-in
/// `idx` (after `EVENT_CREATE_FRAME`, which sets up its localisation).
pub fn read_metadata(host: &Host, idx: usize) {
    let (module, fns) = {
        let entries = host.entries.borrow();
        let Some(e) = entries.get(idx) else { return };
        let Some(f) = e.callable() else { return };
        (e.module, f)
    };
    let id = |f: *const c_void| -> u32 {
        if f.is_null() {
            return 0;
        }
        // SAFETY: a `UINT (void)` export of the plug-in.
        host.call(idx, |_| unsafe { super::seh::get_id(f) })
            .unwrap_or(0)
    };
    let menu_id = id(fns.get_menu_text_id);
    let status_id = id(fns.get_status_message_id);
    let bitmap_id = id(fns.get_bitmap_id);
    let menu = if menu_id != 0 {
        load_string(module, menu_id).map(|s| after_newline(&s))
    } else {
        ep_string(host, idx, EP_GET_MENU_TEXT)
    };
    let status = if status_id != 0 {
        load_string(module, status_id)
    } else {
        ep_string(host, idx, EP_GET_STATUS_MESSAGE)
    };
    let name = ep_string(host, idx, EP_GET_NAMEW);
    let props = host.plugin_proc(idx, EP_QUERY_PROPERTIES, 0, 0) != 0;
    let dropped = host.plugin_proc(idx, EP_USE_DROPPED_FILES, 0, 0) != 0;
    let bmp = host.plugin_proc(
        idx,
        EP_GET_BITMAP,
        (BITMAP_SMALL | BITMAP_24BIT_COLOR) as usize,
        0,
    );
    let mask = host.plugin_proc(
        idx,
        EP_GET_MASK,
        (BITMAP_SMALL | BITMAP_24BIT_COLOR) as usize,
        0,
    );
    let icon = match bmp {
        0 => (bitmap_id != 0)
            .then(|| load_bitmap(module, bitmap_id, None))
            .flatten(),
        id => load_bitmap(module, id as u32, Some(mask as u32)),
    };
    let mut entries = host.entries.borrow_mut();
    if let Some(e) = entries.get_mut(idx) {
        if let Some(m) = menu.filter(|m| !m.trim().is_empty()) {
            e.info.menu_text = m.replace('&', "");
        }
        if let Some(n) = name.filter(|n| !n.trim().is_empty()) {
            e.info.name = n.replace('&', "");
        }
        if let Some(s) = status {
            // "status text\ntooltip"
            e.info.tooltip = s.split_once('\n').map_or(s.clone(), |(a, b)| {
                if b.is_empty() {
                    a.to_owned()
                } else {
                    b.to_owned()
                }
            });
        }
        e.info.has_properties = props;
        e.uses_dropped = dropped;
        e.info.icon = icon;
    }
}

/// A bitmap resource as RGBA; `mask` is the transparent colour
/// (`COLORREF`; `CLR_NONE` = opaque; 0/none = magenta).
pub fn load_bitmap(module: isize, id: u32, mask: Option<u32>) -> Option<Icon> {
    // SAFETY: integer resource id (MAKEINTRESOURCE).
    let h = unsafe {
        LoadImageW(
            module as _,
            id as usize as *const u16,
            IMAGE_BITMAP,
            0,
            0,
            LR_CREATEDIBSECTION,
        )
    };
    if h.is_null() {
        return None;
    }
    let mut bm: BITMAP = unsafe { std::mem::zeroed() };
    // SAFETY: valid bitmap handle and output struct.
    let ok = unsafe {
        GetObjectW(
            h,
            std::mem::size_of::<BITMAP>() as i32,
            (&mut bm as *mut BITMAP).cast(),
        )
    };
    let (w, hgt) = (
        bm.bmWidth.max(0) as usize,
        bm.bmHeight.unsigned_abs() as usize,
    );
    if ok == 0 || w == 0 || hgt == 0 || w > 256 || hgt > 256 {
        // SAFETY: our handle.
        unsafe { DeleteObject(h) };
        return None;
    }
    let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: -(hgt as i32),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { std::mem::zeroed() }
    };
    let mut px = vec![0u8; w * hgt * 4];
    // SAFETY: memory DC for GetDIBits; buffer sized for a 32-bpp image.
    let lines = unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        let n = GetDIBits(
            dc,
            h,
            0,
            hgt as u32,
            px.as_mut_ptr().cast(),
            &mut info,
            DIB_RGB_COLORS,
        );
        DeleteDC(dc);
        DeleteObject(h);
        n
    };
    if lines == 0 {
        return None;
    }
    let key = match mask {
        Some(0xFFFF_FFFF) => None,
        Some(m) if m != 0 => Some(m),
        _ => Some(0x00FF_00FF),
    };
    for p in px.as_chunks_mut::<4>().0 {
        let (b, g, r) = (p[0], p[1], p[2]);
        let colorref = u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16;
        p[0] = r;
        p[2] = b;
        p[3] = if key == Some(colorref) { 0 } else { 255 };
    }
    Some(Icon {
        width: w,
        height: hgt,
        rgba: px,
    })
}

/// `<root>\mui\<lcid>` for the preferred language, falling back to 1033
/// and then to any language folder present.
pub fn language_folder(root: &Path, lcid: u32) -> Option<(PathBuf, u32)> {
    let mui = root.join("mui");
    for l in [lcid, 1033] {
        let d = mui.join(l.to_string());
        if d.join("emedloc.dll").is_file() || d.is_dir() {
            return Some((d, l));
        }
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&mui)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    let d = dirs.into_iter().next()?;
    let l = d.file_name()?.to_str()?.parse().ok()?;
    Some((d, l))
}

/// Loads a resource-only DLL of the EmEditor installation (in place).
pub fn load_resource_dll(path: &Path) -> isize {
    if !path.is_file() {
        return 0;
    }
    let w = wide_path(path);
    // SAFETY: absolute path; resource-only mapping runs no code.
    unsafe {
        LoadLibraryExW(
            w.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
        ) as isize
    }
}

/// `EI_GET_LOC_DLL_INSTANCE`: `mui\<lang>\emedloc.dll`, loaded on demand.
pub fn loc_dll(host: &Host) -> isize {
    if host.loc_dll.get() == 0 {
        if let Some((dir, _)) = host
            .root
            .as_deref()
            .and_then(|r| language_folder(r, host.lcid.get()))
        {
            host.loc_dll
                .set(load_resource_dll(&dir.join("emedloc.dll")));
        }
        if host.loc_dll.get() == 0 {
            host.notices.borrow_mut().push(Notice::Error(
                "No se encontraron los recursos de idioma de EmEditor (mui\\<idioma>\\emedloc.dll); \
                 algunos plug-ins no pueden mostrar sus ventanas sin ellos."
                    .into(),
            ));
        }
    }
    host.loc_dll.get()
}

/// `EI_GET_RES_DLL_INSTANCE`: `emedres.dll` of the installation.
pub fn res_dll(host: &Host) -> isize {
    if host.res_dll.get() == 0 {
        if let Some(root) = host.root.as_deref() {
            host.res_dll
                .set(load_resource_dll(&root.join("emedres.dll")));
        }
    }
    host.res_dll.get()
}
