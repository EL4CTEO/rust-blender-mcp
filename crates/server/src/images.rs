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

/// Encodes one rendered image (PNG/JPEG/BMP/etc.), optionally cropping to a
/// normalized [x0, y0, x1, y1] rectangle (top-left origin), as a scaled JPEG.
/// Returns (jpeg_bytes, full_size, preview_size).
pub fn crop_preview(
    bytes: &[u8],
    crop: Option<[f32; 4]>,
    max_side: u32,
) -> anyhow::Result<(Vec<u8>, [u32; 2], [u32; 2])> {
    let mut img = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .decode()
        .context("decoding rendered image")?;
    let full = [img.width(), img.height()];
    if let Some([x0, y0, x1, y1]) = crop {
        anyhow::ensure!(
            (0.0..=1.0).contains(&x0)
                && (0.0..=1.0).contains(&y0)
                && (0.0..=1.0).contains(&x1)
                && (0.0..=1.0).contains(&y1)
                && x1 > x0
                && y1 > y0,
            "crop must be [x0, y0, x1, y1] within 0..1 with x1 > x0 and y1 > y0"
        );
        let px = (x0 * full[0] as f32).floor() as u32;
        let py = (y0 * full[1] as f32).floor() as u32;
        let pw = (((x1 - x0) * full[0] as f32).round() as u32)
            .max(1)
            .min(full[0].saturating_sub(px));
        let ph = (((y1 - y0) * full[1] as f32).round() as u32)
            .max(1)
            .min(full[1].saturating_sub(py));
        img = img.crop_imm(px, py, pw, ph);
    }
    let flat = fit(flatten(img), max_side.max(1));
    let preview_size = [flat.width(), flat.height()];
    Ok((to_jpeg(&flat, 85)?, full, preview_size))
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
}
