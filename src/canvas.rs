//! A tiny RGB raster with just the drawing the minimap and screenshots need.

use crate::font5x7;

/// an RGB color plus alpha, 255 being opaque
pub type Rgba = [u8; 4];

pub struct Canvas {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)] // canvases are at most a few thousand pixels across
impl Canvas {
    pub fn new(width: usize, height: usize, background: [u8; 3]) -> Self {
        Self {
            width,
            height,
            pixels: background.repeat(width * height),
        }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// blend `color` over the pixel at `x`, `y` with `coverage` (0 to 1) of its alpha
    fn blend(&mut self, x: i64, y: i64, color: Rgba, coverage: f32) {
        let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) else {
            return;
        };
        if x >= self.width || y >= self.height {
            return;
        }
        let alpha = coverage.clamp(0.0, 1.0) * f32::from(color[3]) / 255.0;
        if alpha <= 0.0 {
            return;
        }
        let i = (y * self.width + x) * 3;
        for (pixel, &target) in self.pixels[i..i + 3].iter_mut().zip(&color[..3]) {
            let old = f32::from(*pixel);
            *pixel = (old + (f32::from(target) - old) * alpha).round() as u8;
        }
    }

    /// fill the rectangle from `x0`, `y0` to `x1`, `y1`, with partial edge pixels blended
    pub fn rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Rgba) {
        let (x0, x1) = (x0.min(x1).max(0.0), x0.max(x1).min(self.width as f32));
        let (y0, y1) = (y0.min(y1).max(0.0), y0.max(y1).min(self.height as f32));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for y in y0.floor() as i64..y1.ceil() as i64 {
            let cover_y = (y1.min(y as f32 + 1.0) - y0.max(y as f32)).max(0.0);
            for x in x0.floor() as i64..x1.ceil() as i64 {
                let cover_x = (x1.min(x as f32 + 1.0) - x0.max(x as f32)).max(0.0);
                self.blend(x, y, color, cover_x * cover_y);
            }
        }
    }

    /// an anti-aliased filled circle
    pub fn disc(&mut self, cx: f32, cy: f32, radius: f32, color: Rgba) {
        let r = radius.ceil() as i64 + 1;
        let (x0, y0) = (cx.floor() as i64, cy.floor() as i64);
        for y in y0 - r..=y0 + r {
            for x in x0 - r..=x0 + r {
                let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
                let distance = (dx * dx + dy * dy).sqrt();
                self.blend(x, y, color, radius + 0.5 - distance);
            }
        }
    }

    /// an anti-aliased circle outline of `width` centered on `radius`
    pub fn ring(&mut self, cx: f32, cy: f32, radius: f32, width: f32, color: Rgba) {
        let outer = radius + width / 2.0;
        let inner = radius - width / 2.0;
        let r = outer.ceil() as i64 + 1;
        let (x0, y0) = (cx.floor() as i64, cy.floor() as i64);
        for y in y0 - r..=y0 + r {
            for x in x0 - r..=x0 + r {
                let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
                let distance = (dx * dx + dy * dy).sqrt();
                let coverage = (outer + 0.5 - distance).min(distance - inner + 0.5);
                self.blend(x, y, color, coverage);
            }
        }
    }

    /// an anti-aliased butt-capped line segment of any orientation, clipped to the canvas
    pub fn segment(&mut self, from: (f32, f32), to: (f32, f32), width: f32, color: Rgba) {
        if color[3] == 0 || width <= 0.0 {
            return;
        }
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let len = dx.hypot(dy);
        if !len.is_finite() || len <= f32::EPSILON {
            return;
        }
        let (ux, uy) = (dx / len, dy / len);
        let half_w = width / 2.0;
        let reach = half_w + 1.5;
        let min_x = (from.0.min(to.0) - reach).floor().max(0.0) as i64;
        let max_x = (from.0.max(to.0) + reach).ceil().min(self.width as f32) as i64;
        let min_y = (from.1.min(to.1) - reach).floor().max(0.0) as i64;
        let max_y = (from.1.max(to.1) + reach).ceil().min(self.height as f32) as i64;
        if min_x >= max_x || min_y >= max_y {
            return;
        }
        for y in min_y..max_y {
            let ry = y as f32 + 0.5 - from.1;
            for x in min_x..max_x {
                let rx = x as f32 + 0.5 - from.0;
                let proj = rx * ux + ry * uy;
                let perp = (rx * (-uy) + ry * ux).abs();
                let cov_perp = (half_w + 0.5 - perp).clamp(0.0, 1.0);
                let cov_along = (proj + 0.5).min(len - proj + 0.5).clamp(0.0, 1.0);
                let cov = cov_perp * cov_along;
                if cov > 0.0 {
                    self.blend(x, y, color, cov);
                }
            }
        }
    }

    /// an anti-aliased circle with optional translucent fill and solid or dashed outline,
    /// strictly clipped to the canvas so large zoomed-in circles stay fast
    #[allow(clippy::too_many_arguments)]
    pub fn circle(
        &mut self,
        cx: f32,
        cy: f32,
        radius: f32,
        fill: Rgba,
        stroke: Rgba,
        width: f32,
        dash: Option<[f32; 2]>,
    ) {
        if radius <= 0.0 {
            return;
        }
        let has_fill = fill[3] > 0;
        let half_w = width.max(0.0) / 2.0;
        let has_stroke = stroke[3] > 0 && half_w > 0.0;
        if !has_fill && !has_stroke {
            return;
        }
        let outer = radius + half_w + 1.0;
        let min_x = (cx - outer).floor().max(0.0) as i64;
        let max_x = (cx + outer).ceil().min(self.width as f32) as i64;
        let min_y = (cy - outer).floor().max(0.0) as i64;
        let max_y = (cy + outer).ceil().min(self.height as f32) as i64;
        if min_x >= max_x || min_y >= max_y {
            return;
        }

        let outer_sq = outer * outer;
        let inner_band = (radius - half_w - 1.0).max(0.0);
        let inner_band_sq = inner_band * inner_band;
        let dash_spec = dash.filter(|&[d, g]| d > 0.0 && g > 0.0);

        for y in min_y..max_y {
            let dy = y as f32 + 0.5 - cy;
            let dy_sq = dy * dy;
            for x in min_x..max_x {
                let dx = x as f32 + 0.5 - cx;
                let dist_sq = dx * dx + dy_sq;
                if dist_sq > outer_sq {
                    continue;
                }
                if dist_sq < inner_band_sq {
                    if has_fill {
                        self.blend(x, y, fill, 1.0);
                    }
                    continue;
                }
                let dist = dist_sq.sqrt();
                if has_fill {
                    let fill_cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
                    if fill_cov > 0.0 {
                        self.blend(x, y, fill, fill_cov);
                    }
                }
                if has_stroke {
                    let radial_cov = (radius + half_w + 0.5 - dist)
                        .min(dist - (radius - half_w) + 0.5)
                        .clamp(0.0, 1.0);
                    if radial_cov <= 0.0 {
                        continue;
                    }
                    let stroke_cov = if let Some([dash_len, gap_len]) = dash_spec {
                        let angle = dy.atan2(dx).rem_euclid(std::f32::consts::TAU);
                        let period = dash_len + gap_len;
                        let phase = (angle * radius).rem_euclid(period);
                        let dash_cov = if phase <= dash_len {
                            (phase + 0.5).min(dash_len - phase + 0.5).clamp(0.0, 1.0)
                        } else {
                            let outside = (phase - dash_len).min(period - phase);
                            (0.5 - outside).clamp(0.0, 1.0)
                        };
                        radial_cov * dash_cov
                    } else {
                        radial_cov
                    };
                    if stroke_cov > 0.0 {
                        self.blend(x, y, stroke, stroke_cov);
                    }
                }
            }
        }
    }

    /// an anti-aliased rounded rectangle with fill and border, clipped to the canvas
    #[allow(clippy::too_many_arguments)]
    pub fn rounded_rect(
        &mut self,
        left: f32,
        top: f32,
        width: f32,
        height: f32,
        corner_r: f32,
        fill: Rgba,
        stroke: Rgba,
        border_w: f32,
    ) {
        if width <= 0.0 || height <= 0.0 {
            return;
        }
        let half_w = width / 2.0;
        let half_h = height / 2.0;
        let cx = left + half_w;
        let cy = top + half_h;
        let radius = corner_r.clamp(0.0, half_w.min(half_h));
        let bx = half_w - radius;
        let by = half_h - radius;
        let half_border = border_w.max(0.0) / 2.0;
        let reach = half_border + 1.0;

        let min_x = (left - reach).floor().max(0.0) as i64;
        let max_x = (left + width + reach).ceil().min(self.width as f32) as i64;
        let min_y = (top - reach).floor().max(0.0) as i64;
        let max_y = (top + height + reach).ceil().min(self.height as f32) as i64;
        if min_x >= max_x || min_y >= max_y {
            return;
        }

        for py in min_y..max_y {
            let qy = (py as f32 + 0.5 - cy).abs() - by;
            for px in min_x..max_x {
                let qx = (px as f32 + 0.5 - cx).abs() - bx;
                let sd = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;
                if fill[3] > 0 {
                    let fill_cov = (0.5 - sd).clamp(0.0, 1.0);
                    if fill_cov > 0.0 {
                        self.blend(px, py, fill, fill_cov);
                    }
                }
                if stroke[3] > 0 && half_border > 0.0 {
                    let stroke_cov = (half_border + 0.5 - sd.abs()).clamp(0.0, 1.0);
                    if stroke_cov > 0.0 {
                        self.blend(px, py, stroke, stroke_cov);
                    }
                }
            }
        }
    }

    /// draw ASCII + middle-dot (`·`) text using the embedded 5x7 monospace bitmap font
    pub fn bitmap_text_5x7(&mut self, x: f32, y: f32, text: &str, pixel_scale: usize, color: Rgba) {
        if color[3] == 0 || pixel_scale == 0 {
            return;
        }
        let scale = pixel_scale as f32;
        let mut cursor_x = x.round();
        let start_y = y.round();
        let advance = (font5x7::GLYPH_ADVANCE * pixel_scale) as f32;

        for ch in text.chars() {
            let rows = font5x7::glyph(ch);
            for (row_idx, &bits) in rows.iter().enumerate() {
                if bits == 0 {
                    continue;
                }
                let py = start_y + (row_idx * pixel_scale) as f32;
                for col in 0..font5x7::GLYPH_WIDTH {
                    if bits & (0b1_0000 >> col) != 0 {
                        let px = cursor_x + (col * pixel_scale) as f32;
                        self.rect(px, py, px + scale, py + scale, color);
                    }
                }
            }
            cursor_x += advance;
        }
    }

    /// A convex polygon, filled and outlined with `width` centered on its edges, both
    /// anti-aliased. Either winding works.
    pub fn polygon(&mut self, points: &[(f32, f32)], fill: Rgba, stroke: Rgba, width: f32) {
        if points.len() < 3 {
            return;
        }
        let area: f32 = (0..points.len())
            .map(|i| {
                let (a, b) = (points[i], points[(i + 1) % points.len()]);
                a.0 * b.1 - b.0 * a.1
            })
            .sum();
        if area.abs() < f32::EPSILON {
            return;
        }
        let side = area.signum();
        // per edge: start point and inward unit normal, so the distance inside is a dot product
        let edges: Vec<((f32, f32), (f32, f32))> = (0..points.len())
            .filter_map(|i| {
                let (a, b) = (points[i], points[(i + 1) % points.len()]);
                let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                let length = (dx * dx + dy * dy).sqrt();
                (length > f32::EPSILON).then(|| (a, (-dy * side / length, dx * side / length)))
            })
            .collect();
        let half = width.max(0.0) / 2.0;
        let reach = half + 1.0;
        let (min_x, max_x) = points.iter().fold((f32::MAX, f32::MIN), |(lo, hi), p| {
            (lo.min(p.0), hi.max(p.0))
        });
        let (min_y, max_y) = points.iter().fold((f32::MAX, f32::MIN), |(lo, hi), p| {
            (lo.min(p.1), hi.max(p.1))
        });
        let x0 = (min_x - reach).floor().max(0.0) as i64;
        let x1 = (max_x + reach).ceil().min(self.width as f32) as i64;
        let y0 = (min_y - reach).floor().max(0.0) as i64;
        let y1 = (max_y + reach).ceil().min(self.height as f32) as i64;
        for y in y0..y1 {
            for x in x0..x1 {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                // signed distance to the outline, positive inside (exact for convex shapes
                // except just outside the corners, where it's a little short)
                let distance = edges
                    .iter()
                    .map(|((ax, ay), (nx, ny))| (px - ax) * nx + (py - ay) * ny)
                    .fold(f32::MAX, f32::min);
                self.blend(x, y, fill, distance + 0.5);
                if half > 0.0 {
                    self.blend(x, y, stroke, half + 0.5 - distance.abs());
                }
            }
        }
    }

    /// digits only, in a 3x5 pixel font drawn at twice the size
    pub fn digits(&mut self, x: f32, y: f32, text: &str, color: Rgba) {
        const DIGITS: [[u8; 5]; 10] = [
            [0b111, 0b101, 0b101, 0b101, 0b111],
            [0b010, 0b110, 0b010, 0b010, 0b111],
            [0b111, 0b001, 0b111, 0b100, 0b111],
            [0b111, 0b001, 0b111, 0b001, 0b111],
            [0b101, 0b101, 0b111, 0b001, 0b001],
            [0b111, 0b100, 0b111, 0b001, 0b111],
            [0b111, 0b100, 0b111, 0b101, 0b111],
            [0b111, 0b001, 0b001, 0b001, 0b001],
            [0b111, 0b101, 0b111, 0b101, 0b111],
            [0b111, 0b101, 0b111, 0b001, 0b111],
        ];
        let (mut x, y) = (x.round(), y.round());
        for digit in text.chars().filter_map(|c| c.to_digit(10)) {
            for (row, bits) in DIGITS[digit as usize].iter().enumerate() {
                for col in 0..3u8 {
                    if bits & (0b100 >> col) != 0 {
                        let (px, py) = (x + f32::from(col) * 2.0, y + row as f32 * 2.0);
                        self.rect(px, py, px + 2.0, py + 2.0, color);
                    }
                }
            }
            x += 8.0;
        }
    }

    /// a 1 pixel frame around the whole canvas
    pub fn border(&mut self, color: Rgba) {
        let (w, h) = (self.width as f32, self.height as f32);
        self.rect(0.0, 0.0, w, 1.0, color);
        self.rect(0.0, h - 1.0, w, h, color);
        self.rect(0.0, 0.0, 1.0, h, color);
        self.rect(w - 1.0, 0.0, w, h, color);
    }

    #[allow(
        clippy::many_single_char_names,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss
    )]
    /// Draw `image` scaled smoothly into `(x, y, w, h)` using premultiplied-alpha area/bilinear
    /// resampling (eliminates jagged downscaling and dark/light transparent edge halos).
    pub fn image_smooth(&mut self, image: &RgbaImage, x: f32, y: f32, w: f32, h: f32) {
        if image.width == 0 || image.height == 0 || w <= 0.0 || h <= 0.0 {
            return;
        }
        let x_start = (x.floor() as i64).max(0);
        let x_end = ((x + w).ceil() as i64).min(self.width as i64);
        let y_start = (y.floor() as i64).max(0);
        let y_end = ((y + h).ceil() as i64).min(self.height as i64);
        let iw = image.width as f32;
        let ih = image.height as f32;

        for py in y_start..y_end {
            let v0 = (py as f32 - y) / h * ih;
            let v1 = (py as f32 + 1.0 - y) / h * ih;
            for px in x_start..x_end {
                let u0 = (px as f32 - x) / w * iw;
                let u1 = (px as f32 + 1.0 - x) / w * iw;
                let (pr, pg, pb, a) = sample_rgba_premul(image, u0, v0, u1, v1);
                if a <= 0.001 {
                    continue;
                }
                let inv_a = 1.0 / a;
                let r = (pr * inv_a).clamp(0.0, 255.0).round() as u8;
                let g = (pg * inv_a).clamp(0.0, 255.0).round() as u8;
                let b = (pb * inv_a).clamp(0.0, 255.0).round() as u8;
                self.blend(px, py, [r, g, b, 255], a);
            }
        }
    }

    #[allow(
        clippy::many_single_char_names,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss
    )]
    /// Draw an alpha mask (`mask`) scaled smoothly into `(x, y, w, h)` tinted to `tint`.
    pub fn tinted_mask(&mut self, mask: &RgbaImage, x: f32, y: f32, w: f32, h: f32, tint: Rgba) {
        if mask.width == 0 || mask.height == 0 || w <= 0.0 || h <= 0.0 || tint[3] == 0 {
            return;
        }
        let x_start = (x.floor() as i64).max(0);
        let x_end = ((x + w).ceil() as i64).min(self.width as i64);
        let y_start = (y.floor() as i64).max(0);
        let y_end = ((y + h).ceil() as i64).min(self.height as i64);
        let iw = mask.width as f32;
        let ih = mask.height as f32;

        for py in y_start..y_end {
            let v0 = (py as f32 - y) / h * ih;
            let v1 = (py as f32 + 1.0 - y) / h * ih;
            for px in x_start..x_end {
                let u0 = (px as f32 - x) / w * iw;
                let u1 = (px as f32 + 1.0 - x) / w * iw;
                let a = sample_alpha(mask, u0, v0, u1, v1);
                if a <= 0.001 {
                    continue;
                }
                self.blend(px, py, tint, a);
            }
        }
    }

    pub fn png(&self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let width = u32::try_from(self.width).ok()?;
        let height = u32::try_from(self.height).ok()?;
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&self.pixels).ok()?;
        writer.finish().ok()?;
        Some(out)
    }
}

