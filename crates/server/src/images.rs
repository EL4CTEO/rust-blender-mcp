//! Turns the PNG tiles the bridge renders into one labelled, compressed image.

use anyhow::Context;
use image::{DynamicImage, ImageReader, Rgb, RgbImage, imageops::FilterType};
use std::io::Cursor;

/// 5x7 bitmap font, one row per byte, most significant of 5 bits on the left.
const GLYPHS: &[(char, [u8; 7])] = &[
    ('A', [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11]),
    ('B', [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E]),
    ('C', [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E]),
    ('D', [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E]),
    ('E', [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F]),
    ('F', [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10]),
    ('G', [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F]),
    ('H', [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11]),
    ('I', [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E]),
    ('J', [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C]),
    ('K', [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11]),
    ('L', [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F]),
    ('M', [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11]),
    ('N', [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11]),
    ('O', [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E]),
    ('P', [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10]),
    ('Q', [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D]),
    ('R', [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11]),
    ('S', [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E]),
    ('T', [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04]),
    ('U', [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E]),
    ('V', [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04]),
    ('W', [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11]),
    ('X', [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11]),
    ('Y', [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04]),
    ('Z', [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F]),
    ('0', [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E]),
    ('1', [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E]),
    ('2', [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F]),
    ('3', [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E]),
    ('4', [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02]),
    ('5', [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E]),
    ('6', [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E]),
    ('7', [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08]),
    ('8', [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E]),
    ('9', [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C]),
    ('-', [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00]),
    ('_', [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F]),
    ('.', [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C]),
    (':', [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00]),
    ('/', [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10]),
    ('+', [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00]),
];

const SCALE: u32 = 2;
const BAR: u32 = 7 * SCALE + 8;

fn draw_text(img: &mut RgbImage, x0: u32, y0: u32, text: &str, color: Rgb<u8>) {
    let mut x = x0;
    for ch in text.to_uppercase().chars() {
        if let Some((_, rows)) = GLYPHS.iter().find(|(c, _)| *c == ch) {
            for (ry, row) in rows.iter().enumerate() {
                for cx in 0..5u32 {
                    if row & (0x10 >> cx) != 0 {
                        for dy in 0..SCALE {
                            for dx in 0..SCALE {
                                let (px, py) = (x + cx * SCALE + dx, y0 + ry as u32 * SCALE + dy);
                                if px < img.width() && py < img.height() {
                                    img.put_pixel(px, py, color);
                                }
                            }
                        }
                    }
                }
            }
        }
        x += 6 * SCALE;
    }
}

fn to_jpeg(img: &RgbImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::with_capacity((img.width() * img.height() / 4) as usize);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(img)?;
    Ok(out)
}

/// Drops the alpha channel by compositing over a grey checkerboard, so a
/// render with a transparent background does not come out as black.
fn flatten(img: DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let cell = (rgba.width().max(rgba.height()) / 48).max(8);
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let p = rgba.get_pixel(x, y).0;
        let a = p[3] as u32;
        if a == 255 {
            return Rgb([p[0], p[1], p[2]]);
        }
        let back: u32 = if (x / cell + y / cell).is_multiple_of(2) {
            150
        } else {
            110
        };
        let mix = |c: u8| ((c as u32 * a + back * (255 - a)) / 255) as u8;
        Rgb([mix(p[0]), mix(p[1]), mix(p[2])])
    })
}

fn fit(img: RgbImage, max_side: u32) -> RgbImage {
    let (w, h) = img.dimensions();
    let longest = w.max(h);
    if longest <= max_side {
        return img;
    }
    let k = max_side as f32 / longest as f32;
    let (nw, nh) = (
        ((w as f32 * k).round() as u32).max(1),
        ((h as f32 * k).round() as u32).max(1),
    );
    DynamicImage::ImageRgb8(img)
        .resize_exact(nw, nh, FilterType::Triangle)
        .to_rgb8()
}

