//! Test-only automation of EmEditor-compatible plug-ins (cargo features
//! `e2e` + `emeditor-plugins`, Windows). Runs the plug-ins' commands from
//! inside the app (no OS input), then reads what their windows show
//! through Win32 on our own process's windows — at a safe point, outside
//! the egui frame, so plug-ins can call back — and checks it against the
//! open documents.
//!
//! * `MYEDIT_E2E_PLUGINS`: comma-separated plug-ins to run, in order (DLL
//!   stems: `WordCount`, `Search`, `OpenDocuments`, `Explorer`, ...).
//! * `MYEDIT_E2E_DIR`: output folder: `plugins_e2e_log.txt` (PASS / FAIL /
//!   INFO lines), egui screenshots and `bar_<name>.bmp` (the native bar,
//!   rendered with `PrintWindow`).
//! * `MYEDIT_E2E_SEARCH`: text typed into the Search bar (default `dos`).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use eframe::egui::{Context, ViewportCommand};
use myedit_core::LoadState;
use myedit_plugins as plugins;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows_sys::Win32::Storage::Xps::{PrintWindow, PW_CLIENTONLY};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClientRect, PostMessageW, SendMessageW, SetWindowTextW, BM_CLICK, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP,
};

use super::e2e::save_bmp;
use super::MyEditApp;

/// What a deferred inspection found.
type Inspection = Rc<RefCell<Option<Vec<String>>>>;

#[derive(Default)]
pub(super) struct PluginsE2e {
    queue: Vec<String>,
    dir: PathBuf,
    search: String,
    started: Option<Instant>,
    phase: u32,
    at: Option<Instant>,
    current: Option<(String, usize)>,
    inspect: Option<Inspection>,
    log: String,
    failures: u32,
    done: bool,
}

thread_local! {
    static STATE: RefCell<Option<PluginsE2e>> = const { RefCell::new(None) };
}

fn from_env() -> Option<PluginsE2e> {
    let list = std::env::var("MYEDIT_E2E_PLUGINS").ok()?;
    Some(PluginsE2e {
        queue: list
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .rev()
            .collect(),
        dir: PathBuf::from(std::env::var("MYEDIT_E2E_DIR").ok()?),
        search: std::env::var("MYEDIT_E2E_SEARCH").unwrap_or_else(|_| "dos".into()),
        ..Default::default()
    })
}

/// A native window of ours rendered to a BMP (in-app, never the screen).
fn print_window(hwnd: isize, path: PathBuf) -> bool {
    let h = hwnd as HWND;
    // SAFETY: GDI calls on our own window, buffers sized from its rect.
    unsafe {
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(h, &mut rc);
        let (w, hh) = (rc.right, rc.bottom);
        if w <= 0 || hh <= 0 {
            return false;
        }
        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, hh);
        let old = SelectObject(dc, bmp);
        let ok = PrintWindow(h, dc, PW_CLIENTONLY | 2) != 0;
        SelectObject(dc, old);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -hh,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut px = vec![0u8; (w * hh * 4) as usize];
        GetDIBits(
            dc,
            bmp,
            0,
            hh as u32,
            px.as_mut_ptr().cast(),
            &mut info,
            DIB_RGB_COLORS,
        );
        DeleteObject(bmp);
        DeleteDC(dc);
        ReleaseDC(std::ptr::null_mut(), screen);
        let pixels = px
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| eframe::egui::Color32::from_rgb(p[2], p[1], p[0]))
            .collect();
        let img = std::sync::Arc::new(eframe::egui::ColorImage::new(
            [w as usize, hh as usize],
            pixels,
        ));
        save_bmp(path, &img);
        ok
    }
}

fn row_value(lines: &[String], label: &str, col: usize) -> Option<String> {
    lines.iter().find_map(|l| {
        let cells: Vec<&str> = l
            .trim()
            .trim_start_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        (cells.first().is_some_and(|c| c.eq_ignore_ascii_case(label)))
            .then(|| cells.get(col).map(|s| s.to_string()))
            .flatten()
    })
}

