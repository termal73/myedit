//! Shared pieces of the host tests: a fake editor backed by real
//! `myedit_core::Document`s, a hidden frame window and a message pump.

#![allow(dead_code)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use myedit_core::Document;
use myedit_plugins::*;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ----------------------------------------------------------------------
// Fake editor
// ----------------------------------------------------------------------

pub struct FakeDoc {
    pub id: u64,
    pub doc: Document,
    pub anchor: u64,
    pub caret: u64,
    /// Extra selections (multi-selection tests), `(anchor, caret)`.
    pub extra: Vec<(u64, u64)>,
    pub title: Option<String>,
}

pub struct Fake {
    pub docs: Vec<FakeDoc>,
    pub active: usize,
    pub status: Vec<String>,
    pub commands: Vec<HostCommand>,
    pub opened: Vec<PathBuf>,
    /// `EE_COMPARE` calls: (left, right, report).
    pub compared: Vec<(Option<PathBuf>, PathBuf, Option<PathBuf>)>,
}

impl Fake {
    pub fn new() -> Fake {
        Fake {
            docs: vec![
                FakeDoc {
                    id: 7,
                    doc: Document::from_text("ab\r\nñ😀x\nlast"),
                    anchor: 0,
                    caret: 0,
                    extra: Vec::new(),
                    title: None,
                },
                FakeDoc {
                    id: 9,
                    doc: Document::from_text("hello world\nhello again\n"),
                    anchor: 0,
                    caret: 0,
                    extra: Vec::new(),
                    title: None,
                },
            ],
            active: 0,
            status: Vec::new(),
            commands: Vec::new(),
            opened: Vec::new(),
            compared: Vec::new(),
        }
    }

    fn find(&self, id: DocId) -> Option<&FakeDoc> {
        self.docs.iter().find(|d| d.id == id)
    }

    pub fn state(&self) -> EditorState {
        let d = &self.docs[self.active];
        EditorState {
            docs: self.docs.iter().map(|d| d.id).collect(),
            active: d.id,
            version: d.doc.version(),
            dirty: d.doc.is_dirty(),
            anchor: d.anchor,
            caret: d.caret,
            scroll: (0, 0),
            window_focused: true,
            editor_focused: true,
            loaded: Vec::new(),
            typed: Vec::new(),
            dark: false,
        }
    }
}

impl EditorHost for Fake {
    fn doc_ids(&self) -> Vec<DocId> {
        self.docs.iter().map(|d| d.id).collect()
    }
    fn active_doc(&self) -> DocId {
        self.docs[self.active].id
    }
    fn activate_doc(&mut self, id: DocId) -> bool {
        match self.docs.iter().position(|d| d.id == id) {
            Some(i) => {
                self.active = i;
                true
            }
            None => false,
        }
    }
    fn document(&self, id: DocId) -> Option<&Document> {
        self.find(id).map(|d| &d.doc)
    }
    fn document_mut(&mut self, id: DocId) -> Option<&mut Document> {
        self.docs
            .iter_mut()
            .find(|d| d.id == id)
            .map(|d| &mut d.doc)
    }
    fn selection(&self, id: DocId) -> Option<(u64, u64)> {
        self.find(id).map(|d| (d.anchor, d.caret))
    }
    fn set_selection(&mut self, id: DocId, anchor: u64, caret: u64) -> bool {
        match self.docs.iter_mut().find(|d| d.id == id) {
            Some(d) => {
                d.anchor = anchor;
                d.caret = caret;
                true
            }
            None => false,
        }
    }
    fn title(&self, id: DocId) -> String {
        self.find(id)
            .and_then(|d| d.title.clone())
            .unwrap_or_else(|| format!("Sin título {id}"))
    }
    fn read_only(&self, _id: DocId) -> bool {
        false
    }
    fn open_file(&mut self, path: &Path) -> Option<DocId> {
        self.opened.push(path.to_path_buf());
        let doc = Document::open(path).ok()?;
        let id = 100 + self.docs.len() as u64;
        self.docs.push(FakeDoc {
            id,
            doc,
            anchor: 0,
            caret: 0,
            extra: Vec::new(),
            title: None,
        });
        self.active = self.docs.len() - 1;
        Some(id)
    }
    fn close_doc(&mut self, id: DocId) -> bool {
        // Like the app, which opens a new untitled tab: never zero tabs.
        if self.docs.len() == 1 {
            return false;
        }
        let before = self.docs.len();
        self.docs.retain(|d| d.id != id);
        self.active = self.active.min(self.docs.len() - 1);
        before != self.docs.len()
    }
    fn save_doc(&mut self, _id: DocId) -> bool {
        false
    }
    fn exec(&mut self, cmd: HostCommand) -> bool {
        self.commands.push(cmd);
        true
    }
    fn command_status(&self, cmd: HostCommand) -> (bool, bool) {
        (cmd != HostCommand::Redo, cmd == HostCommand::CombineWindows)
    }
    fn set_status(&mut self, text: &str, _kind: StatusKind) {
        self.status.push(text.to_owned());
    }
    fn open_url(&mut self, _url: &str) {}

