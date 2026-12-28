//! Vision grounding helpers inspired by `sayhand`:
//! - Enlarged red-ring crop around a click that caused no visible screen change (`build_press_zoom`)
//! - Side-by-side enlarged region crop that preserves full-screen context (`build_inspect_zoom`)
//! - Pre-click local region drift detection so stale clicks abort instead of hitting shifted UI (`region_drifted`)
//! - In-memory deduplicated screen history so the model can `look_back` at earlier pages (`FrameHistory`)

use std::collections::VecDeque;
use std::io::Cursor;
use std::time::{Duration, Instant};

use image::{imageops::FilterType, DynamicImage, Rgb, RgbImage};

use crate::commands::CoordinateSpace;

/// Half-size (in screenshot pixels) of the area verified before clicking.
pub const DRIFT_HALF_W: i64 = 60;
pub const DRIFT_HALF_H: i64 = 40;
/// Share of pixels in the target patch that must differ significantly to flag drift.
pub const DRIFT_THRESHOLD: f64 = 0.15;
/// Per-channel delta threshold to ignore minor JPEG compression noise / antialiasing.
const PIXEL_DIFF_EPS: u8 = 24;

/// Half-size around a no-effect click to crop for red-ring visual feedback.
const PRESS_CROP_W: u32 = 400;
const PRESS_CROP_H: u32 = 300;
/// Minimum inspect crop dimensions so the model always sees surrounding context.
const MIN_INSPECT_W: u32 = 200;
const MIN_INSPECT_H: u32 = 150;
/// Maximum enlargement scale factor for crops.
const MAX_ZOOM: f64 = 2.5;
/// Cap output crop dimensions to keep token/bandwidth costs modest.
const MAX_CROP_OUT_W: u32 = 1280;
const MAX_CROP_OUT_H: u32 = 960;

/// An extra enlarged JPEG image sent alongside the full screenshot.
#[derive(Debug, Clone)]
pub struct ExtraImage {
    pub jpeg_bytes: Vec<u8>,
    pub caption: String,
    /// True for one-shot diagnostic views (like red-ring press feedback) that should not be kept in multi-turn history.
    pub one_shot: bool,
}

fn encode_rgb_jpeg(img: &RgbImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Cursor::new(Vec::new());
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode_image(img)
        .map_err(|e| format!("encode crop jpeg: {e}"))?;
    Ok(out.into_inner())
}

/// Draw a high-contrast red target ring with white outline and 4 short crosshair ticks pointing at `(cx, cy)`.
/// The center itself is left untouched so the model can clearly see what pixel/text it actually clicked.
pub fn draw_target_ring(img: &mut RgbImage, cx: f64, cy: f64) {
    const RADIUS: f64 = 20.0;
    const TICK_LEN: f64 = 12.0;
    let (w, h) = (img.width() as i32, img.height() as i32);
    let reach = (RADIUS + TICK_LEN + 4.0) as i32;
    let x0 = (cx as i32 - reach).max(0);
    let x1 = (cx as i32 + reach + 1).min(w);
    let y0 = (cy as i32 - reach).max(0);
    let y1 = (cy as i32 + reach + 1).min(h);

    for y in y0..y1 {
        for x in x0..x1 {
            let dx = (x as f64 + 0.5 - cx).abs();
            let dy = (y as f64 + 0.5 - cy).abs();
            let tick = |along: f64, across: f64| {
                if (RADIUS..=RADIUS + TICK_LEN).contains(&along) {
                    across
                } else {
                    f64::MAX
                }
            };
            let dist = (dx.hypot(dy) - RADIUS)
                .abs()
                .min(tick(dx, dy))
                .min(tick(dy, dx));
            if dist <= 2.0 {
                img.put_pixel(x as u32, y as u32, Rgb([235, 32, 32]));
            } else if dist <= 4.0 {
                img.put_pixel(x as u32, y as u32, Rgb([255, 255, 255]));
            }
        }
    }
}

