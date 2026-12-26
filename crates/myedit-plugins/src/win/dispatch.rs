//! `EE_*` messages from plug-ins: decodes wParam/lParam and the SDK
//! structures (through the SEH barrier), calls [`crate::ops`] /
//! [`EditorHost`] and encodes the results. Unknown or unimplemented
//! messages return 0 (FALSE / NULL), the documented failure value, and are
//! counted in the coverage log.

use std::ffi::c_void;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Globalization::{MultiByteToWideChar, WideCharToMultiByte, CP_ACP};
use windows_sys::Win32::Graphics::Gdi::{GetSysColor, COLOR_BTNFACE, COLOR_BTNTEXT};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;

use super::host::{host, Host, Request};
use super::{loader, seh, wnd};
use crate::editor::{DocId, EditorHost, HostCommand, StatusKind};
use crate::ffi::*;
use crate::ops;
use crate::regstore::{self, Query};
use crate::sdk::*;
use crate::text16::{read_wstr, read_wunits, to_utf16};

/// Entry point from the window procedures.
pub fn dispatch(_hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    let Some(h) = host() else { return 0 };
    // While closing only settings and static information are answered:
    // editor queries fail at once so plug-in threads finish quickly.
    if h.closing.get()
        && !matches!(
            msg,
            EE_REG_SET_VALUE
                | EE_REG_QUERY_VALUE
                | EE_INFO
                | EE_CUSTOM_BAR_CLOSE
                | EE_TOOLBAR_CLOSE
        )
    {
        return 0;
    }
    // SAFETY: arguments come from the plug-in per the SDK contract; every
    // structure is read/written through the SEH barrier or after checks.
    let r = unsafe { handle(&h, msg, wp, lp) };
    if tracing() {
        let what = match msg {
            EE_INFO => format!("EE_INFO({})", ei_name(loword(wp)).unwrap_or("?")),
            m => ee_name(m).unwrap_or("EE_?").to_owned(),
        };
        eprintln!(
            "[plug-ins] {} {what} w=0x{wp:x} l=0x{lp:x} -> {r}",
            h.plugin_name(h.current_plugin())
        );
    }
    r
}

/// `MYEDIT_PLUGINS_TRACE=1`: log every `EE_*` message to stderr.
fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("MYEDIT_PLUGINS_TRACE").is_some_and(|v| v == "1"))
}

// ----------------------------------------------------------------------
// Helpers
// ----------------------------------------------------------------------

/// Writes `units` to a plug-in buffer of `cch` units ("cch, buffer"
/// convention) through the barrier. Returns the required size with NUL.
pub(super) unsafe fn put_wbuf(buf: *mut u16, cch: usize, units: &[u16]) -> usize {
    if !buf.is_null() && cch > 0 {
        let n = units.len().min(cch - 1);
        let mut tmp = Vec::with_capacity(n + 1);
        tmp.extend_from_slice(&units[..n]);
        tmp.push(0);
        // SAFETY: the plug-in declared `cch` writable units.
        let _ = unsafe { seh::copy(buf.cast(), tmp.as_ptr().cast(), tmp.len() * 2) };
    }
    units.len() + 1
}

pub(super) unsafe fn put_abuf(buf: *mut u8, cch: usize, bytes: &[u8]) -> usize {
    if !buf.is_null() && cch > 0 {
        let n = bytes.len().min(cch - 1);
        let mut tmp = Vec::with_capacity(n + 1);
        tmp.extend_from_slice(&bytes[..n]);
        tmp.push(0);
        // SAFETY: as above.
        let _ = unsafe { seh::copy(buf.cast(), tmp.as_ptr().cast(), tmp.len()) };
    }
    bytes.len() + 1
}

/// A string into a plug-in `MAX_PATH` buffer (the `EI_*` string calls).
unsafe fn put_max_path(buf: *mut u16, s: &str) -> usize {
    let w: Vec<u16> = s.encode_utf16().collect();
    // SAFETY: the SDK requires MAX_PATH (260) writable units.
    unsafe { put_wbuf(buf, 260, &w) }
}

/// UTF-16 to the ANSI code page.
pub fn to_ansi(units: &[u16]) -> Vec<u8> {
    if units.is_empty() {
        return Vec::new();
    }
    // SAFETY: sizes passed match the buffers.
    unsafe {
        let n = WideCharToMultiByte(
            CP_ACP,
            0,
            units.as_ptr(),
            units.len() as i32,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            std::ptr::null_mut(),
        );
        let mut out = vec![0u8; n.max(0) as usize];
        WideCharToMultiByte(
            CP_ACP,
            0,
            units.as_ptr(),
            units.len() as i32,
            out.as_mut_ptr(),
            n,
            std::ptr::null(),
            std::ptr::null_mut(),
        );
        out
    }
}

/// An ANSI (code page) NUL-terminated string from a plug-in.
pub(super) unsafe fn read_astr(p: *const u8) -> Option<String> {
    // SAFETY: forwarded.
    unsafe { read_astr_n(p) }.map(|(s, _)| s)
}

