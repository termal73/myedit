use super::*;
use egui::{Event, RawInput, Rect, vec2};

const SIZE: [usize; 2] = [900, 620];

fn frame(ctx: &egui::Context, n: usize, events: Vec<Event>) -> egui::FullOutput {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(SIZE[0] as f32, SIZE[1] as f32),
        )),
        time: Some(n as f64 / 60.0),
        events,
        ..Default::default()
    };
    ctx.run_ui(input, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(format!("Fotograma {n}"));
            let mut on = n % 3 == 0;
            ui.checkbox(&mut on, "Casilla");
            let _ = ui.button("Botón áéí");
            ui.add(egui::ProgressBar::new((n % 20) as f32 / 20.0));
            egui::ScrollArea::vertical()
                .vertical_scroll_offset(n as f32 * 7.3)
                .show(ui, |ui| {
                    for i in 0..200 {
                        ui.monospace(format!("{i:04} línea de texto {}", i * 7919 % 1000));
                    }
                });
        });
    })
}

/// What is kept from frame to frame is what drawing everything would give.
#[test]
fn partial_equals_whole() {
    let ctx = egui::Context::default();
    let (mut kept, mut fresh) = (Painter::default(), Painter::default());
    let mut a = vec![[0; 4]; SIZE[0] * SIZE[1]];
    let mut b = a.clone();
    let mut partial = 0;
    for n in 0..60 {
        // Still frames too, and a pointer over the button.
        let state = if n < 30 { n / 3 } else { n };
        let at = pos2(40.0 + (n % 7) as f32 * 9.0, 60.0 + (n % 5) as f32 * 8.0);
        let mut out = frame(&ctx, state, vec![Event::PointerMoved(at)]);
        let delta = std::mem::take(&mut out.textures_delta);
        let primitives = ctx.tessellate(out.shapes, out.pixels_per_point);
        kept.set_textures(&delta);
        fresh.set_textures(&delta);
        let areas = kept.paint(&mut a, SIZE, Color32::BLACK, &primitives, 1.0, n == 0);
        fresh.paint(&mut b, SIZE, Color32::BLACK, &primitives, 1.0, true);
        if areas.iter().map(|r| r.w * r.h).sum::<usize>() < a.len() {
            partial += 1;
        }
        let worst = a
            .iter()
            .flatten()
            .zip(b.iter().flatten())
            .map(|(x, y)| x.abs_diff(*y))
            .max();
        assert!(worst <= Some(1), "frame {n}: differs by {worst:?}");
        kept.free_textures(&delta);
        fresh.free_textures(&delta);
        let mut delta = delta;
        delta.clear();
    }
    assert!(partial > 40, "{partial}");
}

#[test]
fn nothing_changed_draws_nothing() {
    let ctx = egui::Context::default();
    let mut p = Painter::default();
    let mut px = vec![[0; 4]; SIZE[0] * SIZE[1]];
    let mut last = Vec::new();
    for _ in 0..4 {
        let mut out = frame(&ctx, 1, Vec::new());
        let mut delta = std::mem::take(&mut out.textures_delta);
        let primitives = ctx.tessellate(out.shapes, out.pixels_per_point);
        p.set_textures(&delta);
        last = p.paint(&mut px, SIZE, Color32::BLACK, &primitives, 1.0, false);
        delta.clear();
    }
    assert_eq!(last, Vec::new());
    assert!(px.iter().any(|p| p[0] > 100), "there is text");
}

#[test]
fn bad_meshes_are_ignored() {
    let ctx = egui::Context::default();
    let mut out = frame(&ctx, 1, Vec::new());
    let mut delta = std::mem::take(&mut out.textures_delta);
    let mut p = Painter::default();
    p.set_textures(&delta);
    delta.clear();
    let mut mesh = egui::Mesh::default();
    for v in [f32::NAN, f32::INFINITY, -1e30, 1e30, 5.0] {
        mesh.colored_vertex(pos2(v, 3.0), Color32::RED);
        mesh.colored_vertex(pos2(9.0, v), Color32::RED);
    }
    mesh.indices = vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 99, 1, 4, 6, 8, 1];
    let primitives = [ClippedPrimitive {
        clip_rect: Rect::EVERYTHING,
        primitive: Primitive::Mesh(mesh),
    }];
    let mut px = vec![[0; 4]; 50 * 40];
    p.paint(&mut px, [50, 40], Color32::BLACK, &primitives, 1.0, true);
}