fn clamped_box_around(cx: f64, cy: f64, want_w: u32, want_h: u32, full_w: u32, full_h: u32) -> (u32, u32, u32, u32) {
    let cw = want_w.min(full_w).max(1);
    let ch = want_h.min(full_h).max(1);
    let x0 = (cx - cw as f64 / 2.0)
        .round()
        .clamp(0.0, (full_w - cw) as f64) as u32;
    let y0 = (cy - ch as f64 / 2.0)
        .round()
        .clamp(0.0, (full_h - ch) as f64) as u32;
    (x0, y0, cw, ch)
}

fn scaled_crop_size(cw: u32, ch: u32) -> (u32, u32) {
    let scale_w = MAX_CROP_OUT_W as f64 / cw.max(1) as f64;
    let scale_h = MAX_CROP_OUT_H as f64 / ch.max(1) as f64;
    let k = scale_w.min(scale_h).min(MAX_ZOOM).max(1.0);
    let out_w = ((cw as f64 * k).round() as u32).clamp(1, MAX_CROP_OUT_W);
    let out_h = ((ch as f64 * k).round() as u32).clamp(1, MAX_CROP_OUT_H);
    (out_w, out_h)
}

/// Build an enlarged close-up with a red target ring showing the exact pixel `(px, py)` that was clicked
/// when the click produced no visible screen change.
pub fn build_press_zoom(frame_jpeg: &[u8], px: i64, py: i64) -> Result<ExtraImage, String> {
    build_press_zoom_in_space(frame_jpeg, px, py, CoordinateSpace::Pixels)
}

pub fn build_press_zoom_in_space(
    frame_jpeg: &[u8],
    px: i64,
    py: i64,
    space: CoordinateSpace,
) -> Result<ExtraImage, String> {
    let full = image::load_from_memory(frame_jpeg)
        .map_err(|e| format!("decode frame for press zoom: {e}"))?
        .to_rgb8();
    let (fw, fh) = full.dimensions();
    if fw < 8 || fh < 8 {
        return Err("frame too small for press zoom".into());
    }
    let clamped_x = px.clamp(0, fw as i64 - 1) as f64;
    let clamped_y = py.clamp(0, fh as i64 - 1) as f64;
    let (x0, y0, cw, ch) = clamped_box_around(clamped_x, clamped_y, PRESS_CROP_W, PRESS_CROP_H, fw, fh);
    let cropped = DynamicImage::ImageRgb8(full).crop_imm(x0, y0, cw, ch);
    let (out_w, out_h) = scaled_crop_size(cw, ch);
    let mut zoomed = cropped.resize_exact(out_w, out_h, FilterType::CatmullRom).to_rgb8();

    let ring_x = (clamped_x + 0.5 - x0 as f64) * (out_w as f64 / cw as f64);
    let ring_y = (clamped_y + 0.5 - y0 as f64) * (out_h as f64 / ch as f64);
    draw_target_ring(&mut zoomed, ring_x, ring_y);

    let jpeg_bytes = encode_rgb_jpeg(&zoomed, 88)?;
    let caption = match space {
        CoordinateSpace::Pixels => {
            let ax = cw as f64 / out_w as f64;
            let ay = ch as f64 / out_h as f64;
            format!(
                "Enlarged close-up of your last click (which caused no visible screen change). The center of the red ring is the exact point you clicked: ({px}, {py}). This crop covers full-screen pixels ({x0}, {y0}) to ({}, {}) (point (u, v) on this crop = ({x0} + {ax:.3}*u, {y0} + {ay:.3}*v)). Check whether you missed slightly, hit a disabled control, or need a different approach. Always output FULL-SCREEN pixel coordinates.",
                x0 + cw,
                y0 + ch
            )
        }
        CoordinateSpace::Norm1000 => {
            let nx = ((px as f64 / fw.max(1) as f64) * 1000.0).round() as i64;
            let ny = ((py as f64 / fh.max(1) as f64) * 1000.0).round() as i64;
            let gx0 = ((x0 as f64 / fw.max(1) as f64) * 1000.0).round() as i64;
            let gy0 = ((y0 as f64 / fh.max(1) as f64) * 1000.0).round() as i64;
            let gx1 = (((x0 + cw) as f64 / fw.max(1) as f64) * 1000.0).round() as i64;
            let gy1 = (((y0 + ch) as f64 / fh.max(1) as f64) * 1000.0).round() as i64;
            format!(
                "Enlarged close-up of your last click (which caused no visible screen change). The center of the red ring is the exact 0-1000 point you clicked: ({nx}, {ny}). This crop covers 0-1000 full-screen region ({gx0}, {gy0}) to ({gx1}, {gy1}). Check whether you missed slightly, hit a disabled control, or need a different approach. Always output 0-1000 FULL-SCREEN coordinates."
            )
        }
    };
    Ok(ExtraImage {
        jpeg_bytes,
        caption,
        one_shot: true,
    })
}

