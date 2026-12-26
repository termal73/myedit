//! The integrated title bar: one row in the app's own colours with the
//! program icon, the menu bar, a dim file name in the middle and the
//! caption buttons (minimize, maximize / restore, close; close turns red).
//! The empty part of the row moves the window and double-clicking it
//! maximizes or restores.
//!
//! * Windows: the native frame is kept and only its caption removed
//!   (`win_frame.rs`): resize borders, shadow, snapping and the snap
//!   layouts flyout of the maximize button are the system's own.
//! * Elsewhere the window has no decorations and thin bands along the
//!   edges resize it.
//!
//! The OS title (taskbar, Alt+Tab) is still "archivo — My Edit"; it is not
//! drawn in the bar.
//!
//! Child module of `app`.

use eframe::egui::{
    self, Color32, Context, CursorIcon, FontId, Id, Pos2, Rect, Sense, Stroke, Ui, Vec2,
    ViewportCommand,
};
use egui::viewport::ResizeDirection;

use super::MyEditApp;

/// Height of the title bar.
pub(super) const TITLE_H: f32 = 32.0;
/// Width of a caption button (as in Windows 11).
const BUTTON_W: f32 = 46.0;
/// Width of the resize band along the edges (no system frame).
const EDGE: f32 = 5.0;

/// The app draws its title bar (every platform).
pub const CUSTOM_FRAME: bool = true;
/// The window is created without system decorations: everywhere but on
/// Windows, where the frame stays and only the caption goes (win_frame.rs).
pub const UNDECORATED: bool = !cfg!(windows);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Caption {
    Minimize,
    Maximize,
    Close,
}

/// The resize direction for a pointer at `p` in a window `r` (none in the
/// middle).
pub(super) fn edge_at(r: Rect, p: Pos2, edge: f32) -> Option<ResizeDirection> {
    if !r.contains(p) {
        return None;
    }
    let (l, rt) = (p.x - r.min.x < edge, r.max.x - p.x < edge);
    let (t, b) = (p.y - r.min.y < edge, r.max.y - p.y < edge);
    Some(match (l, rt, t, b) {
        (true, _, true, _) => ResizeDirection::NorthWest,
        (_, true, true, _) => ResizeDirection::NorthEast,
        (true, _, _, true) => ResizeDirection::SouthWest,
        (_, true, _, true) => ResizeDirection::SouthEast,
        (true, ..) => ResizeDirection::West,
        (_, true, ..) => ResizeDirection::East,
        (_, _, true, _) => ResizeDirection::North,
        (_, _, _, true) => ResizeDirection::South,
        _ => return None,
    })
}

fn cursor_for(d: ResizeDirection) -> CursorIcon {
    match d {
        ResizeDirection::North => CursorIcon::ResizeNorth,
        ResizeDirection::South => CursorIcon::ResizeSouth,
        ResizeDirection::East => CursorIcon::ResizeEast,
        ResizeDirection::West => CursorIcon::ResizeWest,
        ResizeDirection::NorthEast => CursorIcon::ResizeNorthEast,
        ResizeDirection::NorthWest => CursorIcon::ResizeNorthWest,
        ResizeDirection::SouthEast => CursorIcon::ResizeSouthEast,
        ResizeDirection::SouthWest => CursorIcon::ResizeSouthWest,
    }
}

/// Paints a caption button glyph (thin lines like Segoe Fluent Icons).
fn glyph(ui: &Ui, rect: Rect, which: Caption, maximized: bool, color: Color32) {
    let p = ui.painter();
    let c = rect.center();
    let s = 5.0;
    let stroke = Stroke::new(1.0, color);
    match which {
        Caption::Minimize => {
            p.line_segment([c + Vec2::new(-s, 0.0), c + Vec2::new(s, 0.0)], stroke);
        }
        Caption::Maximize if maximized => {
            let front =
                Rect::from_center_size(c + Vec2::new(-1.0, 1.0), Vec2::splat(2.0 * s - 2.0));
            p.rect_stroke(front, 1.0, stroke, egui::StrokeKind::Middle);
            let o = 2.0;
            let (tl, tr) = (
                Pos2::new(front.min.x + o, front.min.y - o),
                Pos2::new(front.max.x + o, front.min.y - o),
            );
            p.line_segment([tl, tr], stroke);
            p.line_segment([tr, Pos2::new(tr.x, front.max.y - o)], stroke);
        }
        Caption::Maximize => {
            let r = Rect::from_center_size(c, Vec2::splat(2.0 * s));
            p.rect_stroke(r, 1.0, stroke, egui::StrokeKind::Middle);
        }
        Caption::Close => {
            p.line_segment([c + Vec2::new(-s, -s), c + Vec2::new(s, s)], stroke);
            p.line_segment([c + Vec2::new(-s, s), c + Vec2::new(s, -s)], stroke);
        }
    }
}

