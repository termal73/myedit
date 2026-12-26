//! The window drawn by the processor: no graphics driver in the process, so
//! it starts sooner and takes a fraction of the memory.

use std::num::NonZeroU32;
use std::rc::Rc;
use std::time::{Duration, Instant};

use eframe::egui::{self, ViewportCommand, ViewportEvent, ViewportId};
use egui_software_render::{Area, Painter, Pixel};
use egui_winit::ActionRequested;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window as NativeWindow, WindowId};

use crate::app;

/// Side of the texture of letters.
const FONT_TEXTURE: usize = 2048;
/// Between frames of a window nobody sees.
const HIDDEN: Duration = Duration::from_millis(100);

/// `MYEDIT_RENDER` (`cpu` or `gpu`) goes before the setting.
pub fn wanted(graphics_card: bool) -> bool {
    match std::env::var("MYEDIT_RENDER").as_deref() {
        Ok("cpu") => true,
        Ok("gpu") => false,
        _ => !graphics_card,
    }
}

/// egui asks for a frame at this time (from any thread).
struct Repaint(Instant);

struct Screen {
    window: Rc<NativeWindow>,
    input: egui_winit::State,
    surface: softbuffer::Surface<Rc<NativeWindow>, Rc<NativeWindow>>,
    app: Box<dyn app::Window>,
    hwnd: Option<isize>,
}

type Start = Box<dyn FnOnce(&egui::Context, Option<isize>) -> Box<dyn app::Window>>;

struct Runner {
    ctx: egui::Context,
    viewport: egui::ViewportBuilder,
    start: Option<Start>,
    screen: Option<Screen>,
    info: egui::ViewportInfo,
    painter: Painter,
    /// When the next frame is due.
    next: Option<Instant>,
    /// When the last one started.
    last: Instant,
    /// Shortest time between frames.
    gap: Duration,
    shown: bool,
    error: Option<String>,
    #[cfg(feature = "e2e")]
    bench: Option<bench::Bench>,
}

pub fn run(viewport: egui::ViewportBuilder, start: Start) -> Result<(), String> {
    let events = EventLoop::<Repaint>::with_user_event()
        .build()
        .map_err(|e| e.to_string())?;
    let ctx = egui::Context::default();
    let proxy = events.create_proxy();
    ctx.set_request_repaint_callback(move |r| {
        if let Some(at) = Instant::now().checked_add(r.delay) {
            let _ = proxy.send_event(Repaint(at));
        }
    });
    myedit_core::hold_index();
    let mut runner = Runner {
        ctx,
        viewport,
        start: Some(start),
        screen: None,
        info: egui::ViewportInfo::default(),
        painter: Painter::default(),
        next: None,
        last: Instant::now(),
        gap: Duration::from_micros(16_600),
        shown: false,
        error: None,
        #[cfg(feature = "e2e")]
        bench: bench::Bench::from_env(),
    };
    events.run_app(&mut runner).map_err(|e| e.to_string())?;
    runner.error.map_or(Ok(()), Err)
}

impl Runner {
    fn open(&mut self, events: &ActiveEventLoop) -> Result<(), String> {
        let Some(start) = self.start.take() else {
            return Ok(());
        };
        // Hidden until it has something to show.
        let mut viewport = self.viewport.clone().with_visible(false);
        // Not larger than the largest monitor.
        let largest = events
            .available_monitors()
            .map(|m| m.size().to_logical::<f32>(m.scale_factor()))
            .fold(egui::Vec2::ZERO, |v, s| {
                v.max(egui::vec2(s.width, s.height))
            });
        if let Some(size) = viewport.inner_size.filter(|_| largest.min_elem() > 0.0) {
            viewport = viewport.with_inner_size(size.min(largest));
        }
        let window = Rc::new(
            egui_winit::create_window(&self.ctx, events, &viewport).map_err(|e| e.to_string())?,
        );
        let input = egui_winit::State::new(
            self.ctx.clone(),
            ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(FONT_TEXTURE),
        );
        let context = softbuffer::Context::new(window.clone()).map_err(|e| e.to_string())?;
        let surface =
            softbuffer::Surface::new(&context, window.clone()).map_err(|e| e.to_string())?;
        egui_winit::update_viewport_info(&mut self.info, &self.ctx, &window, true);
        let hwnd = native_handle(&window);
        let app = start(&self.ctx, hwnd);
        self.screen = Some(Screen {
            window,
            input,
            surface,
            app,
            hwnd,
        });
        self.pace();
        self.next = Some(Instant::now());
        Ok(())
    }

    /// As many frames as the monitor shows.
    fn pace(&mut self) {
        let hz = self
            .screen
            .as_ref()
            .and_then(|s| s.window.current_monitor())
            .and_then(|m| m.refresh_rate_millihertz())
            .map_or(60.0, |m| m as f64 / 1000.0)
            .clamp(30.0, 500.0);
        // A little less: `wait_for_screen` sets the exact pace.
        self.gap = Duration::from_secs_f64(0.8 / hz);
    }