/// Premultiplied-alpha area integration (downscaling) or bilinear sampling (upscaling) over `[u0, u1] x [v0, v1]`.
#[allow(
    clippy::many_single_char_names,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn sample_rgba_premul(image: &RgbaImage, u0: f32, v0: f32, u1: f32, v1: f32) -> (f32, f32, f32, f32) {
    let du = u1 - u0;
    let dv = v1 - v0;
    if du <= 0.0 || dv <= 0.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }

    // Bilinear path when upscaling on either axis
    if du < 1.0 || dv < 1.0 {
        let u = (u0 + u1) * 0.5 - 0.5;
        let v = (v0 + v1) * 0.5 - 0.5;
        let x0 = u.floor() as i64;
        let y0 = v.floor() as i64;
        let fx = u - x0 as f32;
        let fy = v - y0 as f32;
        let fetch = |sx: i64, sy: i64| -> (f32, f32, f32, f32) {
            if sx < 0 || sy < 0 || sx >= image.width as i64 || sy >= image.height as i64 {
                return (0.0, 0.0, 0.0, 0.0);
            }
            let i = (sy as usize * image.width + sx as usize) * 4;
            let a = f32::from(image.pixels[i + 3]) / 255.0;
            (
                f32::from(image.pixels[i]) * a,
                f32::from(image.pixels[i + 1]) * a,
                f32::from(image.pixels[i + 2]) * a,
                a,
            )
        };
        let p00 = fetch(x0, y0);
        let p10 = fetch(x0 + 1, y0);
        let p01 = fetch(x0, y0 + 1);
        let p11 = fetch(x0 + 1, y0 + 1);
        let w00 = (1.0 - fx) * (1.0 - fy);
        let w10 = fx * (1.0 - fy);
        let w01 = (1.0 - fx) * fy;
        let w11 = fx * fy;
        return (
            p00.0 * w00 + p10.0 * w10 + p01.0 * w01 + p11.0 * w11,
            p00.1 * w00 + p10.1 * w10 + p01.1 * w01 + p11.1 * w11,
            p00.2 * w00 + p10.2 * w10 + p01.2 * w01 + p11.2 * w11,
            p00.3 * w00 + p10.3 * w10 + p01.3 * w01 + p11.3 * w11,
        );
    }

    // Exact area box integration for crisp anti-aliased downscaling
    let sx0 = (u0.floor() as i64).max(0);
    let sx1 = (u1.ceil() as i64).min(image.width as i64);
    let sy0 = (v0.floor() as i64).max(0);
    let sy1 = (v1.ceil() as i64).min(image.height as i64);
    if sx0 >= sx1 || sy0 >= sy1 {
        return (0.0, 0.0, 0.0, 0.0);
    }

    let inv_area = 1.0 / (du * dv);
    let (mut pr, mut pg, mut pb, mut pa) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for sy in sy0..sy1 {
        let wy = (v1.min((sy + 1) as f32) - v0.max(sy as f32)).max(0.0);
        if wy <= 0.0 {
            continue;
        }
        let row = sy as usize * image.width;
        for sx in sx0..sx1 {
            let wx = (u1.min((sx + 1) as f32) - u0.max(sx as f32)).max(0.0);
            if wx <= 0.0 {
                continue;
            }
            let w = wx * wy;
            let i = (row + sx as usize) * 4;
            let a = f32::from(image.pixels[i + 3]) / 255.0;
            let wa = w * a;
            pr += f32::from(image.pixels[i]) * wa;
            pg += f32::from(image.pixels[i + 1]) * wa;
            pb += f32::from(image.pixels[i + 2]) * wa;
            pa += wa;
        }
    }
    (pr * inv_area, pg * inv_area, pb * inv_area, (pa * inv_area).clamp(0.0, 1.0))
}

