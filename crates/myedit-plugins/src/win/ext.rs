//! `EE_*` / `EI_*` messages of phases 3-5 (files and preview, editing
//! plug-ins, heavy plug-ins): configurations, save a copy, temporary
//! documents, the Output panel and processes, view/pixel conversions,
//! `EVENT_CHAR`, undo groups, attributes and colours, multiple selections,
//! ANSI variants, titles and dark mode. Called from `dispatch` for messages
//! it does not handle itself.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Globalization::{GetACP, MultiByteToWideChar, CP_OEMCP};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use super::dispatch::{
    doc_by_handle, doc_by_index, put_abuf, put_wbuf, read_astr, read_astr_n, to_ansi,
};
use super::host::{Host, Request, WM_APP_PLUGINS};
use super::{darkmode, seh, wnd};
use crate::editor::{DocId, EditorHost, StatusKind};
use crate::ffi::*;
use crate::ops;
use crate::sdk::*;
use crate::text16::{read_wstr, to_utf16};

const TEMP_INFO_CLOSE: u32 = 1;
const TEMP_INFO_SAVE: u32 = 2;
const E_FAIL: isize = 0x8000_4005u32 as i32 as isize;
const INT_MIN: isize = i32::MIN as isize;
/// Output kept by the Output panel (characters).
const MAX_OUTPUT: usize = 4 << 20;

/// A temporary document (`EE_EDIT_TEMP`) owned by a plug-in.
#[derive(Clone, Debug)]
pub struct TempDoc {
    pub doc: DocId,
    pub plugin: usize,
    pub id: u32,
}

/// Output of a running `EE_OUTPUT_PROCESS`.
enum ProcMsg {
    Text(String),
    Done {
        code: Option<i32>,
        insert: Option<(DocId, String)>,
    },
}

#[derive(Default)]
pub struct ExtState {
    /// Configuration chosen with `EE_SET_CONFIGW` per document.
    pub configs: RefCell<HashMap<DocId, String>>,
    pub markdown: RefCell<HashSet<DocId>>,
    pub temps: RefCell<Vec<TempDoc>>,
    pub next_temp: Cell<u32>,
    /// Output panel text, visibility, current folder.
    pub output: RefCell<String>,
    pub output_open: Cell<bool>,
    pub output_dir: RefCell<Option<PathBuf>>,
    procs: RefCell<Vec<Receiver<ProcMsg>>>,
    /// Files dropped on the window, offered to plug-ins.
    pub dropped: RefCell<Vec<PathBuf>>,
    /// Documents inside an `EI_COMBINE_HISTORY` undo group.
    pub combining: RefCell<HashSet<DocId>>,
    /// Typed characters waiting for `EVENT_CHAR`.
    pub typed: RefCell<Vec<u16>>,
    pub dark: Cell<bool>,
    /// Temporary documents whose save the user asked for.
    pub temp_saves: RefCell<Vec<DocId>>,
}

/// Configuration names offered to plug-ins (`EE_ENUM_CONFIG`); My Edit has
/// no per-language profiles, so the name only follows the file type.
pub const CONFIGS: [&str; 14] = [
    "Text",
    "Batch",
    "C#",
    "C++",
    "CSS",
    "HTML",
    "INI",
    "Java",
    "JavaScript",
    "JSON",
    "Markdown",
    "PHP",
    "Python",
    "XML",
];

pub fn config_for_path(path: Option<&std::path::Path>) -> &'static str {
    let ext = path
        .and_then(|p| p.extension())
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "md" | "markdown" | "mkd" => "Markdown",
        "htm" | "html" | "xhtml" => "HTML",
        "css" => "CSS",
        "js" | "mjs" | "cjs" | "ts" => "JavaScript",
        "json" | "jsonl" => "JSON",
        "xml" | "xsl" | "svg" => "XML",
        "c" | "cpp" | "cc" | "h" | "hpp" | "cxx" => "C++",
        "cs" => "C#",
        "java" => "Java",
        "py" => "Python",
        "php" => "PHP",
        "ini" | "cfg" => "INI",
        "bat" | "cmd" => "Batch",
        _ => "Text",
    }
}

fn config_of(h: &Host, e: &dyn EditorHost, id: DocId) -> String {
    if let Some(c) = h.ext.configs.borrow().get(&id) {
        return c.clone();
    }
    config_for_path(e.document(id).and_then(|d| d.path())).to_owned()
}

fn status(h: &Host, text: &str, kind: StatusKind) {
    h.with_editor(|e| e.set_status(text, kind));
    h.editor.request_repaint();
}

/// Appends text to the Output panel.
pub fn output_append(h: &Host, s: &str) {
    let mut o = h.ext.output.borrow_mut();
    o.push_str(s);
    if o.len() > MAX_OUTPUT {
        let cut = o.len() - MAX_OUTPUT;
        let cut = (cut..o.len())
            .find(|&i| o.is_char_boundary(i))
            .unwrap_or(o.len());
        o.drain(..cut);
    }
    h.ext.output_open.set(true);
    h.editor.request_repaint();
}

/// Text of a code page (`nCP`; 0 = OEM, the console default).
fn decode(bytes: &[u8], cp: u32) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if cp == CODEPAGE_UTF8 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let cp = if cp == 0 { CP_OEMCP } else { cp };
    // SAFETY: sizes match the buffers.
    unsafe {
        let n = MultiByteToWideChar(
            cp,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            std::ptr::null_mut(),
            0,
        );
        if n <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut w = vec![0u16; n as usize];
        MultiByteToWideChar(cp, 0, bytes.as_ptr(), bytes.len() as i32, w.as_mut_ptr(), n);
        String::from_utf16_lossy(&w)
    }
}

