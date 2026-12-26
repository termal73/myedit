//! The plug-in host: plug-in table, lifecycle, safe-point request queue,
//! event fan-out and the state the `EE_*` dispatcher works on.
//!
//! Re-entrancy rules:
//! * plug-in code only runs at safe points: our own posted message
//!   (`WM_APP_PLUGINS`) handled in the frame subclass, the message hook,
//!   plug-in window procedures, and messages plug-ins send us;
//! * no `RefCell` of the host is borrowed while plug-in code runs (fn
//!   pointers are copied out first);
//! * the editor is reached through [`EditorAccess::with`], which fails
//!   (message returns its failure value) when the app is inside its frame.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;

use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, IsWindow, KillTimer, PostMessageW, SetTimer, ShowWindow, SW_HIDE, WM_APP,
};

use super::seh::{self, SehResult};
use super::{hook, loader, wnd};
use crate::editor::{EditorAccess, EditorHost};
use crate::ffi::CUSTOM_BAR_CLOSE_INFO;
use crate::regstore::RegStore;
use crate::sdk::*;
use crate::types::*;

/// Our private safe-point message, posted to the frame.
pub const WM_APP_PLUGINS: u32 = WM_APP + 0x2E1;
/// Timer that retries the queue while the editor is busy.
pub const RETRY_TIMER: usize = 0x4D45_5047;

/// Entry points of a loaded plug-in (raw export addresses).
#[derive(Clone, Copy, Debug)]
pub struct Fns {
    pub on_command: *const c_void,
    pub query_status: *const c_void,
    pub on_events: *const c_void,
    pub get_menu_text_id: *const c_void,
    pub get_status_message_id: *const c_void,
    pub get_bitmap_id: *const c_void,
    pub plugin_proc: *const c_void,
}

/// One DLL found in the folder (loaded or not).
pub struct Entry {
    pub info: PluginInfo,
    pub module: isize,
    pub fns: Option<Fns>,
    /// EVENT_CREATE / CREATE_FRAME delivered.
    pub created: bool,
    /// `EP_USE_DROPPED_FILES` answered TRUE.
    pub uses_dropped: bool,
}

impl Entry {
    pub fn callable(&self) -> Option<Fns> {
        match self.info.state {
            PluginState::Active => self.fns,
            _ => None,
        }
    }
}

/// A docked custom bar.
pub struct Bar {
    pub info: BarInfo,
    pub container: HWND,
    pub client: HWND,
    pub rect: Option<PxRect>,
    pub applied: Option<PxRect>,
    /// `TOOLBAR_INFO` of a plug-in toolbar (events carry it).
    pub toolbar: Option<Box<crate::ffi::TOOLBAR_INFO>>,
}

/// Work deferred to the next safe point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Init,
    Command(usize),
    Properties(usize),
    Layout,
    CloseBar(u32),
    Flush,
}

pub struct Host {
    pub frame: HWND,
    pub view: HWND,
    pub editor: Rc<dyn EditorAccess>,
    pub entries: RefCell<Vec<Entry>>,
    pub requests: RefCell<VecDeque<Request>>,
    pub posted: Cell<bool>,
    pub events: Cell<u32>,
    pub closed_docs: RefCell<Vec<u64>>,
    pub last_state: RefCell<Option<EditorState>>,
    /// Document ids, most recently active first (`EI_ZORDER_TO_DOC`).
    pub mru: RefCell<Vec<u64>>,
    pub bars: RefCell<Vec<Bar>>,
    /// Bars a plug-in asked to bring to the front (`EI_BRING_CUSTOM_BAR_TOP`).
    pub top_requests: RefCell<Vec<u32>>,
    pub next_bar: Cell<u32>,
    pub store: RefCell<RegStore>,
    pub import_registry: bool,
    pub root: Option<PathBuf>,
    pub lcid: Cell<u32>,
    pub loc_dll: Cell<isize>,
    pub res_dll: Cell<isize>,
    pub notices: RefCell<Vec<Notice>>,
    /// Unimplemented messages: (plug-in or "?", message) -> count.
    pub coverage: RefCell<BTreeMap<(String, String), u64>>,
    /// Plug-ins whose code is running (innermost last).
    pub current: RefCell<Vec<usize>>,
    pub status: RefCell<String>,
    pub closing: Cell<bool>,
    pub initialized: Cell<bool>,
    pub editor_focused: Cell<bool>,
    pub editor_rect: Cell<PxRect>,
    pub view_rect_applied: Cell<PxRect>,
    pub depth: Cell<u32>,
    pub busy_hits: Cell<u64>,
    /// Phases 3-5 state (configurations, temporary documents, output...).
    pub ext: super::ext::ExtState,
    /// Closures to run at the next safe point (`defer`).
    pub deferred: RefCell<Vec<Box<dyn FnOnce()>>>,
}