/// Build an enlarged close-up for `inspect X Y W H` / `look_closer X Y W H` to send **alongside**
/// the full screenshot (never replacing the full screenshot).
pub fn build_inspect_zoom(frame_jpeg: &[u8], ix: i64, iy: i64, iw: i64, ih: i64) -> Result<ExtraImage, String> {
    build_inspect_zoom_in_space(frame_jpeg, ix, iy, iw, ih, CoordinateSpace::Pixels)
}

pub fn build_inspect_zoom_in_space(
    frame_jpeg: &[u8],
    ix: i64,
    iy: i64,
    iw: i64,
    ih: i64,
    space: CoordinateSpace,
) -> Result<ExtraImage, String> {
    let full = image::load_from_memory(frame_jpeg)
        .map_err(|e| format!("decode frame for inspect zoom: {e}"))?
        .to_rgb8();
    let (fw, fh) = full.dimensions();
    if fw < 8 || fh < 8 {
        return Err("frame too small for inspect zoom".into());
    }
    let rx0 = ix.clamp(0, fw as i64 - 1) as f64;
    let ry0 = iy.clamp(0, fh as i64 - 1) as f64;
    let rw = (iw.max(1) as f64).min(fw as f64);
    let rh = (ih.max(1) as f64).min(fh as f64);
    let cx = (rx0 + rw / 2.0).clamp(0.0, fw as f64 - 1.0);
    let cy = (ry0 + rh / 2.0).clamp(0.0, fh as f64 - 1.0);
    let want_w = (rw.round() as u32).max(MIN_INSPECT_W);
    let want_h = (rh.round() as u32).max(MIN_INSPECT_H);
    let (x0, y0, cw, ch) = clamped_box_around(cx, cy, want_w, want_h, fw, fh);

    let cropped = DynamicImage::ImageRgb8(full).crop_imm(x0, y0, cw, ch);
    let (out_w, out_h) = scaled_crop_size(cw, ch);
    let zoomed = cropped.resize_exact(out_w, out_h, FilterType::CatmullRom).to_rgb8();
    let jpeg_bytes = encode_rgb_jpeg(&zoomed, 90)?;

    let caption = match space {
        CoordinateSpace::Pixels => {
            let ax = cw as f64 / out_w as f64;
            let ay = ch as f64 / out_h as f64;
            format!(
                "Enlarged close-up of the region you requested: full-screen pixels ({x0}, {y0}) to ({}, {}) scaled to {out_w}x{out_h}. A point (u, v) on this close-up corresponds to ({x0} + {ax:.3}*u, {y0} + {ay:.3}*v) on the full screen. Always output FULL-SCREEN pixel coordinates.",
                x0 + cw,
                y0 + ch
            )
        }
        CoordinateSpace::Norm1000 => {
            let gx0 = ((x0 as f64 / fw.max(1) as f64) * 1000.0).round() as i64;
            let gy0 = ((y0 as f64 / fh.max(1) as f64) * 1000.0).round() as i64;
            let gx1 = (((x0 + cw) as f64 / fw.max(1) as f64) * 1000.0).round() as i64;
            let gy1 = (((y0 + ch) as f64 / fh.max(1) as f64) * 1000.0).round() as i64;
            format!(
                "Enlarged close-up of the region you requested (0-1000 full-screen region ({gx0}, {gy0}) to ({gx1}, {gy1})). Read details here and always output 0-1000 FULL-SCREEN coordinates."
            )
        }
    };
    Ok(ExtraImage {
        jpeg_bytes,
        caption,
        one_shot: false,
    })
}

