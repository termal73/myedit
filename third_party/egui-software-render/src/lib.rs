//! Draws the meshes of egui into a buffer kept from frame to frame, with the
//! processor. The window is divided into tiles; a tile is drawn again only
//! when something that touches it is different from the last frame.
//!
//! The rasteriser itself is third-party code, see NOTICE.

#[allow(dead_code)]
mod color;
mod egui_texture;
mod math;
mod raster;
mod render;

use std::collections::HashMap;
use std::ops::Range;

use egui::epaint::{Primitive, Vertex};
use egui::{ClippedPrimitive, Color32, TextureId, TexturesDelta, pos2};

use color::{AvailableImpl, swizzle_rgba_bgra};
use egui_texture::EguiTexture;
use render::{Mesh, draw_egui_mesh, egui_orient2df};

/// Pixels as `0x00RRGGBB` in little endian, what Windows, X11 and Wayland take.
pub type Pixel = [u8; 4];

const TILE_W: usize = 64;
const TILE_H: usize = 32;
/// Larger areas are shared among threads.
const PARALLEL: usize = 500_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

struct MeshInfo {
    texture: TextureId,
    vertices: usize,
    /// Left, top, right, bottom, in pixels.
    clip: [i64; 4],
}

/// A triangle, or the two of a rectangle.
struct Shape {
    mesh: u32,
    first: u32,
    count: u32,
    /// The pixels it may touch: left, top, right, bottom.
    at: [i32; 4],
}

#[derive(Default)]
pub struct Painter {
    textures: HashMap<TextureId, EguiTexture>,
    simd: AvailableImpl,
    size: [usize; 2],
    background: Pixel,
    tiles: Vec<u64>,
    previous: Vec<u64>,
    meshes: Vec<MeshInfo>,
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
    shapes: Vec<Shape>,
    /// A texture changed under shapes that look the same.
    stale: bool,
}

impl Painter {
    /// Before `paint`; also for a frame that is not painted.
    pub fn set_textures(&mut self, delta: &TexturesDelta) {
        for (id, deltas) in &delta.set {
            for d in deltas {
                let egui::ImageData::Color(image) = &d.image;
                let [w, h] = image.size;
                let Some([x0, y0]) = d.pos else {
                    if w > 0 && h > 0 {
                        self.stale = true;
                        self.textures
                            .insert(*id, EguiTexture::new(d.options, image.size, &image.pixels));
                    }
                    continue;
                };
                // New letters go to free places of the font texture.
                self.stale |= *id != TextureId::default();
                let Some(t) = self.textures.get_mut(id) else {
                    continue;
                };
                if w == 0 || x0 + w > t.width || y0 + h > t.height {
                    continue;
                }
                for (y, row) in image.pixels.chunks_exact(w).enumerate() {
                    let at = (y0 + y) * t.width + x0;
                    for (to, from) in t.data[at..at + w].iter_mut().zip(row) {
                        *to = swizzle_rgba_bgra(from.to_array());
                    }
                }
            }
        }
    }

    /// After `paint`.
    pub fn free_textures(&mut self, delta: &TexturesDelta) {
        for id in &delta.free {
            self.textures.remove(id);
        }
    }

    /// Brings `pixels` (`width` × `height`) up to date and returns what
    /// changed. `whole`: `pixels` does not hold the last frame.
    pub fn paint(
        &mut self,
        pixels: &mut [Pixel],
        [width, height]: [usize; 2],
        background: Color32,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
        whole: bool,
    ) -> Vec<Area> {
        assert_eq!(pixels.len(), width * height);
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let [r, g, b, _] = background.to_array();
        let background = [b, g, r, 0];
        let whole = whole
            || std::mem::take(&mut self.stale)
            || self.size != [width, height]
            || self.background != background;
        self.size = [width, height];
        self.background = background;
        self.read(primitives, pixels_per_point);
        self.sign();
        let areas = if whole {
            vec![Area {
                x: 0,
                y: 0,
                w: width,
                h: height,
            }]
        } else {
            self.changed()
        };
        std::mem::swap(&mut self.tiles, &mut self.previous);
        for a in &areas {
            self.draw(pixels, *a);
        }
        areas
    }