    fn selections(&self, id: DocId) -> Option<(Vec<(u64, u64)>, usize)> {
        let d = self.find(id)?;
        let mut v = vec![(d.anchor, d.caret)];
        v.extend(d.extra.iter().copied());
        v.sort_by_key(|&(a, c)| a.min(c));
        let p = v
            .iter()
            .position(|&s| s == (d.anchor, d.caret))
            .unwrap_or(0);
        Some((v, p))
    }

    fn set_selections(&mut self, id: DocId, list: &[(u64, u64)], primary: usize) -> bool {
        let Some(d) = self.docs.iter_mut().find(|d| d.id == id) else {
            return false;
        };
        let Some(&(a, c)) = list.get(primary) else {
            return false;
        };
        d.anchor = a;
        d.caret = c;
        d.extra = list
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != primary)
            .map(|(_, s)| *s)
            .collect();
        true
    }

    fn compare_files(&mut self, left: Option<&Path>, right: &Path, report: Option<&Path>) -> bool {
        self.compared.push((
            left.map(Path::to_path_buf),
            right.to_path_buf(),
            report.map(Path::to_path_buf),
        ));
        right.exists()
    }

    fn new_temp_doc(&mut self, title: &str, text: &str) -> Option<DocId> {
        let id = 200 + self.docs.len() as u64;
        self.docs.push(FakeDoc {
            id,
            doc: Document::from_text(text),
            anchor: 0,
            caret: 0,
            extra: Vec::new(),
            title: Some(title.to_owned()),
        });
        self.active = self.docs.len() - 1;
        Some(id)
    }

    fn set_title_override(&mut self, id: DocId, title: Option<String>) -> bool {
        match self.docs.iter_mut().find(|d| d.id == id) {
            Some(d) => {
                d.title = title;
                true
            }
            None => false,
        }
    }

    fn view_metrics(&self) -> Option<ViewMetrics> {
        Some(ViewMetrics {
            text_left: 50.0,
            text_top: 30.0,
            text_width: 400.0,
            text_height: 320.0,
            view_left: 10.0,
            line_height: 16.0,
            char_width: 8.0,
            top_line: 0,
            top_offset: 0.0,
            scroll_x: 0.0,
            pad: 4.0,
            tab_width: 4,
            wrap: false,
        })
    }
}

pub struct Access(pub Rc<RefCell<Fake>>);

impl EditorAccess for Access {
    fn with(&self, f: &mut dyn FnMut(&mut dyn EditorHost)) -> Option<()> {
        let mut g = self.0.try_borrow_mut().ok()?;
        f(&mut *g);
        Some(())
    }
    fn available(&self) -> bool {
        self.0.try_borrow_mut().is_ok()
    }
    fn request_repaint(&self) {}
}

unsafe extern "system" fn frame_wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: default processing.
    unsafe { DefWindowProcW(h, m, w, l) }
}

pub fn create_frame() -> HWND {
    let cls: Vec<u16> = "MyEditTestFrame\0".encode_utf16().collect();
    // SAFETY: registering and creating a hidden top-level window.
    unsafe {
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(frame_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: GetModuleHandleW(std::ptr::null()),
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: cls.as_ptr(),
        };
        RegisterClassW(&wc);
        let h = CreateWindowExW(
            0,
            cls.as_ptr(),
            cls.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            800,
            600,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        assert!(!h.is_null());
        h
    }
}

pub fn pump(ms: u64) {
    let until = Instant::now() + Duration::from_millis(ms);
    loop {
        // SAFETY: standard message loop of this thread.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if Instant::now() >= until {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
