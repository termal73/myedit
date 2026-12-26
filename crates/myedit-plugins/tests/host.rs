//! Headless tests of the plug-in host (Windows only, no EmEditor needed):
//! a hidden Win32 frame window, a fake editor backed by real
//! `myedit_core::Document`s, and our own test plug-in DLL
//! (`crates/myedit-testplugin`) driven by JSON scripts.

#![cfg(windows)]

mod common;

use std::cell::RefCell;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;

use common::{create_frame, pump, Access, Fake};
use myedit_plugins::*;
use serde_json::{json, Value};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Tests share the test DLL (one copy per process) and env vars.
static SERIAL: Mutex<()> = Mutex::new(());

// ----------------------------------------------------------------------
// Harness
// ----------------------------------------------------------------------

/// Builds `myedit-testplugin` (in its own target dir, so it never waits on
/// the lock of the running `cargo test`) and returns the DLL path.
fn test_plugin_dll() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let profile_dir = exe.parent().unwrap().parent().unwrap().to_path_buf(); // target/<profile>
    let target = profile_dir.parent().unwrap().join("testplugin");
    let release = profile_dir.file_name().is_some_and(|n| n == "release");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = std::process::Command::new(cargo);
    cmd.args(["build", "-q", "-p", "myedit-testplugin"])
        .env("CARGO_TARGET_DIR", &target)
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    if release {
        cmd.arg("--release");
    }
    let st = cmd.status().expect("cargo build myedit-testplugin");
    assert!(st.success(), "no se pudo compilar el plug-in de prueba");
    let dll = target
        .join(if release { "release" } else { "debug" })
        .join("myedit_testplugin.dll");
    assert!(dll.is_file(), "{}", dll.display());
    dll
}

struct Session {
    frame: HWND,
    fake: Rc<RefCell<Fake>>,
    dir: PathBuf,
    log: PathBuf,
}