/// Lays labelled tiles out on a near-square grid. Returns JPEG bytes.
pub fn contact_sheet(tiles: &[(String, Vec<u8>)], max_side: u32) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(!tiles.is_empty(), "no views to compose");
    let n = tiles.len() as u32;
    let cols = (n as f64).sqrt().ceil() as u32;
    let rows = n.div_ceil(cols);
    let (mut width, mut height) = (1, 1);
    for (_, bytes) in tiles {
        let (w, h) = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()?
            .into_dimensions()
            .context("reading the dimensions of a view")?;
        width = width.max(w);
        height = height.max(h);
    }

    // Work at preview scale and decode one tile at a time. Keep labels at
    // their native size when there is room to draw them.
    let gap = 4u32;
    let longest = (u64::from(cols) * (u64::from(width) + u64::from(gap)))
        .max(u64::from(rows) * (u64::from(height) + u64::from(BAR + gap)))
        + u64::from(gap);
    let scale = (f64::from(max_side) / longest as f64).min(1.0);
    let scaled = |n: u32| (f64::from(n) * scale).floor() as u32;
    let gap = scaled(gap).max(1);
    let tw = scaled(width).max(1);
    let cell_height = scaled(height.saturating_add(BAR)).max(1);
    let bar = if cell_height >= BAR * 2 { BAR } else { 0 };
    let th = cell_height - bar;
    let (cw, ch) = (tw + gap, cell_height + gap);
    let mut sheet = RgbImage::from_pixel(cols * cw + gap, rows * ch + gap, Rgb([24, 24, 28]));
    for (i, (label, bytes)) in tiles.iter().enumerate() {
        let (c, r) = (i as u32 % cols, i as u32 / cols);
        let (x, y) = (gap + c * cw, gap + r * ch);
        if bar > 0 {
            let chars = tw.saturating_sub(8) / (6 * SCALE);
            let label: String = label.chars().take(chars as usize).collect();
            draw_text(&mut sheet, x + 4, y + 4, &label, Rgb([235, 235, 235]));
        }
        let tile = flatten(image::load_from_memory(bytes).context("decoding a view")?);
        let scale =
            (f64::from(tw) / f64::from(tile.width())).min(f64::from(th) / f64::from(tile.height()));
        let tile_limit = (f64::from(tile.width().max(tile.height())) * scale) as u32;
        let tile = fit(tile, tile_limit);
        image::imageops::replace(
            &mut sheet,
            &tile,
            (x + (tw - tile.width()) / 2) as i64,
            (y + bar) as i64,
        );
    }
    to_jpeg(&fit(sheet, max_side), 88)
}

fn to_png(img: &RgbImage) -> anyhow::Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

fn fill(img: &mut RgbImage, x0: i64, y0: i64, w: i64, h: i64, color: Rgb<u8>) {
    let (iw, ih) = (i64::from(img.width()), i64::from(img.height()));
    for y in y0.max(0)..(y0 + h).min(ih) {
        for x in x0.max(0)..(x0 + w).min(iw) {
            img.put_pixel(x as u32, y as u32, color);
        }
    }
}

/// Width in pixels of a label drawn by draw_text.
fn text_width(text: &str) -> u32 {
    (text.chars().count() as u32 * 6).saturating_sub(1) * SCALE
}

/// Marks each (name, x, y) with a cross and its name on a dark tag, kept
/// inside the picture. Returns PNG bytes.
pub fn draw_labels(bytes: &[u8], labels: &[(String, f64, f64)]) -> anyhow::Result<Vec<u8>> {
    let mut img = flatten(image::load_from_memory(bytes).context("decoding a view")?);
    let (iw, ih) = (i64::from(img.width()), i64::from(img.height()));
    let marker = Rgb([255, 214, 10]);
    let dark = Rgb([16, 16, 20]);
    for (name, x, y) in labels {
        let (x, y) = (x.round() as i64, y.round() as i64);
        // A cross with a dark outline reads on any background.
        fill(&mut img, x - 6, y - 2, 13, 5, dark);
        fill(&mut img, x - 2, y - 6, 5, 13, dark);
        fill(&mut img, x - 5, y - 1, 11, 3, marker);
        fill(&mut img, x - 1, y - 5, 3, 11, marker);
        let max_chars = ((iw - 8).max(6) / i64::from(6 * SCALE)) as usize;
        let text: String = name.chars().take(max_chars).collect();
        let (tw, th) = (i64::from(text_width(&text)) + 6, i64::from(7 * SCALE) + 6);
        // Beside the marker, or above or below it when neither side has room.
        let (tx, ty) = if x + 9 + tw <= iw {
            (x + 9, y - th / 2)
        } else if x - 9 - tw >= 0 {
            (x - 9 - tw, y - th / 2)
        } else if y + 9 + th <= ih {
            (x - tw / 2, y + 9)
        } else {
            (x - tw / 2, y - 9 - th)
        };
        let tx = tx.clamp(0, (iw - tw).max(0));
        let ty = ty.clamp(0, (ih - th).max(0));
        fill(&mut img, tx, ty, tw, th, dark);
        draw_text(
            &mut img,
            tx as u32 + 3,
            ty as u32 + 3,
            &text,
            Rgb([245, 245, 245]),
        );
    }
    to_png(&img)
}

