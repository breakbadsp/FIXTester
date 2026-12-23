//! Zero-unsafe, multi-tier CPU software rasterizer for `egui` primitives.
//!
//! Renders directly into a `softbuffer`-compatible `0x00RRGGBB` (`u32`) pixel buffer
//! with dedicated fast paths for axis-aligned solid quads (panels, cards, table rows)
//! and axis-aligned textured quads (font glyphs), plus a general barycentric triangle
//! rasterizer for rounded corners, circles, shadows, and gradients.

use std::collections::HashMap;

use egui::epaint::{ClippedPrimitive, ImageData, ImageDelta, Mesh, Primitive, Vertex};
use egui::{Color32, ColorImage, Rect, TextureFilter, TextureId, TextureOptions, TextureWrapMode};

/// Packed `0x00RRGGBB` pixel used by `softbuffer`.
#[inline]
pub fn pack_rgb(r: u32, g: u32, b: u32) -> u32 {
    (r << 16) | (g << 8) | b
}

/// Exact rounded division by 255 for all `x` in `0..=65025` (`255 * 255`) with no division instruction.
#[inline]
fn div255(x: u32) -> u32 {
    let y = x + 128;
    (y + (y >> 8)) >> 8
}

/// Premultiplied sRGBA Source-Over blend onto an opaque `0x00RRGGBB` destination pixel.
#[inline]
fn blend_premultiplied(dst: u32, sr: u32, sg: u32, sb: u32, sa: u32) -> u32 {
    if sa == 255 {
        return pack_rgb(sr, sg, sb);
    }
    if sa == 0 && (sr | sg | sb) == 0 {
        return dst;
    }
    let inv_a = 255 - sa;
    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;
    let out_r = (sr + div255(dr * inv_a)).min(255);
    let out_g = (sg + div255(dg * inv_a)).min(255);
    let out_b = (sb + div255(db * inv_a)).min(255);
    pack_rgb(out_r, out_g, out_b)
}

/// Multiply two premultiplied gamma-space colors (matching `egui_glow`'s fragment shader).
#[inline]
fn mul_color(v: Color32, t: Color32) -> (u32, u32, u32, u32) {
    (
        div255(u32::from(v.r()) * u32::from(t.r())),
        div255(u32::from(v.g()) * u32::from(t.g())),
        div255(u32::from(v.b()) * u32::from(t.b())),
        div255(u32::from(v.a()) * u32::from(t.a())),
    )
}

#[derive(Debug)]
struct CpuTexture {
    width: usize,
    height: usize,
    pixels: Vec<Color32>,
    options: TextureOptions,
}

impl CpuTexture {
    fn from_image(image: &ColorImage, options: TextureOptions) -> Self {
        Self {
            width: image.width(),
            height: image.height(),
            pixels: image.pixels.clone(),
            options,
        }
    }

    fn patch(&mut self, pos: [usize; 2], image: &ColorImage, options: TextureOptions) {
        self.options = options;
        let [ox, oy] = pos;
        let src_w = image.width();
        let src_h = image.height();
        if ox >= self.width || oy >= self.height || src_w == 0 || src_h == 0 {
            return;
        }
        let copy_w = src_w.min(self.width - ox);
        let copy_h = src_h.min(self.height - oy);
        for row in 0..copy_h {
            let src_start = row * src_w;
            let dst_start = (oy + row) * self.width + ox;
            if src_start + copy_w <= image.pixels.len() && dst_start + copy_w <= self.pixels.len() {
                self.pixels[dst_start..dst_start + copy_w]
                    .copy_from_slice(&image.pixels[src_start..src_start + copy_w]);
            }
        }
    }

    #[inline]
    fn wrap_index(mut idx: i32, len: i32, mode: TextureWrapMode) -> usize {
        if len <= 1 {
            return 0;
        }
        let clamped = match mode {
            TextureWrapMode::ClampToEdge => idx.clamp(0, len - 1),
            TextureWrapMode::Repeat => idx.rem_euclid(len),
            TextureWrapMode::MirroredRepeat => {
                let period = len * 2;
                idx = idx.rem_euclid(period);
                if idx >= len { period - 1 - idx } else { idx }
            }
        };
        usize::try_from(clamped).unwrap_or(0)
    }

    #[inline]
    fn texel(&self, x: i32, y: i32) -> Color32 {
        let w = i32::try_from(self.width).unwrap_or(i32::MAX);
        let h = i32::try_from(self.height).unwrap_or(i32::MAX);
        let xi = Self::wrap_index(x, w, self.options.wrap_mode);
        let yi = Self::wrap_index(y, h, self.options.wrap_mode);
        self.pixels
            .get(yi * self.width + xi)
            .copied()
            .unwrap_or(Color32::WHITE)
    }