thread_local! {
    static HOST: RefCell<Option<Rc<Host>>> = const { RefCell::new(None) };
}

/// The host of this (UI) thread, if installed.
pub fn host() -> Option<Rc<Host>> {
    HOST.with(|h| h.borrow().clone())
}

pub fn set_host(h: Option<Rc<Host>>) {
    HOST.with(|slot| *slot.borrow_mut() = h);
}

impl Host {
    pub fn new(frame: HWND, view: HWND, editor: Rc<dyn EditorAccess>, opts: &HostOptions) -> Host {
        let store = RegStore::open(opts.data_dir.join("settings.json"));
        Host {
            frame,
            view,
            editor,
            entries: RefCell::new(Vec::new()),
            requests: RefCell::new(VecDeque::new()),
            posted: Cell::new(false),
            events: Cell::new(0),
            closed_docs: RefCell::new(Vec::new()),
            last_state: RefCell::new(None),
            mru: RefCell::new(Vec::new()),
            bars: RefCell::new(Vec::new()),
            top_requests: RefCell::new(Vec::new()),
            next_bar: Cell::new(1),
            store: RefCell::new(store),
            import_registry: opts.config.import_emeditor_settings,
            root: opts.emeditor_root.clone(),
            lcid: Cell::new(opts.lcid),
            loc_dll: Cell::new(0),
            res_dll: Cell::new(0),
            notices: RefCell::new(Vec::new()),
            coverage: RefCell::new(BTreeMap::new()),
            current: RefCell::new(Vec::new()),
            status: RefCell::new(String::new()),
            closing: Cell::new(false),
            initialized: Cell::new(false),
            editor_focused: Cell::new(false),
            editor_rect: Cell::new(PxRect::default()),
            view_rect_applied: Cell::new(PxRect::default()),
            depth: Cell::new(0),
            busy_hits: Cell::new(0),
            ext: Default::default(),
            deferred: RefCell::new(Vec::new()),
        }
    }

    // ------------------------------------------------------------------
    // Calls into plug-ins
    // ------------------------------------------------------------------

    /// Runs `f` with the entry points of plug-in `idx` (if active) and
    /// handles a fault. No host borrow is held while `f` runs.
    pub fn call<R>(&self, idx: usize, f: impl FnOnce(&Fns) -> SehResult<R>) -> Option<R> {
        if self.closing.get() && !self.initialized.get() {
            return None;
        }
        let fns = self.entries.borrow().get(idx).and_then(Entry::callable)?;
        self.current.borrow_mut().push(idx);
        self.depth.set(self.depth.get() + 1);
        let r = f(&fns);
        self.depth.set(self.depth.get() - 1);
        self.current.borrow_mut().pop();
        match r {
            Ok(v) => Some(v),
            Err(code) => {
                self.fault(idx, code);
                None
            }
        }
    }

    pub fn on_events(&self, idx: usize, ev: u32, lp: isize) {
        let view = if ev == EVENT_CLOSE {
            std::ptr::null_mut()
        } else {
            self.view
        };
        self.call(idx, |f| {
            // SAFETY: export of a loaded plug-in; lParam valid for `ev`.
            unsafe { seh::on_events(f.on_events, view, ev, lp) }
        });
    }

    pub fn plugin_proc(&self, idx: usize, msg: u32, wp: usize, lp: isize) -> isize {
        self.plugin_proc_on(idx, self.view, msg, wp, lp)
    }