/// How far two images are apart. Channel values are on a 0..1 scale.
#[derive(Debug, Clone, PartialEq)]
pub struct Difference {
    pub width: u32,
    pub height: u32,
    /// Mean absolute difference over every channel of every pixel.
    pub mae: f64,
    /// Root mean square difference over every channel of every pixel.
    pub rmse: f64,
    /// Largest difference of any channel.
    pub max_diff: f64,
    /// Pixels where some channel differs by more than 2/255.
    pub changed_pixels: u64,
    pub changed_pixel_pct: f64,
    /// The right image was resampled to the size of the left one.
    pub resized: bool,
    /// Factor the heatmap multiplies the difference by.
    pub gain: f64,
}

/// Black through red and yellow to white.
fn heat(t: f64) -> Rgb<u8> {
    let t = t.clamp(0.0, 1.0) * 3.0;
    let c = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Rgb([c(t), c(t - 1.0), c(t - 2.0)])
}

/// Compares two images and lays them out as [left | right | difference],
/// each panel labelled, the whole at most max_side wide. Returns the
/// metrics and the composite as PNG bytes.
pub fn compare(
    left: (&str, &[u8]),
    right: (&str, &[u8]),
    max_side: u32,
) -> anyhow::Result<(Difference, Vec<u8>)> {
    let a = flatten(image::load_from_memory(left.1).context("decoding the left image")?);
    let mut b = flatten(image::load_from_memory(right.1).context("decoding the right image")?);
    let (w, h) = a.dimensions();
    let resized = b.dimensions() != (w, h);
    if resized {
        b = DynamicImage::ImageRgb8(b)
            .resize_exact(w, h, FilterType::Triangle)
            .to_rgb8();
    }
    let mut peak = vec![0u8; (w * h) as usize];
    let (mut sum, mut sq, mut max, mut changed) = (0u64, 0u64, 0u8, 0u64);
    for (i, (pa, pb)) in a.pixels().zip(b.pixels()).enumerate() {
        let mut p = 0u8;
        for c in 0..3 {
            let d = pa.0[c].abs_diff(pb.0[c]);
            sum += u64::from(d);
            sq += u64::from(d) * u64::from(d);
            p = p.max(d);
        }
        if p > 2 {
            changed += 1;
        }
        max = max.max(p);
        peak[i] = p;
    }
    let samples = (u64::from(w) * u64::from(h) * 3).max(1) as f64;
    let pixels = (u64::from(w) * u64::from(h)).max(1) as f64;
    // Amplify so the largest difference is bright, but not past 32x, so
    // noise does not look like a change.
    let gain = if max == 0 {
        1.0
    } else {
        (255.0 / f64::from(max)).clamp(1.0, 32.0)
    };
    let diff = RgbImage::from_fn(w, h, |x, y| {
        heat(f64::from(peak[(y * w + x) as usize]) * gain / 255.0)
    });
    let metrics = Difference {
        width: w,
        height: h,
        mae: sum as f64 / samples / 255.0,
        rmse: (sq as f64 / samples).sqrt() / 255.0,
        max_diff: f64::from(max) / 255.0,
        changed_pixels: changed,
        changed_pixel_pct: changed as f64 * 100.0 / pixels,
        resized,
        gain,
    };

    let gap = 4u32;
    let panel = ((max_side.saturating_sub(4 * gap)) / 3).max(16);
    let panels = [
        (left.0.to_string(), a),
        (right.0.to_string(), b),
        (format!("diff x{}", gain.round()), diff),
    ];
    let panels: Vec<(String, RgbImage)> = panels
        .into_iter()
        .map(|(label, img)| (label, fit(img, panel)))
        .collect();
    let (pw, ph) = panels[0].1.dimensions();
    let bar = if pw >= 6 * SCALE * 4 { BAR } else { 0 };
    let mut sheet = RgbImage::from_pixel(3 * pw + 4 * gap, ph + bar + 2 * gap, Rgb([24, 24, 28]));
    for (i, (label, img)) in panels.iter().enumerate() {
        let x = gap + i as u32 * (pw + gap);
        if bar > 0 {
            let chars = pw.saturating_sub(8) / (6 * SCALE);
            let label: String = label.chars().take(chars as usize).collect();
            draw_text(&mut sheet, x + 4, gap + 4, &label, Rgb([235, 235, 235]));
        }
        image::imageops::replace(&mut sheet, img, i64::from(x), i64::from(gap + bar));
    }
    Ok((metrics, to_png(&sheet)?))
}