    fn wake(&mut self, at: Instant) {
        self.next = Some(self.next.map_or(at, |n| n.min(at)));
    }

    fn due(&self) -> bool {
        self.next
            .is_some_and(|n| n.max(self.last + self.gap) <= Instant::now())
    }

    /// `whole`: the system lost what the window showed.
    fn frame(&mut self, events: &ActiveEventLoop, whole: bool) {
        let Some(s) = self.screen.as_mut() else {
            return;
        };
        self.last = Instant::now();
        self.next = None;
        let window = s.window.clone();
        egui_winit::update_viewport_info(&mut self.info, &self.ctx, &window, false);
        let mut raw = s.input.take_egui_input(&window);
        raw.viewports.insert(ViewportId::ROOT, self.info.clone());
        self.info.events.clear();
        let closing = raw.viewport().close_requested();
        #[cfg(feature = "e2e")]
        if let Some(b) = &mut self.bench {
            b.feed(&self.ctx, &mut raw);
        }
        s.app.raw_input(&self.ctx, &mut raw);
        let app = &mut s.app;
        let hwnd = s.hwnd;
        let mut out = self.ctx.run_ui(raw, |ui| app.frame(ui, hwnd));
        #[cfg(feature = "e2e")]
        let ui_time = self.last.elapsed();
        s.input.handle_platform_output(&window, out.platform_output);

        let mut actions = Vec::new();
        let mut canceled = false;
        let mut delay = Duration::MAX;
        if let Some(v) = out.viewport_output.remove(&ViewportId::ROOT) {
            delay = v.repaint_delay;
            canceled = v.commands.contains(&ViewportCommand::CancelClose);
            egui_winit::process_viewport_commands(
                &self.ctx,
                &mut self.info,
                v.commands,
                &window,
                &mut actions,
            );
        }
        if closing && !canceled {
            out.textures_delta.clear();
            s.app.exit();
            events.exit();
            return;
        }
        if !self.info.events.is_empty() {
            // `ViewportCommand::Close`: the app sees it in the next frame.
            delay = Duration::ZERO;
        }

        let mut textures = std::mem::take(&mut out.textures_delta);
        self.painter.set_textures(&textures);
        let hidden = self.shown && hidden(&window);
        if hidden {
            delay = delay.max(HIDDEN);
        } else {
            let primitives = self.ctx.tessellate(out.shapes, out.pixels_per_point);
            let background = self.ctx.global_style().visuals.panel_fill;
            if let Err(e) = paint(
                &mut s.surface,
                &mut self.painter,
                &window,
                background,
                &primitives,
                out.pixels_per_point,
                whole,
                &mut actions,
            ) {
                eprintln!("My Edit: {e}");
            }
            if !self.shown {
                self.shown = true;
                window.set_visible(true);
                myedit_core::release_index();
            }
        }
        self.painter.free_textures(&textures);
        textures.clear();
        for a in actions {
            let event = match a {
                ActionRequested::Cut => egui::Event::Cut,
                ActionRequested::Copy => egui::Event::Copy,
                ActionRequested::Paste => match s.input.clipboard_text() {
                    Some(t) if !t.is_empty() => egui::Event::Paste(t.replace("\r\n", "\n")),
                    _ => continue,
                },
                _ => continue,
            };
            s.input.egui_input_mut().events.push(event);
            delay = Duration::ZERO;
        }
        #[cfg(feature = "e2e")]
        if let Some(b) = &mut self.bench {
            if b.done(ui_time, self.last.elapsed(), &window) {
                s.app.exit();
                events.exit();
                return;
            }
            delay = Duration::ZERO;
        }
        if delay < self.gap && !hidden {
            wait_for_screen();
        }
        if let Some(at) = self.last.checked_add(delay) {
            self.wake(at);
        }
    }
}

/// Minimised, or in the notification area.
fn hidden(window: &NativeWindow) -> bool {
    window.is_minimized() == Some(true) || window.is_visible() == Some(false)
}

#[allow(clippy::too_many_arguments)]
fn paint(
    surface: &mut softbuffer::Surface<Rc<NativeWindow>, Rc<NativeWindow>>,
    painter: &mut Painter,
    window: &NativeWindow,
    background: egui::Color32,
    primitives: &[egui::ClippedPrimitive],
    pixels_per_point: f32,
    whole: bool,
    actions: &mut Vec<ActionRequested>,
) -> Result<(), softbuffer::SoftBufferError> {
    let size = window.inner_size();
    let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
        return Ok(());
    };
    surface.resize(w, h)?;
    let mut buffer = surface.buffer_mut()?;
    let whole = whole || buffer.age() != 1;
    let size = [size.width as usize, size.height as usize];
    let pixels: &mut [Pixel] = bytemuck::cast_slice_mut(&mut buffer);
    let changed = painter.paint(
        pixels,
        size,
        background,
        primitives,
        pixels_per_point,
        whole,
    );
    actions.retain(|a| {
        let ActionRequested::Screenshot(callback) = a else {
            return true;
        };
        let rgb = pixels
            .iter()
            .flat_map(|p| [p[2], p[1], p[0]])
            .collect::<Vec<u8>>();
        let image = egui::ColorImage::from_rgb(size, &rgb);
        callback.clone().complete(std::sync::Arc::new(image));
        false
    });
    let damage: Vec<softbuffer::Rect> = changed.iter().filter_map(rect).collect();
    if !damage.is_empty() {
        window.pre_present_notify();
        buffer.present_with_damage(&damage)?;
    }
    Ok(())
}