/// [`read_astr`] plus the length of the string in bytes (without the NUL).
/// Length and copy go through the SEH barrier; a fault gives `None`.
///
/// # Safety
/// `p` is null or plug-in memory (faults are reported, not raised).
pub(super) unsafe fn read_astr_n(p: *const u8) -> Option<(String, usize)> {
    if p.is_null() {
        return None;
    }
    // SAFETY: barrier-protected length and copy.
    let bytes = unsafe { super::seh::read_narrow(p, crate::text16::MAX_IN_STRING) }.ok()?;
    let n = bytes.len();
    if n == 0 {
        return Some((String::new(), 0));
    }
    // SAFETY: `bytes` is our own copy; output sized by the first call.
    unsafe {
        let w = MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), n as i32, std::ptr::null_mut(), 0);
        let mut out = vec![0u16; w.max(0) as usize];
        MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), n as i32, out.as_mut_ptr(), w);
        Some((String::from_utf16_lossy(&out), n))
    }
}

/// Column of a position in the requested coordinate system: UTF-16
/// units for `POS_LOGICAL_W` / `POS_VIEW` (no wrapping is reported), ANSI
/// bytes for `POS_LOGICAL_A`.
fn col_out(e: &dyn EditorHost, id: DocId, off: u64, logical: u32) -> POINT_PTR {
    let Some(doc) = e.document(id) else {
        return POINT_PTR::default();
    };
    let (line, col) = ops::pos_of_offset(doc, off);
    let x = if logical & 0x0F == POS_LOGICAL_A {
        let start = doc.offset_of_line(line).unwrap_or(0);
        // Bounded: a line may be gigabytes long.
        let near = off.min(start + (64 << 20));
        to_ansi(&to_utf16(&doc.bytes(start..near))).len() as u64
    } else {
        col
    };
    POINT_PTR {
        x: x as isize,
        y: line as isize,
    }
}

fn off_in(e: &dyn EditorHost, id: DocId, p: POINT_PTR, logical: u32) -> u64 {
    let Some(doc) = e.document(id) else { return 0 };
    let line = p.y.max(0) as u64;
    let mut col = p.x.max(0) as u64;
    if logical & 0x0F == POS_LOGICAL_A {
        // ANSI byte column -> UTF-16 column.
        if let Some((text, _)) = ops::line_text16(doc, line, false) {
            let mut bytes = 0u64;
            let mut units = 0u64;
            for c in char::decode_utf16(text.iter().copied()) {
                if bytes >= col {
                    break;
                }
                let c = c.unwrap_or('\u{FFFD}');
                let mut b = [0u16; 2];
                bytes += to_ansi(c.encode_utf16(&mut b)).len().max(1) as u64;
                units += c.len_utf16() as u64;
            }
            col = units;
        }
    }
    ops::offset_of_pos(doc, line, col)
}

/// Document selected by `HIWORD(wParam)` (`iDoc + 1`, 0 = active).
pub(super) fn doc_by_index(e: &dyn EditorHost, hi: u32) -> Option<DocId> {
    if hi == 0 {
        Some(e.active_doc())
    } else {
        e.doc_ids().get(hi as usize - 1).copied()
    }
}

/// Document from a `HEEDOC` (0 = active).
pub(super) fn doc_by_handle(e: &dyn EditorHost, hdoc: isize) -> Option<DocId> {
    if hdoc == 0 {
        return Some(e.active_doc());
    }
    let id = hdoc as u64;
    e.doc_ids().contains(&id).then_some(id)
}

/// Index selector or handle (`HIWORD == 0` with a non-zero handle, or
/// `USE_HDOC`).
fn doc_sel(e: &dyn EditorHost, hi: u32, hdoc: isize) -> Option<DocId> {
    if hi == USE_HDOC || (hi == 0 && hdoc != 0) {
        doc_by_handle(e, hdoc)
    } else {
        doc_by_index(e, hi)
    }
}

fn b(v: bool) -> isize {
    isize::from(v)
}

// ----------------------------------------------------------------------
// The dispatcher
// ----------------------------------------------------------------------