    #[inline]
    fn sample(&self, u: f32, v: f32) -> Color32 {
        if self.width == 0
            || self.height == 0
            || self.pixels.is_empty()
            || !u.is_finite()
            || !v.is_finite()
        {
            return Color32::WHITE;
        }
        #[allow(clippy::cast_precision_loss)]
        let wf = self.width as f32;
        #[allow(clippy::cast_precision_loss)]
        let hf = self.height as f32;

        if self.options.magnification == TextureFilter::Nearest {
            #[allow(clippy::cast_possible_truncation)]
            let x = (u * wf).floor() as i32;
            #[allow(clippy::cast_possible_truncation)]
            let y = (v * hf).floor() as i32;
            return self.texel(x, y);
        }

        let fx = u * wf - 0.5;
        let fy = v * hf - 0.5;
        let x0f = fx.floor();
        let y0f = fy.floor();
        if !x0f.is_finite() || !y0f.is_finite() {
            return Color32::WHITE;
        }
        let tx = fx - x0f;
        let ty = fy - y0f;
        #[allow(clippy::cast_possible_truncation)]
        let x0 = x0f as i32;
        #[allow(clippy::cast_possible_truncation)]
        let y0 = y0f as i32;

        // Exact texel center fast path (avoids 3 extra fetches for pixel-aligned glyphs).
        if tx.abs() < 1e-4 && ty.abs() < 1e-4 {
            return self.texel(x0, y0);
        }

        let x1 = x0.saturating_add(1);
        let y1 = y0.saturating_add(1);
        let c00 = self.texel(x0, y0);
        let c10 = self.texel(x1, y0);
        let c01 = self.texel(x0, y1);
        let c11 = self.texel(x1, y1);

        if c00 == c10 && c00 == c01 && c00 == c11 {
            return c00;
        }

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let wx = (tx.clamp(0.0, 1.0) * 256.0).round() as u32;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let wy = (ty.clamp(0.0, 1.0) * 256.0).round() as u32;
        let ix = 256 - wx;
        let iy = 256 - wy;

        let bilerp = |p00: u8, p10: u8, p01: u8, p11: u8| -> u8 {
            let top = u32::from(p00) * ix + u32::from(p10) * wx;
            let bot = u32::from(p01) * ix + u32::from(p11) * wx;
            let val = (top * iy + bot * wy + 32_768) >> 16;
            #[allow(clippy::cast_possible_truncation)]
            let clamped = val.min(255) as u8;
            clamped
        };

        Color32::from_rgba_premultiplied(
            bilerp(c00.r(), c10.r(), c01.r(), c11.r()),
            bilerp(c00.g(), c10.g(), c01.g(), c11.g()),
            bilerp(c00.b(), c10.b(), c01.b(), c11.b()),
            bilerp(c00.a(), c10.a(), c01.a(), c11.a()),
        )
    }

    /// True if all given UVs sample the exact same opaque white texel (e.g. `WHITE_UV`).
    #[inline]
    fn is_solid_white_uv(&self, uvs: &[egui::Pos2]) -> bool {
        let Some(first) = uvs.first() else {
            return true;
        };
        if uvs
            .iter()
            .all(|uv| (uv.x - first.x).abs() < 1e-5 && (uv.y - first.y).abs() < 1e-5)
        {
            return self.sample(first.x, first.y) == Color32::WHITE;
        }
        false
    }
}

/// CPU software rasterizer holding `egui` textures and painting clipped meshes.
#[derive(Debug, Default)]
pub struct CpuRasterizer {
    textures: HashMap<TextureId, CpuTexture>,
}

/// Integer clipping rectangle in physical pixel coordinates `[min_x..max_x, min_y..max_y)`.
#[derive(Debug, Clone, Copy)]
struct PixelClip {
    min_x: usize,
    min_y: usize,
    max_x: usize,
    max_y: usize,
}

impl PixelClip {
    fn from_egui(clip_rect: Rect, ppp: f32, width: usize, height: usize) -> Option<Self> {
        #[allow(clippy::cast_precision_loss)]
        let wf = width as f32;
        #[allow(clippy::cast_precision_loss)]
        let hf = height as f32;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let min_x = (clip_rect.min.x * ppp).round().clamp(0.0, wf) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let min_y = (clip_rect.min.y * ppp).round().clamp(0.0, hf) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let max_x = (clip_rect.max.x * ppp).round().clamp(0.0, wf) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let max_y = (clip_rect.max.y * ppp).round().clamp(0.0, hf) as usize;
        (min_x < max_x && min_y < max_y).then_some(Self {
            min_x,
            min_y,
            max_x,
            max_y,
        })
    }
}

impl CpuRasterizer {
    pub fn apply_textures_delta(&mut self, delta: &mut egui::TexturesDelta) {
        for (id, image_deltas) in delta.set.drain() {
            for image_delta in image_deltas {
                self.set_texture(id, &image_delta);
            }
        }
    }

    pub fn free_textures(&mut self, delta: &mut egui::TexturesDelta) {
        for id in delta.free.drain() {
            self.textures.remove(&id);
        }
    }

    fn set_texture(&mut self, id: TextureId, delta: &ImageDelta) {
        let ImageData::Color(image) = &delta.image;
        if let Some(pos) = delta.pos
            && let Some(existing) = self.textures.get_mut(&id)
        {
            existing.patch(pos, image, delta.options);
            return;
        }
        self.textures
            .insert(id, CpuTexture::from_image(image, delta.options));
    }

    /// Clear `target` to `clear_color` and rasterize all `primitives` directly into it.
    pub fn paint(
        &self,
        target: &mut [u32],
        width: usize,
        height: usize,
        pixels_per_point: f32,
        clear_color: Color32,
        primitives: &[ClippedPrimitive],
    ) {
        if width == 0 || height == 0 || target.len() < width.saturating_mul(height) {
            return;
        }
        let clear = pack_rgb(
            u32::from(clear_color.r()),
            u32::from(clear_color.g()),
            u32::from(clear_color.b()),
        );
        target[..width * height].fill(clear);

        for ClippedPrimitive {
            clip_rect,
            primitive,
        } in primitives
        {
            let Primitive::Mesh(mesh) = primitive else {
                continue;
            };
            let Some(clip) = PixelClip::from_egui(*clip_rect, pixels_per_point, width, height)
            else {
                continue;
            };
            self.paint_mesh(target, width, pixels_per_point, clip, mesh);
        }
    }

