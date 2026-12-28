//! Freefall-parity frame processing, dense 256x160 luma change gate, coordinate mapping,
//! pixel-to-scroll-line conversion, and OS-neutral event/held-state planning.
//!
//! Ported from:
//! - `app/Sources/FreefallClient/FrameGate.swift`
//! - `clients/windows/src/frame.rs`
//! - `clients/core/src/plan.rs`

use std::fmt;

use crate::commands::Command;

/// Maximum longer edge before JPEG encoding (matches Freefall `frame::MAX_EDGE`).
pub const MAX_EDGE: u32 = 1920;

/// Screenshot pixels per scroll line (matches Freefall `SCROLL_PX_PER_LINE`).
pub const SCROLL_PX_PER_LINE: i64 = 40;

/// Lines per mouse wheel notch (120 px = 3 lines = 1 Windows `WHEEL_DELTA`).
pub const LINES_PER_NOTCH: i64 = 3;

/// Packed 8-bit BGRA image (`width * 4` bytes per row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bgra {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Bgra {
    pub fn black(width: u32, height: u32) -> Bgra {
        let mut data = vec![0u8; width as usize * height as usize * 4];
        for px in data.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Bgra { width, height, data }
    }

    /// Copy rows out of a padded staging buffer (`row_pitch` bytes per row).
    pub fn from_rows(width: u32, height: u32, row_pitch: usize, src: &[u8]) -> Result<Bgra, String> {
        let row = width as usize * 4;
        if width == 0
            || height == 0
            || row_pitch < row
            || src.len() < row_pitch * (height as usize).saturating_sub(1) + row
        {
            return Err("capture: short texture readback".into());
        }
        let mut data = Vec::with_capacity(row * height as usize);
        for y in 0..height as usize {
            data.extend_from_slice(&src[y * row_pitch..y * row_pitch + row]);
        }
        Ok(Bgra { width, height, data })
    }

    fn px(&self, x: u32, y: u32) -> &[u8] {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        &self.data[i..i + 4]
    }

    /// Convert BGRA pixels into tight 24-bit RGB bytes for `image::RgbImage`.
    pub fn to_rgb24(&self) -> Vec<u8> {
        let mut rgb = Vec::with_capacity(self.width as usize * self.height as usize * 3);
        for px in self.data.chunks_exact(4) {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
        rgb
    }

    /// 24-bit BGR rows padded to 4-byte boundaries (for Windows WIC JPEG encoder).
    pub fn to_bgr24(&self) -> (u32, Vec<u8>) {
        let stride = (self.width as usize * 3).div_ceil(4) * 4;
        let mut out = vec![0u8; stride * self.height as usize];
        for y in 0..self.height as usize {
            for x in 0..self.width as usize {
                let s = (y * self.width as usize + x) * 4;
                let d = y * stride + x * 3;
                out[d..d + 3].copy_from_slice(&self.data[s..s + 3]);
            }
        }
        (stride as u32, out)
    }
}

/// Whether a capture content size contains pixels (minimized/resizing windows report 0x0).
pub fn has_pixels(width: i32, height: i32) -> bool {
    width > 0 && height > 0
}

/// True when content grew larger than the capture pool's allocated buffers.
pub fn cut_off(content: [i32; 2], buffers: [i32; 2]) -> bool {
    content[0] > buffers[0] || content[1] > buffers[1]
}

fn clamp_rect(r: [f64; 4], w: u32, h: u32) -> Option<[u32; 4]> {
    let x0 = r[0].floor().max(0.0) as i64;
    let y0 = r[1].floor().max(0.0) as i64;
    let x1 = ((r[0] + r[2]).ceil() as i64).min(w as i64);
    let y1 = ((r[1] + r[3]).ceil() as i64).min(h as i64);
    (x1 > x0 && y1 > y0).then_some([x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32])
}

/// Crop `region` (global coordinates) out of `src` whose top-left is at `origin`.
pub fn crop(src: &Bgra, origin: [f64; 2], region: [f64; 4]) -> Result<Bgra, String> {
    let local = [
        region[0] - origin[0],
        region[1] - origin[1],
        region[2],
        region[3],
    ];
    let [x, y, w, h] =
        clamp_rect(local, src.width, src.height).ok_or("capture: region outside the display")?;
    let mut data = Vec::with_capacity(w as usize * h as usize * 4);
    for row in y..y + h {
        let start = (row as usize * src.width as usize + x as usize) * 4;
        data.extend_from_slice(&src.data[start..start + w as usize * 4]);
    }
    Ok(Bgra {
        width: w,
        height: h,
        data,
    })
}