    pub fn plugin_proc_on(&self, idx: usize, hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
        self.call(idx, |f| {
            // SAFETY: export of a loaded plug-in; arguments per `msg`.
            unsafe { seh::plugin_proc(f.plugin_proc, hwnd, msg, wp, lp) }
        })
        .unwrap_or(0)
    }

    pub fn query_status(&self, idx: usize) -> Option<(bool, bool)> {
        self.call(idx, |f| {
            if f.query_status.is_null() {
                return Ok((true, false));
            }
            // SAFETY: export of a loaded plug-in.
            unsafe { seh::query_status(f.query_status, self.view) }
        })
    }

    pub fn on_command(&self, idx: usize) {
        self.call(idx, |f| {
            // SAFETY: export of a loaded plug-in.
            unsafe { seh::on_command(f.on_command, self.view) }
        });
    }

    /// Turns plug-in `idx` off after an exception.
    pub fn fault(&self, idx: usize, code: u32) {
        let name = {
            let mut entries = self.entries.borrow_mut();
            let Some(e) = entries.get_mut(idx) else {
                return;
            };
            if matches!(e.info.state, PluginState::Faulted(_)) {
                return;
            }
            e.info.state = PluginState::Faulted(format!("Excepción 0x{code:08X}"));
            e.info.name.clone()
        };
        eprintln!("myedit-plugins: «{name}» ha fallado con la excepción 0x{code:08X}");
        // Its bars stay alive (its threads may still use them) but hidden.
        let hidden: Vec<HWND> = {
            let mut bars = self.bars.borrow_mut();
            let mut out = Vec::new();
            bars.retain(|b| {
                if b.info.plugin == idx {
                    out.push(b.container);
                    false
                } else {
                    true
                }
            });
            out
        };
        for c in hidden {
            // SAFETY: our own container window.
            unsafe { ShowWindow(c, SW_HIDE) };
        }
        self.notices
            .borrow_mut()
            .push(Notice::Fault { plugin: name, code });
        self.editor.request_repaint();
    }

    /// The plug-in whose code is currently running, if known.
    pub fn current_plugin(&self) -> Option<usize> {
        self.current.borrow().last().copied()
    }

    pub fn plugin_name(&self, idx: Option<usize>) -> String {
        idx.and_then(|i| self.entries.borrow().get(i).map(|e| e.info.file.clone()))
            .unwrap_or_else(|| "?".into())
    }

    pub fn index_of_cmd(&self, cmd: u32) -> Option<usize> {
        self.entries
            .borrow()
            .iter()
            .position(|e| e.info.cmd_id == cmd && e.fns.is_some())
    }

    pub fn index_of_module(&self, module: isize) -> Option<usize> {
        self.entries
            .borrow()
            .iter()
            .position(|e| e.module == module && module != 0)
    }