    fn paint_mesh(&self, target: &mut [u32], width: usize, ppp: f32, clip: PixelClip, mesh: &Mesh) {
        if mesh.indices.len() < 3 || mesh.vertices.is_empty() {
            return;
        }
        let texture = self.textures.get(&mesh.texture_id);
        let indices = &mesh.indices;
        let vertices = &mesh.vertices;
        let mut cursor = 0;

        while cursor + 2 < indices.len() {
            // Try fast-path pair of triangles forming an axis-aligned rectangle (solid or textured).
            if cursor + 5 < indices.len()
                && let Some(quad) = detect_axis_aligned_quad(vertices, &indices[cursor..cursor + 6])
            {
                draw_axis_aligned_quad(target, width, ppp, clip, &quad, texture);
                cursor += 6;
                continue;
            }

            let Some(&v0) = vertices.get(indices[cursor] as usize) else {
                cursor += 3;
                continue;
            };
            let Some(&v1) = vertices.get(indices[cursor + 1] as usize) else {
                cursor += 3;
                continue;
            };
            let Some(&v2) = vertices.get(indices[cursor + 2] as usize) else {
                cursor += 3;
                continue;
            };
            draw_triangle(target, width, ppp, clip, v0, v1, v2, texture);
            cursor += 3;
        }
    }
}

/// Convert a `0x00RRGGBB` framebuffer into an `egui::ColorImage` for screenshot capture.
pub fn buffer_to_color_image(buffer: &[u32], width: usize, height: usize) -> ColorImage {
    let total = width.saturating_mul(height).min(buffer.len());
    let mut pixels = Vec::with_capacity(total);
    for &px in &buffer[..total] {
        #[allow(clippy::cast_possible_truncation)]
        let r = ((px >> 16) & 0xFF) as u8;
        #[allow(clippy::cast_possible_truncation)]
        let g = ((px >> 8) & 0xFF) as u8;
        #[allow(clippy::cast_possible_truncation)]
        let b = (px & 0xFF) as u8;
        pixels.push(Color32::from_rgb(r, g, b));
    }
    #[allow(clippy::cast_precision_loss)]
    let source_size = egui::vec2(width as f32, height as f32);
    ColorImage {
        size: [width, height],
        source_size,
        pixels,
    }
}

struct AxisQuad {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    u0: f32,
    v0: f32,
    u1: f32,
    v1: f32,
    color: Color32,
    uniform_uv: bool,
}

/// Detects whether 6 indices (2 triangles) form an axis-aligned rectangle with uniform
/// vertex color and axis-aligned (or constant) UVs.
fn detect_axis_aligned_quad(vertices: &[Vertex], idx: &[u32]) -> Option<AxisQuad> {
    if idx.len() < 6 {
        return None;
    }
    let mut pts = [Vertex::default(); 6];
    for (slot, &i) in pts.iter_mut().zip(idx.iter()) {
        let v = *vertices.get(i as usize)?;
        if !v.pos.x.is_finite()
            || !v.pos.y.is_finite()
            || !v.uv.x.is_finite()
            || !v.uv.y.is_finite()
        {
            return None;
        }
        *slot = v;
    }

    let color = pts[0].color;
    if pts[1..].iter().any(|v| v.color != color) {
        return None;
    }

    let (min_x, min_y, max_x, max_y) = quad_bounds(&pts)?;
    let [top_left_uv, top_right_uv, bot_left_uv, bot_right_uv] =
        quad_corner_uvs(&pts, min_x, min_y, max_x, max_y)?;

    // Check axis-aligned UVs: u depends only on x, v depends only on y.
    if !((top_left_uv.x - bot_left_uv.x).abs() <= 1e-5
        && (top_right_uv.x - bot_right_uv.x).abs() <= 1e-5
        && (top_left_uv.y - top_right_uv.y).abs() <= 1e-5
        && (bot_left_uv.y - bot_right_uv.y).abs() <= 1e-5)
    {
        return None;
    }

    let uniform_uv = (top_left_uv.x - top_right_uv.x).abs() < 1e-5
        && (top_left_uv.y - bot_left_uv.y).abs() < 1e-5;
    Some(AxisQuad {
        min_x,
        min_y,
        max_x,
        max_y,
        u0: top_left_uv.x,
        v0: top_left_uv.y,
        u1: bot_right_uv.x,
        v1: bot_right_uv.y,
        color,
        uniform_uv,
    })
}

fn quad_bounds(pts: &[Vertex; 6]) -> Option<(f32, f32, f32, f32)> {
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for v in pts {
        min_x = min_x.min(v.pos.x);
        max_x = max_x.max(v.pos.x);
        min_y = min_y.min(v.pos.y);
        max_y = max_y.max(v.pos.y);
    }
    if max_x - min_x <= 1e-4 || max_y - min_y <= 1e-4 {
        return None;
    }
    Some((min_x, min_y, max_x, max_y))
}

