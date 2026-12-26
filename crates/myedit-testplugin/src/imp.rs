#![allow(non_snake_case, clippy::missing_safety_doc)]

use std::ffi::c_void;
use std::sync::Mutex;

use serde_json::{json, Value};
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows_sys::Win32::System::Threading::INFINITE;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, GetAncestor, GetClassNameW, GetParent, IsWindow,
    MsgWaitForMultipleObjects, PeekMessageW, SendMessageW, TranslateMessage, GA_ROOTOWNER, MSG,
    PM_REMOVE, QS_ALLINPUT, QS_SENDMESSAGE, WS_CHILD, WS_VISIBLE,
};

// Values from the SDK's plugin.h (MIT).
const EE_FIRST: u32 = 0x800;
const EP_FIRST: u32 = 0x900;
const EP_GET_NAMEW: u32 = EP_FIRST + 3;
const EP_GET_INFO: u32 = EP_FIRST + 10;
const EP_PRE_TRANSLATE_MSG: u32 = EP_FIRST + 11;
const EP_GET_MENU_TEXT: u32 = EP_FIRST + 13;
const EP_GET_STATUS_MESSAGE: u32 = EP_FIRST + 14;
const EP_USER_MSG: u32 = EP_FIRST + 16;
const EPGI_USE_CUSTOM_BAR: usize = 7;
const EVENT_CREATE: u32 = 0x400;
const EVENT_CREATE_FRAME: u32 = 0x10000;
const EVENT_CUSTOM_BAR_CLOSED: u32 = 0x40_0000;
const EVENT_CUSTOM_BAR_CLOSING: u32 = 0x80_0000;

const EE_QUERY_STATUS: u32 = EE_FIRST + 1;
const EE_GET_LINES: u32 = EE_FIRST + 4;
const EE_GET_CARET_POS: u32 = EE_FIRST + 6;
const EE_SET_CARET_POS: u32 = EE_FIRST + 18;
const EE_EXEC_COMMAND: u32 = EE_FIRST + 22;
const EE_GET_MODIFIED: u32 = EE_FIRST + 23;
const EE_GET_SEL_START: u32 = EE_FIRST + 26;
const EE_GET_SEL_END: u32 = EE_FIRST + 27;
const EE_GET_SEL_TYPE: u32 = EE_FIRST + 45;
const EE_GET_SEL_TEXTW: u32 = EE_FIRST + 46;
const EE_GET_LINEW: u32 = EE_FIRST + 47;
const EE_LOAD_FILEW: u32 = EE_FIRST + 48;
const EE_INSERT_STRINGW: u32 = EE_FIRST + 52;
const EE_FINDW: u32 = EE_FIRST + 53;
const EE_REPLACEW: u32 = EE_FIRST + 54;
const EE_SET_STATUSW: u32 = EE_FIRST + 56;
const EE_IS_CHAR_HALF_OR_FULL: u32 = EE_FIRST + 57;
const EE_INFO: u32 = EE_FIRST + 58;
const EE_GET_ANCHOR_POS: u32 = EE_FIRST + 69;
const EE_CUSTOM_BAR_OPEN: u32 = EE_FIRST + 73;
const EE_CUSTOM_BAR_CLOSE: u32 = EE_FIRST + 74;
const EE_MATCH_REGEX: u32 = EE_FIRST + 75;
const EE_FIND_REGEX: u32 = EE_FIRST + 76;
const EE_REG_SET_VALUE: u32 = EE_FIRST + 85;
const EE_REG_QUERY_VALUE: u32 = EE_FIRST + 86;
const EE_INFO_EX: u32 = EE_FIRST + 128;
const EE_GET_CMD_ID: u32 = EE_FIRST;
const EEREG_EMEDITORPLUGIN: u32 = 0x7fff_ff30;
const REG_DWORD: u32 = 4;
const MAX_BACK_REF: usize = 1001;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct PointPtr {
    x: isize,
    y: isize,
}

#[repr(C)]
struct GetLineInfo {
    cch: usize,
    flags: u32,
    y_line: usize,
    byte_crlf: u8,
    h_doc: *mut c_void,
}

#[repr(C)]
struct CustomBarInfo {
    cb_size: usize,
    hwnd_custom_bar: HWND,
    hwnd_client: HWND,
    psz_title: *const u16,
    i_pos: i32,
}

#[repr(C)]
struct RegSetValueInfo {
    cb_size: usize,
    dw_key: u32,
    psz_config: *const u16,
    psz_value: *const u16,
    dw_type: u32,
    lp_data: *const u8,
    cb_data: u32,
    dw_flags: u32,
}