/// Splits a command line into program and the raw rest (CreateProcess
/// rules for the first token).
fn split_cmdline(cmd: &str) -> (String, String) {
    let cmd = cmd.trim_start();
    if let Some(rest) = cmd.strip_prefix('"') {
        match rest.find('"') {
            Some(i) => (rest[..i].to_owned(), rest[i + 1..].trim_start().to_owned()),
            None => (rest.to_owned(), String::new()),
        }
    } else {
        match cmd.find(char::is_whitespace) {
            Some(i) => (cmd[..i].to_owned(), cmd[i..].trim_start().to_owned()),
            None => (cmd.to_owned(), String::new()),
        }
    }
}

/// `EE_OUTPUT_PROCESS`: runs a command, its output going to the Output
/// panel (or into the document with `FLAG_INSERT_VIEW`).
unsafe fn output_process(h: &Host, p: *const PROCESS_INFO) -> isize {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    // SAFETY: barrier-protected read.
    let Ok(pi) = (unsafe { seh::read(p) }) else {
        return 0;
    };
    if pi.cbSize < std::mem::size_of::<PROCESS_INFO>() {
        return 0;
    }
    // SAFETY: plug-in strings.
    let app = unsafe { read_wstr(pi.pszAppName) }.filter(|s| !s.is_empty());
    let cmdline = unsafe { read_wstr(pi.pszCmdLine) }.unwrap_or_default();
    let dir = unsafe { read_wstr(pi.pszDir) }
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| h.ext.output_dir.borrow().clone());
    let (prog, args) = match app {
        Some(a) => {
            let (_, rest) = split_cmdline(&cmdline);
            (a, rest)
        }
        None => split_cmdline(&cmdline),
    };
    if prog.is_empty() {
        return 0;
    }
    let flags = pi.nFlags;
    let cp = pi.nCP;
    let mut cmd = Command::new(&prog);
    if !args.is_empty() {
        cmd.raw_arg(&args);
    }
    if let Some(d) = &dir {
        cmd.current_dir(d);
    }
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(if flags & FLAG_INCLUDE_STDERR != 0 {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdin(if flags & FLAG_STDIN != 0 {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let stdin_text = if flags & FLAG_STDIN != 0 {
        h.with_editor(|e| ops::selection_text16(e, e.active_doc()))
            .flatten()
            .map(|t| String::from_utf16_lossy(&t))
    } else {
        None
    };
    let insert_doc = if flags & FLAG_INSERT_VIEW != 0 {
        h.with_editor(|e| e.active_doc())
    } else {
        None
    };
    if flags & FLAG_CLEAR_OUTPUT != 0 {
        h.ext.output.borrow_mut().clear();
    }
    if insert_doc.is_none() {
        output_append(h, &format!("> {cmdline}\r\n"));
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            output_append(h, &format!("No se pudo ejecutar «{prog}»: {e}\r\n"));
            return 0;
        }
    };
    if let (Some(text), Some(mut si)) = (stdin_text, child.stdin.take()) {
        let _ = si.write_all(text.as_bytes());
    }
    let (tx, rx) = channel();
    let frame = h.frame as isize;
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let wait = flags & FLAG_WAIT_FINISHED != 0;
    let worker = std::thread::spawn(move || {
        let mut all = Vec::new();
        if let Some(e) = err.take() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut e = e;
                let mut buf = Vec::new();
                let _ = e.read_to_end(&mut buf);
                let _ = tx.send(ProcMsg::Text(decode(&buf, cp)));
            });
        }
        if let Some(o) = out.as_mut() {
            let mut buf = [0u8; 8192];
            loop {
                match o.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if insert_doc.is_some() {
                            all.extend_from_slice(&buf[..n]);
                        } else {
                            let _ = tx.send(ProcMsg::Text(decode(&buf[..n], cp)));
                            // SAFETY: wake the UI thread (posted, no wait).
                            unsafe { PostMessageW(frame as HWND, WM_APP_PLUGINS, 0, 0) };
                        }
                    }
                }
            }
        }
        let code = child.wait().ok().and_then(|s| s.code());
        let insert = insert_doc.map(|d| (d, decode(&all, cp)));
        let _ = tx.send(ProcMsg::Done { code, insert });
        // SAFETY: as above.
        unsafe { PostMessageW(frame as HWND, WM_APP_PLUGINS, 0, 0) };
    });
    if wait {
        let _ = worker.join();
    }
    h.ext.procs.borrow_mut().push(rx);
    if wait {
        poll_processes(h);
    }
    1
}

/// Delivers process output received so far.
pub fn poll_processes(h: &Host) {
    let msgs: Vec<ProcMsg> = h
        .ext
        .procs
        .borrow()
        .iter()
        .flat_map(|rx| rx.try_iter().collect::<Vec<_>>())
        .collect();
    for m in msgs {
        match m {
            ProcMsg::Text(t) => output_append(h, &t),
            ProcMsg::Done { code, insert } => match insert {
                Some((doc, text)) => {
                    h.with_editor(|e| {
                        if e.activate_doc(doc) {
                            ops::insert_text(e, doc, &text, true, false);
                        }
                    });
                }
                None => output_append(
                    h,
                    &format!(
                        "(terminado{})\r\n",
                        code.map_or(String::new(), |c| format!(", código {c}"))
                    ),
                ),
            },
        }
    }
}

/// Text of a document for a temporary-document save event.
fn doc_text16(e: &dyn EditorHost, id: DocId) -> Vec<u16> {
    e.document(id)
        .map(|d| to_utf16(&d.bytes(0..d.byte_len().min(ops::MAX_TEXT_BYTES))))
        .unwrap_or_default()
}