fn quad_corner_uvs(
    pts: &[Vertex; 6],
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
) -> Option<[egui::Pos2; 4]> {
    let eps = 1e-4;
    let mut corners: [Option<egui::Pos2>; 4] = [None; 4];
    let mut tri_masks = [0u8; 2];
    for (k, v) in pts.iter().enumerate() {
        let on_min_x = (v.pos.x - min_x).abs() <= eps;
        let on_max_x = (v.pos.x - max_x).abs() <= eps;
        let on_min_y = (v.pos.y - min_y).abs() <= eps;
        let on_max_y = (v.pos.y - max_y).abs() <= eps;
        if (!on_min_x && !on_max_x) || (!on_min_y && !on_max_y) {
            return None;
        }
        let c = usize::from(on_max_x) | (usize::from(on_max_y) << 1);
        if let Some(prev_uv) = corners[c]
            && ((prev_uv.x - v.uv.x).abs() > 1e-5 || (prev_uv.y - v.uv.y).abs() > 1e-5)
        {
            return None;
        }
        corners[c] = Some(v.uv);
        tri_masks[k / 3] |= 1u8 << c;
    }

    if tri_masks[0].count_ones() != 3
        || tri_masks[1].count_ones() != 3
        || tri_masks[0] == tri_masks[1]
        || (tri_masks[0] | tri_masks[1]) != 0b1111
    {
        return None;
    }

    Some([corners[0]?, corners[1]?, corners[2]?, corners[3]?])
}

#[derive(Clone, Copy)]
struct PixelRect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