unsafe fn handle(h: &Host, msg: u32, wp: usize, lp: isize) -> isize {
    let hi = hiword(wp);
    match msg {
        EE_GET_CMD_ID => h
            .index_of_module(lp)
            .map_or(0, |i| h.entries.borrow()[i].info.cmd_id as isize),

        EE_QUERY_STATUS => {
            let cmd = wp as u32;
            let (en, ch) = if let Some(i) = h.index_of_cmd(cmd) {
                h.query_status(i).unwrap_or((false, false))
            } else if let Some(c) = HostCommand::from_eeid(cmd) {
                h.with_editor(|e| e.command_status(c))
                    .unwrap_or((false, false))
            } else if let Some(s) = h.with_editor(|e| e.eeid_status(cmd)).flatten() {
                s
            } else {
                h.unimplemented(format!("EE_QUERY_STATUS({cmd})"));
                (false, false)
            };
            if lp != 0 {
                // SAFETY: BOOL* from the plug-in.
                let _ = unsafe { seh::write(lp as *mut BOOL, BOOL::from(ch)) };
            }
            b(en)
        }

        EE_UPDATE_TOOLBAR => {
            h.post(Request::Flush);
            0
        }

        EE_REDRAW => {
            h.editor.request_repaint();
            0
        }

        EE_GET_LINES => h
            .with_editor(|e| {
                doc_sel(e, hi, lp)
                    .and_then(|d| e.document(d))
                    .map_or(0, |doc| ops::line_count(doc) as isize)
            })
            .unwrap_or(0),

        EE_GET_LINEW | EE_GET_LINEA => {
            // SAFETY: GET_LINE_INFO* (hDoc only read when selected).
            let Ok(mut gli) = (unsafe { seh::read(wp as *const GET_LINE_INFO) }) else {
                return 0;
            };
            let sel = hiword(gli.flags as usize);
            let with_nl = gli.flags & FLAG_WITH_CRLF != 0;
            let r = h.with_editor(|e| {
                let id = if sel == USE_HDOC {
                    doc_by_handle(e, gli.hDoc as isize)
                } else {
                    doc_by_index(e, sel)
                }?;
                ops::line_text16(e.document(id)?, gli.yLine as u64, with_nl)
            });
            let Some(Some((text, kind))) = r else {
                return 0;
            };
            if gli.flags & FLAG_GET_CRLF_BYTE != 0 {
                gli.byteCrLf = kind;
                // SAFETY: write back the out field.
                let _ = unsafe {
                    seh::write(
                        std::ptr::addr_of_mut!((*(wp as *mut GET_LINE_INFO)).byteCrLf),
                        kind,
                    )
                };
            }
            if msg == EE_GET_LINEW {
                // SAFETY: buffer of `cch` units from the plug-in.
                unsafe { put_wbuf(lp as *mut u16, gli.cch, &text) as isize }
            } else {
                // SAFETY: as above, bytes.
                unsafe { put_abuf(lp as *mut u8, gli.cch, &to_ansi(&text)) as isize }
            }
        }

        EE_GET_CARET_POS | EE_GET_ANCHOR_POS | EE_GET_SEL_START | EE_GET_SEL_END => {
            let logical = wp as u32;
            let p = h.with_editor(|e| {
                let id = e.active_doc();
                let (anchor, caret) = e.selection(id)?;
                let off = match msg {
                    EE_GET_CARET_POS => caret,
                    EE_GET_ANCHOR_POS => anchor,
                    EE_GET_SEL_START => anchor.min(caret),
                    _ => anchor.max(caret),
                };
                Some(col_out(e, id, off, logical))
            });
            if let Some(Some(p)) = p {
                // SAFETY: POINT_PTR* from the plug-in.
                let _ = unsafe { seh::write(lp as *mut POINT_PTR, p) };
            }
            0
        }

        EE_SET_CARET_POS | EE_SET_ANCHOR_POS => {
            // SAFETY: POINT_PTR* from the plug-in.
            let Ok(p) = (unsafe { seh::read(lp as *const POINT_PTR) }) else {
                return 0;
            };
            let logical = loword(wp);
            let extend = hi != 0;
            h.with_editor(|e| {
                let id = e.active_doc();
                let Some((anchor, caret)) = e.selection(id) else {
                    return;
                };
                let off = off_in(e, id, p, logical);
                if msg == EE_SET_CARET_POS {
                    e.set_selection(id, if extend { anchor } else { off }, off);
                } else {
                    e.set_selection(id, off, caret);
                }
            });
            h.editor.request_repaint();
            0
        }

        EE_SET_SEL_VIEW => {
            // SAFETY: two POINT_PTR* from the plug-in.
            let (Ok(s), Ok(t)) = (unsafe { seh::read(wp as *const POINT_PTR) }, unsafe {
                seh::read(lp as *const POINT_PTR)
            }) else {
                return 0;
            };
            h.with_editor(|e| {
                let id = e.active_doc();
                let a = off_in(e, id, s, POS_LOGICAL_W);
                let c = off_in(e, id, t, POS_LOGICAL_W);
                e.set_selection(id, a, c);
            });
            0
        }

        EE_GET_SEL_TYPE => h
            .with_editor(|e| {
                let id = e.active_doc();
                let multi = e.selections(id).is_some_and(|(l, _)| l.len() > 1);
                let t = ops::sel_type(e, id, wp != 0);
                (if multi { t | SEL_TYPE_MULTI } else { t }) as isize
            })
            .unwrap_or(0),

        EE_GET_SEL_TEXTW | EE_GET_SEL_TEXTA => {
            let Some(Some(text)) = h.with_editor(|e| ops::selection_text16(e, e.active_doc()))
            else {
                return 0;
            };
            if msg == EE_GET_SEL_TEXTW {
                // SAFETY: buffer of `wp` units.
                unsafe { put_wbuf(lp as *mut u16, wp, &text) as isize }
            } else {
                // SAFETY: buffer of `wp` bytes.
                unsafe { put_abuf(lp as *mut u8, wp, &to_ansi(&text)) as isize }
            }
        }

        EE_GET_SEL_LENGTH => h
            .with_editor(|e| {
                let id = e.active_doc();
                let r = ops::selection_range(e, id)?;
                let doc = e.document(id)?;
                let cap = if wp == 0 { u64::MAX } else { wp as u64 };
                let len = (r.end - r.start).min(ops::MAX_TEXT_BYTES);
                Some(crate::text16::utf16_len(&doc.bytes(r.start..r.start + len)).min(cap) as isize)
            })
            .flatten()
            .unwrap_or(0),

        EE_GET_TEXTW => {
            const CAP: u64 = 64 << 20;
            let text = h.with_editor(|e| {
                let doc = e.document(e.active_doc())?;
                (doc.byte_len() <= CAP).then(|| to_utf16(&doc.bytes(0..doc.byte_len())))
            });
            match text {
                // SAFETY: buffer of `wp` units.
                Some(Some(t)) => unsafe { put_wbuf(lp as *mut u16, wp, &t) as isize },
                _ => 0,
            }
        }

        EE_GET_MODIFIED => h
            .with_editor(|e| {
                doc_sel(e, hi, lp)
                    .and_then(|d| e.document(d))
                    .is_some_and(|d| d.is_dirty())
            })
            .map_or(0, b),

        EE_INSERT_STRINGW | EE_INSERT_STRINGA => {
            // SAFETY: NUL-terminated string from the plug-in.
            let text = if msg == EE_INSERT_STRINGW {
                unsafe { read_wstr(lp as *const u16) }
            } else {
                unsafe { read_astr(lp as *const u8) }
            };
            let Some(text) = text else { return 0 };
            let keep = wp as u32 & KEEP_DEST_RETURN_TYPE != 0;
            let overwrite = wp as u32 & OVERWRITE_MASK == OVERWRITE_OVERWRITE;
            h.with_editor(|e| {
                let id = e.active_doc();
                ops::insert_text(e, id, &text, keep, overwrite)
            });
            h.editor.request_repaint();
            0
        }

        EE_IS_CHAR_HALF_OR_FULL => match lp {
            0 => ops::unit_width(wp as u16) as isize,
            -1 => char::from_u32(wp as u32).map_or(1, ops::char_width) as isize,
            p => {
                let n = (wp as isize).clamp(0, crate::text16::MAX_IN_STRING as isize) as usize;
                if n == 0 {
                    return 0;
                }
                let mut s = vec![0u16; n];
                // SAFETY: `n` units at `p` per the SDK, copied through the
                // barrier.
                if unsafe { seh::copy(s.as_mut_ptr().cast(), p as *const c_void, n * 2) }.is_err() {
                    return 0;
                }
                ops::str_width(&s) as isize
            }
        },

        EE_MATCH_REGEX => unsafe { match_regex(h, lp as *mut MATCH_REGEX_INFO_EX) },
        EE_FIND_REGEX => unsafe { find_regex(h, lp as *mut FIND_REGEX_INFO) },

        EE_FINDW | EE_FINDA => {
            // SAFETY: NUL-terminated string from the plug-in.
            let pat = if msg == EE_FINDW {
                unsafe { read_wstr(lp as *const u16) }
            } else {
                unsafe { read_astr(lp as *const u8) }
            };
            let Some(pat) = pat else { return 0 };
            let flags = wp as u32;
            let r = h
                .with_editor(|e| {
                    let id = e.active_doc();
                    ops::find_in_doc(e, id, &pat, flags)
                })
                .unwrap_or(0);
            h.editor.request_repaint();
            r as isize
        }

        EE_REPLACEW => {
            // SAFETY: "find\0replace\0" from the plug-in.
            let Some(find) = (unsafe { read_wunits(lp as *const u16) }) else {
                return 0;
            };
            let flen = find.len();
            // SAFETY: the replacement follows the first terminator.
            let repl = unsafe { read_wstr((lp as *const u16).add(flen + 1)) }.unwrap_or_default();
            let find = String::from_utf16_lossy(&find);
            let r = h
                .with_editor(|e| {
                    let id = e.active_doc();
                    ops::replace_in_doc(e, id, &find, &repl, wp as u32)
                })
                .unwrap_or(0);
            h.editor.request_repaint();
            r as isize
        }

        EE_LOAD_FILEW | EE_LOAD_FILEA => {
            // SAFETY: NUL-terminated path from the plug-in.
            let path = if msg == EE_LOAD_FILEW {
                unsafe { read_wstr(lp as *const u16) }
            } else {
                unsafe { read_astr(lp as *const u8) }
            };
            let Some(path) = path.filter(|p| !p.is_empty()) else {
                return 0;
            };
            let path = PathBuf::from(path);
            if !path.is_file() {
                return 0;
            }
            let opened = h.with_editor(|e| e.open_file(&path)).flatten();
            h.editor.request_repaint();
            b(opened.is_some())
        }

        EE_EXEC_COMMAND => {
            let cmd = wp as u32;
            if let Some(i) = h.index_of_cmd(cmd) {
                h.post(Request::Command(i));
                return 1;
            }
            let Some(c) = HostCommand::from_eeid(cmd) else {
                // The editor's full id table (shared with its macros).
                if let Some(r) = h.with_editor(|e| e.exec_eeid(cmd)).flatten() {
                    h.editor.request_repaint();
                    return b(r);
                }
                h.unimplemented(format!("EE_EXEC_COMMAND({cmd})"));
                return 0;
            };
            if c == HostCommand::FocusEditor {
                // SAFETY: focus back to our own window.
                unsafe {
                    windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(h.frame);
                }
            }
            let r = h.with_editor(|e| e.exec(c)).unwrap_or(false);
            h.editor.request_repaint();
            b(r)
        }

        EE_CUSTOM_BAR_OPEN => unsafe { wnd::open_bar(h, lp as *mut CUSTOM_BAR_INFO) },
        EE_CUSTOM_BAR_CLOSE => b(wnd::close_bar(h, wp as u32, 0)),

        EE_REG_SET_VALUE => unsafe { reg_set(h, lp as *const REG_SET_VALUE_INFO) },
        EE_REG_QUERY_VALUE => unsafe { reg_query(h, lp as *const REG_QUERY_VALUE_INFO) },

        EE_INFO => unsafe { info(h, loword(wp), hi, None, lp) },
        EE_INFO_EX => {
            // SAFETY: INFO_EX_DATA* from the plug-in.
            let Ok(d) = (unsafe { seh::read(wp as *const INFO_EX_DATA) }) else {
                return 0;
            };
            if (d.cbSize as usize) < std::mem::size_of::<INFO_EX_DATA>() {
                return 0;
            }
            unsafe { info(h, d.nCmd, 0, Some(d.hDoc as isize), d.lParam) }
        }

        EE_SET_STATUSW | EE_SET_STATUSA => {
            // SAFETY: NUL-terminated string from the plug-in.
            let text = if msg == EE_SET_STATUSW {
                unsafe { read_wstr(lp as *const u16) }
            } else {
                unsafe { read_astr(lp as *const u8) }
            }
            .unwrap_or_default();
            let kind = match wp as u32 & STATUS_FLAG_COLOR_MASK {
                STATUS_FLAG_WARNING => StatusKind::Warning,
                STATUS_FLAG_ERROR => StatusKind::Error,
                _ => StatusKind::Message,
            };
            *h.status.borrow_mut() = text.clone();
            h.with_editor(|e| e.set_status(&text, kind));
            h.editor.request_repaint();
            0
        }

        EE_GET_STATUSW => {
            let s: Vec<u16> = h.status.borrow().encode_utf16().collect();
            // SAFETY: buffer of `wp` units.
            unsafe { put_wbuf(lp as *mut u16, wp, &s) as isize }
        }

        EE_HELP => {
            // SAFETY: NUL-terminated string.
            let Some(page) = (unsafe { read_wstr(lp as *const u16) }) else {
                return 0;
            };
            let url = if page.starts_with("http://") || page.starts_with("https://") {
                page
            } else {
                format!(
                    "https://help.emeditor.com/en/{}",
                    page.trim_start_matches('/')
                )
            };
            h.with_editor(|e| e.open_url(&url));
            0
        }

        EE_GET_VERSION => {
            if wp != 0 {
                // SAFETY: UINT* from the plug-in.
                let _ = unsafe { seh::write(wp as *mut u32, VERSION_PRO) };
            }
            26000
        }

        EE_EXEC_PLUGIN => unsafe { exec_plugin(h, wp as *mut EXEC_PLUGIN_INFO) },

        EE_GET_ACCEL_ARRAY => unsafe { accel_array(wp, lp as *mut ACCEL) },

        EE_GET_DROPPED_FILE => 0,

        m => match unsafe { super::ext::handle(h, m, wp, lp) } {
            Some(r) => r,
            None => {
                h.unimplemented(sdk_name(m));
                0
            }
        },
    }
}

