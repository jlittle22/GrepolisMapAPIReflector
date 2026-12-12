//! Renders the map's "Copy screenshot link" scenes: a plain text list of what the map drew
//! in its viewport, in screen pixels, so the image matches whatever filters, selections and
//! history snapshot the map was showing. For example:
//!
//! ```text
//! gtmap-screenshot 1
//! size 1280 720 1b1b1b
//! line 0 412.5 1280 412.5 2 3c3c3cff
//! line 0 80 1280 80 1 3c3c3cff 7 7
//! dots b4b4b4ff 1.6
//! 512.3 300.1
//! 515 302.8
//! rings 8fc73eff 3.6 2
//! 515 302.8
//! polys 5870801a 587080ff 1
//! 500 290 530 288 534 310 502 315
//! logo 8 8 46.7 48
//! ```
//!
//! `line` supports horizontal, vertical, and arbitrary diagonal segments with an optional
//! dash and gap length. `circle` draws a filled and/or stroked (solid or dashed) circle,
//! `pill` draws a rounded text badge with a built-in 5x7 bitmap font. `dots` and `rings`
//! apply to the `X Y` lines that follow them, `polys` (fill, outline color and width) to
//! the lines of `X Y X Y ...` corners that follow it, one convex polygon each. Colors are
//! `RRGGBBAA`.

use lazy_static::lazy_static;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

use crate::canvas::{Canvas, Rgba, RgbaImage};
use crate::font5x7;

const HEADER: &str = "gtmap-screenshot 1";
/// largest width or height in pixels
pub const MAX_SIZE: usize = 2000;
/// most `dots`/`rings` points one scene may draw
const MAX_POINTS: usize = 200_000;
/// most lines one scene may draw
const MAX_LINES: usize = 1000;
/// most `polys` polygons one scene may draw
const MAX_POLYGONS: usize = 50_000;
/// most corners of one polygon
const MAX_CORNERS: usize = 64;
/// most `circle` commands one scene may draw
const MAX_CIRCLES: usize = 64;
/// largest circle radius in pixels (rasterization is clipped to canvas bounds)
const MAX_CIRCLE_RADIUS: f32 = 20_000.0;
/// most `pill` text badges one scene may draw
const MAX_PILLS: usize = 16;
/// maximum character length for a single `pill` label
const MAX_PILL_TEXT_LEN: usize = 120;

lazy_static! {
    static ref LOGO: Option<RgbaImage> =
        RgbaImage::decode_png(include_bytes!("../assets/grass_touchers_logo.png"));
}