fn draw_axis_aligned_quad(
    target: &mut [u32],
    width: usize,
    ppp: f32,
    clip: PixelClip,
    quad: &AxisQuad,
    texture: Option<&CpuTexture>,
) {
    if quad.color == Color32::TRANSPARENT {
        return;
    }
    let px_min_x = quad.min_x * ppp;
    let px_min_y = quad.min_y * ppp;
    let px_max_x = quad.max_x * ppp;
    let px_max_y = quad.max_y * ppp;

    #[allow(clippy::cast_precision_loss)]
    let x0_f = (px_min_x - 0.5).ceil().max(clip.min_x as f32);
    #[allow(clippy::cast_precision_loss)]
    let y0_f = (px_min_y - 0.5).ceil().max(clip.min_y as f32);
    #[allow(clippy::cast_precision_loss)]
    let x1_f = (px_max_x - 0.5).ceil().min(clip.max_x as f32);
    #[allow(clippy::cast_precision_loss)]
    let y1_f = (px_max_y - 0.5).ceil().min(clip.max_y as f32);

    if x0_f >= x1_f || y0_f >= y1_f {
        return;
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let rect = PixelRect {
        x0: x0_f as usize,
        y0: y0_f as usize,
        x1: x1_f as usize,
        y1: y1_f as usize,
    };

    // Fast Path 1: Solid color quad (no texture sampling per pixel).
    if quad.uniform_uv || texture.is_none() {
        let tex_color = texture.map_or(Color32::WHITE, |tex| tex.sample(quad.u0, quad.v0));
        fill_solid_rect(target, width, rect, mul_color(quad.color, tex_color));
        return;
    }

    let Some(tex) = texture else {
        return;
    };

    let du = (quad.u1 - quad.u0) / (px_max_x - px_min_x);
    let dv = (quad.v1 - quad.v0) / (px_max_y - px_min_y);
    #[allow(clippy::cast_precision_loss)]
    let u_row_start = quad.u0 + (rect.x0 as f32 + 0.5 - px_min_x) * du;
    #[allow(clippy::cast_precision_loss)]
    let v_start = quad.v0 + (rect.y0 as f32 + 0.5 - px_min_y) * dv;

    // Fast Path 2a: 1:1 pixel-aligned glyph/atlas blit (direct slice read, zero float per pixel).
    if try_blit_aligned_glyph(
        target,
        width,
        rect,
        tex,
        quad.color,
        u_row_start,
        v_start,
        du,
        dv,
    ) {
        return;
    }

    // Fast Path 2b: General axis-aligned scaled/filtered textured quad.
    let vc = quad.color;
    let mut v = v_start;
    for y in rect.y0..rect.y1 {
        let row = y * width;
        let mut u = u_row_start;
        for px in &mut target[row + rect.x0..row + rect.x1] {
            let tex_px = tex.sample(u, v);
            if tex_px != Color32::TRANSPARENT {
                let (sr, sg, sb, sa) = mul_color(vc, tex_px);
                *px = blend_premultiplied(*px, sr, sg, sb, sa);
            }
            u += du;
        }
        v += dv;
    }
}

fn fill_solid_rect(target: &mut [u32], width: usize, rect: PixelRect, color: (u32, u32, u32, u32)) {
    let (sr, sg, sb, sa) = color;
    if sa == 0 && (sr | sg | sb) == 0 {
        return;
    }
    if sa == 255 {
        let packed = pack_rgb(sr, sg, sb);
        for y in rect.y0..rect.y1 {
            let row = y * width;
            target[row + rect.x0..row + rect.x1].fill(packed);
        }
        return;
    }
    let inv_a = 255 - sa;
    for y in rect.y0..rect.y1 {
        let row = y * width;
        for px in &mut target[row + rect.x0..row + rect.x1] {
            let dst = *px;
            let dr = (dst >> 16) & 0xFF;
            let dg = (dst >> 8) & 0xFF;
            let db = dst & 0xFF;
            let out_r = (sr + div255(dr * inv_a)).min(255);
            let out_g = (sg + div255(dg * inv_a)).min(255);
            let out_b = (sb + div255(db * inv_a)).min(255);
            *px = pack_rgb(out_r, out_g, out_b);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_blit_aligned_glyph(
    target: &mut [u32],
    width: usize,
    rect: PixelRect,
    tex: &CpuTexture,
    vc: Color32,
    u_start: f32,
    v_start: f32,
    du: f32,
    dv: f32,
) -> bool {
    #[allow(clippy::cast_precision_loss)]
    let atlas_w = tex.width as f32;
    #[allow(clippy::cast_precision_loss)]
    let atlas_h = tex.height as f32;
    if tex.options.wrap_mode != TextureWrapMode::ClampToEdge
        || tex.pixels.len() < tex.width.saturating_mul(tex.height)
        || !u_start.is_finite()
        || !v_start.is_finite()
        || !du.is_finite()
        || !dv.is_finite()
        || !((du * atlas_w - 1.0).abs() < 1e-3 && (dv * atlas_h - 1.0).abs() < 1e-3)
    {
        return false;
    }
    let tex_col = u_start * atlas_w - 0.5;
    let tex_row = v_start * atlas_h - 0.5;
    if !(tex_col.is_finite()
        && tex_row.is_finite()
        && (tex_col - tex_col.round()).abs() < 1e-2
        && (tex_row - tex_row.round()).abs() < 1e-2)
    {
        return false;
    }
    #[allow(clippy::cast_possible_truncation)]
    let tx0 = tex_col.round() as i32;
    #[allow(clippy::cast_possible_truncation)]
    let ty0 = tex_row.round() as i32;
    let span_x = rect.x1 - rect.x0;
    let span_y = rect.y1 - rect.y0;
    let (Ok(src_x), Ok(src_y)) = (usize::try_from(tx0), usize::try_from(ty0)) else {
        return false;
    };
    if src_x.saturating_add(span_x) > tex.width || src_y.saturating_add(span_y) > tex.height {
        return false;
    }
    for dy in 0..span_y {
        let dst_row = (rect.y0 + dy) * width + rect.x0;
        let src_row = (src_y + dy) * tex.width + src_x;
        let dst_slice = &mut target[dst_row..dst_row + span_x];
        let src_slice = &tex.pixels[src_row..src_row + span_x];
        for (dst, &tex_px) in dst_slice.iter_mut().zip(src_slice.iter()) {
            if tex_px == Color32::TRANSPARENT {
                continue;
            }
            let (sr, sg, sb, sa) = mul_color(vc, tex_px);
            *dst = blend_premultiplied(*dst, sr, sg, sb, sa);
        }
    }
    true
}

#[inline]
fn edge_fn(ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32) -> f32 {
    (px - ax) * (by - ay) - (py - ay) * (bx - ax)
}

#[inline]
fn is_top_left(ax: f32, ay: f32, bx: f32, by: f32) -> bool {
    ((ay - by).abs() < 1e-6 && bx < ax) || (by > ay)
}

/// The pixels of a row of `len` that can be inside a triangle, with a pixel to spare at each
/// end. `edges` holds the value of each edge function at pixel 0 and its step per pixel. A
/// rounded box is a fan of slivers whose bounding boxes each cover the whole box, so testing
/// only this span is what makes a large rounded panel cheap.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn row_span(edges: [(f32, f32); 3], len: usize) -> std::ops::Range<usize> {
    let (mut start, mut end) = (0, len);
    for (at_zero, step) in edges {
        // A float that is out of range saturates in the cast.
        let zero = -at_zero / step;
        if step > 0.0 {
            start = start.max((zero - 1.0) as usize);
        } else if step < 0.0 {
            end = end.min((zero + 2.0) as usize);
        } else if at_zero < 0.0 {
            return 0..0;
        }
    }
    start.min(end)..end
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::similar_names
)]
fn draw_triangle(
    target: &mut [u32],
    width: usize,
    ppp: f32,
    clip: PixelClip,
    v0: Vertex,
    mut v1: Vertex,
    mut v2: Vertex,
    texture: Option<&CpuTexture>,
) {
    let x0 = v0.pos.x * ppp;
    let y0 = v0.pos.y * ppp;
    let mut x1 = v1.pos.x * ppp;
    let mut y1 = v1.pos.y * ppp;
    let mut x2 = v2.pos.x * ppp;
    let mut y2 = v2.pos.y * ppp;
    if !(x0.is_finite()
        && y0.is_finite()
        && x1.is_finite()
        && y1.is_finite()
        && x2.is_finite()
        && y2.is_finite())
    {
        return;
    }

    let mut area = edge_fn(x0, y0, x1, y1, x2, y2);
    if !area.is_finite() || area.abs() < 1e-6 {
        return;
    }
    if area < 0.0 {
        std::mem::swap(&mut v1, &mut v2);
        std::mem::swap(&mut x1, &mut x2);
        std::mem::swap(&mut y1, &mut y2);
        area = -area;
    }

    #[allow(clippy::cast_precision_loss)]
    let min_x_f = x0.min(x1).min(x2).floor().max(clip.min_x as f32);
    #[allow(clippy::cast_precision_loss)]
    let min_y_f = y0.min(y1).min(y2).floor().max(clip.min_y as f32);
    #[allow(clippy::cast_precision_loss)]
    let max_x_f = x0.max(x1).max(x2).ceil().min(clip.max_x as f32);
    #[allow(clippy::cast_precision_loss)]
    let max_y_f = y0.max(y1).max(y2).ceil().min(clip.max_y as f32);

    if min_x_f >= max_x_f || min_y_f >= max_y_f {
        return;
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let min_x = min_x_f as usize;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let min_y = min_y_f as usize;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let max_x = max_x_f as usize;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let max_y = max_y_f as usize;

    let inv_area = 1.0 / area;

    // Edge equation increments: E(x, y) = (x - ax)*(by - ay) - (y - ay)*(bx - ax)
    let a12 = y2 - y1;
    let b12 = x1 - x2;
    let a20 = y0 - y2;
    let b20 = x2 - x0;
    let a01 = y1 - y0;
    let b01 = x0 - x1;

    let bias0 = if is_top_left(x1, y1, x2, y2) {
        0.0
    } else {
        -1e-4
    };
    let bias1 = if is_top_left(x2, y2, x0, y0) {
        0.0
    } else {
        -1e-4
    };
    let bias2 = if is_top_left(x0, y0, x1, y1) {
        0.0
    } else {
        -1e-4
    };

    #[allow(clippy::cast_precision_loss)]
    let start_x = min_x as f32 + 0.5;
    #[allow(clippy::cast_precision_loss)]
    let start_y = min_y as f32 + 0.5;

    let mut w0_row = edge_fn(x1, y1, x2, y2, start_x, start_y) + bias0;
    let mut w1_row = edge_fn(x2, y2, x0, y0, start_x, start_y) + bias1;
    let mut w2_row = edge_fn(x0, y0, x1, y1, start_x, start_y) + bias2;

    let flat_color = v0.color == v1.color && v0.color == v2.color;
    let solid_white_tex = texture.is_none_or(|tex| tex.is_solid_white_uv(&[v0.uv, v1.uv, v2.uv]));

    // Fast path for flat-colored untextured triangles (rounded corners, circles, beacons).
    if flat_color && solid_white_tex {
        let c = v0.color;
        if c == Color32::TRANSPARENT {
            return;
        }
        let sr = u32::from(c.r());
        let sg = u32::from(c.g());
        let sb = u32::from(c.b());
        let sa = u32::from(c.a());
        for y in min_y..max_y {
            let edges = [(w0_row, a12), (w1_row, a20), (w2_row, a01)];
            let span = row_span(edges, max_x - min_x);
            if sa == 255 {
                // A triangle is convex, so its pixels in a row are one run.
                #[allow(clippy::cast_precision_loss)]
                let inside = |at: &usize| {
                    edges
                        .iter()
                        .all(|(at_zero, step)| at_zero + step * *at as f32 >= 0.0)
                };
                if let (Some(first), Some(last)) =
                    (span.clone().find(inside), span.rev().find(inside))
                {
                    let row = y * width + min_x;
                    target[row + first..=row + last].fill(pack_rgb(sr, sg, sb));
                }
                w0_row += b12;
                w1_row += b20;
                w2_row += b01;
                continue;
            }
            #[allow(clippy::cast_precision_loss)]
            let skipped = span.start as f32;
            let mut w0 = w0_row + a12 * skipped;
            let mut w1 = w1_row + a20 * skipped;
            let mut w2 = w2_row + a01 * skipped;
            let row = y * width + min_x;
            for px in &mut target[row + span.start..row + span.end] {
                if w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 {
                    *px = blend_premultiplied(*px, sr, sg, sb, sa);
                }
                w0 += a12;
                w1 += a20;
                w2 += a01;
            }
            w0_row += b12;
            w1_row += b20;
            w2_row += b01;
        }
        return;
    }

    // General path: smooth vertex colors and/or textured triangles.
    let c0 = [
        f32::from(v0.color.r()),
        f32::from(v0.color.g()),
        f32::from(v0.color.b()),
        f32::from(v0.color.a()),
    ];
    let c1 = [
        f32::from(v1.color.r()),
        f32::from(v1.color.g()),
        f32::from(v1.color.b()),
        f32::from(v1.color.a()),
    ];
    let c2 = [
        f32::from(v2.color.r()),
        f32::from(v2.color.g()),
        f32::from(v2.color.b()),
        f32::from(v2.color.a()),
    ];

    for y in min_y..max_y {
        let edges = [(w0_row, a12), (w1_row, a20), (w2_row, a01)];
        let span = row_span(edges, max_x - min_x);
        #[allow(clippy::cast_precision_loss)]
        let skipped = span.start as f32;
        let mut w0 = w0_row + a12 * skipped;
        let mut w1 = w1_row + a20 * skipped;
        let mut w2 = w2_row + a01 * skipped;
        let row = y * width + min_x;
        for px in &mut target[row + span.start..row + span.end] {
            if w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 {
                let l0 = (w0 - bias0) * inv_area;
                let l1 = (w1 - bias1) * inv_area;
                let l2 = (w2 - bias2) * inv_area;

                let vc = if flat_color {
                    v0.color
                } else {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let r = (l0 * c0[0] + l1 * c1[0] + l2 * c2[0])
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let g = (l0 * c0[1] + l1 * c1[1] + l2 * c2[1])
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let b = (l0 * c0[2] + l1 * c1[2] + l2 * c2[2])
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let a = (l0 * c0[3] + l1 * c1[3] + l2 * c2[3])
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    Color32::from_rgba_premultiplied(r, g, b, a)
                };

                let tex_px = if solid_white_tex {
                    Color32::WHITE
                } else if let Some(tex) = texture {
                    let u = l0 * v0.uv.x + l1 * v1.uv.x + l2 * v2.uv.x;
                    let v = l0 * v0.uv.y + l1 * v1.uv.y + l2 * v2.uv.y;
                    tex.sample(u, v)
                } else {
                    Color32::WHITE
                };

                let (sr, sg, sb, sa) = mul_color(vc, tex_px);
                *px = blend_premultiplied(*px, sr, sg, sb, sa);
            }
            w0 += a12;
            w1 += a20;
            w2 += a01;
        }
        w0_row += b12;
        w1_row += b20;
        w2_row += b01;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use egui::{Pos2, pos2};

    fn solid_white_atlas() -> CpuRasterizer {
        let mut raster = CpuRasterizer::default();
        let img = ColorImage::new([4, 4], vec![Color32::WHITE; 16]);
        raster.set_texture(
            TextureId::default(),
            &ImageDelta::full(img, TextureOptions::LINEAR),
        );
        raster
    }

    #[test]
    fn div255_is_exact_across_full_product_domain() {
        for a in 0..=255u32 {
            for b in 0..=255u32 {
                assert_eq!(div255(a * b), (a * b + 127) / 255, "mismatch at {a}*{b}");
            }
        }
    }

    #[test]
    fn opaque_and_translucent_solid_quads_respect_clip_rect() {
        let raster = solid_white_atlas();
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(
            Rect::from_min_max(pos2(2.0, 2.0), pos2(10.0, 10.0)),
            Color32::from_rgb(16, 185, 129),
        );
        mesh.add_colored_rect(
            Rect::from_min_max(pos2(4.0, 4.0), pos2(8.0, 8.0)),
            Color32::from_rgba_unmultiplied(255, 0, 0, 128),
        );

        let mut buf = vec![0u32; 16 * 16];
        raster.paint(
            &mut buf,
            16,
            16,
            1.0,
            Color32::from_rgb(12, 14, 15),
            &[ClippedPrimitive {
                clip_rect: Rect::from_min_max(pos2(3.0, 3.0), pos2(9.0, 9.0)),
                primitive: Primitive::Mesh(mesh),
            }],
        );

        // Outside clip rect remains clear color.
        assert_eq!(buf[2 * 16 + 2], pack_rgb(12, 14, 15));
        // Inside first quad & clip rect, outside overlay = emerald.
        assert_eq!(buf[3 * 16 + 3], pack_rgb(16, 185, 129));
        // Inside translucent red overlay = blended emerald + red.
        let blended = buf[5 * 16 + 5];
        assert!(((blended >> 16) & 0xFF) > 120);
        assert!(((blended >> 8) & 0xFF) > 80);
    }

    #[test]
    fn textured_glyph_quad_blits_1_to_1_and_skips_transparent() {
        let mut raster = CpuRasterizer::default();
        let mut pixels = vec![Color32::TRANSPARENT; 4 * 4];
        pixels[4 + 1] = Color32::WHITE;
        pixels[2 * 4 + 2] = Color32::from_white_alpha(128);
        let img = ColorImage::new([4, 4], pixels);
        raster.set_texture(
            TextureId::default(),
            &ImageDelta::full(img, TextureOptions::LINEAR),
        );

        let mut mesh = Mesh::default();
        mesh.add_rect_with_uv(
            Rect::from_min_max(pos2(2.0, 2.0), pos2(6.0, 6.0)),
            Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
            Color32::from_rgb(0, 200, 100),
        );

        let mut buf = vec![0u32; 8 * 8];
        raster.paint(
            &mut buf,
            8,
            8,
            1.0,
            Color32::BLACK,
            &[ClippedPrimitive {
                clip_rect: Rect::from_min_max(Pos2::ZERO, pos2(8.0, 8.0)),
                primitive: Primitive::Mesh(mesh),
            }],
        );

        assert_eq!(buf[2 * 8 + 2], 0);
        assert_eq!(buf[3 * 8 + 3], pack_rgb(0, 200, 100));
        let half = buf[4 * 8 + 4];
        assert!((95..=105).contains(&((half >> 8) & 0xFF)));
    }

    #[test]
    fn general_triangle_rasterizes_without_panicking_at_bounds() {
        let raster = solid_white_atlas();
        let mut mesh = Mesh::default();
        let color = Color32::from_rgb(240, 160, 40);
        mesh.vertices = vec![
            Vertex {
                pos: pos2(1.0, 1.0),
                uv: Pos2::ZERO,
                color,
            },
            Vertex {
                pos: pos2(14.0, 2.0),
                uv: Pos2::ZERO,
                color,
            },
            Vertex {
                pos: pos2(7.0, 14.0),
                uv: Pos2::ZERO,
                color,
            },
        ];
        mesh.indices = vec![0, 1, 2];

        let mut buf = vec![0u32; 16 * 16];
        raster.paint(
            &mut buf,
            16,
            16,
            1.0,
            Color32::BLACK,
            &[ClippedPrimitive {
                clip_rect: Rect::from_min_max(Pos2::ZERO, pos2(16.0, 16.0)),
                primitive: Primitive::Mesh(mesh),
            }],
        );

        assert_eq!(buf[5 * 16 + 7], pack_rgb(240, 160, 40));
        assert_eq!(buf[0], 0);
    }

    #[test]
    fn a_triangle_paints_every_pixel_inside_it_and_none_outside() {
        // A small generator: the shapes only need to vary in slope, size, and winding.
        let mut seed = 7_u32;
        let mut next = |limit: f32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            #[allow(clippy::cast_precision_loss)]
            let unit = (seed >> 8) as f32 / 16_777_216.0;
            unit * limit * 1.5 - limit * 0.25
        };
        let (width, height) = (64_usize, 48_usize);
        for case in 0..3000 {
            // Every third triangle is a sliver, as in the fan of a rounded box.
            let a = (next(64.0), next(48.0));
            let b = (next(64.0), next(48.0));
            let c = if case % 3 == 0 {
                (b.0 + 1.5, b.1 + 0.5)
            } else {
                (next(64.0), next(48.0))
            };
            for flat in [true, false] {
                let mut mesh = Mesh::default();
                for (index, (x, y)) in [a, b, c].into_iter().enumerate() {
                    let green = if flat || index > 0 { 255 } else { 254 };
                    mesh.colored_vertex(pos2(x, y), Color32::from_rgb(255, green, 255));
                }
                mesh.add_triangle(0, 1, 2);
                let mut buf = vec![0_u32; width * height];
                solid_white_atlas().paint(
                    &mut buf,
                    width,
                    height,
                    1.0,
                    Color32::BLACK,
                    &[ClippedPrimitive {
                        clip_rect: Rect::EVERYTHING,
                        primitive: Primitive::Mesh(mesh),
                    }],
                );
                let area = edge_fn(a.0, a.1, b.0, b.1, c.0, c.1);
                if area.abs() < 0.01 {
                    continue;
                }
                for (index, &pixel) in buf.iter().enumerate() {
                    #[allow(clippy::cast_precision_loss)]
                    let at = ((index % width) as f32 + 0.5, (index / width) as f32 + 0.5);
                    let depth = [(a, b), (b, c), (c, a)]
                        .into_iter()
                        .map(|(p, q)| edge_fn(p.0, p.1, q.0, q.1, at.0, at.1) * area.signum())
                        .fold(f32::INFINITY, f32::min);
                    // Pixels within rounding error of an edge can go either way.
                    if depth.abs() > 0.02 {
                        assert_eq!(pixel != 0, depth > 0.0, "case {case} at {at:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn partial_texture_delta_updates_subrect_safely() {
        let mut raster = solid_white_atlas();
        let patch = ColorImage::new([2, 2], vec![Color32::from_rgb(10, 20, 30); 4]);
        raster.set_texture(
            TextureId::default(),
            &ImageDelta::partial([1, 2], patch, TextureOptions::NEAREST),
        );

        let tex = raster.textures.get(&TextureId::default()).unwrap();
        assert_eq!(tex.texel(0, 0), Color32::WHITE);
        assert_eq!(tex.texel(1, 2), Color32::from_rgb(10, 20, 30));
        assert_eq!(tex.texel(2, 3), Color32::from_rgb(10, 20, 30));
    }

    #[test]
    fn real_egui_workspace_frame_rasterizes_cleanly_across_resizes_and_hidpi() {
        use std::collections::HashSet;

        let ctx = egui::Context::default();
        crate::ui::style(&ctx);
        let mut raster = CpuRasterizer::default();

        for (w, h, ppp) in [
            (0usize, 0usize, 1.0f32),
            (1, 1, 1.0),
            (1280, 800, 1.0),
            (1920, 1080, 1.0),
            (1280, 800, 1.5),
        ] {
            #[allow(clippy::cast_precision_loss)]
            let raw_input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2((w.max(1) as f32) / ppp, (h.max(1) as f32) / ppp),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.heading("FIXTester CPU Rasterizer");
                    ui.horizontal(|ui| {
                        let _ = ui.button("Connect");
                        let _ = ui.button("New Order");
                        ui.label("Buy 100 AAPL @ 190.50");
                    });
                });
            });
            raster.apply_textures_delta(&mut output.textures_delta);
            let primitives = ctx.tessellate(output.shapes, ppp);
            let mut buf = vec![0u32; w * h];
            let clear = ctx.global_style().visuals.panel_fill;
            raster.paint(&mut buf, w, h, ppp, clear, &primitives);
            raster.free_textures(&mut output.textures_delta);

            if w >= 1280 {
                let unique: HashSet<u32> = buf.iter().copied().collect();
                assert!(
                    unique.len() > 16,
                    "expected rich rendered UI colors at {w}x{h}@{ppp}, got {}",
                    unique.len()
                );
                let img = buffer_to_color_image(&buf, w, h);
                assert_eq!(img.size, [w, h]);
            }
        }
    }

    #[test]
    fn non_finite_and_extreme_coordinates_never_panic() {
        let raster = solid_white_atlas();
        let mut mesh = Mesh::default();
        let color = Color32::WHITE;
        mesh.vertices = vec![
            Vertex {
                pos: pos2(f32::NAN, 1.0),
                uv: pos2(f32::INFINITY, f32::NEG_INFINITY),
                color,
            },
            Vertex {
                pos: pos2(10.0, f32::INFINITY),
                uv: pos2(1e30, 1e30),
                color,
            },
            Vertex {
                pos: pos2(2.0, 10.0),
                uv: pos2(f32::NAN, 0.5),
                color,
            },
            Vertex {
                pos: pos2(1.0, 1.0),
                uv: pos2(1e30, 1e30),
                color,
            },
            Vertex {
                pos: pos2(12.0, 1.0),
                uv: pos2(1e30, 1e30),
                color,
            },
            Vertex {
                pos: pos2(6.0, 12.0),
                uv: pos2(1e30, 1e30),
                color,
            },
        ];
        mesh.indices = vec![0, 1, 2, 3, 4, 5];

        let mut buf = vec![0u32; 16 * 16];
        raster.paint(
            &mut buf,
            16,
            16,
            1.0,
            Color32::BLACK,
            &[ClippedPrimitive {
                clip_rect: Rect::from_min_max(Pos2::ZERO, pos2(16.0, 16.0)),
                primitive: Primitive::Mesh(mesh),
            }],
        );
    }
}