/// Compare the local patch around `(px, py)` between the screenshot the model decided on (`seen_jpeg`)
/// and the live screenshot captured right before clicking (`live_jpeg`).
/// Returns `Ok(true)` if the area visibly changed (drifted) beyond `DRIFT_THRESHOLD`.
pub fn region_drifted(seen_jpeg: &[u8], live_jpeg: &[u8], px: i64, py: i64) -> Result<bool, String> {
    let a = image::load_from_memory(seen_jpeg)
        .map_err(|e| format!("decode seen frame: {e}"))?
        .to_rgb8();
    let b = image::load_from_memory(live_jpeg)
        .map_err(|e| format!("decode live frame: {e}"))?
        .to_rgb8();
    if a.dimensions() != b.dimensions() {
        return Ok(true);
    }
    let (w, h) = (a.width() as i64, a.height() as i64);
    let x0 = (px - DRIFT_HALF_W).clamp(0, w.saturating_sub(1)) as u32;
    let x1 = (px + DRIFT_HALF_W).clamp(1, w) as u32;
    let y0 = (py - DRIFT_HALF_H).clamp(0, h.saturating_sub(1)) as u32;
    let y1 = (py + DRIFT_HALF_H).clamp(1, h) as u32;
    if x1 <= x0 || y1 <= y0 {
        return Ok(false);
    }

    let mut total = 0u64;
    let mut diff = 0u64;
    // Step by 2 pixels for fast (<2ms) verification on full HD frames.
    for y in (y0..y1).step_by(2) {
        for x in (x0..x1).step_by(2) {
            let p = a.get_pixel(x, y).0;
            let q = b.get_pixel(x, y).0;
            total += 1;
            if p[0].abs_diff(q[0]) > PIXEL_DIFF_EPS
                || p[1].abs_diff(q[1]) > PIXEL_DIFF_EPS
                || p[2].abs_diff(q[2]) > PIXEL_DIFF_EPS
            {
                diff += 1;
            }
        }
    }
    if total == 0 {
        return Ok(false);
    }
    Ok((diff as f64 / total as f64) >= DRIFT_THRESHOLD)
}

/// Direct pixel-level comparison between a frame captured right before acting (`before_jpeg`)
/// and right after acting (`after_jpeg`), inspired by `sayhand/src/frame.rs`.
/// Returns `true` when either:
/// - More than 0.05% of the whole screen visibly changed (menu, window, scroll, page load), OR
/// - At least 18 sampled pixels inside a 240x160 patch around `near_pt` changed (focus ring,
///   checkbox toggle, button highlight, or a few typed characters).
/// Immune to FrameGate side effects and ignores minor JPEG compression noise (eps > 24).
pub fn frames_visibly_differ(
    before_jpeg: &[u8],
    after_jpeg: &[u8],
    near_pt: Option<(i64, i64)>,
) -> bool {
    let Ok(a_dyn) = image::load_from_memory(before_jpeg) else {
        return true;
    };
    let Ok(b_dyn) = image::load_from_memory(after_jpeg) else {
        return true;
    };
    let a = a_dyn.to_rgb8();
    let b = b_dyn.to_rgb8();
    if a.dimensions() != b.dimensions() {
        return true;
    }
    let (w, h) = (a.width() as i64, a.height() as i64);
    if w < 4 || h < 4 {
        return false;
    }
    let mut total_samples = 0u64;
    let mut changed_whole = 0u64;
    let mut changed_near = 0u64;
    let near_bounds = near_pt.map(|(px, py)| {
        (
            (px - 120).max(0) as u32,
            (px + 120).min(w) as u32,
            (py - 80).max(0) as u32,
            (py + 80).min(h) as u32,
        )
    });

    for y in (0..h as u32).step_by(2) {
        for x in (0..w as u32).step_by(2) {
            total_samples += 1;
            let p = a.get_pixel(x, y).0;
            let q = b.get_pixel(x, y).0;
            if p[0].abs_diff(q[0]) > PIXEL_DIFF_EPS
                || p[1].abs_diff(q[1]) > PIXEL_DIFF_EPS
                || p[2].abs_diff(q[2]) > PIXEL_DIFF_EPS
            {
                changed_whole += 1;
                if let Some((nx0, nx1, ny0, ny1)) = near_bounds {
                    if x >= nx0 && x < nx1 && y >= ny0 && y < ny1 {
                        changed_near += 1;
                    }
                }
            }
        }
    }
    let whole_thresh = ((total_samples as f64) * 0.0005).max(32.0) as u64;
    changed_whole >= whole_thresh || changed_near >= 18
}