/// Fires `EVENT_TEMP_SAVING` for a temporary document (at a safe point).
pub fn temp_saving(h: &Host, doc: DocId, flags: u32) {
    let Some(t) = h.ext.temps.borrow().iter().find(|t| t.doc == doc).cloned() else {
        return;
    };
    let mut text = h.with_editor(|e| doc_text16(e, doc)).unwrap_or_default();
    text.push(0);
    let info = TEMP_INFO {
        cbSize: std::mem::size_of::<TEMP_INFO>(),
        pszTempText: text.as_ptr(),
        pszTitle: std::ptr::null(),
        pszIconPath: std::ptr::null(),
        pszConfig: std::ptr::null(),
        ptInitialCaret: POINT_PTR {
            x: INT_MIN,
            y: INT_MIN,
        },
        nID: t.id,
        nEncoding: 0,
        nFlags: flags,
    };
    h.on_events(t.plugin, EVENT_TEMP_SAVING, &info as *const _ as isize);
    if flags & TEMP_INFO_SAVE != 0 {
        h.with_editor(|e| {
            if let Some(d) = e.document_mut(doc) {
                d.mark_clean();
            }
        });
        h.editor.request_repaint();
    }
}

unsafe fn edit_temp(h: &Host, p: *const TEMP_INFO) -> isize {
    // SAFETY: barrier-protected read.
    let Ok(ti) = (unsafe { seh::read(p) }) else {
        return 0;
    };
    if ti.cbSize < std::mem::size_of::<TEMP_INFO>() {
        return 0;
    }
    let by_id = |id: u32| h.ext.temps.borrow().iter().find(|t| t.id == id).cloned();
    if ti.nFlags & TEMP_INFO_SAVE != 0 {
        return match by_id(ti.nID) {
            Some(t) => {
                temp_saving(h, t.doc, TEMP_INFO_SAVE);
                1
            }
            None => 0,
        };
    }
    if ti.nFlags & TEMP_INFO_CLOSE != 0 {
        let Some(t) = by_id(ti.nID) else { return 0 };
        h.ext.temps.borrow_mut().retain(|x| x.id != t.id);
        let r = h.with_editor(|e| {
            if let Some(d) = e.document_mut(t.doc) {
                d.mark_clean();
            }
            e.close_doc(t.doc)
        });
        h.editor.request_repaint();
        return isize::from(r.unwrap_or(false));
    }
    // SAFETY: plug-in strings.
    let text = unsafe { read_wstr(ti.pszTempText) };
    let caret = (ti.ptInitialCaret.x != INT_MIN).then_some(ti.ptInitialCaret);
    let Some(text) = text else {
        // Activate an existing temporary document.
        let Some(t) = by_id(ti.nID) else { return 0 };
        h.with_editor(|e| {
            e.activate_doc(t.doc);
            if let Some(c) = caret {
                set_caret_logical(e, t.doc, c);
            }
        });
        h.editor.request_repaint();
        return t.id as isize;
    };
    let title = unsafe { read_wstr(ti.pszTitle) }.unwrap_or_else(|| "Temporal".into());
    let plugin = h.current_plugin().unwrap_or(usize::MAX);
    let doc = h.with_editor(|e| {
        let d = e.new_temp_doc(&title, &text)?;
        if let Some(doc) = e.document_mut(d) {
            doc.mark_clean();
        }
        if let Some(c) = caret {
            set_caret_logical(e, d, c);
        }
        Some(d)
    });
    let Some(Some(doc)) = doc else { return 0 };
    let id = h.ext.next_temp.get() + 1;
    h.ext.next_temp.set(id);
    if let Some(cfg) = unsafe { read_wstr(ti.pszConfig) }.filter(|c| !c.is_empty()) {
        h.ext.configs.borrow_mut().insert(doc, cfg);
    }
    h.ext.temps.borrow_mut().push(TempDoc { doc, plugin, id });
    h.editor.request_repaint();
    id as isize
}

fn set_caret_logical(e: &mut dyn EditorHost, id: DocId, p: POINT_PTR) {
    let Some(doc) = e.document(id) else { return };
    let off = ops::offset_of_pos(doc, p.y.max(0) as u64, p.x.max(0) as u64);
    e.set_selection(id, off, off);
}

// ----------------------------------------------------------------------
// View geometry
// ----------------------------------------------------------------------

/// `(line, UTF-16 column)` -> view-relative device pixels.
fn view_to_dev(h: &Host, e: &dyn EditorHost, p: POINT_PTR) -> Option<POINT_PTR> {
    let m = e.view_metrics()?;
    let doc = e.document(e.active_doc())?;
    let line = p.y.max(0) as u64;
    let text = ops::line_text16(doc, line, false)
        .map(|t| t.0)
        .unwrap_or_default();
    let cells = ops::cells_of_col(&text, p.x.max(0) as u64, m.tab_width);
    let origin = h.editor_rect.get();
    let x = m.text_left + m.pad + cells as f32 * m.char_width - m.scroll_x - origin.left as f32;
    let y = m.text_top + (line as f32 - m.top_line as f32) * m.line_height
        - m.top_offset
        - origin.top as f32;
    Some(POINT_PTR {
        x: x.round() as isize,
        y: y.round() as isize,
    })
}

fn dev_to_view(h: &Host, e: &dyn EditorHost, p: POINT_PTR) -> Option<POINT_PTR> {
    let m = e.view_metrics()?;
    let doc = e.document(e.active_doc())?;
    let origin = h.editor_rect.get();
    let y = p.y as f32 + origin.top as f32 - m.text_top + m.top_offset;
    let line = (m.top_line as f32 + (y / m.line_height).floor()).max(0.0) as u64;
    let line = line.min(ops::line_count(doc).saturating_sub(1));
    let x = p.x as f32 + origin.left as f32 - m.text_left - m.pad + m.scroll_x;
    let cells = (x / m.char_width).round().max(0.0) as u64;
    let text = ops::line_text16(doc, line, false)
        .map(|t| t.0)
        .unwrap_or_default();
    Some(POINT_PTR {
        x: ops::col_of_cells(&text, cells, m.tab_width) as isize,
        y: line as isize,
    })
}

// ----------------------------------------------------------------------
// The dispatcher extension
// ----------------------------------------------------------------------