/// One captured window layer for Private-mode compositing.
pub struct Layer<'a> {
    pub image: &'a Bgra,
    pub origin: [f64; 2],
    pub keep: [f64; 4],
}

/// Composite per-window captures onto a black canvas of `region` in paint order (bottom first).
pub fn composite(region: [f64; 4], layers: &[Layer<'_>]) -> Bgra {
    let w = region[2].round().max(1.0) as u32;
    let h = region[3].round().max(1.0) as u32;
    let mut out = Bgra::black(w, h);
    for l in layers {
        let local = [
            l.keep[0] - region[0],
            l.keep[1] - region[1],
            l.keep[2],
            l.keep[3],
        ];
        let Some([x, y, kw, kh]) = clamp_rect(local, w, h) else {
            continue;
        };
        let src_x = |ox: u32| region[0] + ox as f64 - l.origin[0];
        let mut ox = x;
        while ox < x + kw {
            let gx = src_x(ox);
            if !(0.0..l.image.width as f64).contains(&gx) {
                ox += 1;
                continue;
            }
            let sx = gx as u32;
            let limit = (x + kw - ox).min(l.image.width - sx);
            let len = (1..limit)
                .find(|&i| src_x(ox + i) as u32 != sx + i)
                .unwrap_or(limit);
            let bytes = len as usize * 4;
            for oy in y..y + kh {
                let gy = region[1] + oy as f64 - l.origin[1];
                if !(0.0..l.image.height as f64).contains(&gy) {
                    continue;
                }
                let s = (gy as usize * l.image.width as usize + sx as usize) * 4;
                let d = (oy as usize * w as usize + ox as usize) * 4;
                let src_slice = &l.image.data[s..s + bytes];
                let dst_slice = &mut out.data[d..d + bytes];
                for (to, from) in dst_slice.chunks_exact_mut(4).zip(src_slice.chunks_exact(4)) {
                    to[..3].copy_from_slice(&from[..3]);
                }
            }
            ox += len;
        }
    }
    out
}

/// Downscale using a box filter until neither edge exceeds `max_edge`, preserving aspect ratio.
pub fn fit(src: Bgra, max_edge: u32) -> Bgra {
    let edge = max_edge.max(1);
    if src.height <= src.width.max(edge) || src.width == 0 {
        return downscale(src, edge);
    }
    let width = ((src.width as u64 * edge as u64) / src.height as u64).max(1) as u32;
    resize(src, width, edge)
}

pub fn downscale(src: Bgra, max_width: u32) -> Bgra {
    if src.width <= max_width || src.width == 0 {
        return src;
    }
    let w = max_width.max(1);
    let h = ((src.height as u64 * w as u64) / src.width as u64).max(1) as u32;
    resize(src, w, h)
}

fn resize(src: Bgra, w: u32, h: u32) -> Bgra {
    // High-quality bilinear downscale/resize (much sharper UI text & edges than blocky box average).
    let mut data = vec![0u8; w as usize * h as usize * 4];
    let sw = src.width as f64;
    let sh = src.height as f64;
    let dw = w.max(1) as f64;
    let dh = h.max(1) as f64;
    let max_sx = src.width.saturating_sub(1);
    let max_sy = src.height.saturating_sub(1);

    for y in 0..h {
        let fy = ((y as f64 + 0.5) * sh / dh - 0.5).clamp(0.0, max_sy as f64);
        let y0 = fy.floor() as u32;
        let y1 = (y0 + 1).min(max_sy);
        let wy = fy - y0 as f64;
        let wy0 = 1.0 - wy;
        for x in 0..w {
            let fx = ((x as f64 + 0.5) * sw / dw - 0.5).clamp(0.0, max_sx as f64);
            let x0 = fx.floor() as u32;
            let x1 = (x0 + 1).min(max_sx);
            let wx = fx - x0 as f64;
            let wx0 = 1.0 - wx;

            let p00 = src.px(x0, y0);
            let p10 = src.px(x1, y0);
            let p01 = src.px(x0, y1);
            let p11 = src.px(x1, y1);

            let i = (y as usize * w as usize + x as usize) * 4;
            for c in 0..4 {
                let top = p00[c] as f64 * wx0 + p10[c] as f64 * wx;
                let bot = p01[c] as f64 * wx0 + p11[c] as f64 * wx;
                data[i + c] = (top * wy0 + bot * wy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    Bgra {
        width: w,
        height: h,
        data,
    }
}

/// Explain why Windows.Graphics.Capture is unavailable in plain language.
pub fn capture_unavailable(session: Option<u32>, supported: Result<bool, String>) -> Option<String> {
    if session == Some(0) {
        return Some(
            "capture: process runs in Windows session 0 (service/SSH), which has no interactive desktop"
                .into(),
        );
    }
    match supported {
        Ok(true) => None,
        Ok(false) => Some("capture: Windows.Graphics.Capture is not available in this session".into()),
        Err(e) => Some(format!("capture: Windows.Graphics.Capture check failed: {e}")),
    }
}

/// Dense 256x160 luma sample grid change detector (exact Freefall `FrameGate.swift` parity).
///
/// Samples one point every ~5px on a 1280px frame so even a few typed characters or
/// small UI badge updates are reliably detected and reported with their bounding `[x, y, w, h]`.
#[derive(Debug, Clone)]
pub struct FrameGate {
    pub threshold: i32,
    last: Option<Vec<u8>>,
}

impl Default for FrameGate {
    fn default() -> Self {
        Self::new(6)
    }
}

impl FrameGate {
    pub const COLS: usize = 256;
    pub const ROWS: usize = 160;

    pub fn new(threshold: i32) -> Self {
        Self {
            threshold,
            last: None,
        }
    }

    pub fn reset(&mut self) {
        self.last = None;
    }

    /// Sample a 256x160 luma grid from packed 32-bit BGRA pixels.
    pub fn grid_bgra(bytes: &[u8], width: u32, height: u32, bytes_per_row: usize) -> Vec<u8> {
        let mut out = vec![0u8; Self::COLS * Self::ROWS];
        if width == 0 || height == 0 || bytes.is_empty() {
            return out;
        }
        let w = width as usize;
        let h = height as usize;
        let xs: Vec<usize> = (0..Self::COLS)
            .map(|c| (w - 1).min((c * w + w / 2) / Self::COLS) * 4)
            .collect();
        for r in 0..Self::ROWS {
            let row_y = (h - 1).min((r * h + h / 2) / Self::ROWS);
            let row_off = row_y * bytes_per_row;
            if row_off >= bytes.len() {
                continue;
            }
            for (c, &xo) in xs.iter().enumerate() {
                let o = row_off + xo;
                if o + 2 < bytes.len() {
                    let b = bytes[o] as i32;
                    let g = bytes[o + 1] as i32;
                    let red = bytes[o + 2] as i32;
                    out[r * Self::COLS + c] = ((b * 29 + g * 150 + red * 77) >> 8) as u8;
                }
            }
        }
        out
    }

    /// Sample a 256x160 luma grid from packed 24-bit RGB pixels.
    pub fn grid_rgb(bytes: &[u8], width: u32, height: u32) -> Vec<u8> {
        let mut out = vec![0u8; Self::COLS * Self::ROWS];
        if width == 0 || height == 0 || bytes.is_empty() {
            return out;
        }
        let w = width as usize;
        let h = height as usize;
        let row_bytes = w * 3;
        let xs: Vec<usize> = (0..Self::COLS)
            .map(|c| (w - 1).min((c * w + w / 2) / Self::COLS) * 3)
            .collect();
        for r in 0..Self::ROWS {
            let row_y = (h - 1).min((r * h + h / 2) / Self::ROWS);
            let row_off = row_y * row_bytes;
            if row_off >= bytes.len() {
                continue;
            }
            for (c, &xo) in xs.iter().enumerate() {
                let o = row_off + xo;
                if o + 2 < bytes.len() {
                    let red = bytes[o] as i32;
                    let g = bytes[o + 1] as i32;
                    let b = bytes[o + 2] as i32;
                    out[r * Self::COLS + c] = ((b * 29 + g * 150 + red * 77) >> 8) as u8;
                }
            }
        }
        out
    }

    /// Feed a sampled grid; returns `None` when unchanged, or `Some([x, y, w, h])` in frame pixels.
    pub fn feed(&mut self, grid: Vec<u8>, width: u32, height: u32) -> Option<[i64; 4]> {
        let Some(prev) = self.last.as_ref().filter(|p| p.len() == grid.len()) else {
            self.last = Some(grid);
            return Some([0, 0, width as i64, height as i64]);
        };
        let mut min_c = usize::MAX;
        let mut min_r = usize::MAX;
        let mut max_c: isize = -1;
        let mut max_r: isize = -1;
        for (i, (&a, &b)) in grid.iter().zip(prev.iter()).enumerate() {
            if (a as i32 - b as i32).abs() > self.threshold {
                let r = i / Self::COLS;
                let c = i % Self::COLS;
                min_c = min_c.min(c);
                max_c = max_c.max(c as isize);
                min_r = min_r.min(r);
                max_r = max_r.max(r as isize);
            }
        }
        if max_c < 0 {
            return None;
        }
        self.last = Some(grid);
        let cw = width as f64 / Self::COLS as f64;
        let rh = height as f64 / Self::ROWS as f64;
        let x = (min_c as f64 * cw) as i64;
        let y = (min_r as f64 * rh) as i64;
        let x2 = ((max_c + 1) as f64 * cw) as i64;
        let y2 = ((max_r + 1) as f64 * rh) as i64;
        Some([x, y, (x2 - x).max(1), (y2 - y).max(1)])
    }
}

/// Frame-pixel to global-point coordinate mapping (exact Freefall `Mapping` parity).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    pub region: [f64; 4],
    pub frame: [u32; 2],
}

impl Mapping {
    pub fn to_global(&self, px: i64, py: i64) -> Result<(f64, f64), String> {
        let [w, h] = self.frame;
        if w == 0 || h == 0 || px < 0 || py < 0 || px >= w as i64 || py >= h as i64 {
            return Err("bad_command: point outside the frame".into());
        }
        let sx = self.region[2] / w as f64;
        let sy = self.region[3] / h as f64;
        Ok((
            self.region[0] + (px as f64 + 0.5) * sx,
            self.region[1] + (py as f64 + 0.5) * sy,
        ))
    }

    pub fn to_shot(&self, gx: f64, gy: f64) -> Option<(i64, i64)> {
        if self.region[2] <= 0.0 || self.region[3] <= 0.0 {
            return None;
        }
        let px = ((gx - self.region[0]) / self.region[2] * self.frame[0] as f64).floor() as i64;
        let py = ((gy - self.region[1]) / self.region[3] * self.frame[1] as f64).floor() as i64;
        if px < 0 || py < 0 || px >= self.frame[0] as i64 || py >= self.frame[1] as i64 {
            return None;
        }
        Some((px, py))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn from_str_opt(s: Option<&str>) -> Self {
        match s.unwrap_or("left") {
            "right" => Button::Right,
            "middle" => Button::Middle,
            _ => Button::Left,
        }
    }

    pub fn held_name(self) -> &'static str {
        match self {
            Button::Left => "mouse_left",
            Button::Right => "mouse_right",
            Button::Middle => "mouse_middle",
        }
    }
}

pub fn mouse_button(key: &str) -> Option<Button> {
    match key {
        "mouse_left" | "left" => Some(Button::Left),
        "mouse_right" | "right" => Some(Button::Right),
        "mouse_middle" | "middle" => Some(Button::Middle),
        _ => None,
    }
}

/// OS-neutral low-level events planned from one Pi-Dive command line.
#[derive(Debug, Clone, PartialEq)]
pub enum PlannedEvent {
    MouseMove { x: f64, y: f64 },
    MouseDown { button: Button },
    MouseUp { button: Button },
    /// Wheel lines, positive up and left (CGEvent sign; `scroll_lines` converts from pixels).
    Scroll { dx: i64, dy: i64 },
    KeyDown { key: String },
    KeyUp { key: String },
    Unicode { text: String },
    Sleep { ms: u64 },
}

impl fmt::Display for PlannedEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = |b: &Button| match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        };
        match self {
            PlannedEvent::MouseMove { x, y } => write!(f, "mouse_move {x:.1} {y:.1}"),
            PlannedEvent::MouseDown { button } => write!(f, "mouse_down {}", b(button)),
            PlannedEvent::MouseUp { button } => write!(f, "mouse_up {}", b(button)),
            PlannedEvent::Scroll { dx, dy } => write!(f, "scroll {dx} {dy}"),
            PlannedEvent::KeyDown { key } => write!(f, "key_down {key}"),
            PlannedEvent::KeyUp { key } => write!(f, "key_up {key}"),
            PlannedEvent::Unicode { text } => write!(f, "unicode {} chars", text.chars().count()),
            PlannedEvent::Sleep { ms } => write!(f, "sleep {ms}"),
        }
    }
}

/// Tracks keys and mouse buttons currently held down by the agent, plus where the
/// first held button went down so a stop/interrupt moves back there before releasing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Held {
    keys: Vec<String>,
    buttons: Vec<Button>,
    pointer: Option<(f64, f64)>,
    pressed_at: Option<(f64, f64)>,
}