fn rect(a: &Area) -> Option<softbuffer::Rect> {
    Some(softbuffer::Rect {
        x: a.x as u32,
        y: a.y as u32,
        width: NonZeroU32::new(a.w as u32)?,
        height: NonZeroU32::new(a.h as u32)?,
    })
}

/// Until the screen has shown the frame, so movement is even.
fn wait_for_screen() {
    #[cfg(windows)]
    // SAFETY: a call without arguments; if it fails the frames follow `gap`.
    unsafe {
        windows_sys::Win32::Graphics::Dwm::DwmFlush();
    }
}

#[cfg(windows)]
fn native_handle(window: &NativeWindow) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn native_handle(_window: &NativeWindow) -> Option<isize> {
    None
}

impl ApplicationHandler<Repaint> for Runner {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if let Err(e) = self.open(events) {
            self.error = Some(e);
            events.exit();
        }
    }

    fn user_event(&mut self, events: &ActiveEventLoop, Repaint(at): Repaint) {
        let hidden = self.shown && self.screen.as_ref().is_some_and(|s| hidden(&s.window));
        self.wake(if hidden {
            at.max(self.last + HIDDEN)
        } else {
            at
        });
        // While the title bar is held `about_to_wait` is not called.
        if self.due() {
            self.frame(events, false);
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(s) = self.screen.as_mut() else {
            return;
        };
        match &event {
            // Our own frames do not go through here: the system asks for it.
            WindowEvent::RedrawRequested => return self.frame(events, true),
            WindowEvent::CloseRequested => {
                self.info.events.push(ViewportEvent::Close);
                // The app may have something to ask.
                if s.window.is_minimized() == Some(true) {
                    s.window.set_minimized(false);
                }
                return self.wake(Instant::now());
            }
            _ => {}
        }
        let window = s.window.clone();
        let response = s.input.on_window_event(&window, &event);
        match event {
            WindowEvent::Moved(_) | WindowEvent::ScaleFactorChanged { .. } => self.pace(),
            _ => {}
        }
        if response.repaint || matches!(event, WindowEvent::Resized(_)) {
            self.wake(Instant::now());
        }
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        if self.due() {
            self.frame(events, false);
        }
        events.set_control_flow(match self.next {
            Some(n) => ControlFlow::WaitUntil(n.max(self.last + self.gap)),
            None => ControlFlow::Wait,
        });
    }
}

/// `MYEDIT_FRAMES=scroll|pointer`: the window moves by itself for 300 frames,
/// prints what they took and closes.
#[cfg(feature = "e2e")]
mod bench {
    use super::*;

    pub struct Bench {
        scroll: bool,
        from: Instant,
        ui: Vec<f64>,
        all: Vec<f64>,
        starts: Vec<Instant>,
    }

    impl Bench {
        pub fn from_env() -> Option<Self> {
            let what = std::env::var("MYEDIT_FRAMES").ok()?;
            Some(Self {
                scroll: what == "scroll",
                from: Instant::now() + Duration::from_secs(2),
                ui: Vec::new(),
                all: Vec::new(),
                starts: Vec::new(),
            })
        }

        pub fn feed(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
            if Instant::now() < self.from {
                return;
            }
            self.starts.push(Instant::now());
            let n = self.starts.len() as f32;
            let area = ctx.content_rect();
            let turn = if self.scroll { 0.0 } else { n / 30.0 };
            raw.events.push(egui::Event::PointerMoved(
                area.center() + egui::vec2(turn.cos(), turn.sin()) * 200.0,
            ));
            if self.scroll {
                raw.events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0.0, -1.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }

        pub fn done(&mut self, ui: Duration, all: Duration, window: &NativeWindow) -> bool {
            if self.starts.is_empty() {
                return false;
            }
            self.ui.push(ui.as_secs_f64() * 1000.0);
            self.all.push(all.as_secs_f64() * 1000.0);
            if self.all.len() < 300 {
                return false;
            }
            let time = (self.starts[self.starts.len() - 1] - self.starts[0]).as_secs_f64();
            let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
            let (ui, all) = (mean(&self.ui), mean(&self.all));
            self.all.sort_by(f64::total_cmp);
            let size = window.inner_size();
            eprintln!(
                "{}x{}: {all:.2} ms a frame (interface {ui:.2}), 95 % {:.2}, worst {:.2}; {:.0} a second shown",
                size.width,
                size.height,
                self.all[285],
                self.all[299],
                299.0 / time
            );
            true
        }
    }
}