/// Handles `msg` if it belongs to phases 3-5; `None` if unknown.
pub unsafe fn handle(h: &Host, msg: u32, wp: usize, lp: isize) -> Option<isize> {
    let hi = hiword(wp);
    Some(match msg {
        EE_SAVE_FILEW | EE_SAVE_FILEA => {
            let path = if msg == EE_SAVE_FILEW {
                unsafe { read_wstr(lp as *const u16) }
            } else {
                unsafe { read_astr(lp as *const u8) }
            };
            let Some(path) = path.filter(|p| !p.is_empty()).map(PathBuf::from) else {
                return Some(0);
            };
            let replace = loword(wp) != 0;
            let r = h.with_editor(|e| {
                let Some(id) = doc_by_index(e, hi) else {
                    return false;
                };
                if replace {
                    e.save_as(id, &path)
                } else {
                    e.document(id)
                        .is_some_and(|d| ops::save_copy(d, &path).is_ok())
                }
            });
            h.editor.request_repaint();
            isize::from(r.unwrap_or(false))
        }

        EE_GET_CONFIGW | EE_GET_CONFIGA => {
            let name = h
                .with_editor(|e| doc_by_index(e, hi).map(|id| config_of(h, e, id)))
                .flatten()
                .unwrap_or_else(|| "Text".into());
            if msg == EE_GET_CONFIGW {
                let w: Vec<u16> = name.encode_utf16().collect();
                unsafe { put_wbuf(lp as *mut u16, MAX_CONFIG_NAME as usize, &w) };
            } else {
                unsafe { put_abuf(lp as *mut u8, MAX_CONFIG_NAME as usize, name.as_bytes()) };
            }
            0
        }

        EE_SET_CONFIGW | EE_SET_CONFIGA => {
            let name = if msg == EE_SET_CONFIGW {
                unsafe { read_wstr(lp as *const u16) }
            } else {
                unsafe { read_astr(lp as *const u8) }
            };
            let Some(name) = name.filter(|n| !n.is_empty()) else {
                return Some(0);
            };
            let id = h.with_editor(|e| doc_by_index(e, hi)).flatten();
            match id {
                Some(id) => {
                    h.ext.configs.borrow_mut().insert(id, name);
                    h.events.set(h.events.get() | EVENT_CONFIG_CHANGED);
                    h.post(Request::Flush);
                    1
                }
                None => 0,
            }
        }

        EE_LOAD_CONFIGW | EE_LOAD_CONFIGA => 1,

        EE_ENUM_CONFIG => {
            let mut w: Vec<u16> = Vec::new();
            for c in CONFIGS {
                w.extend(c.encode_utf16());
                w.push(0);
            }
            // Double NUL: `put_wbuf` adds the final one.
            unsafe { put_wbuf(lp as *mut u16, wp, &w) as isize }
        }

        EE_RUN_MACRO => unsafe { run_macro(h, lp as *const RunMacroInfo) },

        EE_GET_DROPPED_FILE => {
            let files = h.ext.dropped.borrow();
            let i = wp as i32;
            if i < 0 {
                return Some(files.len() as isize);
            }
            match files.get(i as usize) {
                Some(p) => {
                    let w: Vec<u16> = p.to_string_lossy().encode_utf16().collect();
                    unsafe { put_wbuf(lp as *mut u16, 260, &w) as isize - 1 }
                }
                None => 0,
            }
        }

        EE_INSERT_FILEW | EE_INSERT_FILEA => {
            let path = if msg == EE_INSERT_FILEW {
                unsafe { read_wstr(lp as *const u16) }
            } else {
                unsafe { read_astr(lp as *const u8) }
            };
            let Some(path) = path.filter(|p| !p.is_empty()) else {
                return Some(0);
            };
            // Read directly (at most MAX_TEXT_BYTES), never waiting on a
            // document load: an unreadable file just fails.
            let ansi = |b: &[u8]| decode(b, unsafe { GetACP() });
            let Ok(text) =
                ops::read_text_file(std::path::Path::new(&path), ops::MAX_TEXT_BYTES, &ansi)
            else {
                return Some(0);
            };
            let r = h.with_editor(|e| {
                let id = e.active_doc();
                ops::insert_text(e, id, &text, true, false)
            });
            h.editor.request_repaint();
            isize::from(r.unwrap_or(false))
        }

        EE_REPLACEA => {
            // SAFETY: "find\0replace\0" in the ANSI code page.
            let Some((find, n)) = (unsafe { read_astr_n(lp as *const u8) }) else {
                return Some(0);
            };
            // SAFETY: the replacement follows the first terminator; read
            // through the barrier like the first string.
            let repl = unsafe { read_astr((lp as *const u8).add(n + 1)) }.unwrap_or_default();
            let r = h
                .with_editor(|e| {
                    let id = e.active_doc();
                    ops::replace_in_doc(e, id, &find, &repl, wp as u32)
                })
                .unwrap_or(0);
            h.editor.request_repaint();
            r as isize
        }

        EE_GET_STATUSA => {
            let s = h.status.borrow().clone();
            let w: Vec<u16> = s.encode_utf16().collect();
            unsafe { put_abuf(lp as *mut u8, wp, &to_ansi(&w)) as isize }
        }

        EE_SET_MODIFIED => {
            let r = h.with_editor(|e| {
                let id = e.active_doc();
                if let Some(d) = e.document_mut(id) {
                    if wp != 0 {
                        d.mark_dirty();
                    } else {
                        d.mark_clean();
                    }
                }
            });
            h.editor.request_repaint();
            isize::from(r.is_some())
        }

        EE_EMPTY_UNDO_BUFFER => {
            h.with_editor(|e| {
                let id = e.active_doc();
                if let Some(d) = e.document_mut(id) {
                    d.clear_undo();
                }
            });
            0
        }

        // --- phase 4: geometry ---
        EE_LOGICAL_TO_VIEW | EE_VIEW_TO_LOGICAL => {
            // No wrap mapping: view and logical coordinates coincide.
            if let Ok(p) = unsafe { seh::read(wp as *const POINT_PTR) } {
                let _ = unsafe { seh::write(lp as *mut POINT_PTR, p) };
            }
            0
        }
        EE_VIEW_TO_DEV | EE_DEV_TO_VIEW => {
            let Ok(p) = (unsafe { seh::read(wp as *const POINT_PTR) }) else {
                return Some(0);
            };
            let r = h
                .with_editor(|e| {
                    if msg == EE_VIEW_TO_DEV {
                        view_to_dev(h, e, p)
                    } else {
                        dev_to_view(h, e, p)
                    }
                })
                .flatten();
            if let Some(q) = r {
                let _ = unsafe { seh::write(lp as *mut POINT_PTR, q) };
            }
            0
        }
        EE_GET_PAGE_SIZE => {
            let m = h
                .with_editor(|e| e.view_metrics())
                .flatten()
                .unwrap_or_default();
            let s = SIZE_PTR {
                cx: (m.text_width / m.char_width.max(1.0)) as isize,
                cy: (m.text_height / m.line_height.max(1.0)) as isize,
            };
            let _ = unsafe { seh::write(lp as *mut SIZE_PTR, s) };
            0
        }
        EE_GET_SCROLL_POS => {
            let m = h
                .with_editor(|e| e.view_metrics())
                .flatten()
                .unwrap_or_default();
            let p = POINT_PTR {
                x: (m.scroll_x / m.char_width.max(1.0)) as isize,
                y: m.top_line as isize,
            };
            let _ = unsafe { seh::write(lp as *mut POINT_PTR, p) };
            0
        }
        EE_SET_SCROLL_POS => {
            let Ok(p) = (unsafe { seh::read(lp as *const POINT_PTR) }) else {
                return Some(0);
            };
            h.with_editor(|e| {
                let id = e.active_doc();
                e.scroll_to_line(id, p.y.max(0) as u64);
            });
            h.editor.request_repaint();
            0
        }
        EE_GET_MARGIN => 0,

        EE_GET_WORD => {
            let w = h
                .with_editor(|e| {
                    let id = e.active_doc();
                    let (_, caret) = e.selection(id)?;
                    ops::word_at(e.document(id)?, caret)
                })
                .flatten()
                .unwrap_or_default();
            unsafe { put_wbuf(lp as *mut u16, wp, &w) as isize }
        }

        EE_GET_ATTR => {
            let p = lp as *mut ATTR_INFO;
            let Ok(cb) = (unsafe { seh::read(p as *const usize) }) else {
                return Some(0);
            };
            if cb < std::mem::size_of::<ATTR_INFO>() {
                return Some(0);
            }
            let cfg = h
                .with_editor(|e| {
                    let id = e.active_doc();
                    config_of(h, e, id)
                })
                .unwrap_or_else(|| "Text".into());
            let w: Vec<u16> = cfg.encode_utf16().collect();
            unsafe {
                let _ = seh::write(std::ptr::addr_of_mut!((*p).nAttr), 0);
                put_wbuf(std::ptr::addr_of_mut!((*p).szConfigScope).cast(), 260, &w);
                put_wbuf(std::ptr::addr_of_mut!((*p).szConfigDoc).cast(), 260, &w);
            }
            1
        }

        EE_GET_COLOR => {
            let p = lp as *mut GET_COLOR_INFO;
            let Ok(mut ci) = (unsafe { seh::read(p) }) else {
                return Some(0);
            };
            let c = h.with_editor(|e| e.colors()).unwrap_or_default();
            let (t, b) = match ci.nIndex {
                SMART_COLOR_SEL => (c.sel_text, c.sel_back),
                _ => (c.text, c.back),
            };
            ci.clrText = t;
            ci.clrBack = b;
            ci.nAttr = 0;
            let _ = unsafe { seh::write(p, ci) };
            1
        }

        EE_ENUM_HIGHLIGHT => {
            // No highlighted words: an empty double-NUL list.
            unsafe { put_wbuf(lp as *mut u16, wp, &[]) as isize }
        }

        EE_GET_MULTI_SEL | EE_SET_MULTI_SEL => unsafe { multi_sel(h, msg, wp, lp) },

        // --- Output panel ---
        EE_OUTPUT_STRING => {
            let flags = wp as u32;
            if flags & FLAG_CLEAR_OUTPUT != 0 {
                h.ext.output.borrow_mut().clear();
            }
            if let Some(s) = unsafe { read_wstr(lp as *const u16) } {
                output_append(h, &s);
            }
            if flags & FLAG_OPEN_OUTPUT != 0 {
                h.ext.output_open.set(true);
            }
            if flags & FLAG_CLOSE_OUTPUT != 0 {
                h.ext.output_open.set(false);
            }
            h.editor.request_repaint();
            1
        }
        EE_OUTPUT_DIR => {
            *h.ext.output_dir.borrow_mut() =
                unsafe { read_wstr(lp as *const u16) }.map(PathBuf::from);
            1
        }
        EE_GET_OUTPUT_STRING => {
            let w: Vec<u16> = h.ext.output.borrow().encode_utf16().collect();
            unsafe { put_wbuf(lp as *mut u16, wp, &w) as isize }
        }
        EE_OUTPUT_PROCESS => unsafe { output_process(h, lp as *const PROCESS_INFO) },

        EE_EDIT_TEMP => unsafe { edit_temp(h, lp as *const TEMP_INFO) },

        // --- phase 5 ---
        EE_TOOLBAR_OPEN => unsafe { wnd::open_toolbar(h, lp as *mut TOOLBAR_INFO) },
        EE_TOOLBAR_CLOSE => isize::from(wnd::close_toolbar(h, wp as u32)),
        EE_TOOLBAR_SHOW => isize::from(wnd::show_toolbar(h, wp as u32, lp != 0)),

        EE_COMPARE => unsafe { compare(h, wp as *const CompareInfo) },

        EE_GET_ACTIVE_STRING => unsafe { active_string(h, lp as *mut ActiveStringInfo) },
        EE_GET_CELL | EE_SET_CELL => unsafe { cell(h, msg, wp as *const GetCellInfo, lp) },
        EE_FILTER => unsafe { filter(h, wp as *const FilterInfoEx) },
        EE_SHOW_OUTLINE => {
            h.with_editor(|e| e.show_outline(wp != 0));
            h.editor.request_repaint();
            0
        }

        _ => return None,
    })
}