/// What the server adds to look's pictures: the labels the bridge projected,
/// drawn on their views, and for view=compare the difference metrics and
/// composite in place of the two images. Returns a line for the text.
pub fn look_overlays(
    tiles: &mut Vec<(String, Vec<u8>)>,
    data: &mut Option<serde_json::Value>,
    max_side: u32,
) -> anyhow::Result<Option<String>> {
    use serde_json::{Value, json};
    let Some(Value::Object(map)) = data else {
        return Ok(None);
    };
    if map.contains_key("compare") {
        anyhow::ensure!(tiles.len() == 2, "compare needs two images");
        let (metrics, png) = compare(
            (&tiles[0].0, &tiles[0].1),
            (&tiles[1].0, &tiles[1].1),
            max_side,
        )?;
        let round = |v: f64| (v * 1e6).round() / 1e6;
        if let Some(Value::Object(c)) = map.get_mut("compare") {
            c.insert("size".into(), json!([metrics.width, metrics.height]));
            c.insert("mae".into(), json!(round(metrics.mae)));
            c.insert("rmse".into(), json!(round(metrics.rmse)));
            c.insert("max_diff".into(), json!(round(metrics.max_diff)));
            c.insert("changed_pixels".into(), json!(metrics.changed_pixels));
            c.insert(
                "changed_pixel_pct".into(),
                json!(round(metrics.changed_pixel_pct)),
            );
            c.insert("resized".into(), json!(metrics.resized));
            c.insert("heatmap_gain".into(), json!(round(metrics.gain)));
        }
        let line = format!(
            "{}x{}{}: MAE {:.5}, RMSE {:.5}, max diff {:.4} (0..1), {:.3}% of pixels changed (> 2/255). Heatmap x{}.",
            metrics.width,
            metrics.height,
            if metrics.resized {
                " (right image resampled to the left one's size)"
            } else {
                ""
            },
            metrics.mae,
            metrics.rmse,
            metrics.max_diff,
            metrics.changed_pixel_pct,
            metrics.gain.round()
        );
        *tiles = vec![("compare".into(), png)];
        return Ok(Some(line));
    }
    if let Some(Value::Array(labels)) = map.get("labels") {
        for (view, bytes) in tiles.iter_mut() {
            let marks: Vec<(String, f64, f64)> = labels
                .iter()
                .filter(|l| l["view"] == view.as_str() && l["in_view"] == true)
                .filter_map(|l| {
                    Some((
                        l["object"].as_str()?.to_string(),
                        l["x"].as_f64()?,
                        l["y"].as_f64()?,
                    ))
                })
                .collect();
            if !marks.is_empty() {
                *bytes = draw_labels(bytes, &marks)?;
            }
        }
    }
    Ok(None)
}