fn rows(lines: &[String]) -> Vec<&String> {
    lines
        .iter()
        .filter(|l| l.trim_start().starts_with('|'))
        .collect()
}

/// Posts a double click on row `i` of one of our list views (messages to
/// our own window, handled at a safe point; no system input injection).
fn lv_double_click(list: isize, i: usize) {
    const LVM_GETITEMRECT: u32 = 0x1000 + 14;
    const MK_LBUTTON: usize = 1;
    let mut rc = RECT {
        left: 0, // LVIR_BOUNDS
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: in-process query with a local RECT; posted mouse messages
    // to our own list view.
    unsafe {
        if SendMessageW(list as HWND, LVM_GETITEMRECT, i, &mut rc as *mut _ as isize) == 0 {
            return;
        }
        let x = (rc.left + 8).clamp(0, 0x7FFF) as isize;
        let y = ((rc.top + rc.bottom) / 2).clamp(0, 0x7FFF) as isize;
        let lp = x | (y << 16);
        let h = list as HWND;
        PostMessageW(h, WM_LBUTTONDOWN, MK_LBUTTON, lp);
        PostMessageW(h, WM_LBUTTONUP, 0, lp);
        PostMessageW(h, WM_LBUTTONDBLCLK, MK_LBUTTON, lp);
        PostMessageW(h, WM_LBUTTONUP, 0, lp);
    }
}

impl PluginsE2e {
    fn check(&mut self, ok: bool, what: String) {
        if !ok {
            self.failures += 1;
        }
        self.log += &format!("{} {what}\n", if ok { "PASS" } else { "FAIL" });
    }

    fn bar_of(&self, plugin: usize) -> Option<(isize, isize)> {
        let bars = plugins::bars();
        plugins::bar_windows()
            .into_iter()
            .find(|(id, _, _)| bars.iter().any(|b| b.id == *id && b.plugin == plugin))
            .map(|(_, c, client)| (c, client))
    }

    /// Describes (and renders) a bar at the next safe point.
    fn inspect(&mut self, container: isize, client: isize, shot: Option<PathBuf>) {
        let slot: Inspection = Rc::new(RefCell::new(None));
        let out = slot.clone();
        plugins::defer(Box::new(move || {
            let mut lines = plugins::describe_window(client);
            if let Some(path) = shot {
                lines.push(format!("PrintWindow: {}", print_window(container, path)));
            }
            *out.borrow_mut() = Some(lines);
        }));
        self.inspect = Some(slot);
    }

    fn take_inspection(&mut self) -> Option<Vec<String>> {
        let slot = self.inspect.as_ref()?;
        let lines = slot.borrow_mut().take()?;
        self.inspect = None;
        Some(lines)
    }

    fn dump(&mut self, title: &str, lines: &[String]) {
        self.log += &format!("--- {title}\n");
        for l in lines {
            self.log += &format!("    {l}\n");
        }
    }
}

impl MyEditApp {
    /// One step of the plug-in e2e (after every frame).
    pub(super) fn plugins_e2e_step(&mut self, ctx: &Context) {
        let mut st = STATE.with(|s| s.borrow_mut().take()).or_else(from_env);
        let Some(e) = st.as_mut() else { return };
        if !e.done {
            ctx.request_repaint_after(Duration::from_millis(50));
            self.plugins_e2e_tick(ctx, e);
        }
        STATE.with(|s| *s.borrow_mut() = st);
    }

    fn plugins_e2e_tick(&mut self, ctx: &Context, e: &mut PluginsE2e) {
        let t0 = *e.started.get_or_insert_with(Instant::now);
        let ready = plugins::is_ready()
            && t0.elapsed() > Duration::from_millis(800)
            && self.tabs.iter().all(|t| {
                matches!(t.doc.load_state(), LoadState::Ready) && t.doc.line_count().complete
            });
        if !ready {
            if t0.elapsed() > Duration::from_secs(30) {
                e.check(false, "los plug-ins no se inicializaron en 30 s".into());
                self.plugins_e2e_finish(ctx, e);
            }
            return;
        }
        let since = e.at.map_or(Duration::MAX, |a| a.elapsed());
        let (name, idx) = e.current.clone().unwrap_or_default();
        let lname = name.to_ascii_lowercase();
        match e.phase {
            // Next plug-in: run its command.
            0 => {
                let Some(next) = e.queue.pop() else {
                    self.plugins_e2e_finish(ctx, e);
                    return;
                };
                let found = plugins::plugins().into_iter().find(|p| {
                    p.path
                        .file_stem()
                        .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(&next))
                });
                match found {
                    Some(p) if p.state == plugins::PluginState::Active => {
                        if next.eq_ignore_ascii_case("WordCount") {
                            // Select the first line: selection vs document.
                            self.active = 0;
                            let t = &mut self.tabs[0];
                            let end = t.doc.line_range(0).map_or(0, |r| r.end);
                            t.ed.select(&mut t.doc, 0..end);
                        }
                        plugins::run_command(p.index);
                        e.log += &format!("== {next}: OnCommand\n");
                        e.current = Some((next, p.index));
                        e.phase = 1;
                        e.at = Some(Instant::now());
                    }
                    other => {
                        let state = other.map(|p| format!("{:?}", p.state));
                        e.check(false, format!("{next}: no está activo ({state:?})"));
                    }
                }
            }
            // Give the plug-in time, then inspect its bar at a safe point.
            1 if since > Duration::from_millis(2500) => {
                let faulted = plugins::plugins()
                    .get(idx)
                    .is_some_and(|p| matches!(p.state, plugins::PluginState::Faulted(_)));
                e.check(!faulted, format!("{name}: sigue activo (sin excepciones)"));
                if lname == "wordcomplete" {
                    // No bar: completion on typed characters.
                    plugins::push_typed("h");
                    e.phase = 0;
                    e.log += &format!(
                        "INFO {name}: activado={}\n",
                        plugins::plugins().get(idx).is_some_and(|p| p.checked)
                    );
                    return;
                }
                let Some((container, client)) = e.bar_of(idx) else {
                    e.check(false, format!("{name}: no abrió su barra"));
                    e.phase = 0;
                    return;
                };
                e.check(true, format!("{name}: barra acoplada"));
                let shot = e.dir.join(format!("bar_{name}.bmp"));
                e.inspect(container, client, Some(shot));
                let path = e.dir.join(format!("app_{name}.bmp"));
                ctx.request_screenshot(move |img| save_bmp(path, &img));
                e.phase = 2;
            }
            // Inspection ready: plug-in specific checks.
            2 => {
                let Some(lines) = e.take_inspection() else {
                    return;
                };
                e.dump(&format!("{name}: contenido de la barra"), &lines);
                let client = e.bar_of(idx).map_or(0, |b| b.1);
                match lname.as_str() {
                    "wordcount" => {
                        let t = &self.tabs[0];
                        let text = t.doc.text(0..t.doc.byte_len()).into_owned();
                        // A word has a letter or digit ("#" alone is not one).
                        let is_word = |w: &&str| w.chars().any(char::is_alphanumeric);
                        let words = text.split_whitespace().filter(is_word).count();
                        let chars = text.encode_utf16().count();
                        let lines_n = t.doc.line_count().known;
                        let first = t.doc.line(0).unwrap_or_default().into_owned();
                        let sel_words = first.split_whitespace().filter(is_word).count();
                        for (label, col, want) in [
                            // Columns: query | whole document | selection.
                            ("Palabras", 1, words),
                            ("Caracteres", 1, chars),
                            ("Líneas", 1, lines_n as usize),
                            ("Palabras", 2, sel_words),
                        ] {
                            let got = row_value(&lines, label, col);
                            e.check(
                                got.as_deref() == Some(want.to_string().as_str()),
                                format!(
                                    "WordCount {label} (columna {col}): {got:?}, esperado {want}"
                                ),
                            );
                        }
                        e.phase = 0;
                    }
                    "search" => {
                        let edit = plugins::find_control(client, "Edit", "");
                        let button = plugins::find_control(client, "Button", "buscar");
                        let w: Vec<u16> =
                            e.search.encode_utf16().chain(std::iter::once(0)).collect();
                        // SAFETY: controls of our own process; the click is
                        // posted (handled at a safe point).
                        unsafe {
                            SetWindowTextW(edit as HWND, w.as_ptr());
                            PostMessageW(button as HWND, BM_CLICK, 0, 0);
                        }
                        e.phase = 10;
                        e.at = Some(Instant::now());
                    }
                    "opendocuments" => {
                        let named = rows(&lines).iter().filter(|l| l.trim().len() > 2).count();
                        e.check(
                            rows(&lines).len() == self.tabs.len() && named == self.tabs.len(),
                            format!(
                                "OpenDocuments lista {} documentos con nombre {named} (hay {})",
                                rows(&lines).len(),
                                self.tabs.len()
                            ),
                        );
                        self.active = 0;
                        let list = plugins::find_control(client, "SysListView32", "");
                        lv_double_click(if list == 0 { client } else { list }, 1);
                        e.phase = 20;
                        e.at = Some(Instant::now());
                    }
                    _ => {
                        e.log += &format!(
                            "INFO {name}: {} controles en la barra\n",
                            lines.len().saturating_sub(1)
                        );
                        e.phase = 0;
                    }
                }
            }
            // Search: results listed; jump to the first one.
            10 if since > Duration::from_millis(1500) => {
                if let Some((c, client)) = e.bar_of(idx) {
                    e.inspect(c, client, None);
                }
                e.phase = 11;
            }
            11 => {
                let Some(lines) = e.take_inspection() else {
                    return;
                };
                e.dump("Search: resultados", &lines);
                let n = rows(&lines).len();
                let expected = self
                    .tabs
                    .iter()
                    .filter(|t| t.doc.text(0..t.doc.byte_len()).contains(e.search.as_str()))
                    .count();
                e.check(
                    n >= expected && n > 0,
                    format!(
                        "Search «{}»: {n} resultados (documentos con coincidencias: {expected})",
                        e.search
                    ),
                );
                // Start from the other tab: the jump must switch tabs.
                self.active = self.tabs.len() - 1;
                let client = e.bar_of(idx).map_or(0, |b| b.1);
                let list = plugins::find_control(client, "SysListView32", "");
                lv_double_click(list, 0);
                e.phase = 12;
                e.at = Some(Instant::now());
            }
            12 if since > Duration::from_millis(1200) => {
                let t = &self.tabs[self.active];
                let sel = t.doc.text(t.ed.selection()).into_owned();
                let line = t.doc.line_of_offset(t.ed.caret()).unwrap_or(0) + 1;
                e.log += &format!(
                    "    tras doble clic: pestaña {} línea {line} selección {sel:?}\n",
                    self.active
                );
                e.check(
                    self.active == 0
                        && t
                            .doc
                            .line(line - 1)
                            .is_some_and(|l| l.contains(e.search.as_str())),
                    format!(
                        "Search: doble clic en el primer resultado lleva a la coincidencia (pestaña {}, línea {line})",
                        self.active + 1
                    ),
                );
                e.phase = 0;
            }
            // OpenDocuments: double click on row 2 activates the second tab.
            20 if since > Duration::from_millis(1200) => {
                e.check(
                    self.active == 1,
                    format!(
                        "OpenDocuments: doble clic en la fila 2 activa la pestaña 2 (activa: {})",
                        self.active + 1
                    ),
                );
                e.phase = 0;
            }
            _ => {}
        }
    }

    fn plugins_e2e_finish(&mut self, ctx: &Context, e: &mut PluginsE2e) {
        e.log += "== Mensajes no implementados\n";
        for (p, m, n) in plugins::coverage() {
            e.log += &format!("    {p}: {m} ×{n}\n");
        }
        e.log += &format!("busy: {}\n", plugins::busy_hits());
        e.log += &format!("RESULT {}\n", if e.failures == 0 { "PASS" } else { "FAIL" });
        let _ = std::fs::write(e.dir.join("plugins_e2e_log.txt"), &e.log);
        e.done = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }
}