/// The leading members of `RUN_MACRO_INFO` that My Edit reads.
#[repr(C)]
#[derive(Clone, Copy)]
struct RunMacroInfo {
    cb_size: usize,
    file: *const u16,
    text: *const u16,
    flags: u32,
    lang: i32,
}

/// `EE_RUN_MACRO`: a JavaScript macro (file or source text) through My
/// Edit's macro engine; VBScript is refused.
unsafe fn run_macro(h: &Host, p: *const RunMacroInfo) -> isize {
    const MACRO_LANG_VBSCRIPT: i32 = 1;
    // SAFETY: barrier-protected read.
    let Ok(ri) = (unsafe { seh::read(p) }) else {
        return E_FAIL;
    };
    if ri.cb_size < std::mem::size_of::<RunMacroInfo>() {
        return E_FAIL;
    }
    let _ = ri.flags;
    if ri.lang == MACRO_LANG_VBSCRIPT {
        status(
            h,
            "My Edit solo ejecuta macros JavaScript",
            StatusKind::Warning,
        );
        return E_FAIL;
    }
    let file = unsafe { read_wstr(ri.file) }
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let text = unsafe { read_wstr(ri.text) }.filter(|s| !s.is_empty());
    if file.is_none() && text.is_none() {
        return E_FAIL;
    }
    let r = h
        .with_editor(|e| e.run_macro(file.as_deref(), text.as_deref()))
        .unwrap_or_else(|| Err("El editor está ocupado".into()));
    h.editor.request_repaint();
    match r {
        Ok(()) => 0,
        Err(e) => {
            status(h, &e, StatusKind::Warning);
            // S_FALSE: the macro itself failed.
            1
        }
    }
}