/// Shrinks one image for preview. Returns JPEG bytes.
pub fn preview(bytes: &[u8], max_side: u32) -> anyhow::Result<Vec<u8>> {
    // A JPEG that already fits goes out as it is.
    if image::guess_format(bytes).ok() == Some(image::ImageFormat::Jpeg)
        && let Ok((w, h)) =
            image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Jpeg)
                .into_dimensions()
        && w.max(h) <= max_side
    {
        return Ok(bytes.to_vec());
    }
    let img = flatten(image::load_from_memory(bytes).context("decoding the image")?);
    to_jpeg(&fit(img, max_side), 88)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn png(img: DynamicImage) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn transparent_pixels_become_a_checkerboard() {
        let mut img = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 0]));
        img.put_pixel(1, 1, Rgba([200, 10, 10, 255]));
        let flat = flatten(DynamicImage::ImageRgba8(img));
        assert_eq!(flat.get_pixel(1, 1).0, [200, 10, 10]);
        assert_eq!(flat.get_pixel(0, 0).0, [150, 150, 150]);
        assert_eq!(flat.get_pixel(8, 0).0, [110, 110, 110]);
    }

    #[test]
    fn sheets_and_previews_decode_as_jpeg() {
        let tile = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            40,
            30,
            Rgb([10, 200, 30]),
        )));
        let sheet = contact_sheet(
            &[("front".into(), tile.clone()), ("top".into(), tile.clone())],
            2048,
        )
        .unwrap();
        let decoded = image::load_from_memory(&sheet).unwrap();
        assert!(decoded.width() > 80 && decoded.height() > 30);
        let small_sheet = contact_sheet(
            &[("front".into(), tile.clone()), ("top".into(), tile.clone())],
            32,
        )
        .unwrap();
        let decoded = image::load_from_memory(&small_sheet).unwrap();
        assert!((25..=32).contains(&decoded.width().max(decoded.height())));
        let jpeg = preview(&tile, 64).unwrap();
        assert_eq!(
            preview(&jpeg, 64).unwrap(),
            jpeg,
            "a fitting JPEG passes through"
        );
        let small = preview(&tile, 20).unwrap();
        let decoded = image::load_from_memory(&small).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (20, 15));
    }

    #[test]
    fn labels_are_drawn_where_the_bridge_projected_them() {
        let tile = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            128,
            64,
            Rgb([40, 40, 40]),
        )));
        let marked = draw_labels(&tile, &[("Cube".into(), 20.0, 24.0)]).unwrap();
        let img = image::load_from_memory(&marked).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (128, 64));
        assert_eq!(img.get_pixel(20, 24).0, [255, 214, 10], "the marker");
        assert_eq!(img.get_pixel(2, 2).0, [40, 40, 40], "untouched");
        assert_eq!(img.get_pixel(40, 24).0, [16, 16, 20], "the tag");
        // A label at the right edge flips to the left of its marker.
        let edge = draw_labels(&tile, &[("Cube".into(), 126.0, 24.0)]).unwrap();
        let img = image::load_from_memory(&edge).unwrap().to_rgb8();
        assert_eq!(img.get_pixel(126, 24).0, [255, 214, 10]);
        assert_eq!(img.get_pixel(100, 24).0, [16, 16, 20]);
    }

    #[test]
    fn comparisons_measure_and_lay_out_three_panels() {
        let a = RgbImage::from_pixel(40, 30, Rgb([100, 100, 100]));
        let mut b = a.clone();
        b.put_pixel(0, 0, Rgb([200, 100, 100]));
        b.put_pixel(1, 0, Rgb([101, 100, 100]));
        let (pa, pb) = (
            png(DynamicImage::ImageRgb8(a)),
            png(DynamicImage::ImageRgb8(b)),
        );
        let (same, _) = compare(("a", &pa), ("a", &pa), 1024).unwrap();
        assert_eq!((same.mae, same.rmse, same.max_diff), (0.0, 0.0, 0.0));
        assert_eq!(same.changed_pixels, 0);
        let (d, sheet) = compare(("a", &pa), ("b", &pb), 1024).unwrap();
        let samples = 40.0 * 30.0 * 3.0;
        assert!((d.mae - 101.0 / samples / 255.0).abs() < 1e-12);
        assert!((d.rmse - ((10000.0 + 1.0) / samples).sqrt() / 255.0).abs() < 1e-12);
        assert!((d.max_diff - 100.0 / 255.0).abs() < 1e-12);
        assert_eq!(d.changed_pixels, 1, "a 1/255 change is noise");
        assert!((d.changed_pixel_pct - 100.0 / 1200.0).abs() < 1e-9);
        assert!(!d.resized);
        let sheet = image::load_from_memory(&sheet).unwrap();
        assert!(sheet.width() > 3 * 40 && sheet.height() > 30);

        let small = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            20,
            15,
            Rgb([100, 100, 100]),
        )));
        let (r, _) = compare(("a", &pa), ("small", &small), 1024).unwrap();
        assert!(r.resized && r.mae < 1e-9);
    }
}