    pub fn active_indices(&self) -> Vec<usize> {
        self.entries
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, e)| e.callable().is_some())
            .map(|(i, _)| i)
            .collect()
    }

    /// Records an unimplemented message once per (plug-in, message).
    pub fn unimplemented(&self, what: String) {
        let who = self.plugin_name(self.current_plugin());
        let mut cov = self.coverage.borrow_mut();
        let n = cov.entry((who.clone(), what.clone())).or_insert(0);
        if *n == 0 {
            eprintln!("myedit-plugins: {who}: {what} no implementado");
        }
        *n += 1;
    }

    /// Runs `f` against the editor; `None` when it is busy.
    pub fn with_editor<R>(&self, f: impl FnOnce(&mut dyn EditorHost) -> R) -> Option<R> {
        let mut f = Some(f);
        let mut out = None;
        let r = self.editor.with(&mut |e| {
            if let Some(f) = f.take() {
                out = Some(f(e));
            }
        });
        if r.is_none() {
            self.busy_hits.set(self.busy_hits.get() + 1);
        }
        out
    }

    // ------------------------------------------------------------------
    // Safe-point queue
    // ------------------------------------------------------------------

    pub fn post(&self, r: Request) {
        {
            let mut q = self.requests.borrow_mut();
            if (r == Request::Flush || r == Request::Layout) && q.contains(&r) {
                drop(q);
                return self.wake();
            }
            q.push_back(r);
        }
        self.wake();
    }

    fn wake(&self) {
        if !self.posted.replace(true) {
            // SAFETY: plain Win32 call on our frame.
            unsafe { PostMessageW(self.frame, WM_APP_PLUGINS, 0, 0) };
        }
    }

    /// Handles queued requests (frame subclass, `WM_APP_PLUGINS` / timer).
    pub fn run_queue(&self) {
        self.posted.set(false);
        if !self.editor.available() {
            // Inside the egui frame (a modal loop pumping messages): retry.
            // SAFETY: timer on our own frame window.
            unsafe { SetTimer(self.frame, RETRY_TIMER, 30, None) };
            return;
        }
        // SAFETY: as above.
        unsafe { KillTimer(self.frame, RETRY_TIMER) };
        let mut guard = 0;
        loop {
            let r = self.requests.borrow_mut().pop_front();
            let Some(r) = r else { break };
            match r {
                Request::Init => self.init_plugins(),
                Request::Command(i) => {
                    self.on_command(i);
                    self.events.set(self.events.get() | EVENT_IDLE);
                }
                Request::Properties(i) => {
                    self.plugin_proc_on(i, self.frame, EP_SET_PROPERTIES, 0, 0);
                }
                Request::Layout => wnd::apply_layout(self),
                Request::CloseBar(id) => {
                    wnd::close_bar(self, id, 0);
                }
                Request::Flush => {}
            }
            guard += 1;
            if guard > 64 {
                self.wake();
                break;
            }
        }
        self.flush_events();
        super::ext::after_queue(self);
        let jobs: Vec<Box<dyn FnOnce()>> = std::mem::take(&mut *self.deferred.borrow_mut());
        for j in jobs {
            j();
        }
        self.refresh_status();
        self.editor.request_repaint();
    }

    // ------------------------------------------------------------------
    // Lifecycle
    // ------------------------------------------------------------------

    /// `EVENT_CREATE` + `EVENT_CREATE_FRAME` and metadata of every loaded
    /// plug-in (first safe point after the window exists).
    pub fn init_plugins(&self) {
        if self.initialized.replace(true) {
            return;
        }
        let n = self.entries.borrow().len();
        for i in 0..n {
            let cmd = self.entries.borrow()[i].info.cmd_id;
            if self.entries.borrow()[i].callable().is_none() {
                continue;
            }
            self.on_events(i, EVENT_CREATE, cmd as isize);
            self.on_events(i, EVENT_CREATE_FRAME, cmd as isize);
            if let Some(e) = self.entries.borrow_mut().get_mut(i) {
                e.created = true;
            }
            loader::read_metadata(self, i);
        }
        self.refresh_status();
    }

    /// Closes bars and sends `EVENT_CLOSE_FRAME` / `EVENT_CLOSE`, then
    /// unloads (faulted plug-ins stay mapped: their threads may still run).
    pub fn shutdown(&self) {
        if self.closing.replace(true) {
            return;
        }
        // Plug-in worker threads may be blocked sending us a message while
        // their owner, about to be closed, waits for them without pumping:
        // answer what is pending (with failure values: we are closing)
        // before closing anything.
        drain_sent_messages(std::time::Duration::from_millis(400));
        // Safety net: a plug-in waiting forever in its own message loop
        // while closing must not keep the editor alive (unsaved documents
        // were already handled by the normal close flow).
        static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(5));
            if !DONE.load(std::sync::atomic::Ordering::SeqCst) {
                eprintln!("myedit-plugins: un plug-in no termina de cerrarse; se fuerza la salida");
                std::process::exit(0);
            }
        });
        let _done = scopeguard(|| DONE.store(true, std::sync::atomic::Ordering::SeqCst));
        // In opening order (oldest first). Newest first made WordCount
        // hang in its EVENT_CUSTOM_BAR_CLOSING handler (after saving its
        // settings) whenever another bar had been closed before its own,
        // until the watchdog below ended the process (0.5.0 e2e with
        // WordCount + Search; tools/e2e_plugins.ps1 checks the trace).
        let ids: Vec<u32> = self.bars.borrow().iter().map(|b| b.info.id).collect();
        for id in ids {
            if std::env::var_os("MYEDIT_PLUGINS_TRACE").is_some() {
                let owner = self
                    .bars
                    .borrow()
                    .iter()
                    .find(|b| b.info.id == id)
                    .map(|b| b.info.plugin);
                eprintln!(
                    "[plug-ins] cierre: barra {id} de {}",
                    self.plugin_name(owner)
                );
            }
            wnd::close_bar(self, id, CLOSED_FRAME_WINDOW);
        }
        let trace = std::env::var_os("MYEDIT_PLUGINS_TRACE").is_some();
        let n = self.entries.borrow().len();
        for i in (0..n).rev() {
            if self.entries.borrow()[i].created {
                if trace {
                    eprintln!("[plug-ins] cierre: {}", self.plugin_name(Some(i)));
                }
                self.on_events(i, EVENT_CLOSE_FRAME, 0);
                self.on_events(i, EVENT_CLOSE, 0);
            }
        }
        if trace {
            eprintln!("[plug-ins] cierre: eventos entregados");
        }
        hook::uninstall();
        // Released first: a plug-in's DllMain may call back into the host.
        let mut modules = Vec::new();
        for e in self.entries.borrow_mut().iter_mut() {
            if e.module != 0 && matches!(e.info.state, PluginState::Active) {
                modules.push(e.module);
            }
            e.module = 0;
            e.fns = None;
        }
        for m in modules {
            // SAFETY: module loaded by us; no more calls into it.
            unsafe { FreeLibrary(m as _) };
        }
        for dll in [self.loc_dll.replace(0), self.res_dll.replace(0)] {
            if dll != 0 {
                // SAFETY: data-file modules loaded by us.
                unsafe { FreeLibrary(dll as _) };
            }
        }
        // SAFETY: our own windows.
        unsafe {
            if IsWindow(self.view) != 0 {
                DestroyWindow(self.view);
            }
        }
        self.initialized.set(false);
    }

    // ------------------------------------------------------------------
    // Events
    // ------------------------------------------------------------------

    /// Diffs the editor state of the last frame into pending events.
    pub fn notify(&self, s: EditorState) {
        self.editor_focused
            .set(s.editor_focused && s.window_focused);
        if self.ext.dark.replace(s.dark) != s.dark && self.last_state.borrow().is_some() {
            self.events.set(self.events.get() | EVENT_UI_CHANGED);
            self.post(Request::Flush);
        }
        if !s.typed.is_empty() {
            self.ext.typed.borrow_mut().extend_from_slice(&s.typed);
            self.post(Request::Flush);
        }
        let mut ev = 0u32;
        {
            let mut last = self.last_state.borrow_mut();
            if let Some(p) = last.as_ref() {
                if p.active != s.active {
                    ev |= EVENT_DOC_SEL_CHANGED | EVENT_SEL_CHANGED | EVENT_CARET_MOVED;
                } else {
                    if p.version != s.version {
                        ev |= EVENT_CHANGE;
                    }
                    if (p.anchor, p.caret) != (s.anchor, s.caret) {
                        ev |= EVENT_SEL_CHANGED;
                    }
                    if p.caret != s.caret {
                        ev |= EVENT_CARET_MOVED;
                    }
                    if p.scroll != s.scroll {
                        ev |= EVENT_SCROLL;
                    }
                }
                if p.dirty != s.dirty && p.active == s.active {
                    ev |= EVENT_MODIFIED;
                }
                let closed: Vec<u64> = p
                    .docs
                    .iter()
                    .filter(|d| !s.docs.contains(d))
                    .copied()
                    .collect();
                if !closed.is_empty() {
                    self.closed_docs.borrow_mut().extend(closed);
                }
                if s.loaded.iter().any(|d| !p.loaded.contains(d)) {
                    ev |= EVENT_FILE_OPENED;
                }
                let kept: Vec<u64> = p
                    .docs
                    .iter()
                    .filter(|d| s.docs.contains(d))
                    .copied()
                    .collect();
                let still: Vec<u64> = s
                    .docs
                    .iter()
                    .filter(|d| p.docs.contains(d))
                    .copied()
                    .collect();
                if kept != still {
                    ev |= EVENT_TAB_MOVED;
                }
                if p.editor_focused != s.editor_focused || p.window_focused != s.window_focused {
                    let now = s.editor_focused && s.window_focused;
                    let before = p.editor_focused && p.window_focused;
                    if now && !before {
                        ev |= EVENT_SET_FOCUS;
                    } else if before && !now {
                        ev |= EVENT_KILL_FOCUS;
                    }
                }
            } else {
                ev |= EVENT_DOC_SEL_CHANGED | EVENT_SEL_CHANGED;
            }
            {
                let mut mru = self.mru.borrow_mut();
                mru.retain(|d| s.docs.contains(d) && *d != s.active);
                mru.insert(0, s.active);
                for d in &s.docs {
                    if !mru.contains(d) {
                        mru.push(*d);
                    }
                }
            }
            *last = Some(s);
        }
        if ev != 0 || !self.closed_docs.borrow().is_empty() {
            self.events.set(self.events.get() | ev | EVENT_IDLE);
            self.post(Request::Flush);
        }
    }

    /// Delivers pending events, one `OnEvents` per bit per plug-in.
    pub fn flush_events(&self) {
        if !self.initialized.get() || self.closing.get() {
            return;
        }
        let closed: Vec<u64> = std::mem::take(&mut *self.closed_docs.borrow_mut());
        let bits = self.events.replace(0);
        const ORDER: [u32; 12] = [
            EVENT_FILE_OPENED,
            EVENT_DOC_SEL_CHANGED,
            EVENT_TAB_MOVED,
            EVENT_MODIFIED,
            EVENT_CHANGE,
            EVENT_SEL_CHANGED,
            EVENT_CARET_MOVED,
            EVENT_SCROLL,
            EVENT_KILL_FOCUS,
            EVENT_SET_FOCUS,
            EVENT_UI_CHANGED,
            EVENT_IDLE,
        ];
        if !closed.is_empty() {
            super::ext::docs_closed(self, &closed);
        }
        super::ext::flush_chars(self);
        let dropped = bits & EVENT_DROPPED != 0;
        for i in self.active_indices() {
            for d in &closed {
                self.on_events(i, EVENT_DOC_CLOSE, *d as isize);
            }
            if dropped && self.entries.borrow().get(i).is_some_and(|e| e.uses_dropped) {
                self.on_events(i, EVENT_DROPPED, 0);
            }
            for b in ORDER {
                if bits & b != 0 {
                    self.on_events(i, b, 0);
                }
            }
        }
    }

    /// Refreshes the cached `QueryStatus` of every plug-in.
    pub fn refresh_status(&self) {
        if !self.initialized.get() {
            return;
        }
        for i in self.active_indices() {
            if let Some((en, ch)) = self.query_status(i) {
                if let Some(e) = self.entries.borrow_mut().get_mut(i) {
                    e.info.enabled = en;
                    e.info.checked = ch;
                }
            }
        }
    }

    /// Fires a custom-bar close event to its plug-in.
    pub fn bar_event(&self, plugin: usize, ev: u32, info: &CUSTOM_BAR_CLOSE_INFO) {
        self.on_events(plugin, ev, info as *const _ as isize);
    }

    pub fn set_editor_rect(&self, r: PxRect) {
        if self.editor_rect.replace(r) != r {
            self.post(Request::Layout);
        }
    }
}

/// Processes messages other threads sent to this thread, for up to `max`.
pub fn drain_sent_messages(max: std::time::Duration) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MsgWaitForMultipleObjects, PeekMessageW, MSG, PM_NOREMOVE, PM_QS_SENDMESSAGE,
        QS_SENDMESSAGE,
    };
    let until = std::time::Instant::now() + max;
    while std::time::Instant::now() < until {
        // SAFETY: waits and peeks on this thread's own queue.
        unsafe {
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 20, QS_SENDMESSAGE);
            let mut msg: MSG = std::mem::zeroed();
            PeekMessageW(
                &mut msg,
                std::ptr::null_mut(),
                0,
                0,
                PM_NOREMOVE | PM_QS_SENDMESSAGE,
            );
        }
    }
}

/// Runs `f` when dropped.
fn scopeguard(f: impl FnOnce()) -> impl Drop {
    struct G<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for G<F> {
        fn drop(&mut self) {
            if let Some(f) = self.0.take() {
                f();
            }
        }
    }
    G(Some(f))
}