/// The id a scene is stored under: the first 16 hex digits of its SHA-256, so the map can
/// work out the link before uploading.
pub fn id(scene: &[u8]) -> String {
    Sha256::digest(scene)[..8]
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// what the `X Y` lines after a `dots` or `rings` draw
enum Points {
    None,
    Dots(Rgba, f32),
    Rings(Rgba, f32, f32),
    /// fill, outline color and width
    Polygons(Rgba, Rgba, f32),
}

/// Render `scene` to a PNG. `Err` says what's wrong with it.
#[allow(clippy::many_single_char_names)]
pub fn render(scene: &str) -> Result<Vec<u8>, String> {
    let mut lines = scene.lines();
    if lines.next() != Some(HEADER) {
        return Err(format!("first line must be `{HEADER}`"));
    }
    let size = lines.next().ok_or("missing size")?;
    let mut canvas = match size.split(' ').collect::<Vec<_>>()[..] {
        ["size", w, h, background] => {
            let w: usize = w.parse().map_err(|_| "bad width")?;
            let h: usize = h.parse().map_err(|_| "bad height")?;
            if !(1..=MAX_SIZE).contains(&w) || !(1..=MAX_SIZE).contains(&h) {
                return Err(format!("size must be 1 to {MAX_SIZE} pixels"));
            }
            let [r, g, b, _] = color(&format!("{background}ff"))?;
            Canvas::new(w, h, [r, g, b])
        }
        _ => return Err("second line must be `size W H RRGGBB`".to_owned()),
    };

    let mut points = Points::None;
    let (mut point_count, mut line_count, mut polygon_count, mut circle_count, mut pill_count) =
        (0, 0, 0, 0, 0);

    for (number, line) in lines.enumerate() {
        let fail = |what: &str| format!("line {}: {what}", number + 3);
        if let Some(rest) = line.strip_prefix("pill ") {
            pill_count += 1;
            if pill_count > MAX_PILLS {
                return Err(fail("too many pills"));
            }
            draw_pill(&mut canvas, rest).map_err(|e| fail(&e))?;
            continue;
        }
        let words: Vec<&str> = line.split(' ').collect();
        match words[..] {
            ["line", x1, y1, x2, y2, width, rgba, ref dash @ ..] => {
                line_count += 1;
                if line_count > MAX_LINES {
                    return Err(fail("too many lines"));
                }
                let [x1, y1, x2, y2, width] =
                    numbers([x1, y1, x2, y2, width]).ok_or_else(|| fail("bad line"))?;
                let dash = match dash {
                    [] => None,
                    [dash, gap] => Some(numbers([dash, gap]).ok_or_else(|| fail("bad dash"))?),
                    _ => return Err(fail("bad dash")),
                };
                let rgba = color(rgba).map_err(|e| fail(&e))?;
                draw_line(&mut canvas, (x1, y1), (x2, y2), width, rgba, dash);
            }
            ["circle", ref args @ ..] => {
                circle_count += 1;
                if circle_count > MAX_CIRCLES {
                    return Err(fail("too many circles"));
                }
                draw_circle(&mut canvas, args).map_err(|e| fail(&e))?;
            }
            ["dots", rgba, radius] => {
                let [radius] = numbers([radius]).ok_or_else(|| fail("bad radius"))?;
                points = Points::Dots(color(rgba).map_err(|e| fail(&e))?, radius.min(50.0));
            }
            ["rings", rgba, radius, width] => {
                let [radius, width] = numbers([radius, width]).ok_or_else(|| fail("bad ring"))?;
                points = Points::Rings(
                    color(rgba).map_err(|e| fail(&e))?,
                    radius.min(50.0),
                    width.min(20.0),
                );
            }
            ["polys", fill, stroke, width] => {
                let [width] = numbers([width]).ok_or_else(|| fail("bad polys"))?;
                points = Points::Polygons(
                    color(fill).map_err(|e| fail(&e))?,
                    color(stroke).map_err(|e| fail(&e))?,
                    width.min(20.0),
                );
            }
            ["logo", x, y, w, h] => {
                let [x, y, w, h] = numbers([x, y, w, h]).ok_or_else(|| fail("bad logo"))?;
                #[allow(clippy::cast_precision_loss)]
                let max = MAX_SIZE as f32;
                if let Some(logo) = LOGO.as_ref() {
                    canvas.image(logo, x, y, w.min(max), h.min(max));
                }
            }
            ref corners if matches!(points, Points::Polygons(..)) => {
                let Points::Polygons(fill, stroke, width) = points else {
                    unreachable!()
                };
                polygon_count += 1;
                if polygon_count > MAX_POLYGONS {
                    return Err(fail("too many polygons"));
                }
                let corner_points = corners_of(corners)
                    .ok_or_else(|| fail("a polygon needs 3 or more `X Y` corners"))?;
                canvas.polygon(&corner_points, fill, stroke, width);
            }
            [x, y] => {
                point_count += 1;
                if point_count > MAX_POINTS {
                    return Err(fail("too many points"));
                }
                let [x, y] = numbers([x, y]).ok_or_else(|| fail("bad point"))?;
                match points {
                    Points::None => return Err(fail("point before `dots` or `rings`")),
                    Points::Dots(rgba, radius) => canvas.disc(x, y, radius, rgba),
                    Points::Rings(rgba, radius, width) => canvas.ring(x, y, radius, width, rgba),
                    Points::Polygons(..) => unreachable!("handled above"),
                }
            }
            [""] => {}
            _ => return Err(fail("unknown command")),
        }
    }
    canvas.png().ok_or_else(|| "failed to encode".to_owned())
}

/// the corners of a polygon line, `None` unless it's 3 to `MAX_CORNERS` `X Y` pairs
#[allow(clippy::manual_is_multiple_of)] // is_multiple_of needs Rust 1.87, the image has 1.83
fn corners_of(words: &[&str]) -> Option<Vec<(f32, f32)>> {
    if words.len() < 6 || words.len() % 2 != 0 || words.len() > MAX_CORNERS * 2 {
        return None;
    }
    words
        .chunks(2)
        .map(|pair| numbers([pair[0], pair[1]]).map(|[x, y]| (x, y)))
        .collect()
}

/// parse finite numbers, `None` if any isn't one
fn numbers<const N: usize>(words: [&str; N]) -> Option<[f32; N]> {
    let mut out = [0.0; N];
    for (slot, word) in out.iter_mut().zip(words) {
        *slot = word.parse().ok().filter(|n: &f32| n.is_finite())?;
    }
    Some(out)
}

fn color(hex: &str) -> Result<Rgba, String> {
    let bad = || format!("bad color `{hex}`, expected RRGGBBAA");
    if hex.len() != 8 {
        return Err(bad());
    }
    let mut out = [0; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(hex.get(i * 2..i * 2 + 2).ok_or_else(bad)?, 16)
            .map_err(|_| bad())?;
    }
    Ok(out)
}

/// Draw a horizontal, vertical, or arbitrary diagonal line (solid or dashed).
/// Axis-aligned lines use the exact fast rectangle path for backwards compatibility.
fn draw_line(
    canvas: &mut Canvas,
    from: (f32, f32),
    to: (f32, f32),
    width: f32,
    rgba: Rgba,
    dash: Option<[f32; 2]>,
) {
    let clamped_width = width.clamp(0.0, 20.0);
    if clamped_width <= 0.0 || rgba[3] == 0 {
        return;
    }
    if (from.1 - to.1).abs() < f32::EPSILON || (from.0 - to.0).abs() < f32::EPSILON {
        axis_line(canvas, from, to, clamped_width, rgba, dash);
        return;
    }
    diagonal_line(canvas, from, to, clamped_width, rgba, dash);
}

/// A horizontal or vertical line, solid or dashed with dashes starting at `from`.
fn axis_line(
    canvas: &mut Canvas,
    from: (f32, f32),
    to: (f32, f32),
    width: f32,
    rgba: Rgba,
    dash: Option<[f32; 2]>,
) {
    let half = width.clamp(0.0, 20.0) / 2.0;
    // the line as a run along one axis at a fixed position on the other
    let (horizontal, at, start, end) = if (from.1 - to.1).abs() < f32::EPSILON {
        (true, from.1, from.0, to.0)
    } else if (from.0 - to.0).abs() < f32::EPSILON {
        (false, from.0, from.1, to.1)
    } else {
        return;
    };
    let mut draw = |a: f32, b: f32| {
        if horizontal {
            canvas.rect(a, at - half, b, at + half, rgba);
        } else {
            canvas.rect(at - half, a, at + half, b, rgba);
        }
    };
    let (direction, length) = (if end >= start { 1.0 } else { -1.0 }, (end - start).abs());
    #[allow(clippy::cast_precision_loss)]
    let limit = MAX_SIZE as f32 + 1.0;
    match dash {
        Some([dash, gap]) if dash > 0.0 && gap >= 0.0 => {
            // skip the dashes before the canvas, the line can run far outside it
            let period = dash + gap;
            if !period.is_finite() || period < 0.5 {
                draw(start, end);
                return;
            }
            let visible_from = if direction > 0.0 {
                -1.0 - start
            } else {
                start - limit
            };
            let mut t = (visible_from / period).floor().max(0.0) * period;
            if !t.is_finite() {
                return;
            }
            while t < length {
                let a = start + direction * t;
                let b = start + direction * (t + dash).min(length);
                if (direction > 0.0 && a > limit) || (direction < 0.0 && a < -1.0) {
                    break;
                }
                draw(a, b);
                let next = t + period;
                if !(next > t) {
                    break;
                }
                t = next;
            }
        }
        _ => draw(start, end),
    }
}

/// Parse and render `circle cx cy radius fill stroke width [dash gap]`.
fn draw_circle(canvas: &mut Canvas, args: &[&str]) -> Result<(), String> {
    let [cx, cy, radius, fill, stroke, width, ref dash @ ..] = args[..] else {
        return Err("bad circle".to_owned());
    };
    let [cx, cy, radius, width] = numbers([cx, cy, radius, width]).ok_or("bad circle")?;
    if radius <= 0.0 || radius > MAX_CIRCLE_RADIUS {
        return Err("bad circle radius".to_owned());
    }
    let dash = match dash {
        [] => None,
        [dash_s, gap_s] => {
            let [dash_len, gap_len] = numbers([dash_s, gap_s]).ok_or("bad dash")?;
            if dash_len <= 0.0 || gap_len < 0.0 {
                return Err("bad dash".to_owned());
            }
            if gap_len == 0.0 {
                None
            } else {
                Some([dash_len, gap_len])
            }
        }
        _ => return Err("bad dash".to_owned()),
    };
    let fill = color(fill)?;
    let stroke = color(stroke)?;
    canvas.circle(cx, cy, radius, fill, stroke, width.clamp(0.0, 20.0), dash);
    Ok(())
}

/// An arbitrary-angle line segment, solid or dashed, clipped to the canvas before stepping dashes.
/// Uses `f64` geometry so extreme finite `f32` coordinates cannot overflow or suffer ULP stagnation.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn diagonal_line(
    canvas: &mut Canvas,
    from: (f32, f32),
    to: (f32, f32),
    width: f32,
    rgba: Rgba,
    dash: Option<[f32; 2]>,
) {
    let (fx, fy) = (f64::from(from.0), f64::from(from.1));
    let (tx, ty) = (f64::from(to.0), f64::from(to.1));
    let (dx, dy) = (tx - fx, ty - fy);
    let length = dx.hypot(dy);
    if !length.is_finite() || length <= f64::from(f32::EPSILON) {
        return;
    }
    let (ux, uy) = (dx / length, dy / length);
    let (canvas_w, canvas_h) = (canvas.width() as f64, canvas.height() as f64);
    let margin = f64::from(width) / 2.0 + 2.0;

    // Slab clip the ray `from + t * (ux, uy)` against the expanded canvas box.
    let mut t_min = 0.0_f64;
    let mut t_max = length;
    for (origin, dir, lo, hi) in [
        (fx, ux, -margin, canvas_w + margin),
        (fy, uy, -margin, canvas_h + margin),
    ] {
        if dir.abs() < 1e-12 {
            if origin < lo || origin > hi {
                return;
            }
        } else {
            let t1 = (lo - origin) / dir;
            let t2 = (hi - origin) / dir;
            t_min = t_min.max(t1.min(t2));
            t_max = t_max.min(t1.max(t2));
            if !t_min.is_finite() || !t_max.is_finite() || t_min > t_max {
                return;
            }
        }
    }

    match dash {
        Some([dash_len, gap_len])
            if dash_len > 0.0 && gap_len > 0.0 && dash_len + gap_len >= 0.5 =>
        {
            let dash_f = f64::from(dash_len);
            let period = dash_f + f64::from(gap_len);
            if !period.is_finite() || period < 0.5 {
                let p0 = ((fx + ux * t_min) as f32, (fy + uy * t_min) as f32);
                let p1 = ((fx + ux * t_max) as f32, (fy + uy * t_max) as f32);
                canvas.segment(p0, p1, width, rgba);
                return;
            }
            // Iterate strictly over the visible dash indices in `[t_min, t_max]` (bounded by canvas size).
            let mut cursor = (t_min / period).floor().max(0.0) * period;
            let mut steps = 0usize;
            const MAX_DASH_STEPS: usize = 20_000;
            while cursor < t_max && steps < MAX_DASH_STEPS {
                let seg_start = cursor.max(t_min);
                let seg_end = (cursor + dash_f).min(t_max);
                if seg_end > seg_start {
                    let p0 = ((fx + ux * seg_start) as f32, (fy + uy * seg_start) as f32);
                    let p1 = ((fx + ux * seg_end) as f32, (fy + uy * seg_end) as f32);
                    canvas.segment(p0, p1, width, rgba);
                }
                let next = cursor + period;
                if !(next > cursor) {
                    break;
                }
                cursor = next;
                steps += 1;
            }
        }
        _ => {
            let p0 = ((fx + ux * t_min) as f32, (fy + uy * t_min) as f32);
            let p1 = ((fx + ux * t_max) as f32, (fy + uy * t_max) as f32);
            canvas.segment(p0, p1, width, rgba);
        }
    }
}