#[repr(C)]
struct RegQueryValueInfo {
    cb_size: usize,
    dw_key: u32,
    psz_config: *const u16,
    psz_value: *const u16,
    dw_type: u32,
    lp_data: *mut u8,
    lpcb_data: *mut u32,
    dw_flags: u32,
}

#[repr(C)]
struct MatchRegexInfoEx {
    cb_size: usize,
    n_flags: u64,
    psz_regex: *const u16,
    psz_text: *const u16,
    psz_replace: *const u16,
    psz_result: *mut u16,
    cch_result: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BackRef {
    begin: u32,
    end: u32,
}

#[repr(C)]
struct FindRegexInfoEx {
    cb_size: usize,
    n_flags: u64,
    psz_regex: *const u16,
    psz_text: *const u16,
    ppsz_start: *mut *const u16,
    ppsz_end: *mut *const u16,
    ppsz_next: *mut *const u16,
    psz_replace: *const u16,
    psz_result: *mut u16,
    cch_result: u32,
    psz_start_at: *const u16,
    n_back_ref_result: u32,
    n_back_ref_buf: u32,
    back_ref: [BackRef; MAX_BACK_REF],
}

#[repr(C)]
struct InfoExData {
    cb_size: u32,
    n_cmd: u32,
    h_doc: *mut c_void,
    l_param: isize,
}

struct State {
    cmd_id: u32,
    frame: usize,
    view: usize,
    log: Vec<Value>,
    bar: u32,
    client: usize,
    pretranslate: u64,
    toolbar: u32,
}

static STATE: Mutex<State> = Mutex::new(State {
    cmd_id: 0,
    frame: 0,
    view: 0,
    log: Vec::new(),
    bar: 0,
    client: 0,
    pretranslate: 0,
    toolbar: 0,
});

fn st<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g)
}

fn log(v: Value) {
    st(|s| s.log.push(v));
    flush_log();
}

fn flush_log() {
    if let Ok(path) = std::env::var("MYEDIT_TESTPLUGIN_LOG") {
        let text = st(|s| serde_json::to_string_pretty(&s.log).unwrap_or_default());
        let _ = std::fs::write(path, text);
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

fn frame() -> HWND {
    st(|s| s.frame) as HWND
}

fn send(msg: u32, wp: usize, lp: isize) -> isize {
    // SAFETY: message to the host's frame window.
    unsafe { SendMessageW(frame(), msg, wp, lp) }
}

fn makewparam(lo: u32, hi: u32) -> usize {
    ((lo & 0xFFFF) | ((hi & 0xFFFF) << 16)) as usize
}

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: buffer of the stated size.
    let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn own_module() -> isize {
    let mut m = std::ptr::null_mut();
    // SAFETY: address of a function of this DLL.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            own_module as *const u16,
            &mut m,
        );
    }
    m as isize
}

