//! Row-band redraw detector — 1:1 Rust port of Freefall's `brain/redraw.py`.
//!
//! After clicking a page row (such as a checkbox inside a web menu), the click ack often
//! arrives before the browser repaints the checkmark. This module compares only the row's
//! pixel band (widened slightly on the left for checkboxes, excluding the cursor hover box
//! around the click point) so the planner never sees an un-repainted frame and double-clicks.

pub const REDRAW_WAIT_MS: u64 = 1000;
pub const REDRAW_QUIET_MS: u64 = 400;
const BAND_LEFT_PX: i64 = 32;
const POINTER_BOX: [i64; 4] = [-8, -8, 32, 32];
const PIXEL_DELTA: u8 = 48;
const MIN_PIXELS: usize = 30;
const MIN_SHARE: f64 = 0.003;

/// Compute the compared band `[left, top, right, bottom)` for row `rect = [x, y, w, h]`.
pub fn band(rect: [i64; 4], width: u32, height: u32) -> Option<[u32; 4]> {
    let [x, y, w, h] = rect;
    let left = (x - BAND_LEFT_PX).max(0).min(width as i64) as u32;
    let top = y.max(0).min(height as i64) as u32;
    let right = (x + w).max(0).min(width as i64) as u32;
    let bottom = (y + h).max(0).min(height as i64) as u32;
    (right > left && bottom > top).then_some([left, top, right, bottom])
}

/// True when the pixels inside row `rect` visibly changed between `before_jpeg` and `after_jpeg`,
/// excluding a small box around `click` where hover highlights appear.
pub fn band_changed(
    before_jpeg: &[u8],
    after_jpeg: &[u8],
    rect: [i64; 4],
    click: Option<(i64, i64)>,
) -> bool {
    let Ok(img_a) = image::load_from_memory(before_jpeg) else {
        return false;
    };
    let Ok(img_b) = image::load_from_memory(after_jpeg) else {
        return false;
    };
    let a = img_a.to_luma8();
    let b = img_b.to_luma8();
    if a.dimensions() != b.dimensions() {
        return false;
    }
    let (w, h) = a.dimensions();
    let Some([left, top, right, bottom]) = band(rect, w, h) else {
        return false;
    };
    let excl = click.map(|(cx, cy)| {
        (
            cx + POINTER_BOX[0],
            cy + POINTER_BOX[1],
            cx + POINTER_BOX[2],
            cy + POINTER_BOX[3],
        )
    });
    let mut changed = 0usize;
    let bw = (right - left) as usize;
    let bh = (bottom - top) as usize;
    let area = (bw * bh).max(1);
    for y in top..bottom {
        for x in left..right {
            if let Some((ex0, ey0, ex1, ey1)) = excl {
                let (xi, yi) = (x as i64, y as i64);
                if xi >= ex0 && xi < ex1 && yi >= ey0 && yi < ey1 {
                    continue;
                }
            }
            let pa = a.get_pixel(x, y)[0];
            let pb = b.get_pixel(x, y)[0];
            if pa.abs_diff(pb) > PIXEL_DELTA {
                changed += 1;
            }
        }
    }
    changed >= MIN_PIXELS && (changed as f64) >= MIN_SHARE * (area as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_rgb(img: &image::RgbImage) -> Vec<u8> {
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img.clone())
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Jpeg)
            .unwrap();
        out
    }

    #[test]
    fn detects_checkbox_redraw_while_ignoring_pointer_hover_box() {
        let base = image::RgbImage::from_pixel(300, 120, image::Rgb([240, 240, 240]));
        let before = encode_rgb(&base);

        // Paint ONLY inside the click pointer box -> ignored!
        let mut hover_only = base.clone();
        for y in 42..58 {
            for x in 122..138 {
                hover_only.put_pixel(x, y, image::Rgb([30, 30, 30]));
            }
        }
        assert!(!band_changed(
            &before,
            &encode_rgb(&hover_only),
            [80, 35, 160, 30],
            Some((125, 45))
        ));

        // Paint a checkmark to the left of the text label -> detected!
        let mut checked = base;
        for y in 40..56 {
            for x in 55..70 {
                checked.put_pixel(x, y, image::Rgb([20, 20, 20]));
            }
        }
        assert!(band_changed(
            &before,
            &encode_rgb(&checked),
            [80, 35, 160, 30],
            Some((125, 45))
        ));
    }
}
