//! Windows: the system title bar is removed while the native frame is
//! kept (resize borders, shadow, snapping, Win 11 rounded corners). The
//! main window is subclassed:
//!
//! * `WM_NCCALCSIZE`: the client area takes the caption row (the left,
//!   right and bottom borders stay; they are invisible resize bands on
//!   Windows 10/11). Maximized, the part off-screen is left out.
//! * `WM_NCHITTEST`: the top resize band, the empty part of the app's title
//!   bar (`HTCAPTION`: move, double-click, Aero snap, system menu) and the
//!   maximize button (`HTMAXBUTTON`: the snap layouts flyout of Windows 11).
//! * Clicks on the maximize button are handled here; its hover state is
//!   published for the app to paint it.
//!
//! The app publishes the rectangles each frame ([`set_regions`]) in client
//! pixels.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::OnceLock;

use eframe::egui::Context;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowRect, IsZoomed, SetWindowPos, ShowWindow, HTCAPTION, HTCLIENT,
    HTMAXBUTTON, HTTOP, HTTOPLEFT, HTTOPRIGHT, NCCALCSIZE_PARAMS, SM_CXPADDEDBORDER, SM_CYFRAME,
    SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_MAXIMIZE, SW_RESTORE, WM_MOUSEMOVE,
    WM_NCCALCSIZE, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP,
    WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
};

/// (left, top, right, bottom) in client pixels; right <= left = none.
struct Region([AtomicI32; 4]);

impl Region {
    const fn new() -> Region {
        Region([
            AtomicI32::new(0),
            AtomicI32::new(0),
            AtomicI32::new(0),
            AtomicI32::new(0),
        ])
    }

    fn set(&self, r: Option<[i32; 4]>) {
        let r = r.unwrap_or([0; 4]);
        for (a, v) in self.0.iter().zip(r) {
            a.store(v, Ordering::Relaxed);
        }
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        let [l, t, r, b] = self.0.each_ref().map(|a| a.load(Ordering::Relaxed));
        l < r && t < b && x >= l && x < r && y >= t && y < b
    }
}

static CAPTION: Region = Region::new();
static MAX_BUTTON: Region = Region::new();
static MAX_HOVER: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static CTX: OnceLock<Context> = OnceLock::new();

/// Publishes the draggable part of the title bar and the maximize button
/// (client pixels).
pub fn set_regions(caption: Option<[i32; 4]>, max_button: Option<[i32; 4]>) {
    CAPTION.set(caption);
    MAX_BUTTON.set(max_button);
}

/// The pointer is over the maximize button (it then gets no client mouse
/// messages).
pub fn max_hovered() -> bool {
    MAX_HOVER.load(Ordering::Relaxed)
}

/// Whether the frame is extended (the system caption is gone).
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Relaxed)
}

fn set_hover(on: bool) {
    if MAX_HOVER.swap(on, Ordering::Relaxed) != on {
        if let Some(c) = CTX.get() {
            c.request_repaint();
        }
    }
}

/// Resize border thickness (frame + padding) at the window's DPI.
///
/// SAFETY: `h` is a window.
unsafe fn border(h: HWND) -> i32 {
    let dpi = GetDpiForWindow(h);
    GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
}

/// Hit test of a client point when the default says `HTCLIENT`.
pub fn hit(x: i32, y: i32, width: i32, border: i32, maximized: bool) -> u32 {
    if !maximized && y < border {
        return if x < 2 * border {
            HTTOPLEFT
        } else if x >= width - 2 * border {
            HTTOPRIGHT
        } else {
            HTTOP
        };
    }
    if MAX_BUTTON.contains(x, y) {
        return HTMAXBUTTON;
    }
    if CAPTION.contains(x, y) {
        return HTCAPTION;
    }
    HTCLIENT
}

unsafe extern "system" fn subclass(
    h: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_NCCALCSIZE if w != 0 => {
            let p = &mut *(l as *mut NCCALCSIZE_PARAMS);
            let top = p.rgrc[0].top;
            let r = DefSubclassProc(h, msg, w, l);
            p.rgrc[0].top = top;
            if IsZoomed(h) != 0 {
                // Maximized windows hang over the monitor by the border.
                p.rgrc[0].top += border(h);
            }
            return r;
        }
        WM_NCHITTEST => {
            let r = DefSubclassProc(h, msg, w, l);
            if r != HTCLIENT as LRESULT {
                return r;
            }
            let mut pt = POINT {
                x: (l & 0xFFFF) as i16 as i32,
                y: ((l >> 16) & 0xFFFF) as i16 as i32,
            };
            ScreenToClient(h, &mut pt);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(h, &mut rc);
            return hit(pt.x, pt.y, rc.right, border(h), IsZoomed(h) != 0) as LRESULT;
        }
        WM_NCMOUSEMOVE => {
            set_hover(w == HTMAXBUTTON as usize);
            let mut t = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE | TME_NONCLIENT,
                hwndTrack: h,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut t);
        }
        WM_NCMOUSELEAVE | WM_MOUSEMOVE => set_hover(false),
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if w == HTMAXBUTTON as usize => return 0,
        WM_NCLBUTTONUP if w == HTMAXBUTTON as usize => {
            ShowWindow(
                h,
                if IsZoomed(h) != 0 {
                    SW_RESTORE
                } else {
                    SW_MAXIMIZE
                },
            );
            return 0;
        }
        _ => {}
    }
    DefSubclassProc(h, msg, w, l)
}

/// Extends the client area of the main window over its caption.
pub fn install(hwnd: isize, ctx: Context) -> bool {
    let _ = CTX.set(ctx);
    let h = hwnd as HWND;
    // SAFETY: our own main window, on its thread (the UI thread).
    unsafe {
        let client_h = |h: HWND| {
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(h, &mut rc);
            rc.bottom - rc.top
        };
        let before = client_h(h);
        if SetWindowSubclass(h, Some(subclass), 0x4D45_4652, 0) == 0 {
            return false;
        }
        SetWindowPos(
            h,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
        );
        // The caption became client area: keep the client size the window
        // was created with (and restores to), so it does not grow.
        let grown = client_h(h) - before;
        if grown > 0 && IsZoomed(h) == 0 {
            let mut wr: RECT = std::mem::zeroed();
            GetWindowRect(h, &mut wr);
            SetWindowPos(
                h,
                std::ptr::null_mut(),
                0,
                0,
                wr.right - wr.left,
                wr.bottom - wr.top - grown,
                SWP_NOMOVE | SWP_NOZORDER,
            );
        }
    }
    INSTALLED.store(true, Ordering::Relaxed);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_test_regions() {
        set_regions(Some([300, 0, 800, 32]), Some([846, 0, 892, 32]));
        // Top band resizes unless maximized; corners diagonally.
        assert_eq!(hit(500, 2, 1000, 8, false), HTTOP);
        assert_eq!(hit(5, 2, 1000, 8, false), HTTOPLEFT);
        assert_eq!(hit(995, 2, 1000, 8, false), HTTOPRIGHT);
        assert_eq!(hit(500, 2, 1000, 8, true), HTCAPTION);
        assert_eq!(hit(500, 20, 1000, 8, false), HTCAPTION);
        assert_eq!(hit(850, 20, 1000, 8, false), HTMAXBUTTON);
        assert_eq!(hit(100, 20, 1000, 8, false), HTCLIENT, "menus");
        assert_eq!(hit(500, 200, 1000, 8, false), HTCLIENT);
        set_regions(None, None);
        assert_eq!(hit(500, 20, 1000, 8, false), HTCLIENT);
    }
}