// ============================================================================
// In-Memory Screen History (`FrameHistory`) for `look_back`
// ============================================================================

const THUMB_W: usize = 48;
const THUMB_H: usize = 27;
/// Maximum fraction of thumbnail cells that may differ for two captures to count as the same page.
const SAME_PAGE_DIFF: f32 = 0.035;
/// Maximum number of distinct pages retained in memory (never written to disk).
const MAX_HISTORY_PAGES: usize = 30;
/// Maximum age of a retained page (30 minutes).
const MAX_HISTORY_AGE: Duration = Duration::from_secs(1800);
/// Maximum pages listed to the model in prompt context.
const MAX_LISTED_PAGES: usize = 10;

#[derive(Debug, Clone)]
pub struct HistoryPage {
    pub id: u32,
    pub title: String,
    pub display_id: u32,
    pub width: u32,
    pub height: u32,
    pub first_seen: Instant,
    pub last_seen: Instant,
    pub thumb: Vec<u8>,
    pub jpeg_bytes: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct FrameHistory {
    pages: VecDeque<HistoryPage>,
    next_id: u32,
}

fn compute_thumb(jpeg_bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(jpeg_bytes).ok()?.to_rgb8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w == 0 || h == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(THUMB_W * THUMB_H);
    for cy in 0..THUMB_H {
        let y = (cy * h + h / 2) / THUMB_H;
        let y = y.min(h - 1) as u32;
        for cx in 0..THUMB_W {
            let x = (cx * w + w / 2) / THUMB_W;
            let x = x.min(w - 1) as u32;
            let p = img.get_pixel(x, y).0;
            let luma = ((p[0] as u32 * 77 + p[1] as u32 * 150 + p[2] as u32 * 29) >> 8) as u8;
            out.push(luma);
        }
    }
    Some(out)
}

fn thumb_diff(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 1.0;
    }
    let changed = a
        .iter()
        .zip(b.iter())
        .filter(|(x, y)| x.abs_diff(**y) > 8)
        .count();
    changed as f32 / a.len() as f32
}