/// `ACTIVE_STRING_INFO`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ActiveStringInfo {
    cb_size: u32,
    buf: *mut u16,
    cch: u32,
    flags: u32,
}

/// `EE_GET_ACTIVE_STRING`: copies the active string under the caret;
/// returns the units needed (with the NUL), 0 when there is none.
unsafe fn active_string(h: &Host, p: *mut ActiveStringInfo) -> isize {
    // SAFETY: barrier-protected read.
    let Ok(ai) = (unsafe { seh::read(p as *const ActiveStringInfo) }) else {
        return 0;
    };
    let Some(text) = h.with_editor(|e| e.active_string(e.active_doc())).flatten() else {
        return 0;
    };
    let w: Vec<u16> = text.encode_utf16().collect();
    unsafe { put_wbuf(ai.buf, ai.cch as usize, &w) as isize }
}

/// `GET_CELL_INFO`.
#[repr(C)]
#[derive(Clone, Copy)]
struct GetCellInfo {
    cch: usize,
    flags: u32,
    line: usize,
    column: i32,
}

/// `EE_GET_CELL` / `EE_SET_CELL` on the active document in CSV mode:
/// `yLine` is the logical line (0-based), `iColumn` the column (1-based).
unsafe fn cell(h: &Host, msg: u32, p: *const GetCellInfo, lp: isize) -> isize {
    // SAFETY: barrier-protected read.
    let Ok(ci) = (unsafe { seh::read(p) }) else {
        return if msg == EE_GET_CELL { 0 } else { E_FAIL };
    };
    let col = (ci.column.max(1) - 1) as usize;
    let line = ci.line as u64;
    let _ = ci.flags;
    if msg == EE_GET_CELL {
        let Some(v) = h
            .with_editor(|e| e.cell(e.active_doc(), line, col))
            .flatten()
        else {
            return 0;
        };
        let w: Vec<u16> = v.encode_utf16().collect();
        return unsafe { put_wbuf(lp as *mut u16, ci.cch, &w) as isize };
    }
    let value = unsafe { read_wstr(lp as *const u16) }.unwrap_or_default();
    let ok = h
        .with_editor(|e| e.set_cell(e.active_doc(), line, col, &value))
        .unwrap_or(false);
    h.editor.request_repaint();
    if ok {
        0
    } else {
        E_FAIL
    }
}

/// `FILTER_INFO_EX` (the members read).
#[repr(C)]
#[derive(Clone, Copy)]
struct FilterInfoEx {
    cb_size: u32,
    flags: u64,
    column: i32,
    filter: *const u16,
}

/// `EE_FILTER`: My Edit's line filter on the active document (an empty
/// text removes it). Filtering runs in the background: returns 0.
unsafe fn filter(h: &Host, p: *const FilterInfoEx) -> isize {
    // SAFETY: barrier-protected read.
    let Ok(fi) = (unsafe { seh::read(p) }) else {
        return E_FAIL;
    };
    let text = unsafe { read_wstr(fi.filter) }.unwrap_or_default();
    let f = fi.flags as u32;
    let column = (fi.column > 0).then(|| fi.column as usize - 1);
    let done = h
        .with_editor(|e| {
            e.filter(
                &text,
                column,
                f & FLAG_FIND_CASE != 0,
                f & FLAG_FIND_REG_EXP != 0,
                f & FLAG_FIND_ONLY_WORD != 0,
                f & FLAG_FIND_NEGATIVE != 0,
            )
        })
        .flatten();
    h.editor.request_repaint();
    if done.is_some() {
        0
    } else {
        E_FAIL
    }
}