/// Parse and render a `pill x y bg border borderWidth textColor scale <text...>` badge.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn draw_pill(canvas: &mut Canvas, rest: &str) -> Result<(), String> {
    let mut parts = rest.splitn(8, ' ');
    let (Some(x), Some(y), Some(bg), Some(border), Some(border_w), Some(text_rgba), Some(scale), Some(raw_text)) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err("bad pill".to_owned());
    };
    let [x, y, border_w, scale] = numbers([x, y, border_w, scale]).ok_or("bad pill numbers")?;
    let bg = color(bg)?;
    let border = color(border)?;
    let text_rgba = color(text_rgba)?;
    let text = raw_text.trim();
    if text.is_empty() || text.chars().count() > MAX_PILL_TEXT_LEN {
        return Err("bad pill text length".to_owned());
    }
    if text.chars().any(char::is_control) {
        return Err("pill text contains control characters".to_owned());
    }

    let scale = scale.clamp(0.5, 4.0);
    let border_w = border_w.clamp(0.0, 10.0);
    let canvas_w = canvas.width() as f32;
    let canvas_h = canvas.height() as f32;
    let margin = (10.0 * scale).round().max(4.0).min((canvas_w.min(canvas_h) / 4.0).max(1.0));
    let max_pill_w = (canvas_w - 2.0 * margin).max(16.0);
    let pad_x = (8.0 * scale).round().max(4.0);
    let pad_y = (5.0 * scale).round().max(3.0);

    let mut pixel_scale = (scale * 1.5).round().clamp(1.0, 4.0) as usize;
    let char_count = text.chars().count();
    let measure_text_w = |chars: usize, pscale: usize| -> f32 {
        if chars == 0 {
            0.0
        } else {
            ((chars - 1) * font5x7::GLYPH_ADVANCE + font5x7::GLYPH_WIDTH) as f32 * pscale as f32
        }
    };
    while pixel_scale > 1 && measure_text_w(char_count, pixel_scale) + 2.0 * pad_x > max_pill_w {
        pixel_scale -= 1;
    }

    // Truncate with "..." only if even 1x bitmap scale exceeds the available canvas width.
    let rendered_text: String =
        if measure_text_w(char_count, pixel_scale) + 2.0 * pad_x > max_pill_w {
            let max_text_w = (max_pill_w - 2.0 * pad_x).max(0.0);
            let max_chars = ((max_text_w / (font5x7::GLYPH_ADVANCE * pixel_scale) as f32).floor()
                as usize)
                .max(1);
            if max_chars <= 3 {
                text.chars().take(max_chars).collect()
            } else {
                let mut s: String = text.chars().take(max_chars - 3).collect();
                s.push_str("...");
                s
            }
        } else {
            text.to_owned()
        };

    let text_w = measure_text_w(rendered_text.chars().count(), pixel_scale);
    let text_h = (font5x7::GLYPH_HEIGHT * pixel_scale) as f32;
    let pill_w = (text_w + 2.0 * pad_x).min(canvas_w);
    let pill_h = (text_h + 2.0 * pad_y).min(canvas_h);

    let max_x = (canvas_w - pill_w - margin).max(margin);
    let max_y = (canvas_h - pill_h - margin).max(margin);
    let mut px = x.clamp(margin, max_x);
    let mut py = y.clamp(margin, max_y);

    // Avoid overlapping the top-left Grass Touchers watermark logo (`10, 10, 48, 48` * scale).
    let logo_clear = (66.0 * scale).round();
    if px < logo_clear && py < logo_clear {
        if logo_clear <= max_x {
            px = logo_clear;
        } else if logo_clear <= max_y {
            py = logo_clear;
        }
    }

    let corner_r = (6.0 * scale).min(pill_h / 2.0);
    canvas.rounded_rect(px, py, pill_w, pill_h, corner_r, bg, border, border_w);
    canvas.bitmap_text_5x7(px + pad_x, py + pad_y, &rendered_text, pixel_scale, text_rgba);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_a_scene() {
        let scene = "gtmap-screenshot 1\nsize 64 48 101010\nline 0 10 64 10 2 404040ff\n\
                     line 20 0 20 48 1 404040ff 7 7\ndots b4b4b4ff 1.5\n5 5\n30.5 20\n\
                     rings 8fc73eff 3 2\n30.5 20\npolys 5870801a 587080ff 1\n\
                     40 10 60 12 58 30 42 28\nlogo 2 2 10 10\n";
        let png = render(scene).unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }

    #[test]
    fn rejects_bad_scenes() {
        assert!(render("nope").is_err());
        assert!(render("gtmap-screenshot 1\nsize 5000 10 000000").is_err());
        assert!(render("gtmap-screenshot 1\nsize 10 10 000000\n1 2").is_err());
        assert!(render("gtmap-screenshot 1\nsize 10 10 000000\ndots red 2").is_err());
        let polys = "gtmap-screenshot 1\nsize 10 10 000000\npolys 000000ff 000000ff 1\n";
        assert!(render(&format!("{polys}1 2 3 4")).is_err());
        assert!(render(&format!("{polys}1 2 3 4 5 6 7")).is_err());
        assert!(render(&format!("{polys}1 2 3 4 5 6")).is_ok());
    }

    #[test]
    fn id_is_16_hex_digits() {
        assert_eq!(id(b"abc"), "ba7816bf8f01cfea");
    }

    #[test]
    fn renders_timing_circle_diagonal_and_pill() {
        let scene = "gtmap-screenshot 1\n\
            size 400 240 0f1722\n\
            circle 180 120 85 38bdf817 38bdf8f2 2.0\n\
            circle 180 120 60 00000000 f87171d9 1.5 6 5\n\
            line 180 120 265 120 1.5 e2e8f08c 4 4\n\
            line 180 120 240 60 1.5 e2e8f08c 4 4\n\
            dots 0f172aff 5\n\
            180 120\n\
            rings 38bdf8f2 5 2\n\
            180 120\n\
            pill 250 108 0f1722f0 38bdf8f2 1.5 f1f5f9ff 1.0 02:08:06 \u{00B7} CS \u{00B7} 142 towns\n\
            logo 10 10 48 48\n";
        let png = render(scene).unwrap();
        assert_eq!(&png[1..4], b"PNG");

        // Decode PNG and confirm non-background pixels appear on the circle stroke, diagonal spoke, and pill.
        let mut decoder = png::Decoder::new(png.as_slice()).read_info().unwrap();
        let mut buf = vec![0; decoder.output_buffer_size()];
        decoder.next_frame(&mut buf).unwrap();
        let px = |x: usize, y: usize| -> [u8; 3] {
            let i = (y * 400 + x) * 3;
            [buf[i], buf[i + 1], buf[i + 2]]
        };
        let bg = [0x0f, 0x17, 0x22];
        // Circle outline at top (180, 35) must be colored (sky blue)
        let top_ring = px(180, 35);
        assert!(top_ring[2] > 180 && top_ring != bg, "expected sky ring at (180,35), got {top_ring:?}");
        // Interior fill at (160, 120) must be subtly tinted brighter than background
        let interior = px(160, 120);
        assert!(interior[2] > bg[2], "expected translucent fill inside circle, got {interior:?}");
        // Diagonal spoke starts at (180, 120) toward (240, 60); pixel near (188, 112) must differ from fill
        let near_spoke_any = (186..=200).any(|k| {
            let p = px(k, 300 - k);
            p[0] > 80 && p[1] > 80
        });
        assert!(near_spoke_any, "expected diagonal dashed spoke pixels");
        // Pill gets clamped cleanly inside canvas width (x <= 400 - margin)
        let pill_area_bright = (80..150).any(|y| (150..395).any(|x| px(x, y)[0] > 200 && px(x, y)[1] > 200));
        assert!(pill_area_bright, "expected legible light text inside pill");
    }

    #[test]
    fn handles_zoomed_in_large_circle_and_extreme_diagonal_fast() {
        let scene = "gtmap-screenshot 1\n\
            size 1600 900 0f1722\n\
            circle -3500 -2000 5000 38bdf817 38bdf8f2 2.0\n\
            circle -3500 -2000 4800 00000000 f87171d9 1.5 6 5\n\
            line -1000000 -1000000 1000000 1000000 1.5 e2e8f08c 4 4\n\
            line -1e8 -1e8 1e8 1e8 1.5 e2e8f08c 1 1\n\
            line -2e38 -2e38 2e38 2e38 1.5 e2e8f08c 4 4\n\
            line -1e8 10 1e8 10 1.5 e2e8f08c 1 1\n\
            pill 2 2 0f1722f0 38bdf8f2 1.5 f1f5f9ff 1.0 52:10:00 (>48h cap) \u{00B7} CS \u{00B7} 1,245 towns\n";
        let png = render(scene).unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }

    #[test]
    fn narrow_canvas_pill_scales_down_and_truncates_safely() {
        let scene = "gtmap-screenshot 1\n\
            size 120 60 0f1722\n\
            pill 10 10 0f1722f0 38bdf8f2 1.2 f1f5f9ff 2.0 52:10:00 (>48h cap) \u{00B7} CS \u{00B7} 1,245 towns\n";
        let png = render(scene).unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }

    #[test]
    fn rejects_invalid_circle_and_pill_commands() {
        // Radius <= 0 or > MAX_CIRCLE_RADIUS
        assert!(render("gtmap-screenshot 1\nsize 64 64 000000\ncircle 10 10 0 00000000 ffffffff 1").is_err());
        assert!(render("gtmap-screenshot 1\nsize 64 64 000000\ncircle 10 10 25000 00000000 ffffffff 1").is_err());
        // Bad dash
        assert!(render("gtmap-screenshot 1\nsize 64 64 000000\ncircle 10 10 20 00000000 ffffffff 1 -2 5").is_err());
        // Too many circles
        let mut many_circles = "gtmap-screenshot 1\nsize 64 64 000000\n".to_owned();
        for _ in 0..=MAX_CIRCLES {
            many_circles.push_str("circle 10 10 5 00000000 ffffffff 1\n");
        }
        assert!(render(&many_circles).is_err());
        // Empty pill text or control char or too long
        assert!(render("gtmap-screenshot 1\nsize 64 64 000000\npill 5 5 000000ff ffffffff 1 ffffffff 1.0    ").is_err());
        assert!(render("gtmap-screenshot 1\nsize 64 64 000000\npill 5 5 000000ff ffffffff 1 ffffffff 1.0 hi\x07there").is_err());
        let long_text = "a".repeat(MAX_PILL_TEXT_LEN + 1);
        assert!(render(&format!("gtmap-screenshot 1\nsize 64 64 000000\npill 5 5 000000ff ffffffff 1 ffffffff 1.0 {long_text}")).is_err());
        // Too many pills
        let mut many_pills = "gtmap-screenshot 1\nsize 64 64 000000\n".to_owned();
        for _ in 0..=MAX_PILLS {
            many_pills.push_str("pill 5 5 000000ff ffffffff 1 ffffffff 1.0 ok\n");
        }
        assert!(render(&many_pills).is_err());
    }
}