/// A rectangle in client pixels (Windows hit testing).
#[cfg(windows)]
fn px(r: Rect, ppp: f32) -> [i32; 4] {
    [
        (r.min.x * ppp).round() as i32,
        (r.min.y * ppp).round() as i32,
        (r.max.x * ppp).round() as i32,
        (r.max.y * ppp).round() as i32,
    ]
}

impl MyEditApp {
    /// The title bar row (menu included).
    pub(super) fn title_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let full = ui.max_rect();
        let icon = self.app_icon(&ctx);
        let name = self.tabs[self.active].title();
        let mut caption = None;
        ui.horizontal_centered(|ui| {
            ui.set_height(TITLE_H);
            ui.add_space(10.0);
            ui.add(egui::Image::new(&icon).fit_to_exact_size(Vec2::splat(16.0)));
            ui.add_space(6.0);
            self.menu_bar(ui);
            // The rest of the row: drag area, then the buttons.
            let start = self.wh.menu_end + 8.0;
            let buttons_x = full.max.x - 3.0 * BUTTON_W;
            let drag = Rect::from_min_max(
                Pos2::new(start, full.min.y),
                Pos2::new(buttons_x.max(start), full.max.y),
            );
            let r = ui.interact(drag, Id::unique("titlebar-drag"), Sense::click_and_drag());
            if r.double_clicked() {
                ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
            } else if r.drag_started_by(egui::PointerButton::Primary) {
                ctx.send_viewport_cmd(ViewportCommand::StartDrag);
            }
            // A dim file name centred in the window, when it fits.
            let color = ui.visuals().weak_text_color();
            let galley = ui
                .painter()
                .layout_no_wrap(name, FontId::proportional(12.5), color);
            let w = galley.size().x;
            if w + 24.0 < drag.width() {
                let x = (full.center().x - w / 2.0).clamp(drag.min.x + 12.0, drag.max.x - 12.0 - w);
                let pos = Pos2::new(x, full.center().y - galley.size().y / 2.0);
                ui.painter().galley(pos, galley, color);
            }
            let mut max_rect: Option<Rect> = None;
            for (k, which) in [Caption::Minimize, Caption::Maximize, Caption::Close]
                .into_iter()
                .enumerate()
            {
                let rect = Rect::from_min_size(
                    Pos2::new(buttons_x + k as f32 * BUTTON_W, full.min.y),
                    Vec2::new(BUTTON_W, full.height()),
                );
                let r = ui.interact(rect, Id::unique(("caption", k)), Sense::click());
                let close = which == Caption::Close;
                // Windows: the maximize button belongs to the system (snap
                // layouts), which reports its hover.
                #[cfg(windows)]
                let hovered = if which == Caption::Maximize && crate::win_frame::installed() {
                    max_rect = Some(rect);
                    crate::win_frame::max_hovered()
                } else {
                    r.hovered()
                };
                #[cfg(not(windows))]
                let hovered = r.hovered();
                let mut fg = ui.visuals().text_color();
                if hovered {
                    let down = r.is_pointer_button_down_on();
                    let bg = if close {
                        fg = Color32::WHITE;
                        if down {
                            Color32::from_rgb(0x94, 0x1F, 0x15)
                        } else {
                            Color32::from_rgb(0xC4, 0x2B, 0x1C)
                        }
                    } else if down {
                        ui.visuals().widgets.active.weak_bg_fill
                    } else {
                        ui.visuals().widgets.hovered.weak_bg_fill
                    };
                    ui.painter().rect_filled(rect, 0.0, bg);
                }
                glyph(ui, rect, which, maximized, fg);
                let tip = match which {
                    Caption::Minimize => "Minimizar",
                    Caption::Maximize if maximized => "Restaurar",
                    Caption::Maximize => "Maximizar",
                    Caption::Close => "Cerrar",
                };
                if r.on_hover_text(tip).clicked() {
                    caption = Some(which);
                }
            }
            #[cfg(windows)]
            {
                let ppp = ctx.pixels_per_point();
                crate::win_frame::set_regions(Some(px(drag, ppp)), max_rect.map(|r| px(r, ppp)));
            }
            let _ = &mut max_rect;
        });
        self.wh.titlebar_drawn = true;
        self.wh.titlebar_free = (full.max.x - 3.0 * BUTTON_W - self.wh.menu_end - 8.0).max(0.0);
        match caption {
            Some(Caption::Minimize) => ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
            Some(Caption::Maximize) => {
                ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized))
            }
            Some(Caption::Close) => ctx.send_viewport_cmd(ViewportCommand::Close),
            None => {}
        }
    }

    /// Resize bands along the edges of a window without system frame.
    pub(super) fn resize_edges(&mut self, ctx: &Context) {
        if !UNDECORATED {
            return;
        }
        let (maximized, fullscreen) = ctx.input(|i| {
            let v = i.viewport();
            (v.maximized.unwrap_or(false), v.fullscreen.unwrap_or(false))
        });
        if maximized || fullscreen {
            return;
        }
        let screen = ctx.content_rect();
        egui::Area::new(Id::unique("resize-edges"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .interactable(true)
            .show(ctx, |ui| {
                let bands = [
                    Rect::from_min_max(screen.min, Pos2::new(screen.max.x, screen.min.y + EDGE)),
                    Rect::from_min_max(Pos2::new(screen.min.x, screen.max.y - EDGE), screen.max),
                    Rect::from_min_max(screen.min, Pos2::new(screen.min.x + EDGE, screen.max.y)),
                    Rect::from_min_max(Pos2::new(screen.max.x - EDGE, screen.min.y), screen.max),
                ];
                for (k, band) in bands.into_iter().enumerate() {
                    let r = ui.interact(band, Id::unique(("resize-edge", k)), Sense::drag());
                    let Some(p) = r.hover_pos().or(r.interact_pointer_pos()) else {
                        continue;
                    };
                    let Some(dir) = edge_at(screen, p, EDGE) else {
                        continue;
                    };
                    ui.ctx().set_cursor_icon(cursor_for(dir));
                    if r.drag_started_by(egui::PointerButton::Primary) {
                        ui.ctx()
                            .send_viewport_cmd(ViewportCommand::BeginResize(dir));
                    }
                }
                // A frame line so the window edge shows on any background.
                ui.painter().rect_stroke(
                    screen,
                    0.0,
                    Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
                    egui::StrokeKind::Inside,
                );
            });
    }

    /// Windows: removes the system caption once the window exists.
    pub(super) fn install_frame(&mut self, ctx: &Context) {
        #[cfg(windows)]
        if !crate::win_frame::installed() {
            if let Some(h) = self.wh.hwnd {
                crate::win_frame::install(h, ctx.clone());
            }
        }
        #[cfg(not(windows))]
        let _ = ctx;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_and_corners() {
        let r = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        assert_eq!(edge_at(r, Pos2::new(400.0, 300.0), 5.0), None);
        assert_eq!(edge_at(r, Pos2::new(900.0, 300.0), 5.0), None);
        assert_eq!(
            edge_at(r, Pos2::new(1.0, 1.0), 5.0),
            Some(ResizeDirection::NorthWest)
        );
        assert_eq!(
            edge_at(r, Pos2::new(799.0, 2.0), 5.0),
            Some(ResizeDirection::NorthEast)
        );
        assert_eq!(
            edge_at(r, Pos2::new(2.0, 598.0), 5.0),
            Some(ResizeDirection::SouthWest)
        );
        assert_eq!(
            edge_at(r, Pos2::new(798.0, 599.0), 5.0),
            Some(ResizeDirection::SouthEast)
        );
        assert_eq!(
            edge_at(r, Pos2::new(400.0, 2.0), 5.0),
            Some(ResizeDirection::North)
        );
        assert_eq!(
            edge_at(r, Pos2::new(400.0, 597.0), 5.0),
            Some(ResizeDirection::South)
        );
        assert_eq!(
            edge_at(r, Pos2::new(3.0, 300.0), 5.0),
            Some(ResizeDirection::West)
        );
        assert_eq!(
            edge_at(r, Pos2::new(797.0, 300.0), 5.0),
            Some(ResizeDirection::East)
        );
    }
}