impl FrameHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a captured frame in memory, updating the existing entry if it looks like the same page
    /// or appending a new numbered page otherwise.
    pub fn record(&mut self, display_id: u32, width: u32, height: u32, title: &str, jpeg_bytes: &[u8]) -> Option<u32> {
        let thumb = compute_thumb(jpeg_bytes)?;
        let now = Instant::now();
        self.pages
            .retain(|p| now.saturating_duration_since(p.last_seen) < MAX_HISTORY_AGE);

        let clean_title: String = title.trim().chars().take(60).collect();
        if let Some(pos) = self
            .pages
            .iter()
            .position(|p| p.display_id == display_id && thumb_diff(&p.thumb, &thumb) <= SAME_PAGE_DIFF)
        {
            let mut page = self.pages.remove(pos)?;
            page.last_seen = now;
            if !clean_title.is_empty() {
                page.title = clean_title;
            }
            page.width = width;
            page.height = height;
            page.thumb = thumb;
            page.jpeg_bytes = jpeg_bytes.to_vec();
            let id = page.id;
            self.pages.push_back(page);
            return Some(id);
        }

        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.pages.push_back(HistoryPage {
            id,
            title: clean_title,
            display_id,
            width,
            height,
            first_seen: now,
            last_seen: now,
            thumb,
            jpeg_bytes: jpeg_bytes.to_vec(),
        });
        while self.pages.len() > MAX_HISTORY_PAGES {
            self.pages.pop_front();
        }
        Some(id)
    }

    /// Format a compact directory of earlier pages (excluding the current screen) for the prompt.
    pub fn format_listing(&self, current_display: u32, current_jpeg: &[u8]) -> String {
        let cur_thumb = compute_thumb(current_jpeg);
        let now = Instant::now();
        let candidates: Vec<&HistoryPage> = self
            .pages
            .iter()
            .filter(|p| {
                if now.saturating_duration_since(p.last_seen) >= MAX_HISTORY_AGE {
                    return false;
                }
                if let Some(ref ct) = cur_thumb {
                    if p.display_id == current_display && thumb_diff(&p.thumb, ct) <= SAME_PAGE_DIFF {
                        return false;
                    }
                }
                true
            })
            .collect();
        if candidates.is_empty() {
            return String::new();
        }
        let start = candidates.len().saturating_sub(MAX_LISTED_PAGES);
        let mut lines = vec!["Earlier screens in memory (use `look_back ID` to inspect them alongside the current screen):".to_string()];
        for p in &candidates[start..] {
            let ago = now.saturating_duration_since(p.last_seen).as_secs();
            let title = if p.title.is_empty() { "(untitled)" } else { p.title.as_str() };
            lines.push(format!("- #{}: \"{}\" (display {}, {}s ago)", p.id, title, p.display_id, ago));
        }
        lines.join("\n")
    }

    pub fn get(&self, id: u32) -> Option<&HistoryPage> {
        self.pages.iter().find(|p| p.id == id)
    }

    pub fn len(&self) -> usize {
        self.pages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_pixel(w, h, Rgb(rgb));
        encode_rgb_jpeg(&img, 95).unwrap()
    }

    #[test]
    fn press_zoom_draws_red_ring_centered_on_click_and_keeps_center_visible() {
        let mut img = RgbImage::from_pixel(1280, 720, Rgb([120, 120, 120]));
        // Draw a distinct dark marker at the clicked point (640, 360)
        for dy in -1..=1 {
            for dx in -1..=1 {
                img.put_pixel((640 + dx) as u32, (360 + dy) as u32, Rgb([10, 10, 10]));
            }
        }
        let base = encode_rgb_jpeg(&img, 95).unwrap();
        let extra = build_press_zoom(&base, 640, 360).unwrap();
        assert!(extra.one_shot);
        assert!(extra.caption.contains("(640, 360)"));
        let decoded = image::load_from_memory(&extra.jpeg_bytes).unwrap().to_rgb8();
        let mut red_xs = Vec::new();
        let mut red_ys = Vec::new();
        for (x, y, p) in decoded.enumerate_pixels() {
            if p.0[0] > 180 && p.0[1] < 80 && p.0[2] < 80 {
                red_xs.push(x as f64);
                red_ys.push(y as f64);
            }
        }
        assert!(!red_xs.is_empty(), "expected visible red ring pixels");
        let mean_x = red_xs.iter().sum::<f64>() / red_xs.len() as f64;
        let mean_y = red_ys.iter().sum::<f64>() / red_ys.len() as f64;
        assert!((mean_x - decoded.width() as f64 / 2.0).abs() < 4.0);
        assert!((mean_y - decoded.height() as f64 / 2.0).abs() < 4.0);
        // Center pixel itself must remain dark (not painted over by the ring)
        let center = decoded.get_pixel(decoded.width() / 2, decoded.height() / 2).0;
        assert!(center[0] < 60 && center[1] < 60 && center[2] < 60);
    }

    #[test]
    fn inspect_zoom_reports_exact_coordinate_mapping_formula() {
        let base = solid_jpeg(1280, 720, [80, 90, 100]);
        let extra = build_inspect_zoom(&base, 300, 200, 240, 180).unwrap();
        assert!(!extra.one_shot);
        assert!(extra.caption.contains("FULL-SCREEN pixel coordinates"));
        let decoded = image::load_from_memory(&extra.jpeg_bytes).unwrap().to_rgb8();
        assert!(decoded.width() >= 240 * 2);

        let norm = build_inspect_zoom_in_space(&base, 300, 200, 240, 180, CoordinateSpace::Norm1000).unwrap();
        assert!(norm.caption.contains("0-1000 FULL-SCREEN coordinates"));
        assert!(!norm.caption.contains("pixel coordinates"));

        let press_norm = build_press_zoom_in_space(&base, 640, 360, CoordinateSpace::Norm1000).unwrap();
        assert!(press_norm.caption.contains("(500, 500)"));
        assert!(press_norm.caption.contains("0-1000"));
        assert!(!press_norm.caption.contains("pixel space"));
    }

    #[test]
    fn region_drifted_detects_local_ui_shift_and_ignores_distant_change() {
        let mut img1 = RgbImage::from_pixel(800, 600, Rgb([200, 200, 200]));
        let mut img2 = img1.clone();
        // Change far away from (400, 300)
        for y in 0..80 {
            for x in 0..80 {
                img2.put_pixel(x, y, Rgb([20, 20, 20]));
            }
        }
        let j1 = encode_rgb_jpeg(&img1, 95).unwrap();
        let j2 = encode_rgb_jpeg(&img2, 95).unwrap();
        assert!(!region_drifted(&j1, &j2, 400, 300).unwrap());

        // Now change right on top of (400, 300)
        for y in 270..330 {
            for x in 360..440 {
                img1.put_pixel(x, y, Rgb([10, 20, 220]));
            }
        }
        let j3 = encode_rgb_jpeg(&img1, 95).unwrap();
        assert!(region_drifted(&j2, &j3, 400, 300).unwrap());
    }

    #[test]
    fn frame_history_deduplicates_same_page_and_lists_earlier_pages() {
        let mut hist = FrameHistory::new();
        let p1 = solid_jpeg(640, 360, [30, 40, 50]);
        let p2 = solid_jpeg(640, 360, [220, 210, 200]);
        let id1 = hist.record(1, 640, 360, "Price List", &p1).unwrap();
        let id1_again = hist.record(1, 640, 360, "Price List", &p1).unwrap();
        assert_eq!(id1, id1_again);
        let id2 = hist.record(1, 640, 360, "Checkout", &p2).unwrap();
        assert_ne!(id1, id2);
        assert_eq!(hist.len(), 2);

        // When currently viewing p2, listing should show p1 but omit p2
        let list = hist.format_listing(1, &p2);
        assert!(list.contains("Price List"));
        assert!(!list.contains("Checkout"));
        assert!(hist.get(id1).is_some());
    }

    #[test]
    fn frames_visibly_differ_catches_small_click_feedback_and_ignores_identical_frames() {
        let mut a = RgbImage::from_pixel(1280, 720, Rgb([180, 180, 180]));
        let ja = encode_rgb_jpeg(&a, 90).unwrap();
        assert!(!frames_visibly_differ(&ja, &ja, Some((500, 300))));

        // Small checkbox / focus ring change (20x20 patch) right near click (500, 300)
        for y in 290..310 {
            for x in 490..510 {
                a.put_pixel(x, y, Rgb([30, 110, 240]));
            }
        }
        let jb = encode_rgb_jpeg(&a, 90).unwrap();
        assert!(frames_visibly_differ(&ja, &jb, Some((500, 300))));
        // Far away from the click, a tiny 20x20 patch (<0.05% of 1280x720) should NOT fool a distant click
        assert!(!frames_visibly_differ(&ja, &jb, Some((50, 50))));
    }
}