impl Session {
    fn start(name: &str) -> Session {
        let dll = test_plugin_dll();
        let dir = std::env::temp_dir().join(format!("myedit-host-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log.json");
        std::env::set_var("MYEDIT_TESTPLUGIN_LOG", &log);
        let frame = create_frame();
        let fake = Rc::new(RefCell::new(Fake::new()));
        let mut config = PluginConfig::default();
        config.set_enabled("myedit_testplugin.dll", true);
        config.import_emeditor_settings = false;
        install(
            frame as isize,
            Rc::new(Access(fake.clone())),
            HostOptions {
                config,
                folder: None,
                emeditor_root: None,
                data_dir: dir.clone(),
                lcid: 3082,
                extra: vec![dll],
            },
        )
        .unwrap();
        pump(100);
        Session {
            frame,
            fake,
            dir,
            log,
        }
    }

    /// Runs the plug-in's command with `steps` and returns the step
    /// results (and every log entry).
    fn run(&self, steps: Value) -> (Vec<Value>, Vec<Value>) {
        let script = self.dir.join("script.json");
        std::fs::write(&script, steps.to_string()).unwrap();
        std::env::set_var("MYEDIT_TESTPLUGIN_SCRIPT", &script);
        run_command(0);
        pump(150);
        let all = self.entries();
        let start = all
            .iter()
            .rposition(|e| e["command"] == "start")
            .expect("the command ran");
        let steps: Vec<Value> = all[start + 1..]
            .iter()
            .filter(|e| e.get("op").is_some())
            .cloned()
            .collect();
        (steps, all)
    }

    fn entries(&self) -> Vec<Value> {
        std::fs::read(&self.log)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn events(&self) -> Vec<u64> {
        self.entries()
            .iter()
            .filter_map(|e| e.get("event").and_then(Value::as_u64))
            .collect()
    }

    /// Shuts the host down; returns the final plug-in log.
    fn finish(self) -> Vec<Value> {
        shutdown();
        // SAFETY: our own window.
        unsafe { DestroyWindow(self.frame) };
        pump(20);
        let all = self.entries();
        let _ = std::fs::remove_dir_all(&self.dir);
        all
    }
}

const EVENT_SEL_CHANGED: u64 = 0x10;
const EVENT_CARET_MOVED: u64 = 0x20;
const EVENT_MODIFIED: u64 = 0x40;
const EVENT_CHANGE: u64 = 0x200;
const EVENT_CREATE: u64 = 0x400;
const EVENT_CLOSE: u64 = 0x800;
const EVENT_CREATE_FRAME: u64 = 0x10000;
const EVENT_CLOSE_FRAME: u64 = 0x20000;
const EVENT_DOC_SEL_CHANGED: u64 = 0x40000;
const EVENT_DOC_CLOSE: u64 = 0x100000;
const EVENT_IDLE: u64 = 0x200000;
const EVENT_CUSTOM_BAR_CLOSED: u64 = 0x400000;
const EVENT_CUSTOM_BAR_CLOSING: u64 = 0x800000;

fn step(steps: &[Value], i: usize) -> &Value {
    &steps[i]
}

// ----------------------------------------------------------------------
// Tests
// ----------------------------------------------------------------------

#[test]
fn lifecycle_metadata_and_messages() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let s = Session::start("main");

    // Lifecycle: EVENT_CREATE then EVENT_CREATE_FRAME with the command id,
    // and the framework's window checks hold.
    let entries = s.entries();
    assert_eq!(entries[0]["event"], EVENT_CREATE);
    assert_eq!(entries[0]["lparam"], 5632);
    assert_eq!(entries[1]["event"], EVENT_CREATE_FRAME);
    assert_eq!(entries[1]["topology_ok"], true);
    assert!(is_ready());
    let p = &plugins()[0];
    assert_eq!(p.state, PluginState::Active);
    assert_eq!(p.menu_text, "Prueba del ABI");
    assert_eq!(p.name, "Plug-in de prueba");
    assert_eq!(p.tooltip, "Ejecuta el guion de prueba");
    assert_eq!(p.cmd_id, 5632);
    assert!(p.enabled && !p.checked);

    // Selection: caret on line 1 after "ñ😀" (UTF-16 column 3).
    {
        let mut f = s.fake.borrow_mut();
        f.docs[0].anchor = 4;
        f.docs[0].caret = 10;
    }
    let (r, _) = s.run(json!([
        {"op": "topology"},
        {"op": "get_cmd_id"},
        {"op": "get_lines"},
        {"op": "get_lines", "doc": 2},
        {"op": "get_line", "line": 0, "flags": 1 | 2 | 4},
        {"op": "get_line", "line": 1},
        {"op": "get_line", "line": 1, "cch": 3},
        {"op": "get_pos", "which": "caret"},
        {"op": "get_pos", "which": "sel_start"},
        {"op": "get_pos", "which": "sel_end"},
        {"op": "sel_text"},
        {"op": "sel_type", "always": true},
        {"op": "char_width", "wparam": 0x65E5, "lparam": 0},
        {"op": "str_width", "text": "a日b"},
        {"op": "match_regex", "regex": "w(or)ld", "text": "hello world", "replace": "[\\1]"},
        {"op": "find_regex", "regex": "(\\d+)-(\\d+)", "text": "x😀 12-345 z"},
        {"op": "info", "cmd": 301},
        {"op": "info", "cmd": 302, "lparam": 1},
        {"op": "info", "cmd": 306},
        {"op": "info", "cmd": 356},
        {"op": "info", "cmd": 377},
        {"op": "info", "cmd": 311, "buf": true, "doc": 2},
        {"op": "info_ex", "cmd": 311, "hdoc": 9, "buf": true},
        {"op": "query_status", "id": 4407},
        {"op": "query_status", "id": 5632},
        {"op": "exec_command", "id": 4409},
        {"op": "exec_command", "id": 1},
        {"op": "reg_set", "name": "Count", "dword": 42},
        {"op": "reg_query", "name": "Count"},
        {"op": "reg_query", "name": "Count", "cap": 1},
        {"op": "reg_query", "name": "Missing"},
        {"op": "thread_get_lines"},
        {"op": "status", "text": "listo"},
        {"op": "modified"},
    ]));
    let get = |i: usize, k: &str| step(&r, i)[k].clone();
    assert_eq!(get(0, "parent_is_frame"), true);
    assert_eq!(get(0, "root_owner_is_frame"), true);
    assert_eq!(get(0, "view_class"), "EmEditorView");
    assert_eq!(get(1, "ret"), 5632);
    assert_eq!(get(2, "ret"), 3);
    assert_eq!(get(3, "ret"), 3, "doc 2 ends with a newline: 3 lines");
    assert_eq!(get(4, "text"), "ab\r\n");
    assert_eq!(get(4, "crlf"), 0);
    assert_eq!(get(5, "size"), 5, "ñ😀x = 4 units + NUL");
    assert_eq!(get(5, "text"), "ñ😀x");
    assert_eq!(
        get(6, "text"),
        "ñ\u{FFFD}",
        "truncated in the middle of the pair"
    );
    assert_eq!((get(7, "x"), get(7, "y")), (json!(3), json!(1)));
    assert_eq!((get(8, "x"), get(8, "y")), (json!(0), json!(1)));
    assert_eq!(get(9, "x"), 3);
    assert_eq!(get(10, "text"), "ñ😀");
    assert_eq!(get(10, "size"), 4);
    assert_eq!(get(11, "ret"), 1 | 0x20);
    assert_eq!(get(12, "ret"), 2);
    assert_eq!(get(13, "ret"), 4);
    assert_eq!(get(14, "ret"), 1);
    assert_eq!(get(14, "result"), "[or]");
    assert_eq!(get(15, "ret"), 1);
    assert_eq!(
        (get(15, "start"), get(15, "end"), get(15, "next")),
        (json!(4), json!(10), json!(10))
    );
    assert_eq!(get(15, "backrefs"), json!([[4, 10], [4, 6], [7, 10]]));
    assert_eq!(get(16, "ret"), 2);
    assert_eq!(get(17, "ret"), 9);
    assert_eq!(get(18, "ret"), 0);
    assert!(get(19, "ret").as_i64().unwrap() >= 96);
    assert_eq!(get(20, "ret"), 0, "EI_IS_VERY_DARK: light theme");
    assert_eq!(get(21, "text"), "Sin título 9");
    assert_eq!(get(22, "text"), "Sin título 9");
    assert_eq!((get(23, "ret"), get(23, "checked")), (json!(1), json!(1)));
    assert_eq!(get(24, "ret"), 1);
    assert_eq!(get(25, "ret"), 1);
    assert_eq!(get(26, "ret"), 0, "unknown command id");
    assert_eq!(get(27, "ret"), 0);
    assert_eq!(
        (get(28, "ret"), get(28, "value"), get(28, "size")),
        (json!(0), json!(42), json!(4))
    );
    assert_eq!(
        (get(29, "ret"), get(29, "size")),
        (json!(234), json!(4)),
        "ERROR_MORE_DATA"
    );
    assert_eq!(get(30, "ret"), 2, "ERROR_FILE_NOT_FOUND");
    assert_eq!(
        get(31, "ret"),
        3,
        "cross-thread SendMessage while the plug-in pumps"
    );
    assert_eq!(get(33, "ret"), 0);
    {
        let f = s.fake.borrow();
        assert_eq!(f.commands, vec![HostCommand::FocusEditor]);
        assert_eq!(f.status, vec!["listo".to_owned()]);
    }
    assert!(coverage().iter().any(|(_, m, _)| m == "EE_EXEC_COMMAND(1)"));
    // The settings store persisted the value.
    let store = std::fs::read_to_string(s.dir.join("settings.json")).unwrap();
    assert!(
        store.contains("testplugin") && store.contains("2a000000"),
        "{store}"
    );

    // Editing and caret moves through the API.
    let (r, _) = s.run(json!([
        {"op": "set_caret", "x": 1, "y": 0},
        {"op": "set_caret", "x": 2, "y": 1, "extend": true},
        {"op": "sel_text"},
        {"op": "insert", "text": "Z"},
        {"op": "get_line", "line": 0},
        {"op": "get_pos", "which": "caret"},
        {"op": "modified"},
        {"op": "findw", "text": "LAST", "flags": 1},
        {"op": "sel_text"},
        {"op": "findw", "text": "x", "flags": 0x80000},
        {"op": "replacew", "find": "a", "replace": "AA", "flags": 0x10},
        {"op": "get_line", "line": 0},
    ]));
    assert_eq!(step(&r, 2)["text"], "b\r\nñ");
    assert_eq!(step(&r, 4)["text"], "aZ😀x");
    assert_eq!(
        (step(&r, 5)["x"].clone(), step(&r, 5)["y"].clone()),
        (json!(2), json!(0))
    );
    assert_eq!(step(&r, 6)["ret"], 1);
    assert_eq!(step(&r, 7)["ret"], 1, "case-insensitive forward search");
    assert_eq!(step(&r, 8)["text"], "last");
    assert_eq!(step(&r, 9)["ret"], 1, "FLAG_FIND_COUNT");
    assert_eq!(
        step(&r, 10)["ret"],
        2,
        "replace all: one 'a' in line 0, one in 'last'"
    );
    assert_eq!(step(&r, 11)["text"], "AAZ😀x");

    // Events derived from the editor state (coalesced, then IDLE).
    let before = s.events().len();
    notify(s.fake.borrow().state());
    pump(30);
    {
        let mut f = s.fake.borrow_mut();
        f.docs[0].caret = 0;
        f.docs[0].anchor = 0;
    }
    notify(s.fake.borrow().state());
    pump(50);
    let ev = s.events()[before..].to_vec();
    assert!(
        ev.contains(&EVENT_SEL_CHANGED) && ev.contains(&EVENT_CARET_MOVED),
        "{ev:?}"
    );
    assert_eq!(*ev.last().unwrap(), EVENT_IDLE);
    let before = s.events().len();
    {
        let mut f = s.fake.borrow_mut();
        f.docs[0].doc.insert(0, "x").unwrap();
    }
    notify(s.fake.borrow().state());
    pump(50);
    let ev = s.events()[before..].to_vec();
    assert!(ev.contains(&EVENT_CHANGE), "{ev:?}");
    let before = s.events().len();
    {
        let mut f = s.fake.borrow_mut();
        f.active = 1;
    }
    notify(s.fake.borrow().state());
    pump(50);
    let ev = s.events()[before..].to_vec();
    assert!(ev.contains(&EVENT_DOC_SEL_CHANGED), "{ev:?}");
    let before = s.entries().len();
    {
        let mut f = s.fake.borrow_mut();
        f.docs.remove(0);
        f.active = 0;
    }
    notify(s.fake.borrow().state());
    pump(50);
    let closes: Vec<Value> = s.entries()[before..]
        .iter()
        .filter(|e| e["event"] == EVENT_DOC_CLOSE)
        .cloned()
        .collect();
    assert_eq!(closes.len(), 1);
    assert_eq!(closes[0]["lparam"], 7);
    let _ = EVENT_MODIFIED;

    // Custom bars: open docks the client into a container; the app's
    // layout rect positions it; close fires CLOSING then CLOSED.
    let (r, _) = s.run(json!([
        {"op": "bar_open", "title": "Barra", "pos": 2, "text": "hola"},
        {"op": "query_status", "id": 5632},
    ]));
    let id = step(&r, 0)["ret"].as_u64().unwrap() as u32;
    assert!(id > 0);
    assert_eq!(step(&r, 0)["container_set"], true);
    assert_eq!(step(&r, 0)["client_parent_is_container"], true);
    assert_eq!(step(&r, 1)["checked"], 1);
    let open_bars = bars();
    assert_eq!(open_bars.len(), 1);
    assert_eq!(open_bars[0].title, "Barra");
    assert_eq!(open_bars[0].pos, BarPos::Right);
    set_bar_rect(
        id,
        Some(PxRect {
            left: 500,
            top: 40,
            right: 780,
            bottom: 500,
        }),
    );
    pump(30);
    let (_, container, client) = bar_windows()[0];
    // SAFETY: querying our own windows.
    unsafe {
        let mut rc = std::mem::zeroed();
        GetClientRect(container as HWND, &mut rc);
        assert_eq!((rc.right, rc.bottom), (280, 460));
        GetClientRect(client as HWND, &mut rc);
        assert_eq!(
            (rc.right, rc.bottom),
            (280, 460),
            "client fills the container"
        );
    }
    assert!(plugins()[0].checked);
    let before = s.entries().len();
    close_bar(id);
    pump(50);
    let ev: Vec<Value> = s.entries()[before..]
        .iter()
        .filter(|e| e.get("bar").is_some())
        .cloned()
        .collect();
    assert_eq!(ev[0]["event"], EVENT_CUSTOM_BAR_CLOSING);
    assert_eq!(ev[0]["bar"], json!([id, 2, 0]));
    assert_eq!(ev[1]["event"], EVENT_CUSTOM_BAR_CLOSED);
    assert!(bars().is_empty());
    // SAFETY: window query.
    assert_eq!(unsafe { IsWindow(client as HWND) }, 0);
    assert!(!plugins()[0].checked);

    // Shutdown: CLOSE_FRAME then CLOSE.
    let all = s.finish();
    let tail: Vec<u64> = all.iter().filter_map(|e| e["event"].as_u64()).collect();
    assert_eq!(&tail[tail.len() - 2..], &[EVENT_CLOSE_FRAME, EVENT_CLOSE]);
}

#[test]
fn faulting_plugin_is_disabled_and_host_survives() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let s = Session::start("fault");
    let (r, _) = s.run(json!([{"op": "arm_fault"}]));
    assert_eq!(r.len(), 1);
    // The next OnCommand raises an access violation inside the plug-in.
    run_command(0);
    pump(100);
    let p = &plugins()[0];
    assert!(matches!(p.state, PluginState::Faulted(_)), "{:?}", p.state);
    let notices = take_notices();
    assert!(
        notices.iter().any(|n| matches!(
            n,
            Notice::Fault {
                code: 0xC000_0005,
                ..
            }
        )),
        "{notices:?}"
    );
    assert!(notices[0].text().contains("reinicia My Edit"));
    assert!(
        faults_seen()
            .iter()
            .any(|(p, c)| p == "myedit_testplugin.dll" && *c == 0xC000_0005),
        "the vectored handler names the plug-in: {:?}",
        faults_seen()
    );
    // It is never called again (no events, no commands) and the host keeps
    // working.
    let before = s.events().len();
    notify(s.fake.borrow().state());
    {
        s.fake.borrow_mut().docs[0].caret = 2;
    }
    notify(s.fake.borrow().state());
    run_command(0);
    pump(80);
    assert_eq!(s.events().len(), before);
    s.finish();
}