fn get_str(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn get_i(v: &Value, k: &str, d: i64) -> i64 {
    v.get(k).and_then(Value::as_i64).unwrap_or(d)
}

/// Pumps messages until `done` (cross-thread SendMessage needs it).
fn pump_until(done: impl Fn() -> bool) {
    while !done() {
        // SAFETY: standard message loop on this thread.
        unsafe {
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 20, QS_ALLINPUT | QS_SENDMESSAGE);
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    let _ = INFINITE;
}

fn run_step(step: &Value) -> Value {
    let op = get_str(step, "op");
    let mut out = json!({ "op": op });
    let set = |o: &mut Value, k: &str, v: Value| {
        o[k] = v;
    };
    match op.as_str() {
        "topology" => {
            let view = st(|s| s.view) as HWND;
            // SAFETY: plain window queries.
            unsafe {
                set(
                    &mut out,
                    "parent_is_frame",
                    json!(GetParent(view) == frame()),
                );
                set(
                    &mut out,
                    "root_owner_is_frame",
                    json!(GetAncestor(view, GA_ROOTOWNER) == frame()),
                );
                set(&mut out, "view_class", json!(class_name(view)));
                set(&mut out, "view_is_window", json!(IsWindow(view) != 0));
            }
        }
        "get_cmd_id" => set(&mut out, "ret", json!(send(EE_GET_CMD_ID, 0, own_module()))),
        "get_lines" => {
            let doc = get_i(step, "doc", 0) as u32;
            set(
                &mut out,
                "ret",
                json!(send(EE_GET_LINES, makewparam(0, doc), 0)),
            );
        }
        "get_line" => {
            let flags = get_i(step, "flags", 1) as u32;
            let mut gli = GetLineInfo {
                cch: 0,
                flags,
                y_line: get_i(step, "line", 0) as usize,
                byte_crlf: 0xEE,
                h_doc: get_i(step, "hdoc", 0) as *mut c_void,
            };
            let size = send(EE_GET_LINEW, &mut gli as *mut _ as usize, 0);
            let cap = get_i(step, "cch", size as i64).max(0) as usize;
            let mut buf = vec![0xFFFFu16; cap.max(1)];
            gli.cch = cap;
            send(
                EE_GET_LINEW,
                &mut gli as *mut _ as usize,
                buf.as_mut_ptr() as isize,
            );
            set(&mut out, "size", json!(size));
            set(&mut out, "text", json!(from_wide(&buf)));
            set(&mut out, "crlf", json!(gli.byte_crlf));
        }
        "get_pos" => {
            let msg = match get_str(step, "which").as_str() {
                "anchor" => EE_GET_ANCHOR_POS,
                "sel_start" => EE_GET_SEL_START,
                "sel_end" => EE_GET_SEL_END,
                _ => EE_GET_CARET_POS,
            };
            let mut p = PointPtr::default();
            send(
                msg,
                get_i(step, "logical", 2) as usize,
                &mut p as *mut _ as isize,
            );
            set(&mut out, "x", json!(p.x));
            set(&mut out, "y", json!(p.y));
        }
        "set_caret" => {
            let mut p = PointPtr {
                x: get_i(step, "x", 0) as isize,
                y: get_i(step, "y", 0) as isize,
            };
            let ext = u32::from(step.get("extend").and_then(Value::as_bool).unwrap_or(false));
            send(
                EE_SET_CARET_POS,
                makewparam(get_i(step, "logical", 2) as u32, ext),
                &mut p as *mut _ as isize,
            );
        }
        "sel_text" => {
            let size = send(EE_GET_SEL_TEXTW, 0, 0);
            let mut buf = vec![0u16; size.max(1) as usize];
            send(EE_GET_SEL_TEXTW, buf.len(), buf.as_mut_ptr() as isize);
            set(&mut out, "size", json!(size));
            set(&mut out, "text", json!(from_wide(&buf)));
        }
        "sel_type" => {
            let always = usize::from(step.get("always").and_then(Value::as_bool).unwrap_or(false));
            set(&mut out, "ret", json!(send(EE_GET_SEL_TYPE, always, 0)));
        }
        "insert" => {
            let w = wide(&get_str(step, "text"));
            send(
                EE_INSERT_STRINGW,
                get_i(step, "flags", 0) as usize,
                w.as_ptr() as isize,
            );
        }
        "info" => {
            let mut buf = vec![0u16; 260];
            let lp = if step.get("buf").and_then(Value::as_bool).unwrap_or(false) {
                buf.as_mut_ptr() as isize
            } else {
                get_i(step, "lparam", 0) as isize
            };
            let r = send(
                EE_INFO,
                makewparam(get_i(step, "cmd", 0) as u32, get_i(step, "doc", 0) as u32),
                lp,
            );
            set(&mut out, "ret", json!(r));
            set(&mut out, "text", json!(from_wide(&buf)));
        }
        "info_ex" => {
            let mut buf = vec![0u16; 260];
            let mut d = InfoExData {
                cb_size: std::mem::size_of::<InfoExData>() as u32,
                n_cmd: get_i(step, "cmd", 0) as u32,
                h_doc: get_i(step, "hdoc", 0) as *mut c_void,
                l_param: if step.get("buf").and_then(Value::as_bool).unwrap_or(false) {
                    buf.as_mut_ptr() as isize
                } else {
                    get_i(step, "lparam", 0) as isize
                },
            };
            set(
                &mut out,
                "ret",
                json!(send(EE_INFO_EX, &mut d as *mut _ as usize, 0)),
            );
            set(&mut out, "text", json!(from_wide(&buf)));
        }
        "match_regex" => {
            let re = wide(&get_str(step, "regex"));
            let text = wide(&get_str(step, "text"));
            let repl = step.get("replace").and_then(Value::as_str).map(wide);
            let mut result = vec![0u16; 256];
            let mut info = MatchRegexInfoEx {
                cb_size: std::mem::size_of::<MatchRegexInfoEx>(),
                n_flags: get_i(step, "flags", 0) as u64,
                psz_regex: re.as_ptr(),
                psz_text: text.as_ptr(),
                psz_replace: repl.as_ref().map_or(std::ptr::null(), |r| r.as_ptr()),
                psz_result: result.as_mut_ptr(),
                cch_result: result.len() as u32,
            };
            set(
                &mut out,
                "ret",
                json!(send(EE_MATCH_REGEX, 0, &mut info as *mut _ as isize)),
            );
            set(&mut out, "result", json!(from_wide(&result)));
        }
        "find_regex" => {
            let re = wide(&get_str(step, "regex"));
            let text = wide(&get_str(step, "text"));
            let (mut s, mut e, mut n) = (std::ptr::null(), std::ptr::null(), std::ptr::null());
            let mut info: Box<FindRegexInfoEx> = Box::new(FindRegexInfoEx {
                cb_size: std::mem::size_of::<FindRegexInfoEx>(),
                n_flags: get_i(step, "flags", 0) as u64,
                psz_regex: re.as_ptr(),
                psz_text: text.as_ptr(),
                ppsz_start: &mut s,
                ppsz_end: &mut e,
                ppsz_next: &mut n,
                psz_replace: std::ptr::null(),
                psz_result: std::ptr::null_mut(),
                cch_result: 0,
                // SAFETY: start offset within `text`.
                psz_start_at: unsafe { text.as_ptr().add(get_i(step, "start_at", 0) as usize) },
                n_back_ref_result: 0,
                n_back_ref_buf: MAX_BACK_REF as u32,
                back_ref: [BackRef::default(); MAX_BACK_REF],
            });
            let r = send(EE_FIND_REGEX, 0, &mut *info as *mut _ as isize);
            let base = text.as_ptr() as isize;
            let off = |p: *const u16| {
                if p.is_null() {
                    -1
                } else {
                    (p as isize - base) / 2
                }
            };
            set(&mut out, "ret", json!(r));
            set(&mut out, "start", json!(off(s)));
            set(&mut out, "end", json!(off(e)));
            set(&mut out, "next", json!(off(n)));
            let refs: Vec<Value> = info.back_ref[..info.n_back_ref_result as usize]
                .iter()
                .map(|b| json!([b.begin, b.end]))
                .collect();
            set(&mut out, "backrefs", json!(refs));
        }
        "findw" => {
            let w = wide(&get_str(step, "text"));
            set(
                &mut out,
                "ret",
                json!(send(
                    EE_FINDW,
                    get_i(step, "flags", 0) as usize,
                    w.as_ptr() as isize
                )),
            );
        }
        "replacew" => {
            let mut w: Vec<u16> = get_str(step, "find").encode_utf16().collect();
            w.push(0);
            w.extend(get_str(step, "replace").encode_utf16());
            w.push(0);
            set(
                &mut out,
                "ret",
                json!(send(
                    EE_REPLACEW,
                    get_i(step, "flags", 0) as usize,
                    w.as_ptr() as isize
                )),
            );
        }
        "bar_open" => {
            let cls = wide("STATIC");
            let text = wide(&get_str(step, "text"));
            // SAFETY: a plain static control as the bar's client window.
            let client = unsafe {
                CreateWindowExW(
                    0,
                    cls.as_ptr(),
                    text.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    0,
                    0,
                    100,
                    100,
                    frame(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            let title = wide(&get_str(step, "title"));
            let mut info = CustomBarInfo {
                cb_size: std::mem::size_of::<CustomBarInfo>(),
                hwnd_custom_bar: std::ptr::null_mut(),
                hwnd_client: client,
                psz_title: title.as_ptr(),
                i_pos: get_i(step, "pos", 2) as i32,
            };
            let id = send(EE_CUSTOM_BAR_OPEN, 0, &mut info as *mut _ as isize);
            st(|s| {
                s.bar = id as u32;
                s.client = client as usize;
            });
            set(&mut out, "ret", json!(id));
            set(
                &mut out,
                "container_set",
                json!(!info.hwnd_custom_bar.is_null()),
            );
            // SAFETY: window query.
            set(
                &mut out,
                "client_parent_is_container",
                json!(unsafe { GetParent(client) } == info.hwnd_custom_bar),
            );
        }
        "bar_close" => {
            let id = st(|s| s.bar);
            set(
                &mut out,
                "ret",
                json!(send(EE_CUSTOM_BAR_CLOSE, id as usize, 0)),
            );
            let client = st(|s| s.client) as HWND;
            // SAFETY: window query.
            set(
                &mut out,
                "client_alive",
                json!(unsafe { IsWindow(client) } != 0),
            );
        }
        "reg_set" => {
            let cfg = wide("TestPlugin");
            let name = wide(&get_str(step, "name"));
            let v = get_i(step, "dword", 0) as u32;
            let info = RegSetValueInfo {
                cb_size: std::mem::size_of::<RegSetValueInfo>(),
                dw_key: EEREG_EMEDITORPLUGIN,
                psz_config: cfg.as_ptr(),
                psz_value: name.as_ptr(),
                dw_type: REG_DWORD,
                lp_data: (&v as *const u32).cast(),
                cb_data: 4,
                dw_flags: 0,
            };
            set(
                &mut out,
                "ret",
                json!(send(EE_REG_SET_VALUE, 0, &info as *const _ as isize)),
            );
        }
        "reg_query" => {
            let cfg = wide("TestPlugin");
            let name = wide(&get_str(step, "name"));
            let mut v = [0u8; 8];
            let mut size = get_i(step, "cap", 4) as u32;
            let info = RegQueryValueInfo {
                cb_size: std::mem::size_of::<RegQueryValueInfo>(),
                dw_key: EEREG_EMEDITORPLUGIN,
                psz_config: cfg.as_ptr(),
                psz_value: name.as_ptr(),
                dw_type: REG_DWORD,
                lp_data: v.as_mut_ptr(),
                lpcb_data: &mut size,
                dw_flags: 0,
            };
            set(
                &mut out,
                "ret",
                json!(send(EE_REG_QUERY_VALUE, 0, &info as *const _ as isize)),
            );
            set(&mut out, "size", json!(size));
            set(
                &mut out,
                "value",
                json!(u32::from_le_bytes([v[0], v[1], v[2], v[3]])),
            );
        }
        "exec_command" => {
            set(
                &mut out,
                "ret",
                json!(send(EE_EXEC_COMMAND, get_i(step, "id", 0) as usize, 0)),
            );
        }
        "query_status" => {
            let mut checked = 0i32;
            let r = send(
                EE_QUERY_STATUS,
                get_i(step, "id", 0) as usize,
                &mut checked as *mut _ as isize,
            );
            set(&mut out, "ret", json!(r));
            set(&mut out, "checked", json!(checked));
        }
        "modified" => set(&mut out, "ret", json!(send(EE_GET_MODIFIED, 0, 0))),
        "char_width" => {
            set(
                &mut out,
                "ret",
                json!(send(
                    EE_IS_CHAR_HALF_OR_FULL,
                    get_i(step, "wparam", 0) as usize,
                    get_i(step, "lparam", 0) as isize
                )),
            );
        }
        "str_width" => {
            let w: Vec<u16> = get_str(step, "text").encode_utf16().collect();
            set(
                &mut out,
                "ret",
                json!(send(EE_IS_CHAR_HALF_OR_FULL, w.len(), w.as_ptr() as isize)),
            );
        }
        "load_file" => {
            let w = wide(&get_str(step, "path"));
            set(
                &mut out,
                "ret",
                json!(send(EE_LOAD_FILEW, 0, w.as_ptr() as isize)),
            );
        }
        "status" => {
            let w = wide(&get_str(step, "text"));
            send(EE_SET_STATUSW, 0, w.as_ptr() as isize);
        }
        "thread_get_lines" => {
            let f = st(|s| s.frame);
            let done = std::sync::Arc::new(Mutex::new(None::<isize>));
            let d2 = done.clone();
            std::thread::spawn(move || {
                // SAFETY: cross-thread SendMessage to the host frame.
                let r = unsafe { SendMessageW(f as HWND, EE_GET_LINES, 0, 0) };
                *d2.lock().unwrap() = Some(r);
            });
            pump_until(|| done.lock().unwrap().is_some());
            set(&mut out, "ret", json!(done.lock().unwrap().unwrap_or(-1)));
        }
        "send" => {
            set(
                &mut out,
                "ret",
                json!(send(
                    get_i(step, "msg", 0) as u32,
                    get_i(step, "wparam", 0) as usize,
                    get_i(step, "lparam", 0) as isize
                )),
            );
        }
        "window_from_point" => {
            let p = POINT {
                x: get_i(step, "x", 0) as i32,
                y: get_i(step, "y", 0) as i32,
            };
            // SAFETY: plain query (goes through the host's import shim).
            let h = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::WindowFromPoint(p) };
            set(&mut out, "is_view", json!(h as usize == st(|s| s.view)));
        }
        "compare" => {
            // EE_COMPARE: wParam = COMPARE_INFO { cbSize, flags, doc1, doc2, result }.
            #[repr(C)]
            struct CompareInfo {
                cb_size: u32,
                flags: u32,
                doc1: *const u16,
                doc2: *const u16,
                result: *const u16,
            }
            let (a, b, r) = (
                wide(&get_str(step, "left")),
                wide(&get_str(step, "right")),
                wide(&get_str(step, "report")),
            );
            let opt = |w: &Vec<u16>| {
                if w.len() > 1 {
                    w.as_ptr()
                } else {
                    std::ptr::null()
                }
            };
            let ci = CompareInfo {
                cb_size: std::mem::size_of::<CompareInfo>() as u32,
                flags: 0,
                doc1: opt(&a),
                doc2: opt(&b),
                result: opt(&r),
            };
            set(
                &mut out,
                "ret",
                json!(send(EE_FIRST + 0x76, &ci as *const CompareInfo as usize, 0)),
            );
        }
        "send_str" => {
            // lParam = NUL-terminated text.
            let wtext = wide(&get_str(step, "text"));
            set(
                &mut out,
                "ret",
                json!(send(
                    get_i(step, "msg", 0) as u32,
                    get_i(step, "wparam", 0) as usize,
                    wtext.as_ptr() as isize
                )),
            );
        }
        "send_buf" => {
            // wParam = buffer size (unless given), lParam = buffer.
            let cch = get_i(step, "cch", 1024) as usize;
            let mut buf = vec![0u16; cch.max(1)];
            let wp = step
                .get("wparam")
                .and_then(Value::as_i64)
                .map_or(cch, |v| v as usize);
            let r = send(get_i(step, "msg", 0) as u32, wp, buf.as_mut_ptr() as isize);
            set(&mut out, "ret", json!(r));
            // Multi-string buffers: NULs shown as '|'.
            let n = buf
                .windows(2)
                .position(|w| w == [0, 0])
                .unwrap_or(buf.len());
            let shown: String = String::from_utf16_lossy(&buf[..n]).replace('\0', "|");
            set(&mut out, "text", json!(shown));
        }
        "send_pt" => {
            // wParam = POINT_PTR in, lParam = POINT_PTR out.
            let pin = PointPtr {
                x: get_i(step, "x", 0) as isize,
                y: get_i(step, "y", 0) as isize,
            };
            let mut pout = PointPtr::default();
            send(
                get_i(step, "msg", 0) as u32,
                &pin as *const _ as usize,
                &mut pout as *mut _ as isize,
            );
            set(&mut out, "x", json!(pout.x));
            set(&mut out, "y", json!(pout.y));
        }
        "edit_temp" => {
            let text = wide(&get_str(step, "text"));
            let title = wide(&get_str(step, "title"));
            let mut ti = [0u8; 72];
            // cbSize, pszTempText, pszTitle at 0/8/16; caret x,y at 40/48.
            ti[0..8].copy_from_slice(&72usize.to_le_bytes());
            ti[8..16].copy_from_slice(&(text.as_ptr() as usize).to_le_bytes());
            ti[16..24].copy_from_slice(&(title.as_ptr() as usize).to_le_bytes());
            ti[40..48].copy_from_slice(&(i32::MIN as isize).to_le_bytes());
            ti[48..56].copy_from_slice(&(i32::MIN as isize).to_le_bytes());
            let flags = get_i(step, "flags", 0) as u32;
            ti[56..60].copy_from_slice(&(get_i(step, "id", 0) as u32).to_le_bytes());
            ti[64..68].copy_from_slice(&flags.to_le_bytes());
            if step.get("text").is_none() {
                ti[8..16].copy_from_slice(&0usize.to_le_bytes());
            }
            set(
                &mut out,
                "ret",
                json!(send(EE_FIRST + 96, 0, ti.as_ptr() as isize)),
            );
        }
        "output_process" => {
            let cmd = wide(&get_str(step, "cmd"));
            let mut pi = [0u8; 40];
            pi[0..8].copy_from_slice(&40usize.to_le_bytes());
            pi[16..24].copy_from_slice(&(cmd.as_ptr() as usize).to_le_bytes());
            pi[32..36].copy_from_slice(&(get_i(step, "flags", 0) as u32).to_le_bytes());
            pi[36..40].copy_from_slice(&(get_i(step, "cp", 0) as u32).to_le_bytes());
            set(
                &mut out,
                "ret",
                json!(send(EE_FIRST + 93, 0, pi.as_ptr() as isize)),
            );
        }
        "get_color" => {
            let mut ci = [0u32; 6];
            ci[0] = 24;
            ci[2] = get_i(step, "index", 0) as u32;
            let r = send(EE_FIRST + 103, 0, ci.as_mut_ptr() as isize);
            set(&mut out, "ret", json!(r));
            set(&mut out, "text_color", json!(ci[3]));
            set(&mut out, "back_color", json!(ci[4]));
        }
        "toolbar_open" => {
            let cls = wide("STATIC");
            // SAFETY: a static control as the toolbar's client window.
            let client = unsafe {
                CreateWindowExW(
                    0,
                    cls.as_ptr(),
                    std::ptr::null(),
                    WS_CHILD | WS_VISIBLE,
                    0,
                    0,
                    100,
                    24,
                    frame(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            let title = wide("Barra de herramientas");
            let mut tb = [0u8; 72];
            tb[0..8].copy_from_slice(&72usize.to_le_bytes());
            tb[16..24].copy_from_slice(&(client as usize).to_le_bytes());
            tb[24..32].copy_from_slice(&(title.as_ptr() as usize).to_le_bytes());
            tb[52..56].copy_from_slice(&24u32.to_le_bytes());
            let id = send(EE_FIRST + 81, 0, tb.as_mut_ptr() as isize);
            st(|s| s.toolbar = id as u32);
            set(&mut out, "ret", json!(id));
            set(&mut out, "rebar_set", json!(tb[8..16] != [0u8; 8]));
        }
        "toolbar_show" => {
            let id = st(|s| s.toolbar);
            let v = isize::from(step.get("visible").and_then(Value::as_bool).unwrap_or(true));
            set(&mut out, "ret", json!(send(EE_FIRST + 83, id as usize, v)));
        }
        "toolbar_close" => {
            let id = st(|s| s.toolbar);
            set(&mut out, "ret", json!(send(EE_FIRST + 82, id as usize, 0)));
        }
        "fuzz" => {
            // Every EE_* message and every EE_INFO sub-command with null,
            // small and zero-filled buffer arguments: the host must answer
            // (failure values) without crashing.
            let mut buf = vec![0u64; 64 * 1024];
            let p = buf.as_mut_ptr() as isize;
            let mut sent = 0u32;
            for msg in EE_FIRST..=EE_FIRST + 0xFF {
                for (wp, lp) in [(0usize, 0isize), (1, 0), (0, p), (2, p), (0x1_0000, p)] {
                    buf.iter_mut().for_each(|x| *x = 0);
                    send(msg, wp, lp);
                    sent += 1;
                }
            }
            for cmd in 256u32..=420 {
                for lp in [0isize, p] {
                    buf.iter_mut().for_each(|x| *x = 0);
                    send(EE_INFO, cmd as usize, lp);
                    sent += 1;
                }
            }
            set(&mut out, "sent", json!(sent));
        }
        "arm_fault" => {
            // The next OnCommand raises an access violation on entry.
            ARMED.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        _ => set(&mut out, "error", json!("op desconocida")),
    }
    out
}

fn run_script() {
    let Ok(path) = std::env::var("MYEDIT_TESTPLUGIN_SCRIPT") else {
        log(json!({ "command": "sin guion" }));
        return;
    };
    let steps: Vec<Value> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    log(json!({ "command": "start", "steps": steps.len() }));
    for s in &steps {
        let r = run_step(s);
        log(r);
    }
    log(json!({ "command": "end" }));
}

static ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Raises an access violation (SEH test). No locals with destructors are
/// live here or in the caller at this point, so nothing runs while the
/// exception unwinds to the host's barrier.
#[inline(never)]
extern "system-unwind" fn fault_now() {
    // SAFETY: deliberately invalid write (address 0x40) for the SEH test.
    unsafe { std::ptr::write_volatile(std::ptr::without_provenance_mut::<u32>(0x40), 1) };
}

/// DLL entry point. With `MYEDIT_TESTPLUGIN_FAULT_ON_LOAD=1` the process
/// attach raises an access violation: the host test of a plug-in that
/// crashes while loading (`system-unwind` for the same reason as
/// `OnCommand`).
#[no_mangle]
pub unsafe extern "system-unwind" fn DllMain(
    _module: *mut c_void,
    reason: u32,
    _reserved: *mut c_void,
) -> i32 {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason == DLL_PROCESS_ATTACH
        && std::env::var_os("MYEDIT_TESTPLUGIN_FAULT_ON_LOAD").is_some_and(|v| v == "1")
    {
        fault_now();
    }
    1
}

/// `extern "system-unwind"`: the access violation of the fault test must
/// reach the host's `__except` without an abort-on-unwind guard here.
#[no_mangle]
pub unsafe extern "system-unwind" fn OnCommand(view: HWND) {
    if ARMED.swap(false, std::sync::atomic::Ordering::SeqCst) {
        fault_now();
        return;
    }
    st(|s| {
        s.view = view as usize;
        // SAFETY: plain window query.
        s.frame = unsafe { GetParent(view) } as usize;
    });
    run_script();
}

#[no_mangle]
pub unsafe extern "system" fn QueryStatus(_view: HWND, checked: *mut i32) -> i32 {
    if !checked.is_null() {
        // SAFETY: host-provided BOOL*.
        unsafe { *checked = i32::from(st(|s| s.bar) != 0) };
    }
    1
}

#[no_mangle]
pub unsafe extern "system" fn OnEvents(view: HWND, event: u32, lparam: isize) {
    let mut entry = json!({ "event": event });
    if event == EVENT_CREATE || event == EVENT_CREATE_FRAME {
        entry["lparam"] = json!(lparam & 0xFFFF);
    }
    if event == EVENT_CREATE_FRAME {
        // SAFETY: the SDK framework's own checks on the view window.
        unsafe {
            let f = GetParent(view);
            st(|s| {
                s.view = view as usize;
                s.frame = f as usize;
                s.cmd_id = (lparam & 0xFFFF) as u32;
            });
            entry["topology_ok"] =
                json!(IsWindow(view) != 0 && !f.is_null() && GetAncestor(view, GA_ROOTOWNER) == f);
        }
    }
    if event == EVENT_CUSTOM_BAR_CLOSING || event == EVENT_CUSTOM_BAR_CLOSED {
        // SAFETY: CUSTOM_BAR_CLOSE_INFO* from the host.
        let (id, pos, flags) = unsafe {
            let p = lparam as *const u32;
            (*p, *p.add(1) as i32, *p.add(2))
        };
        entry["bar"] = json!([id, pos, flags]);
        if event == EVENT_CUSTOM_BAR_CLOSED {
            st(|s| s.bar = 0);
        }
    }
    // DOC_CLOSE (handle), CHAR (unit), UI_CHANGED (kind).
    if event == 0x0010_0000 || event == 0x4000 || event == 0x1000_0000 {
        entry["lparam"] = json!(lparam);
    }
    if event == 0x4000_0000 && lparam != 0 {
        // EVENT_TEMP_SAVING: TEMP_INFO { .., pszTempText @8, nID @56, nFlags @64 }.
        // SAFETY: TEMP_INFO* from the host.
        unsafe {
            let p = lparam as *const u8;
            let text = *(p.add(8) as *const *const u16);
            let id = *(p.add(56) as *const u32);
            let flags = *(p.add(64) as *const u32);
            let mut s = String::new();
            if !text.is_null() {
                let mut n = 0;
                while *text.add(n) != 0 {
                    n += 1;
                }
                s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            }
            entry["temp"] = json!([id, flags, s]);
        }
    }
    log(entry);
}

#[no_mangle]
pub unsafe extern "system" fn GetMenuTextID() -> u32 {
    0
}

#[no_mangle]
pub unsafe extern "system" fn GetStatusMessageID() -> u32 {
    0
}

#[no_mangle]
pub unsafe extern "system" fn GetBitmapID() -> u32 {
    0
}

fn copy_out(buf: *mut u16, cch: usize, s: &str) -> isize {
    let w: Vec<u16> = s.encode_utf16().collect();
    if !buf.is_null() && cch > 0 {
        let n = w.len().min(cch - 1);
        // SAFETY: host buffer of `cch` units.
        unsafe {
            std::ptr::copy_nonoverlapping(w.as_ptr(), buf, n);
            *buf.add(n) = 0;
        }
    }
    w.len() as isize + 1
}

#[no_mangle]
pub unsafe extern "system" fn PlugInProc(_hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    match msg {
        EP_GET_NAMEW => copy_out(lp as *mut u16, wp, "Plug-in de prueba"),
        EP_GET_MENU_TEXT => copy_out(lp as *mut u16, wp, "Prueba del ABI"),
        EP_GET_STATUS_MESSAGE => copy_out(lp as *mut u16, wp, "Prueba\nEjecuta el guion de prueba"),
        EP_GET_INFO => isize::from(wp == EPGI_USE_CUSTOM_BAR),
        EP_PRE_TRANSLATE_MSG => {
            st(|s| s.pretranslate += 1);
            0
        }
        EP_USER_MSG => st(|s| s.pretranslate) as isize,
        _ => 0,
    }
}