/// Smooth area/bilinear alpha-only sampler for monochrome alpha-mask wordmarks.
#[allow(
    clippy::many_single_char_names,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn sample_alpha(mask: &RgbaImage, u0: f32, v0: f32, u1: f32, v1: f32) -> f32 {
    let du = u1 - u0;
    let dv = v1 - v0;
    if du <= 0.0 || dv <= 0.0 {
        return 0.0;
    }

    if du < 1.0 || dv < 1.0 {
        let u = (u0 + u1) * 0.5 - 0.5;
        let v = (v0 + v1) * 0.5 - 0.5;
        let x0 = u.floor() as i64;
        let y0 = v.floor() as i64;
        let fx = u - x0 as f32;
        let fy = v - y0 as f32;
        let fetch = |sx: i64, sy: i64| -> f32 {
            if sx < 0 || sy < 0 || sx >= mask.width as i64 || sy >= mask.height as i64 {
                return 0.0;
            }
            let i = (sy as usize * mask.width + sx as usize) * 4;
            f32::from(mask.pixels[i + 3]) / 255.0
        };
        return (fetch(x0, y0) * (1.0 - fx) * (1.0 - fy)
            + fetch(x0 + 1, y0) * fx * (1.0 - fy)
            + fetch(x0, y0 + 1) * (1.0 - fx) * fy
            + fetch(x0 + 1, y0 + 1) * fx * fy)
            .clamp(0.0, 1.0);
    }

    let sx0 = (u0.floor() as i64).max(0);
    let sx1 = (u1.ceil() as i64).min(mask.width as i64);
    let sy0 = (v0.floor() as i64).max(0);
    let sy1 = (v1.ceil() as i64).min(mask.height as i64);
    if sx0 >= sx1 || sy0 >= sy1 {
        return 0.0;
    }

    let inv_area = 1.0 / (du * dv);
    let mut acc = 0.0f32;
    for sy in sy0..sy1 {
        let wy = (v1.min((sy + 1) as f32) - v0.max(sy as f32)).max(0.0);
        if wy <= 0.0 {
            continue;
        }
        let row = sy as usize * mask.width;
        for sx in sx0..sx1 {
            let wx = (u1.min((sx + 1) as f32) - u0.max(sx as f32)).max(0.0);
            if wx <= 0.0 {
                continue;
            }
            let i = (row + sx as usize) * 4;
            acc += wx * wy * (f32::from(mask.pixels[i + 3]) / 255.0);
        }
    }
    (acc * inv_area).clamp(0.0, 1.0)
}

/// a decoded 8-bit RGBA image, e.g. the logo
pub struct RgbaImage {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl RgbaImage {
    #[cfg(test)]
    pub fn from_rgba(width: usize, height: usize, pixels: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pixels,
        }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// decode an 8-bit RGBA PNG
    pub fn decode_png(bytes: &[u8]) -> Option<Self> {
        let mut reader = png::Decoder::new(bytes).read_info().ok()?;
        let mut pixels = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut pixels).ok()?;
        if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
            return None;
        }
        pixels.truncate(info.buffer_size());
        Some(Self {
            width: usize::try_from(info.width).ok()?,
            height: usize::try_from(info.height).ok()?,
            pixels,
        })
    }
}