impl Held {
    pub fn has_button(&self) -> bool {
        !self.buttons.is_empty()
    }

    pub fn apply(&mut self, e: &PlannedEvent) {
        match e {
            PlannedEvent::KeyDown { key } if !self.keys.contains(key) => {
                self.keys.push(key.clone())
            }
            PlannedEvent::KeyUp { key } => self.keys.retain(|k| k != key),
            PlannedEvent::MouseMove { x, y } => self.pointer = Some((*x, *y)),
            PlannedEvent::MouseDown { button } if !self.buttons.contains(button) => {
                if self.buttons.is_empty() {
                    self.pressed_at = self.pointer;
                }
                self.buttons.push(*button);
            }
            PlannedEvent::MouseUp { button } => {
                self.buttons.retain(|b| b != button);
                if self.buttons.is_empty() {
                    self.pressed_at = None;
                }
            }
            _ => {}
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    pub fn buttons(&self) -> &[Button] {
        &self.buttons
    }

    pub fn pressed_at(&self) -> Option<(f64, f64)> {
        self.pressed_at
    }

    pub fn names(&self) -> Vec<String> {
        self.keys
            .iter()
            .cloned()
            .chain(self.buttons.iter().map(|b| b.held_name().to_string()))
            .collect()
    }

    /// Release everything in place (used by explicit `release all`).
    pub fn release_events(&self) -> Vec<PlannedEvent> {
        self.buttons
            .iter()
            .map(|b| PlannedEvent::MouseUp { button: *b })
            .chain(
                self.keys
                    .iter()
                    .rev()
                    .map(|k| PlannedEvent::KeyUp { key: k.clone() }),
            )
            .collect()
    }

    /// Stop/interrupt release: moves a held mouse button back to where it went down first,
    /// so releasing never clicks whatever the drag hovered over.
    pub fn let_go_events(&self) -> Vec<PlannedEvent> {
        let back = match self.pressed_at {
            Some((x, y)) if !self.buttons.is_empty() => Some(PlannedEvent::MouseMove { x, y }),
            _ => None,
        };
        back.into_iter().chain(self.release_events()).collect()
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.buttons.clear();
        self.pressed_at = None;
    }
}

/// Convert screenshot pixels (`DY > 0` down, `DX > 0` right) to signed wheel lines
/// (positive up/left) using Freefall's exact half-to-even rounding rule.
pub fn scroll_lines(pixels: i64) -> i64 {
    let lines = (pixels as f64 / SCROLL_PX_PER_LINE as f64).round_ties_even() as i64;
    if lines == 0 {
        -pixels.signum()
    } else {
        -lines
    }
}

/// Plan one parsed Pi-Dive command into OS-neutral `PlannedEvent`s.
pub fn plan_command(cmd: &Command, map: &Mapping) -> Result<Vec<PlannedEvent>, String> {
    use PlannedEvent::*;
    let at = |x: i64, y: i64| map.to_global(x, y).map(|(gx, gy)| MouseMove { x: gx, y: gy });
    let click_seq = |button: Button, n: usize| {
        (0..n).flat_map(move |_| [MouseDown { button }, MouseUp { button }])
    };
    Ok(match cmd.verb.as_str() {
        "move" => vec![at(cmd.int("x"), cmd.int("y"))?],
        "click" => {
            let button = Button::from_str_opt(cmd.str_arg("button"));
            let count = cmd.int("count").clamp(1, 3) as usize;
            std::iter::once(at(cmd.int("x"), cmd.int("y"))?)
                .chain(click_seq(button, count))
                .collect()
        }
        "double" => std::iter::once(at(cmd.int("x"), cmd.int("y"))?)
            .chain(click_seq(Button::Left, 2))
            .collect(),
        "drag" => {
            let (x1, y1) = map.to_global(cmd.int("x1"), cmd.int("y1"))?;
            let (x2, y2) = map.to_global(cmd.int("x2"), cmd.int("y2"))?;
            let mut out = vec![MouseMove { x: x1, y: y1 }, MouseDown { button: Button::Left }];
            let steps = 8;
            for s in 1..=steps {
                let frac = s as f64 / steps as f64;
                out.push(MouseMove {
                    x: x1 + (x2 - x1) * frac,
                    y: y1 + (y2 - y1) * frac,
                });
                if s < steps {
                    out.push(Sleep { ms: 8 });
                }
            }
            out.push(MouseUp { button: Button::Left });
            out
        }
        "scroll" => vec![
            at(cmd.int("x"), cmd.int("y"))?,
            Scroll {
                dx: scroll_lines(cmd.int("dx")),
                dy: scroll_lines(cmd.int("dy")),
            },
        ],
        "type" => vec![Unicode {
            text: cmd.str_arg("text").unwrap_or("").to_string(),
        }],
        "press" => {
            let keys = cmd.keys_arg();
            keys.iter()
                .map(|k| KeyDown { key: k.clone() })
                .chain(keys.iter().rev().map(|k| KeyUp { key: k.clone() }))
                .collect()
        }
        "hold" => {
            let key = cmd.str_arg("key").unwrap_or("");
            if key == "mouse" {
                let btn = Button::from_str_opt(cmd.str_arg("button"));
                vec![MouseDown { button: btn }]
            } else {
                vec![KeyDown {
                    key: key.to_string(),
                }]
            }
        }
        "release" => {
            let key = cmd.str_arg("key").unwrap_or("");
            if key == "all" {
                vec![]
            } else if key == "mouse" {
                let btn = Button::from_str_opt(cmd.str_arg("button"));
                vec![MouseUp { button: btn }]
            } else {
                vec![KeyUp {
                    key: key.to_string(),
                }]
            }
        }
        "wait" => vec![Sleep {
            ms: cmd.int("ms").clamp(0, 10_000) as u64,
        }],
        _ => vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_gate_detects_small_localized_changes() {
        let mut gate = FrameGate::default();
        let mut img = vec![100u8; 256 * 160 * 3];
        let first = gate.feed(FrameGate::grid_rgb(&img, 256, 160), 256, 160);
        assert_eq!(first, Some([0, 0, 256, 160]));
        assert_eq!(gate.feed(FrameGate::grid_rgb(&img, 256, 160), 256, 160), None);
        // Modify a small patch around (50, 40)
        for y in 40..44 {
            for x in 50..56 {
                let idx = (y * 256 + x) * 3;
                img[idx] = 220;
                img[idx + 1] = 220;
                img[idx + 2] = 220;
            }
        }
        let changed = gate.feed(FrameGate::grid_rgb(&img, 256, 160), 256, 160);
        assert!(changed.is_some());
        let [cx, cy, cw, ch] = changed.unwrap();
        assert!((48..=52).contains(&cx) && (38..=42).contains(&cy));
        assert!(cw <= 12 && ch <= 10);
    }

    #[test]
    fn mapping_scroll_lines_and_held_let_go_match_freefall() {
        let map = Mapping {
            region: [100.0, 50.0, 640.0, 400.0],
            frame: [1280, 800],
        };
        assert_eq!(map.to_global(0, 0).unwrap(), (100.25, 50.25));
        assert_eq!(map.to_global(1279, 799).unwrap(), (739.75, 449.75));
        assert!(map.to_global(1280, 0).is_err());

        assert_eq!(scroll_lines(360), -9);
        assert_eq!(scroll_lines(120), -3);
        assert_eq!(scroll_lines(3), -1);
        assert_eq!(scroll_lines(-59), 1);
        assert_eq!(scroll_lines(100), -2); // round ties to even

        let mut h = Held::default();
        h.apply(&PlannedEvent::MouseMove { x: 10.0, y: 20.0 });
        h.apply(&PlannedEvent::MouseDown {
            button: Button::Left,
        });
        h.apply(&PlannedEvent::MouseMove { x: 80.0, y: 90.0 });
        assert_eq!(
            h.let_go_events(),
            vec![
                PlannedEvent::MouseMove { x: 10.0, y: 20.0 },
                PlannedEvent::MouseUp {
                    button: Button::Left
                }
            ]
        );
    }

    #[test]
    fn fit_caps_both_landscape_and_portrait_long_edges() {
        let portrait = fit(Bgra::black(2160, 3840), MAX_EDGE);
        assert_eq!((portrait.width, portrait.height), (1080, 1920));
        let landscape = fit(Bgra::black(3840, 2160), MAX_EDGE);
        assert_eq!((landscape.width, landscape.height), (1920, 1080));
    }
}