    /// Meshes to pixel coordinates and the order of colours of the buffer.
    fn read(&mut self, primitives: &[ClippedPrimitive], ppp: f32) {
        self.meshes.clear();
        self.vertices.clear();
        self.indices.clear();
        self.shapes.clear();
        let [width, height] = self.size.map(|v| v as i64);
        for p in primitives {
            let Primitive::Mesh(mesh) = &p.primitive else {
                continue;
            };
            let clip = [
                ((p.clip_rect.min.x * ppp).round() as i64).clamp(0, width),
                ((p.clip_rect.min.y * ppp).round() as i64).clamp(0, height),
                ((p.clip_rect.max.x * ppp).round() as i64).clamp(0, width),
                ((p.clip_rect.max.y * ppp).round() as i64).clamp(0, height),
            ];
            if clip[0] >= clip[2] || clip[1] >= clip[3] {
                continue;
            }
            let base = self.vertices.len();
            self.vertices.extend(mesh.vertices.iter().map(|v| {
                let [r, g, b, a] = swizzle_rgba_bgra(v.color.to_array());
                Vertex {
                    pos: pos2(v.pos.x * ppp, v.pos.y * ppp),
                    uv: v.uv,
                    color: Color32::from_rgba_premultiplied(r, g, b, a),
                }
            }));
            let vertices = &self.vertices[base..];
            let number = self.meshes.len() as u32;
            let mut last: Option<[f32; 4]> = None;
            for t in mesh.indices.chunks_exact(3) {
                let &[a, b, c] = t else { continue };
                let (Some(va), Some(vb), Some(vc)) = (
                    vertices.get(a as usize),
                    vertices.get(b as usize),
                    vertices.get(c as usize),
                ) else {
                    continue;
                };
                let (pa, pb, pc) = (va.pos, vb.pos, vc.pos);
                let bounds = [
                    pa.x.min(pb.x).min(pc.x),
                    pa.y.min(pb.y).min(pc.y),
                    pa.x.max(pb.x).max(pc.x),
                    pa.y.max(pb.y).max(pc.y),
                ];
                let at = [
                    (bounds[0].floor() as i64).max(clip[0]) as i32,
                    (bounds[1].floor() as i64).max(clip[1]) as i32,
                    (bounds[2].ceil() as i64).min(clip[2]) as i32,
                    (bounds[3].ceil() as i64).min(clip[3]) as i32,
                ];
                if !bounds.iter().all(|v| v.abs() < 100_000.0) || at[0] >= at[2] || at[1] >= at[3] {
                    last = None;
                    continue;
                }
                let first = self.indices.len() as u32;
                // The rasteriser draws one winding only.
                if egui_orient2df(&pa, &pb, &pc) < 0.0 {
                    self.indices.extend([a, c, b]);
                } else {
                    self.indices.extend([a, b, c]);
                }
                if last.take() == Some(bounds) {
                    if let Some(s) = self.shapes.last_mut() {
                        s.count = 6;
                        continue;
                    }
                }
                last = Some(bounds);
                self.shapes.push(Shape {
                    mesh: number,
                    first,
                    count: 3,
                    at,
                });
            }
            self.meshes.push(MeshInfo {
                texture: mesh.texture_id,
                vertices: base,
                clip,
            });
        }
    }

    fn vertices_of(&self, mesh: usize) -> &[Vertex] {
        let end = self
            .meshes
            .get(mesh + 1)
            .map_or(self.vertices.len(), |m| m.vertices);
        &self.vertices[self.meshes[mesh].vertices..end]
    }

    /// A signature per tile of all that is drawn on it, in order.
    fn sign(&mut self) {
        let columns = self.size[0].div_ceil(TILE_W);
        let rows = self.size[1].div_ceil(TILE_H);
        let mut tiles = std::mem::take(&mut self.tiles);
        tiles.clear();
        tiles.resize(columns * rows, 0);
        for s in &self.shapes {
            let mesh = &self.meshes[s.mesh as usize];
            let vertices = self.vertices_of(s.mesh as usize);
            let mut h = match mesh.texture {
                TextureId::Managed(n) => n,
                TextureId::User(n) => !n,
            };
            for v in mesh.clip {
                h = mix(h, v as u64);
            }
            for i in &self.indices[range(s)] {
                let v = &vertices[*i as usize];
                h = mix(h, pair(v.pos.x, v.pos.y));
                h = mix(h, pair(v.uv.x, v.uv.y));
                h = mix(h, u32::from_le_bytes(v.color.to_array()) as u64);
            }
            let [x0, y0, x1, y1] = s.at.map(|v| v as usize);
            for y in y0 / TILE_H..=(y1 - 1) / TILE_H {
                for t in &mut tiles[y * columns..][x0 / TILE_W..=(x1 - 1) / TILE_W] {
                    *t = mix(*t, h);
                }
            }
        }
        self.tiles = tiles;
    }