/// `COMPARE_INFO` (x64: 32 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct CompareInfo {
    cb_size: u32,
    flags: u32,
    doc1: *const u16,
    doc2: *const u16,
    result: *const u16,
}

/// `EE_COMPARE`: the two documents (paths) side by side in My Edit's
/// compare view; `pszResultFileName` gets a report when given.
unsafe fn compare(h: &Host, p: *const CompareInfo) -> isize {
    // SAFETY: barrier-protected read.
    let Ok(ci) = (unsafe { seh::read(p) }) else {
        return E_FAIL;
    };
    if (ci.cb_size as usize) < std::mem::size_of::<CompareInfo>() - 8 {
        return E_FAIL;
    }
    let _ = ci.flags;
    let path = |w: *const u16| {
        unsafe { read_wstr(w) }
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    let (a, b) = (path(ci.doc1), path(ci.doc2));
    let report = if (ci.cb_size as usize) >= std::mem::size_of::<CompareInfo>() {
        path(ci.result)
    } else {
        None
    };
    let (left, right) = match (a, b) {
        (Some(a), Some(b)) => (Some(a), b),
        (None, Some(b)) | (Some(b), None) => (None, b),
        (None, None) => {
            status(
                h,
                "EE_COMPARE sin documentos que comparar",
                StatusKind::Warning,
            );
            return E_FAIL;
        }
    };
    let ok = h
        .with_editor(|e| e.compare_files(left.as_deref(), &right, report.as_deref()))
        .unwrap_or(false);
    h.editor.request_repaint();
    if ok {
        0
    } else {
        E_FAIL
    }
}

unsafe fn multi_sel(h: &Host, msg: u32, wp: usize, lp: isize) -> isize {
    let p = lp as *mut SEL_INFO;
    if msg == EE_GET_MULTI_SEL {
        let r = h.with_editor(|e| {
            let id = e.active_doc();
            let (list, _) = e.selections(id)?;
            let doc = e.document(id)?;
            if p.is_null() {
                return Some((list.len(), None));
            }
            let &(a, c) = list.get(wp)?;
            let (s, t) = (a.min(c), a.max(c));
            let pos = |o: u64| {
                let (l, col) = ops::pos_of_offset(doc, o);
                POINT_PTR {
                    x: col as isize,
                    y: l as isize,
                }
            };
            Some((
                list.len(),
                Some(SEL_INFO {
                    cbSize: std::mem::size_of::<SEL_INFO>(),
                    ptStart: pos(s),
                    ptEnd: pos(t),
                    ptCaret: pos(c),
                }),
            ))
        });
        return match r.flatten() {
            Some((n, Some(si))) => {
                let _ = unsafe { seh::write(p, si) };
                n as isize
            }
            Some((n, None)) => n as isize,
            None => 0,
        };
    }
    let Ok(si) = (unsafe { seh::read(p) }) else {
        return 0;
    };
    let r = h.with_editor(|e| {
        let id = e.active_doc();
        let doc = e.document(id)?;
        let off = |q: POINT_PTR| ops::offset_of_pos(doc, q.y.max(0) as u64, q.x.max(0) as u64);
        let (s, t, c) = (off(si.ptStart), off(si.ptEnd), off(si.ptCaret));
        let anchor = if c == s { t } else { s };
        let (mut list, primary) = e.selections(id)?;
        if wp < list.len() {
            list[wp] = (anchor, c);
        } else {
            list.push((anchor, c));
        }
        e.set_selections(id, &list, primary.min(list.len() - 1));
        Some(list.len())
    });
    h.editor.request_repaint();
    r.flatten().map_or(0, |n| n as isize)
}

/// `EE_INFO` sub-commands of phases 3-5.
pub unsafe fn info(h: &Host, cmd: u32, hi: u32, hdoc: Option<isize>, lp: isize) -> Option<isize> {
    let pick = |e: &dyn EditorHost| match hdoc {
        Some(d) => doc_by_handle(e, d),
        None => doc_by_index(e, hi),
    };
    Some(match cmd {
        EI_GET_MARKDOWN_PREVIEW => h
            .with_editor(|e| pick(e))
            .flatten()
            .map_or(0, |id| isize::from(h.ext.markdown.borrow().contains(&id))),
        EI_SET_MARKDOWN_PREVIEW => {
            if let Some(id) = h.with_editor(|e| pick(e)).flatten() {
                if lp != 0 {
                    h.ext.markdown.borrow_mut().insert(id);
                } else {
                    h.ext.markdown.borrow_mut().remove(&id);
                }
            }
            0
        }
        EI_GET_CONFIG => {
            let name = h
                .with_editor(|e| pick(e).map(|id| config_of(h, e, id)))
                .flatten()
                .unwrap_or_else(|| "Text".into());
            let w: Vec<u16> = name.encode_utf16().collect();
            unsafe { put_wbuf(lp as *mut u16, MAX_CONFIG_NAME as usize, &w) };
            0
        }
        EI_SET_CONFIG => {
            let Some(name) = (unsafe { read_wstr(lp as *const u16) }) else {
                return Some(0);
            };
            match h.with_editor(|e| pick(e)).flatten() {
                Some(id) => {
                    h.ext.configs.borrow_mut().insert(id, name);
                    1
                }
                None => 0,
            }
        }
        EI_COMBINE_HISTORY => {
            let r = h.with_editor(|e| {
                let id = pick(e)?;
                let mut set = h.ext.combining.borrow_mut();
                let d = e.document_mut(id)?;
                if lp != 0 && set.insert(id) {
                    d.begin_undo_group();
                } else if lp == 0 && set.remove(&id) {
                    d.end_undo_group();
                }
                Some(())
            });
            let _ = r;
            0
        }
        EI_GET_COMBINE_HISTORY | EI_IS_UNDO_COMBINED => h
            .with_editor(|e| pick(e))
            .flatten()
            .map_or(0, |id| isize::from(h.ext.combining.borrow().contains(&id))),
        EI_SET_TITLE | EI_SET_FILE_NAMEW => {
            let t = unsafe { read_wstr(lp as *const u16) };
            let r = h.with_editor(|e| {
                let id = pick(e)?;
                let title = t.clone().map(|t| match t.split_once('\n') {
                    Some((_, short)) if !short.is_empty() => short.to_owned(),
                    Some((long, _)) => long.to_owned(),
                    None => t,
                });
                Some(e.set_title_override(id, title.filter(|t| !t.is_empty())))
            });
            h.editor.request_repaint();
            if r.flatten().unwrap_or(false) {
                0
            } else {
                E_FAIL
            }
        }
        EI_GET_CLIENT_RECT_NO_BARS => {
            let r = h.editor_rect.get();
            let rc = RECT {
                left: 0,
                top: 0,
                right: r.right - r.left,
                bottom: r.bottom - r.top,
            };
            isize::from(unsafe { seh::write(lp as *mut RECT, rc) }.is_ok())
        }
        EI_GET_ENCODE => h
            .with_editor(|e| {
                pick(e)
                    .and_then(|id| e.document(id))
                    .map_or(CODEPAGE_UTF8, |d| ops::codepage_of(d.encoding()))
            })
            .map_or(0, |c| c as isize),
        EI_GET_RETURN_TYPE | EI_GET_NEWLINE_CODE => h
            .with_editor(|e| {
                pick(e)
                    .and_then(|id| e.document(id))
                    .map_or(0, |d| match d.line_ending() {
                        myedit_core::LineEnding::CrLf => 0,
                        myedit_core::LineEnding::Cr => 1,
                        myedit_core::LineEnding::Lf => 2,
                    })
            })
            .unwrap_or(0),
        EI_GET_FILE_NAMEA | EI_GET_FULL_TITLEA | EI_GET_SHORT_TITLEA | EI_GET_SAVE_AS_TITLEA => {
            let s = h.with_editor(|e| {
                let id = pick(e)?;
                let doc = e.document(id)?;
                let path = doc.path().map(|p| p.to_string_lossy().into_owned());
                Some(match cmd {
                    EI_GET_FILE_NAMEA => path.unwrap_or_default(),
                    EI_GET_SHORT_TITLEA => e.title(id),
                    EI_GET_FULL_TITLEA if doc.is_dirty() => {
                        format!("{} *", path.unwrap_or_else(|| e.title(id)))
                    }
                    _ => path.unwrap_or_else(|| e.title(id)),
                })
            });
            match s.flatten() {
                Some(s) => {
                    let w: Vec<u16> = s.encode_utf16().collect();
                    unsafe { put_abuf(lp as *mut u8, 260, &to_ansi(&w)) as isize }
                }
                None => 0,
            }
        }
        EI_GET_APP_VERSIONA => unsafe { put_abuf(lp as *mut u8, 260, b"26.0.0") as isize },
        EI_IS_VERY_DARK => isize::from(h.ext.dark.get()),
        EI_WM_INITDIALOG | EI_WM_THEMECHANGED => {
            if h.ext.dark.get() {
                darkmode::apply(lp as HWND);
            }
            0
        }
        EI_WM_CTLCOLOR => {
            if h.ext.dark.get() {
                darkmode::ctl_color(lp as *mut c_void)
            } else {
                0
            }
        }
        EI_INIT_LISTVIEW => {
            if h.ext.dark.get() {
                darkmode::list_view(lp as HWND);
            }
            0
        }
        _ => return None,
    })
}

/// After each queue run: process output, close undo groups left open.
pub fn after_queue(h: &Host) {
    poll_processes(h);
    let open: Vec<DocId> = h.ext.combining.borrow_mut().drain().collect();
    if !open.is_empty() {
        h.with_editor(|e| {
            for id in open {
                if let Some(d) = e.document_mut(id) {
                    d.end_undo_group();
                }
            }
        });
    }
    let saves: Vec<DocId> = std::mem::take(&mut *h.ext.temp_saves.borrow_mut());
    for d in saves {
        temp_saving(h, d, TEMP_INFO_SAVE);
    }
}

/// `EVENT_CHAR` for the characters typed since the last flush.
pub fn flush_chars(h: &Host) {
    let typed: Vec<u16> = std::mem::take(&mut *h.ext.typed.borrow_mut());
    if typed.is_empty() {
        return;
    }
    for i in h.active_indices() {
        for &u in &typed {
            h.on_events(i, EVENT_CHAR, u as isize);
        }
    }
}

/// Documents closed: their temporary-document records end.
pub fn docs_closed(h: &Host, closed: &[DocId]) {
    let gone: Vec<TempDoc> = h
        .ext
        .temps
        .borrow()
        .iter()
        .filter(|t| closed.contains(&t.doc))
        .cloned()
        .collect();
    for t in gone {
        let info = TEMP_INFO {
            cbSize: std::mem::size_of::<TEMP_INFO>(),
            pszTempText: std::ptr::null(),
            pszTitle: std::ptr::null(),
            pszIconPath: std::ptr::null(),
            pszConfig: std::ptr::null(),
            ptInitialCaret: POINT_PTR {
                x: INT_MIN,
                y: INT_MIN,
            },
            nID: t.id,
            nEncoding: 0,
            nFlags: TEMP_INFO_CLOSE,
        };
        h.on_events(t.plugin, EVENT_TEMP_SAVING, &info as *const _ as isize);
    }
    h.ext
        .temps
        .borrow_mut()
        .retain(|t| !closed.contains(&t.doc));
    let mut cfg = h.ext.configs.borrow_mut();
    cfg.retain(|d, _| !closed.contains(d));
}