/// `EE_*` name for the coverage log.
fn sdk_name(msg: u32) -> String {
    ee_name(msg).map_or_else(
        || format!("EE_FIRST+{}", msg.wrapping_sub(EE_FIRST)),
        str::to_owned,
    )
}

// ----------------------------------------------------------------------
// EE_INFO
// ----------------------------------------------------------------------

unsafe fn info(h: &Host, cmd: u32, hi: u32, hdoc: Option<isize>, lp: isize) -> isize {
    let pick = |e: &dyn EditorHost| match hdoc {
        Some(d) => doc_by_handle(e, d),
        None => doc_by_index(e, hi),
    };
    let buf = lp as *mut u16;
    match cmd {
        EI_GET_LANGUAGE => {
            let Some(root) = h.root.as_deref() else {
                return 0;
            };
            match loader::language_folder(root, h.lcid.get()) {
                Some((dir, lcid)) => {
                    // SAFETY: MAX_PATH buffer per the SDK.
                    unsafe { put_max_path(buf, &dir.to_string_lossy()) };
                    lcid as isize
                }
                None => 0,
            }
        }
        EI_GET_LOC_DLL_INSTANCE => loader::loc_dll(h),
        EI_GET_RES_DLL_INSTANCE => loader::res_dll(h),
        // SAFETY: plain Win32 calls.
        EI_GET_BAR_TEXT_COLOR if h.ext.dark.get() => super::darkmode::TEXT as isize,
        EI_GET_BAR_BACK_COLOR if h.ext.dark.get() => super::darkmode::BACK as isize,
        EI_GET_BAR_TEXT_COLOR => unsafe { GetSysColor(COLOR_BTNTEXT) as isize },
        EI_GET_BAR_BACK_COLOR => unsafe { GetSysColor(COLOR_BTNFACE) as isize },
        EI_GET_DPI => match unsafe { GetDpiForWindow(h.frame) } {
            0 => 96,
            d => d as isize,
        },
        EI_GET_PRINT_PAGES | EI_USE_INI | EI_GET_SYNC | EI_GET_SYNC_SESSION | EI_GET_FAST_VIEW
        | EI_GET_CSV | EI_GET_CELL_MODE => 0,
        EI_IS_WINDOW_COMBINED => 1,
        EI_GET_DOC_COUNT => h.with_editor(|e| e.doc_ids().len() as isize).unwrap_or(0),
        EI_INDEX_TO_DOC | EI_INDEX_TO_DOC_REAL => h
            .with_editor(|e| e.doc_ids().get(lp as usize).map_or(0, |d| *d as isize))
            .unwrap_or(0),
        EI_DOC_TO_INDEX | EI_DOC_TO_INDEX_REAL => h
            .with_editor(|e| {
                e.doc_ids()
                    .iter()
                    .position(|d| *d as isize == lp)
                    .map_or(-1, |i| i as isize)
            })
            .unwrap_or(-1),
        EI_ZORDER_TO_DOC => h.mru.borrow().get(lp as usize).map_or(0, |d| *d as isize),
        EI_DOC_TO_ZORDER => h
            .mru
            .borrow()
            .iter()
            .position(|d| *d as isize == lp)
            .map_or(-1, |i| i as isize),
        EI_GET_ACTIVE_INDEX => h
            .with_editor(|e| {
                let a = e.active_doc();
                e.doc_ids()
                    .iter()
                    .position(|d| *d == a)
                    .map_or(-1, |i| i as isize)
            })
            .unwrap_or(-1),
        EI_GET_ACTIVE_DOC => h.with_editor(|e| e.active_doc() as isize).unwrap_or(0),
        EI_SET_ACTIVE_INDEX | EI_SET_ACTIVE_DOC => {
            let r = h.with_editor(|e| {
                let id = if cmd == EI_SET_ACTIVE_DOC {
                    doc_by_handle(e, lp)
                } else {
                    pick(e)
                };
                id.is_some_and(|id| e.activate_doc(id))
            });
            h.editor.request_repaint();
            b(r.unwrap_or(false))
        }
        EI_GET_FULL_TITLEW
        | EI_GET_SHORT_TITLEW
        | EI_GET_SAVE_AS_TITLEW
        | EI_GET_FILE_NAMEW
        | EI_GET_TITLE => {
            let s = h.with_editor(|e| {
                let id = pick(e)?;
                let doc = e.document(id)?;
                let path = doc.path().map(|p| p.to_string_lossy().into_owned());
                Some(match cmd {
                    EI_GET_FILE_NAMEW => path.unwrap_or_default(),
                    EI_GET_SHORT_TITLEW => e.title(id),
                    EI_GET_FULL_TITLEW if doc.is_dirty() => {
                        format!("{} *", path.unwrap_or_else(|| e.title(id)))
                    }
                    _ => path.unwrap_or_else(|| e.title(id)),
                })
            });
            match s {
                Some(Some(s)) => {
                    // SAFETY: MAX_PATH buffer per the SDK.
                    unsafe { put_max_path(buf, &s) as isize }
                }
                _ => 0,
            }
        }
        EI_GET_FILE_NAME_EX => {
            // SAFETY: STRING_BUF* from the plug-in.
            let Ok(sb) = (unsafe { seh::read(lp as *const STRING_BUF) }) else {
                return 0;
            };
            let s = h
                .with_editor(|e| {
                    pick(e)
                        .and_then(|id| e.document(id))
                        .and_then(|d| d.path().map(|p| p.to_string_lossy().into_owned()))
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            let w: Vec<u16> = s.encode_utf16().collect();
            // SAFETY: buffer of `cchBuf` units.
            unsafe { put_wbuf(sb.pBuf, sb.cchBuf as usize, &w) as isize }
        }
        EI_GET_CURRENT_FOLDER => {
            let s = h
                .with_editor(|e| e.current_folder().to_string_lossy().into_owned())
                .unwrap_or_default();
            // SAFETY: MAX_PATH buffer.
            unsafe { put_max_path(buf, &s) as isize }
        }
        EI_GET_READ_ONLY => h
            .with_editor(|e| pick(e).is_some_and(|id| e.read_only(id)))
            .map_or(0, b),
        EI_GET_UNTITLED => h
            .with_editor(|e| pick(e).is_some_and(|id| e.is_untitled(id)))
            .map_or(0, b),
        EI_IS_LARGE_DOC => h
            .with_editor(|e| {
                pick(e)
                    .and_then(|id| e.document(id))
                    .is_some_and(|d| d.byte_len() > 64 << 20)
            })
            .map_or(0, b),
        EI_CLOSE_DOC => {
            let r = h.with_editor(|e| pick(e).is_some_and(|id| e.close_doc(id)));
            h.editor.request_repaint();
            b(r.unwrap_or(false))
        }
        EI_SAVE_DOC => {
            let r = h.with_editor(|e| pick(e).is_some_and(|id| e.save_doc(id)));
            h.editor.request_repaint();
            b(r.unwrap_or(false))
        }
        EI_GET_APP_VERSIONW => {
            // SAFETY: MAX_PATH buffer.
            unsafe { put_max_path(buf, "26.0.0") as isize }
        }
        EI_BRING_CUSTOM_BAR_TOP => wnd::bar_pos_of_client(h, lp as HWND) as isize,
        _ => {
            if let Some(r) = unsafe { super::ext::info(h, cmd, hi, hdoc, lp) } {
                return r;
            }
            h.unimplemented(format!(
                "EE_INFO({})",
                ei_name(cmd).map_or_else(|| cmd.to_string(), str::to_owned)
            ));
            0
        }
    }
}

// ----------------------------------------------------------------------
// Registry emulation
// ----------------------------------------------------------------------

unsafe fn reg_set(h: &Host, p: *const REG_SET_VALUE_INFO) -> isize {
    // SAFETY: barrier-protected read.
    let Ok(i) = (unsafe { seh::read(p) }) else {
        return regstore::ERROR_FILE_NOT_FOUND as isize;
    };
    // SAFETY: strings and data from the plug-in.
    let Some(config) = (unsafe { read_wstr(i.pszConfig) }) else {
        return 87; // ERROR_INVALID_PARAMETER
    };
    let value = unsafe { read_wstr(i.pszValue) };
    let data = if i.lpData.is_null() {
        None
    } else {
        let mut v = vec![0u8; i.cbData as usize];
        // SAFETY: `cbData` bytes per the plug-in.
        if unsafe { seh::copy(v.as_mut_ptr().cast(), i.lpData.cast(), v.len()) }.is_err() {
            return 87;
        }
        Some(v)
    };
    h.store.borrow_mut().set(
        i.dwKey,
        &config,
        value.as_deref(),
        i.dwType,
        data.as_deref(),
    );
    regstore::ERROR_SUCCESS as isize
}

unsafe fn reg_query(h: &Host, p: *const REG_QUERY_VALUE_INFO) -> isize {
    // SAFETY: barrier-protected read.
    let Ok(i) = (unsafe { seh::read(p) }) else {
        return regstore::ERROR_FILE_NOT_FOUND as isize;
    };
    // SAFETY: strings from the plug-in.
    let (Some(config), Some(value)) = (unsafe { read_wstr(i.pszConfig) }, unsafe {
        read_wstr(i.pszValue)
    }) else {
        return regstore::ERROR_FILE_NOT_FOUND as isize;
    };
    let data = match h.store.borrow().get(i.dwKey, &config, &value) {
        Query::Found(v) => Some(v.data.clone()),
        Query::NotFound => None,
    };
    let data = match data {
        Some(d) => d,
        None if h.import_registry && i.dwKey == EEREG_EMEDITORPLUGIN => {
            match super::registry::read_emeditor_value(&config, &value) {
                Some(d) => d,
                None => return regstore::ERROR_FILE_NOT_FOUND as isize,
            }
        }
        None => return regstore::ERROR_FILE_NOT_FOUND as isize,
    };
    // SAFETY: DWORD* size from the plug-in.
    let cap = if i.lpcbData.is_null() {
        return 87;
    } else {
        match unsafe { seh::read(i.lpcbData) } {
            Ok(c) => c as usize,
            Err(_) => return 87,
        }
    };
    let (status, copy, size) = regstore::query_result(
        data.len(),
        (!i.lpData.is_null()).then_some(cap),
        i.dwFlags & EE_REG_VARIABLE_SIZE != 0,
    );
    if copy > 0 {
        // SAFETY: the plug-in declared `cap >= copy` bytes.
        let _ = unsafe { seh::copy(i.lpData.cast(), data.as_ptr().cast(), copy) };
    }
    // SAFETY: as above.
    let _ = unsafe { seh::write(i.lpcbData, size as u32) };
    status as isize
}

// ----------------------------------------------------------------------
// Regular expressions on caller buffers
// ----------------------------------------------------------------------

unsafe fn match_regex(h: &Host, p: *mut MATCH_REGEX_INFO_EX) -> isize {
    let _ = h;
    // SAFETY: barrier-protected read (both struct versions share it).
    let Ok(i) = (unsafe { seh::read(p) }) else {
        return -1;
    };
    // SAFETY: NUL-terminated strings from the plug-in.
    let (Some(re), Some(text)) = (unsafe { read_wstr(i.pszRegex) }, unsafe {
        read_wunits(i.pszText)
    }) else {
        return -1;
    };
    let flags = i.nFlags & 0xFFFF_FFFF;
    let Ok(regex) = ops::compile_regex(&re, flags) else {
        return -1;
    };
    let t = ops::Text16::new(&text);
    let repl = unsafe { read_wstr(i.pszReplace) };
    let want_repl = repl.is_some() && !i.pszResult.is_null();
    match ops::find16(
        &regex,
        &t,
        0,
        if want_repl { repl.as_deref() } else { None },
    ) {
        Ok(Some(m)) => {
            if let Some(r) = m.replaced {
                // SAFETY: result buffer of `cchResult` units.
                unsafe { put_wbuf(i.pszResult, i.cchResult as usize, &r) };
            }
            1
        }
        Ok(None) => 0,
        Err(_) => -1,
    }
}

unsafe fn find_regex(h: &Host, p: *mut FIND_REGEX_INFO) -> isize {
    let _ = h;
    // SAFETY: barrier-protected read of the common prefix.
    let Ok(i) = (unsafe { seh::read(p) }) else {
        return -1;
    };
    if i.cbSize < FIND_REGEX_INFO_SIZE {
        return -1;
    }
    // SAFETY: NUL-terminated strings from the plug-in.
    let (Some(re), Some(text)) = (unsafe { read_wstr(i.pszRegex) }, unsafe {
        read_wunits(i.pszText)
    }) else {
        return -1;
    };
    let ex = i.cbSize >= FIND_REGEX_INFO_EX_SIZE;
    let tail = if ex {
        // SAFETY: the plug-in declared the extended size.
        unsafe {
            seh::read(
                p.cast::<u8>()
                    .add(FIND_REGEX_INFO_SIZE)
                    .cast::<FIND_REGEX_INFO_EX_TAIL>(),
            )
        }
        .ok()
    } else {
        None
    };
    let base = i.pszText;
    let start_at = tail
        .filter(|t| !t.pszStartAt.is_null())
        .map(|t| (t.pszStartAt as usize).saturating_sub(base as usize) / 2)
        .unwrap_or(0)
        .min(text.len());
    let flags = i.nFlags & 0xFFFF_FFFF;
    let Ok(regex) = ops::compile_regex(&re, flags) else {
        return -1;
    };
    let t = ops::Text16::new(&text);
    let repl = unsafe { read_wstr(i.pszReplace) };
    let want_repl = repl.is_some() && !i.pszResult.is_null();
    let m = match ops::find16(
        &regex,
        &t,
        start_at,
        if want_repl { repl.as_deref() } else { None },
    ) {
        Ok(Some(m)) => m,
        Ok(None) => return 0,
        Err(_) => return -1,
    };
    // SAFETY: pointers into the caller's own buffer, written through the
    // barrier.
    unsafe {
        let at = |u: usize| base.add(u);
        if !i.ppszStart.is_null() {
            let _ = seh::write(i.ppszStart, at(m.start));
        }
        if !i.ppszEnd.is_null() {
            let _ = seh::write(i.ppszEnd, at(m.end));
        }
        if !i.ppszNext.is_null() {
            let next = if m.end > m.start {
                m.end
            } else {
                (m.end + 1).min(text.len())
            };
            let _ = seh::write(i.ppszNext, at(next));
        }
        if let Some(r) = &m.replaced {
            put_wbuf(i.pszResult, i.cchResult as usize, r);
        }
        if let Some(tail) = tail {
            let n = m
                .groups
                .len()
                .min(tail.nBackRefBuf as usize)
                .min(crate::ffi::MAX_BACK_REF);
            let refs = p
                .cast::<u8>()
                .add(FIND_REGEX_INFO_SIZE + std::mem::size_of::<FIND_REGEX_INFO_EX_TAIL>())
                .cast::<BACK_REF>();
            for (k, g) in m.groups.iter().take(n).enumerate() {
                let (s, e) = g.unwrap_or((0, 0));
                let _ = seh::write(
                    refs.add(k),
                    BACK_REF {
                        cchBegin: s as u32,
                        cchEnd: e as u32,
                    },
                );
            }
            let _ = seh::write(
                std::ptr::addr_of_mut!(
                    (*p.cast::<u8>()
                        .add(FIND_REGEX_INFO_SIZE)
                        .cast::<FIND_REGEX_INFO_EX_TAIL>())
                    .nBackRefResult
                ),
                n as u32,
            );
        }
    }
    1
}

// ----------------------------------------------------------------------
// Inter-plug-in calls and accelerators
// ----------------------------------------------------------------------

unsafe fn exec_plugin(h: &Host, p: *mut EXEC_PLUGIN_INFO) -> isize {
    const E_CANNOT_FIND: isize = 0xA000_0011u32 as i32 as isize;
    // SAFETY: barrier-protected read.
    let Ok(i) = (unsafe { seh::read(p) }) else {
        return E_CANNOT_FIND;
    };
    // SAFETY: NUL-terminated name.
    let Some(name) = (unsafe { read_wstr(i.pszName) }) else {
        return E_CANNOT_FIND;
    };
    let want = std::path::Path::new(&name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let idx = h.entries.borrow().iter().position(|e| {
        e.fns.is_some()
            && e.info
                .path
                .file_stem()
                .is_some_and(|s| s.to_string_lossy().to_ascii_lowercase() == want)
    });
    let Some(idx) = idx else { return E_CANNOT_FIND };
    let flags = i.nFlags as u32 & !PLUGIN_FLAG_ABSOLUTE_PATH;
    let result = match flags {
        PLUGIN_FLAG_USER_MSG => h.plugin_proc(idx, EP_USER_MSG, i.wParam, i.lParam),
        PLUGIN_FLAG_QUERY_STATUS => {
            let (en, ch) = h.query_status(idx).unwrap_or((false, false));
            (if en { STATUS_ENABLED } else { 0 } | if ch { STATUS_LATCHED } else { 0 }) as isize
        }
        _ => {
            h.post(Request::Command(idx));
            0
        }
    };
    // SAFETY: write back nResult.
    let _ = unsafe { seh::write(std::ptr::addr_of_mut!((*p).nResult), result) };
    0
}

/// `EE_GET_ACCEL_ARRAY`: My Edit's fixed shortcuts as `ACCEL`s.
unsafe fn accel_array(cap: usize, out: *mut ACCEL) -> isize {
    const FVIRTKEY: u8 = 1;
    const FCONTROL: u8 = 8;
    const TABLE: [(u16, u32); 12] = [
        (b'N' as u16, EEID_FILE_NEW),
        (b'O' as u16, EEID_FILE_OPEN),
        (b'S' as u16, EEID_FILE_SAVE),
        (b'W' as u16, EEID_CLOSE_TAB),
        (b'Z' as u16, EEID_EDIT_UNDO),
        (b'Y' as u16, EEID_EDIT_REDO),
        (b'X' as u16, EEID_EDIT_CUT),
        (b'C' as u16, EEID_EDIT_COPY),
        (b'V' as u16, EEID_EDIT_PASTE),
        (b'A' as u16, EEID_EDIT_SELECT_ALL),
        (b'F' as u16, EEID_EDIT_FIND),
        (b'H' as u16, EEID_EDIT_REPLACE),
    ];
    if !out.is_null() {
        for (k, (key, cmd)) in TABLE.iter().take(cap).enumerate() {
            let a = ACCEL {
                fVirt: FVIRTKEY | FCONTROL,
                key: *key,
                cmd: *cmd as u16,
            };
            // SAFETY: `cap` ACCELs per the plug-in.
            let _ = unsafe { seh::write(out.add(k), a) };
        }
    }
    TABLE.len() as isize
}