    fn changed(&self) -> Vec<Area> {
        let [width, height] = self.size;
        let columns = width.div_ceil(TILE_W);
        let mut out: Vec<Area> = Vec::new();
        for (row, (now, before)) in self
            .tiles
            .chunks(columns)
            .zip(self.previous.chunks(columns))
            .enumerate()
        {
            let differs = |i: &usize| now[*i] != before[*i];
            let (Some(first), Some(last)) =
                ((0..columns).find(differs), (0..columns).rev().find(differs))
            else {
                continue;
            };
            let (x, y) = (first * TILE_W, row * TILE_H);
            let w = ((last + 1) * TILE_W).min(width) - x;
            let h = (y + TILE_H).min(height) - y;
            match out.last_mut() {
                Some(a) if a.x == x && a.w == w && a.y + a.h == y => a.h += h,
                _ => out.push(Area { x, y, w, h }),
            }
        }
        out
    }

    fn draw(&self, pixels: &mut [Pixel], area: Area) {
        let width = self.size[0];
        let rows = &mut pixels[area.y * width..(area.y + area.h) * width];
        let threads = if area.w * area.h < PARALLEL {
            1
        } else {
            std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, 4))
        };
        if threads == 1 {
            return self.band(rows, area);
        }
        let step = area.h.div_ceil(threads);
        std::thread::scope(|s| {
            let mut bands = rows.chunks_mut(step * width).enumerate();
            let own = bands.next();
            for (i, band) in bands {
                let y = area.y + i * step;
                let h = band.len() / width;
                s.spawn(move || self.band(band, Area { y, h, ..area }));
            }
            if let Some((_, band)) = own {
                let h = band.len() / width;
                self.band(band, Area { h, ..area });
            }
        });
    }

    /// Draws `area` on `rows`, the whole rows of the window it covers.
    fn band(&self, rows: &mut [Pixel], area: Area) {
        let width = self.size[0];
        for row in rows.chunks_exact_mut(width) {
            row[area.x..area.x + area.w].fill(self.background);
        }
        let mut target = BufferMutRef::new(rows, width);
        let (left, top) = (area.x as i32, area.y as i32);
        let (right, bottom) = (left + area.w as i32, top + area.h as i32);
        let mut indices: Vec<u32> = Vec::new();
        let mut shapes = self.shapes.iter().peekable();
        while let Some(s) = shapes.next() {
            if s.at[0] < right && s.at[2] > left && s.at[1] < bottom && s.at[3] > top {
                indices.extend_from_slice(&self.indices[range(s)]);
            }
            if shapes.peek().is_some_and(|n| n.mesh == s.mesh) || indices.is_empty() {
                continue;
            }
            let info = &self.meshes[s.mesh as usize];
            if let Some(texture) = self.textures.get(&info.texture) {
                let mesh = Mesh {
                    vertices: self.vertices_of(s.mesh as usize),
                    indices: &indices,
                    texture,
                    clip: [
                        info.clip[0].max(left as i64),
                        info.clip[1].max(top as i64) - top as i64,
                        info.clip[2].min(right as i64),
                        info.clip[3].min(bottom as i64) - top as i64,
                    ],
                    up: top as f32,
                };
                if self.size[0] > 4096 || self.size[1] > 4096 {
                    draw_egui_mesh::<2>(self.simd, &mut target, &mesh);
                } else {
                    draw_egui_mesh::<8>(self.simd, &mut target, &mesh);
                }
            }
            indices.clear();
        }
    }
}

fn range(s: &Shape) -> Range<usize> {
    s.first as usize..(s.first + s.count) as usize
}

fn pair(a: f32, b: f32) -> u64 {
    (a.to_bits() as u64) << 32 | b.to_bits() as u64
}

fn mix(h: u64, v: u64) -> u64 {
    let m = ((h ^ v) as u128).wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C835);
    (m >> 64) as u64 ^ (m as u64).rotate_left(23) ^ h.rotate_left(7)
}

/// The rows being drawn.
struct BufferMutRef<'a> {
    data: &'a mut [Pixel],
    width: usize,
    height: usize,
}

impl<'a> BufferMutRef<'a> {
    fn new(data: &'a mut [Pixel], width: usize) -> Self {
        let height = data.len() / width;
        Self {
            data,
            width,
            height,
        }
    }

    #[inline(always)]
    fn get_mut_span(&mut self, start: usize, end: usize, y: usize) -> &mut [Pixel] {
        &mut self.data[y * self.width..][start..end]
    }

    #[inline(always)]
    fn get_mut(&mut self, x: usize, y: usize) -> &mut Pixel {
        &mut self.data[x + y * self.width]
    }
}

#[cfg(test)]
mod tests;