/// A plug-in whose DllMain crashes is caught by the SEH barrier around
/// LoadLibraryExW: it is reported as not loaded and the process survives.
#[test]
fn plugin_crashing_in_dllmain_does_not_kill_the_app() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dll = test_plugin_dll();
    let dir = std::env::temp_dir().join(format!("myedit-host-dllmain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Another file name: a separate module, so its DllMain runs now.
    let copy = dir.join("crash_on_load.dll");
    std::fs::copy(&dll, &copy).unwrap();
    let w: Vec<u16> = copy
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    std::env::set_var("MYEDIT_TESTPLUGIN_FAULT_ON_LOAD", "1");
    // SAFETY: NUL-terminated path; the load runs inside the barrier.
    let r = unsafe { seh::load_library(&w, 0) };
    std::env::remove_var("MYEDIT_TESTPLUGIN_FAULT_ON_LOAD");
    match r {
        // The barrier caught the access violation...
        Err(code) => assert_eq!(code, 0xC000_0005),
        // ...or the loader itself turned it into a failed load.
        Ok((m, err)) => assert_eq!((m, err), (0, 1114), "ERROR_DLL_INIT_FAILED"),
    }
    // The process (and the loader) still work.
    let copy2 = dir.join("loads_fine.dll");
    std::fs::copy(&dll, &copy2).unwrap();
    let w2: Vec<u16> = copy2
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: as above.
    let (m, _) = unsafe { seh::load_library(&w2, 0) }.unwrap();
    assert_ne!(m, 0);
}

#[test]
fn busy_editor_returns_failure_values() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let s = Session::start("busy");
    // While the app holds the editor (inside its frame), queued work waits
    // and plug-in calls that need the editor would fail instead of
    // panicking.
    // The test DLL's log may hold entries of earlier tests (a faulted
    // plug-in stays loaded by design): count from here.
    let starts = |s: &Session| {
        s.entries()
            .iter()
            .filter(|e| e["command"] == "start")
            .count()
    };
    let before = starts(&s);
    let guard = s.fake.borrow_mut();
    let script = s.dir.join("script.json");
    std::fs::write(&script, r#"[{"op":"get_lines"}]"#).unwrap();
    std::env::set_var("MYEDIT_TESTPLUGIN_SCRIPT", &script);
    run_command(0);
    pump(80);
    assert_eq!(starts(&s), before, "commands wait for a safe point");
    drop(guard);
    pump(150);
    let e = s.entries();
    assert_eq!(starts(&s), before + 1);
    let got = e
        .iter()
        .rev()
        .find(|e| e["op"] == "get_lines")
        .expect("ran later");
    assert_eq!(got["ret"], 3);
    s.finish();
}

#[test]
fn phases_3_to_5_messages() {
    use myedit_plugins::sdk::*;
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let s = Session::start("ext");
    let copy = s.dir.join("copia.txt");
    let cmd = r#"cmd /c echo eco-123"#;
    let (r, _) = s.run(json!([
        {"op": "send_buf", "msg": EE_GET_CONFIGW, "wparam": 0, "cch": 260},
        {"op": "send_str", "msg": EE_SET_CONFIGW, "text": "Markdown"},
        {"op": "send_buf", "msg": EE_GET_CONFIGW, "wparam": 0, "cch": 260},
        {"op": "send_buf", "msg": EE_ENUM_CONFIG, "cch": 1024},
        {"op": "send_str", "msg": EE_SAVE_FILEW, "wparam": 0, "text": copy.to_string_lossy()},
        {"op": "send_str", "msg": EE_OUTPUT_STRING, "wparam": FLAG_OPEN_OUTPUT, "text": "hola\r\n"},
        {"op": "send_buf", "msg": EE_GET_OUTPUT_STRING, "cch": 256},
        {"op": "output_process", "cmd": cmd, "flags": FLAG_WAIT_FINISHED},
        {"op": "get_color", "index": 0},
        {"op": "send", "msg": EE_COMPARE},
        {"op": "send", "msg": EE_RUN_MACRO},
        {"op": "send_pt", "msg": EE_VIEW_TO_DEV, "x": 1, "y": 1},
        {"op": "send_pt", "msg": EE_DEV_TO_VIEW, "x": 62, "y": 46},
        {"op": "info", "cmd": EI_COMBINE_HISTORY, "lparam": 1},
        {"op": "insert", "text": "A"},
        {"op": "insert", "text": "B"},
        {"op": "info", "cmd": EI_COMBINE_HISTORY, "lparam": 0},
        {"op": "toolbar_open"},
        {"op": "toolbar_show", "visible": false},
        {"op": "toolbar_close"},
        {"op": "edit_temp", "text": "contenido temp", "title": "Temporal"},
        {"op": "compare", "left": "", "right": copy.to_string_lossy(), "report": "informe.html"},
    ]));
    let get = |i: usize, k: &str| step(&r, i)[k].clone();
    assert_eq!(get(0, "text"), "Text");
    assert_eq!(get(1, "ret"), 1);
    assert_eq!(get(2, "text"), "Markdown");
    assert!(get(3, "text").as_str().unwrap().contains("Markdown|"));
    assert_eq!(get(4, "ret"), 1, "save a copy");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "ab\r\nñ😀x\nlast");
    assert!(
        s.fake.borrow().docs[0].doc.path().is_none(),
        "the document keeps its name"
    );
    assert_eq!(get(6, "text"), "hola\r\n");
    assert_eq!(get(7, "ret"), 1);
    assert!(output_text().contains("eco-123"), "{}", output_text());
    assert!(output_open());
    assert_eq!(
        (get(8, "ret"), get(8, "back_color")),
        (json!(1), json!(0xFFFFFF))
    );
    assert_eq!(
        get(9, "ret"),
        0x8000_4005u32 as i32,
        "EE_COMPARE without COMPARE_INFO: E_FAIL"
    );
    assert_eq!(get(21, "ret"), 0, "EE_COMPARE: S_OK");
    assert_eq!(
        s.fake.borrow().compared,
        vec![(None, copy.clone(), Some(PathBuf::from("informe.html")))],
        "EE_COMPARE reaches the editor's compare"
    );
    assert_eq!(
        get(10, "ret"),
        0x8000_4005u32 as i32,
        "EE_RUN_MACRO: E_FAIL"
    );
    // Fake view: text at x=50 (+4 pad), 8 px cells, lines of 16 px from y=30.
    assert_eq!((get(11, "x"), get(11, "y")), (json!(62), json!(46)));
    assert_eq!((get(12, "x"), get(12, "y")), (json!(1), json!(1)));
    let tb = get(17, "ret").as_u64().unwrap();
    assert!(tb > 0 && get(17, "rebar_set") == true);
    assert_eq!((get(18, "ret"), get(19, "ret")), (json!(1), json!(1)));
    let temp_id = get(20, "ret").as_u64().unwrap();
    assert!(temp_id > 0);
    {
        let mut f = s.fake.borrow_mut();
        // Undo group: both inserts are one step.
        let d = &mut f.docs[0].doc;
        assert!(d.text(0..d.byte_len()).starts_with("AB"));
        d.undo();
        assert_eq!(d.text(0..d.byte_len()), "ab\r\nñ😀x\nlast");
        assert_eq!(f.docs.last().unwrap().title.as_deref(), Some("Temporal"));
    }
    let events: Vec<Value> = s.entries();
    let ev = |code: u64| events.iter().filter(|e| e["event"] == code).count();
    assert_eq!(ev(0x0200_0000), 1, "EVENT_TOOLBAR_SHOW");
    assert_eq!(ev(0x0100_0000), 1, "EVENT_TOOLBAR_CLOSED");

    // Saving the temporary document goes to its plug-in.
    let temp_doc = s.fake.borrow().docs.last().unwrap().id;
    assert!(intercept_save(temp_doc));
    pump(80);
    let saved = s
        .entries()
        .into_iter()
        .find(|e| e.get("temp").is_some())
        .expect("EVENT_TEMP_SAVING");
    assert_eq!(saved["temp"], json!([temp_id, 2, "contenido temp"]));

    // EVENT_CHAR for typed characters; dark theme.
    let before = s.entries().len();
    let mut st = s.fake.borrow().state();
    st.typed = "é".encode_utf16().collect();
    st.dark = true;
    notify(st);
    pump(80);
    let chars: Vec<Value> = s.entries()[before..]
        .iter()
        .filter(|e| e["event"] == 0x4000)
        .cloned()
        .collect();
    assert_eq!(chars.len(), 1);
    assert_eq!(chars[0]["lparam"], 0xE9);
    let (r, _) = s.run(json!([{"op": "info", "cmd": EI_IS_VERY_DARK}]));
    assert_eq!(step(&r, 0)["ret"], 1);

    // Multiple selections: one insert per selection.
    {
        let mut f = s.fake.borrow_mut();
        f.active = 0;
        f.docs[0].anchor = 0;
        f.docs[0].caret = 0;
        f.docs[0].extra = vec![(4, 4)];
    }
    let (r, _) = s.run(json!([
        {"op": "insert", "text": "Z"},
        {"op": "send", "msg": EE_GET_SEL_TYPE, "wparam": 1},
    ]));
    {
        let f = s.fake.borrow();
        let d = &f.docs[0].doc;
        assert_eq!(d.text(0..d.byte_len()), "Zab\r\nZñ😀x\nlast");
    }
    assert_eq!(
        step(&r, 1)["ret"].as_u64().unwrap() & 0x80,
        0x80,
        "SEL_TYPE_MULTI"
    );
    s.finish();
}

#[test]
fn dispatcher_survives_fuzzing() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let s = Session::start("fuzz");
    let (r, _) = s.run(json!([{"op": "fuzz"}, {"op": "get_lines"}]));
    assert!(step(&r, 0)["sent"].as_u64().unwrap() > 1000);
    assert!(
        step(&r, 1)["ret"].as_u64().unwrap() >= 1,
        "the host still answers"
    );
    assert_eq!(plugins()[0].state, PluginState::Active);
    s.finish();
}
