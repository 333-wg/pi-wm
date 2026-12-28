//! Continuous local screen frame store & DXGI background capture engine
//! directly modeled on `Lenfaa/sayhand` (`frame.rs` + `capture.rs`).
//!
//! Key capabilities (100% local, zero cloud egress):
//! - Background 25 FPS Windows DXGI Desktop Duplication (with automatic GDI fallback
//!   for static screens, UAC prompts, resolution switches, and rotated monitors).
//! - Instant `< 0.1ms` access to the latest desktop frame (`FrameStore::latest()`).
//! - 64x64 tile-based motion memory (`MEMORY = 10s`) that automatically identifies
//!   continuously moving regions (videos, live wallpapers, level meters, games) via `calm()`.
//! - Zero-false-positive pre-click drift verification (`drift() -> Same | Always | Changed`).
//! - Adaptive screen-settle waiter (`settle()`) that finishes in ~180ms once the screen
//!   reacts and stops changing, without ever being fooled by a blinking caret or playing video.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, RgbaImage};

/// Share of sampled pixels that must differ before the whole screen counts as changed
/// (a blinking text caret stays below this threshold).
const SCREEN_CHANGED: f64 = 0.0005;
const REGION_CHANGED: f64 = 0.15;
/// Side length of the motion-tracking tile grid.
const TILE: usize = 64;
/// How far back the store keeps tile motion history.
const MEMORY: Duration = Duration::from_secs(10);
/// Short settle cap immediately after switching to another monitor.
const SWITCHED: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub struct RawFrame {
    pub w: u32,
    pub h: u32,
    /// Tightly packed BGRA pixels (`w * h * 4` bytes).
    pub bgra: Vec<u8>,
    /// Virtual desktop top-left origin in physical pixels.
    pub x: i32,
    pub y: i32,
    /// 1-based display id.
    pub display_id: u32,
    /// Display DPI scale factor (1.0 = 100%, 1.5 = 150%, 2.0 = 200%).
    pub scale: f64,
    pub at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Rect {
    pub fn around(x: i32, y: i32, hw: i32, hh: i32) -> Self {
        Self {
            x0: x - hw,
            y0: y - hh,
            x1: x + hw,
            y1: y + hh,
        }
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.x0..self.x1).contains(&x) && (self.y0..self.y1).contains(&y)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Settle {
    /// Maximum wait for the first visible reaction after an action.
    pub first: Duration,
    /// How long the screen must stay quiet after reacting before counting as settled.
    pub quiet: Duration,
    /// Hard upper bound even if animations keep going.
    pub max: Duration,
}

impl Default for Settle {
    fn default() -> Self {
        Self {
            first: Duration::from_millis(350),
            quiet: Duration::from_millis(150),
            max: Duration::from_millis(1500),
        }
    }
}

impl Settle {
    /// Patient profile when opening an app, loading a page, or handling `wait screen`.
    pub fn patient() -> Self {
        Self {
            first: Duration::from_millis(1500),
            quiet: Duration::from_millis(180),
            max: Duration::from_millis(2500),
        }
    }

    /// Hurried profile when another queued keyboard step is waiting in the same batch.
    pub fn hurried_keys() -> Self {
        Self {
            first: Duration::from_millis(150),
            quiet: Duration::from_millis(50),
            max: Duration::from_millis(400),
        }
    }
}

/// What happened to a click target region since the screenshot the Brain saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drift {
    /// Still looks identical to the screenshot the Brain saw.
    Same,
    /// Pixels differ, but that area was already moving continuously (video/game) before and after.
    Always,
    /// Genuine unexpected change (e.g. popup appeared or page scrolled under the target).
    Changed,
}

#[inline]
fn differs_px(p: &[u8], q: &[u8]) -> bool {
    p[0].abs_diff(q[0]) > 24 || p[1].abs_diff(q[1]) > 24 || p[2].abs_diff(q[2]) > 24
}

impl RawFrame {
    pub fn new(w: u32, h: u32, bgra: Vec<u8>) -> Self {
        Self {
            w,
            h,
            bgra,
            x: 0,
            y: 0,
            display_id: 1,
            scale: 1.0,
            at: Instant::now(),
        }
    }

    pub fn same_place(&self, other: &Self) -> bool {
        (self.w, self.h, self.x, self.y, self.display_id)
            == (other.w, other.h, other.x, other.y, other.display_id)
    }

    pub fn tiles(&self) -> (usize, usize) {
        ((self.w as usize).div_ceil(TILE), (self.h as usize).div_ceil(TILE))
    }

    fn threshold(&self) -> u32 {
        (((self.w as usize).div_ceil(2) * (self.h as usize).div_ceil(2)) as f64 * SCREEN_CHANGED)
            as u32
    }

    /// Fraction of pixels in desktop-coordinate `r` that clearly differ between `self` and `other`.
    pub fn diff(&self, other: &Self, r: Rect) -> f64 {
        if !self.same_place(other) {
            return 1.0;
        }
        let (w, h) = (self.w as i32, self.h as i32);
        let x0 = (r.x0 - self.x).clamp(0, w) as usize;
        let x1 = (r.x1 - self.x).clamp(0, w) as usize;
        let y0 = (r.y0 - self.y).clamp(0, h) as usize;
        let y1 = (r.y1 - self.y).clamp(0, h) as usize;
        if x1 <= x0 || y1 <= y0 {
            return 0.0;
        }
        let stride = self.w as usize * 4;
        let mut total = 0u32;
        let mut changed = 0u32;
        for y in y0..y1 {
            let row = y * stride;
            let a = &self.bgra[row + x0 * 4..row + x1 * 4];
            let b = &other.bgra[row + x0 * 4..row + x1 * 4];
            for (p, q) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
                total += 1;
                if differs_px(p, q) {
                    changed += 1;
                }
            }
        }
        if total == 0 {
            0.0
        } else {
            changed as f64 / total as f64
        }
    }

    /// Fraction of pixels in `r` that differ, skipping any tile marked `true` in `skip_tiles`.
    fn diff_ignoring_tiles(&self, other: &Self, r: Rect, skip_tiles: &[bool]) -> f64 {
        if !self.same_place(other) {
            return 1.0;
        }
        let (w, h) = (self.w as i32, self.h as i32);
        let x0 = (r.x0 - self.x).clamp(0, w) as usize;
        let x1 = (r.x1 - self.x).clamp(0, w) as usize;
        let y0 = (r.y0 - self.y).clamp(0, h) as usize;
        let y1 = (r.y1 - self.y).clamp(0, h) as usize;
        if x1 <= x0 || y1 <= y0 {
            return 0.0;
        }
        let tw = self.tiles().0;
        let stride = self.w as usize * 4;
        let mut total = 0u32;
        let mut changed = 0u32;
        for y in y0..y1 {
            let ty = y / TILE;
            let row = y * stride;
            let a = &self.bgra[row + x0 * 4..row + x1 * 4];
            let b = &other.bgra[row + x0 * 4..row + x1 * 4];
            for (dx, (p, q)) in a.chunks_exact(4).zip(b.chunks_exact(4)).enumerate() {
                let tx = (x0 + dx) / TILE;
                let k = ty * tw + tx;
                if skip_tiles.get(k).copied().unwrap_or(false) {
                    continue;
                }
                total += 1;
                if differs_px(p, q) {
                    changed += 1;
                }
            }
        }
        if total == 0 {
            0.0
        } else {
            changed as f64 / total as f64
        }
    }

    /// Changed sampled pixels (every 2nd pixel of every 2nd row) per 64x64 tile.
    pub fn tile_diff(&self, other: &Self) -> Option<Vec<u16>> {
        if !self.same_place(other) {
            return None;
        }
        let (tw, th) = self.tiles();
        let mut out = vec![0u16; tw * th];
        let stride = self.w as usize * 4;
        for y in (0..self.h as usize).step_by(2) {
            let a = &self.bgra[y * stride..(y + 1) * stride];
            let b = &other.bgra[y * stride..(y + 1) * stride];
            let line = &mut out[(y / TILE) * tw..(y / TILE + 1) * tw];
            for x in (0..self.w as usize).step_by(2) {
                let off = x * 4;
                if differs_px(&a[off..off + 4], &b[off..off + 4]) {
                    line[x / TILE] = line[x / TILE].saturating_add(1);
                }
            }
        }
        Some(out)
    }

    /// Target output dimensions fitting within `max_width` (never upscaling).
    pub fn fitted_size(&self, max_width: u32) -> (u32, u32) {
        let cap = max_width.max(320);
        if self.w <= cap {
            return (self.w, self.h);
        }
        let nw = cap;
        let nh = ((self.h as f64 * nw as f64 / self.w.max(1) as f64).round() as u32).max(1);
        (nw, nh)
    }

    /// Encode this BGRA frame to JPEG scaled down to `max_width` (fast triangle downscale).
    pub fn encode_jpeg(&self, max_width: u32, quality: u8) -> Result<(Vec<u8>, u32, u32), String> {
        let mut rgba = vec![0u8; self.bgra.len()];
        for (dst, src) in rgba.chunks_exact_mut(4).zip(self.bgra.chunks_exact(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        }
        let img = RgbaImage::from_raw(self.w, self.h, rgba)
            .ok_or_else(|| "invalid frame buffer dimensions".to_string())?;
        let (nw, nh) = self.fitted_size(max_width);
        let dyn_img = if (nw, nh) != (self.w, self.h) {
            DynamicImage::ImageRgba8(img).resize_exact(nw, nh, FilterType::Triangle)
        } else {
            DynamicImage::ImageRgba8(img)
        };
        let rgb = dyn_img.to_rgb8();
        let mut out = Vec::with_capacity(180 * 1024);
        let mut enc = JpegEncoder::new_with_quality(&mut out, quality.clamp(50, 95));
        enc.encode_image(&DynamicImage::ImageRgb8(rgb))
            .map_err(|e| format!("jpeg encode failed: {e}"))?;
        Ok((out, nw, nh))
    }

    /// Map a pixel point on a resized screenshot `(sent_w, sent_h)` back to virtual desktop pixels.
    pub fn to_desktop(&self, x: i64, y: i64, sent: (u32, u32)) -> (i32, i32) {
        let sx = sent.0.max(1) as f64;
        let sy = sent.1.max(1) as f64;
        let rx = (((x as f64 + 0.5) * self.w as f64 / sx) as i32).clamp(0, self.w as i32 - 1);
        let ry = (((y as f64 + 0.5) * self.h as f64 / sy) as i32).clamp(0, self.h as i32 - 1);
        (self.x + rx, self.y + ry)
    }
}

/// Tiles that were already moving continuously before an action started (video, animated wallpaper, etc.).
pub struct Calm {
    restless: Vec<bool>,
    threshold: u32,
    pub blind: bool,
}

type Moved = Option<Vec<u16>>;

impl Calm {
    fn moved(&self, m: &Moved) -> bool {
        self.moved_besides(m, &[])
    }

    fn moved_besides(&self, m: &Moved, also: &[bool]) -> bool {
        match m {
            None => true,
            Some(t) => {
                let sum: u32 = t
                    .iter()
                    .enumerate()
                    .filter(|&(k, _)| {
                        !self.restless.get(k).copied().unwrap_or(false)
                            && !also.get(k).copied().unwrap_or(false)
                    })
                    .map(|(_, &n)| n as u32)
                    .sum();
                sum > self.threshold
            }
        }
    }
}

fn restless_since(
    history: &VecDeque<(Instant, Moved)>,
    since: Instant,
    now: Instant,
    tiles: usize,
) -> Vec<bool> {
    let mut times: Vec<Vec<Instant>> = vec![Vec::new(); tiles];
    for (t, m) in history.iter().filter(|(t, _)| *t >= since) {
        let Some(m) = m else {
            times.iter_mut().for_each(Vec::clear);
            continue;
        };
        for (k, &n) in m.iter().enumerate().take(tiles) {
            if n > 0 {
                times[k].push(*t);
            }
        }
    }
    times
        .iter()
        .map(|t| {
            t.len() >= 4
                && t[t.len() - 1].saturating_duration_since(t[0]) >= Duration::from_millis(400)
                && now.saturating_duration_since(t[t.len() - 1]) <= Duration::from_millis(250)
        })
        .collect()
}

struct Inner {
    frame: Option<Arc<RawFrame>>,
    last_alive: Option<Instant>,
    history: VecDeque<(Instant, Moved)>,
}

impl Inner {
    fn calm(&self, at: Instant) -> Calm {
        let Some(f) = &self.frame else {
            return Calm {
                restless: Vec::new(),
                threshold: 0,
                blind: false,
            };
        };
        let (tw, th) = f.tiles();
        let threshold = f.threshold();
        let recent: Vec<_> = self
            .history
            .iter()
            .filter(|(t, _)| *t <= at && at.saturating_duration_since(*t) <= Duration::from_millis(800))
            .collect();
        let mut restless = vec![false; tw * th];
        if !recent.iter().any(|(_, m)| m.is_none()) {
            for (i, r) in restless.iter_mut().enumerate() {
                let times: Vec<Instant> = recent
                    .iter()
                    .filter(|(_, m)| m.as_ref().is_some_and(|m| m.get(i).is_some_and(|&n| n > 0)))
                    .map(|(t, _)| *t)
                    .collect();
                *r = times.len() >= 3
                    && times[times.len() - 1].saturating_duration_since(times[0])
                        >= Duration::from_millis(400)
                    && at.saturating_duration_since(times[times.len() - 1])
                        <= Duration::from_millis(250);
            }
        }
        let mut c = Calm {
            restless,
            threshold,
            blind: false,
        };
        let mut sums: Vec<u32> = recent
            .iter()
            .filter_map(|(_, m)| m.as_ref())
            .map(|m| {
                m.iter()
                    .zip(&c.restless)
                    .filter(|&(_, r)| !r)
                    .map(|(&n, _)| n as u32)
                    .sum()
            })
            .collect();
        let going = recent.len() >= 5
            && recent.first().zip(recent.last()).is_some_and(|(a, b)| {
                b.0.saturating_duration_since(a.0) >= Duration::from_millis(400)
                    && at.saturating_duration_since(b.0) <= Duration::from_millis(250)
            });
        if going && !sums.is_empty() {
            sums.sort_unstable();
            c.threshold = threshold.max(sums[sums.len() / 2].saturating_mul(3));
        }
        c.blind = c.restless.iter().filter(|&&r| r).count() * 2 > c.restless.len().max(1);
        c
    }
}

pub struct FrameStore {
    inner: Mutex<Inner>,
    cv: Condvar,
}

impl Default for FrameStore {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                frame: None,
                last_alive: None,
                history: VecDeque::new(),
            }),
            cv: Condvar::new(),
        }
    }
}

impl FrameStore {
    pub fn push(&self, f: RawFrame) {
        let old = self.latest();
        let moved = old.as_ref().map(|o| f.tile_diff(o));
        let changed = match &moved {
            Some(Some(t)) => t.iter().map(|&n| n as u32).sum::<u32>() > f.threshold(),
            _ => true,
        };
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.frame = Some(Arc::new(f));
        guard.last_alive = Some(now);
        match moved {
            Some(Some(t)) if t.iter().all(|&n| n == 0) => {}
            Some(m) => guard.history.push_back((now, m)),
            None => {}
        }
        while guard
            .history
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > MEMORY)
        {
            guard.history.pop_front();
        }
        if changed {
            self.cv.notify_all();
        }
    }

    pub fn latest(&self) -> Option<Arc<RawFrame>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .frame
            .clone()
    }

    /// Record that the DXGI capture loop just polled the output and confirmed zero pixel changes
    /// since the last stored frame (so `latest()` is still live even on a completely static screen).
    pub fn heartbeat(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.frame.is_some() {
            guard.last_alive = Some(Instant::now());
        }
    }

    /// Return the latest frame only if the capture thread either pushed a new frame or confirmed
    /// via `heartbeat()` that the desktop is unchanged within `max_heartbeat_age`.
    pub fn latest_if_live(&self, max_heartbeat_age: Duration) -> Option<Arc<RawFrame>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .last_alive
            .is_some_and(|t| t.elapsed() <= max_heartbeat_age)
        {
            guard.frame.clone()
        } else {
            None
        }
    }

    pub fn region_changed(&self, before: &RawFrame, after: &RawFrame, r: Rect) -> bool {
        after.diff(before, r) > REGION_CHANGED
    }

    /// Pre-click drift verification (`sayhand/src/frame.rs::drift` parity):
    /// distinguishes static-unchanged (`Same`), continuously animating video/game (`Always`),
    /// and true unexpected screen change (`Changed`).
    pub fn drift(&self, before: &RawFrame, after: &RawFrame, r: Rect) -> Drift {
        if !self.region_changed(before, after, r) {
            return Drift::Same;
        }
        if !before.same_place(after) {
            return Drift::Changed;
        }
        let (then, now) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (guard.calm(before.at), guard.calm(Instant::now()))
        };
        let skip: Vec<bool> = then
            .restless
            .iter()
            .zip(now.restless.iter())
            .map(|(&a, &b)| a && b)
            .collect();
        if after.diff_ignoring_tiles(before, r, &skip) > REGION_CHANGED {
            Drift::Changed
        } else {
            Drift::Always
        }
    }

    /// True when `after` differs from `before` outside tiles that were already moving at `at`.
    pub fn differs(&self, before: &RawFrame, after: &RawFrame, at: Instant) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let c = guard.calm(at);
        c.blind || c.moved(&after.tile_diff(before))
    }

    /// Changed pixel samples near `near` (or whole screen) outside already-moving tiles —
    /// detects small UI reactions like focus rings, checkboxes, and a few typed characters.
    pub fn changed_samples(
        &self,
        before: &RawFrame,
        after: &RawFrame,
        at: Instant,
        near: Option<Rect>,
    ) -> u32 {
        let Some(t) = after.tile_diff(before) else {
            return u32::MAX;
        };
        let c = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.calm(at)
        };
        let tw = after.tiles().0;
        t.iter()
            .enumerate()
            .filter(|&(k, _)| {
                if c.restless.get(k).copied().unwrap_or(false) {
                    return false;
                }
                near.is_none_or(|r| {
                    let x = after.x + ((k % tw) * TILE) as i32;
                    let y = after.y + ((k / tw) * TILE) as i32;
                    x < r.x1 && r.x0 < x + TILE as i32 && y < r.y1 && r.y0 < y + TILE as i32
                })
            })
            .map(|(_, &n)| n as u32)
            .sum()
    }

    /// Block until the screen reacts to an action at `since` and becomes quiet again,
    /// ignoring any motion that was already playing before `since`.
    pub fn settle(&self, since: Instant, s: Settle, stop: impl Fn() -> bool) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let calm = guard.calm(since);
        if calm.blind {
            drop(guard);
            let until = since + s.first.min(Duration::from_millis(400));
            while Instant::now() < until && !stop() {
                std::thread::sleep(Duration::from_millis(10));
            }
            return true;
        }
        loop {
            let now = Instant::now();
            let tiles = guard
                .frame
                .as_ref()
                .map_or(0, |f| f.tiles().0 * f.tiles().1);
            let first = guard
                .history
                .iter()
                .find(|(t, m)| *t >= since && calm.moved(m))
                .map(|(t, _)| *t);
            let going = restless_since(&guard.history, since, now, tiles);
            let last = first.map(|f| {
                guard
                    .history
                    .iter()
                    .rev()
                    .take_while(|(t, _)| *t >= since)
                    .find(|(_, m)| calm.moved_besides(m, &going))
                    .map_or(f, |(t, _)| *t)
            });
            let switched = guard
                .history
                .iter()
                .rev()
                .take_while(|(t, _)| *t >= since)
                .find(|(_, m)| m.is_none())
                .map(|(t, _)| *t);
            let until = match (last, switched) {
                (Some(l), Some(w)) => (l + s.quiet).min(w + SWITCHED).min(since + s.max),
                (Some(l), None) => (l + s.quiet).min(since + s.max),
                (None, _) => since + s.first,
            };
            if now >= until || stop() {
                return last.is_some();
            }
            let nap = until.saturating_duration_since(now).min(Duration::from_millis(20));
            guard = self
                .cv
                .wait_timeout(guard, nap)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// Handle keeping a background DXGI capture loop alive until dropped.
pub struct BackgroundCaptureGuard {
    stop: Arc<AtomicBool>,
}

impl Drop for BackgroundCaptureGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(target_os = "windows")]
pub fn start_windows_dxgi_capture(
    store: Arc<FrameStore>,
    fps: u32,
) -> BackgroundCaptureGuard {
    use windows::core::{Interface, BOOL};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE180,
        DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
        DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    };
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
        GetDC, GetMonitorInfoW, MonitorFromWindow, ReleaseDC, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HDC, HMONITOR, MONITORINFO,
        MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
    };
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, MONITORINFOF_PRIMARY};

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct MonSpec {
        id: u32,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        scale_pct: u32,
        hmon: isize,
        primary: bool,
    }

    unsafe extern "system" fn enum_mon(
        hmon: HMONITOR,
        _: HDC,
        _: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = &mut *(lparam.0 as *mut Vec<MonSpec>);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            let mut dx = 96u32;
            let mut dy = 96u32;
            let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let r = info.rcMonitor;
            let w = (r.right - r.left).max(1) as u32;
            let h = (r.bottom - r.top).max(1) as u32;
            list.push(MonSpec {
                id: 0,
                x: r.left,
                y: r.top,
                w,
                h,
                scale_pct: ((dx as f64 / 96.0) * 100.0).round() as u32,
                hmon: hmon.0 as isize,
                primary: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
            });
        }
        BOOL(1)
    }

    fn list_monitors() -> Vec<MonSpec> {
        let mut out: Vec<MonSpec> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(enum_mon),
                LPARAM(&mut out as *mut Vec<MonSpec> as isize),
            );
        }
        out.sort_by_key(|m| (!m.primary, m.x, m.y));
        for (i, m) in out.iter_mut().enumerate() {
            m.id = (i + 1) as u32;
        }
        out
    }

    fn active_monitor(mons: &[MonSpec]) -> Option<MonSpec> {
        if mons.is_empty() {
            return None;
        }
        if mons.len() == 1 {
            return Some(mons[0]);
        }
        let fg = unsafe { GetForegroundWindow() };
        if !fg.0.is_null() {
            let hmon = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY) };
            if let Some(m) = mons.iter().find(|m| m.hmon == hmon.0 as isize) {
                return Some(*m);
            }
        }
        Some(mons[0])
    }

    fn gdi_grab(m: MonSpec) -> Option<RawFrame> {
        let (w, h) = (m.w as i32, m.h as i32);
        unsafe {
            let src = GetDC(None);
            let mem = CreateCompatibleDC(Some(src));
            let head = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(
                Some(mem),
                &BITMAPINFO {
                    bmiHeader: head,
                    ..Default::default()
                },
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )
            .ok();
            let mut out = None;
            if let Some(bmp) = bmp {
                let old = SelectObject(mem, bmp.into());
                if BitBlt(mem, 0, 0, w, h, Some(src), m.x, m.y, SRCCOPY | CAPTUREBLT).is_ok() {
                    let bgra =
                        std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize)
                            .to_vec();
                    out = Some(RawFrame {
                        w: m.w,
                        h: m.h,
                        bgra,
                        x: m.x,
                        y: m.y,
                        display_id: m.id,
                        scale: (m.scale_pct as f64 / 100.0).max(1.0),
                        at: Instant::now(),
                    });
                }
                SelectObject(mem, old);
                let _ = DeleteObject(bmp.into());
            }
            let _ = DeleteDC(mem);
            ReleaseDC(None, src);
            out
        }
    }

    fn upright(px: Vec<u8>, w: u32, h: u32, turn: DXGI_MODE_ROTATION) -> (Vec<u8>, u32, u32) {
        if turn != DXGI_MODE_ROTATION_ROTATE90
            && turn != DXGI_MODE_ROTATION_ROTATE180
            && turn != DXGI_MODE_ROTATION_ROTATE270
        {
            return (px, w, h);
        }
        let (a, b) = (w as usize, h as usize);
        let (nw, nh) = if turn == DXGI_MODE_ROTATION_ROTATE180 {
            (w, h)
        } else {
            (h, w)
        };
        let (cols, rows) = (nw as usize, nh as usize);
        let mut out = vec![0u8; px.len()];
        for y in 0..rows {
            for x in 0..cols {
                let src_idx = match turn {
                    DXGI_MODE_ROTATION_ROTATE90 => (b - 1 - x) * a + y,
                    DXGI_MODE_ROTATION_ROTATE180 => (b - 1 - y) * a + (a - 1 - x),
                    DXGI_MODE_ROTATION_ROTATE270 => x * a + (a - 1 - y),
                    _ => y * a + x,
                };
                let dst_off = (y * cols + x) * 4;
                let src_off = src_idx * 4;
                if src_off + 4 <= px.len() && dst_off + 4 <= out.len() {
                    out[dst_off..dst_off + 4].copy_from_slice(&px[src_off..src_off + 4]);
                }
            }
        }
        (out, nw, nh)
    }

    struct DxgiDup {
        mon: MonSpec,
        turn: DXGI_MODE_ROTATION,
        fresh: bool,
        dev: ID3D11Device,
        ctx: ID3D11DeviceContext,
        dup: IDXGIOutputDuplication,
        staging: Option<(ID3D11Texture2D, u32, u32)>,
    }

    impl DxgiDup {
        fn open(mon: MonSpec) -> Option<Self> {
            unsafe {
                let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
                let mut found: Option<(IDXGIAdapter1, IDXGIOutput1)> = None;
                for a in 0.. {
                    let Ok(adapter) = factory.EnumAdapters1(a) else {
                        break;
                    };
                    for o in 0.. {
                        let Ok(out) = adapter.EnumOutputs(o) else {
                            break;
                        };
                        let Ok(desc) = out.GetDesc() else { continue };
                        let r = desc.DesktopCoordinates;
                        if (r.left, r.top, (r.right - r.left) as u32, (r.bottom - r.top) as u32)
                            == (mon.x, mon.y, mon.w, mon.h)
                        {
                            if let Ok(o1) = out.cast::<IDXGIOutput1>() {
                                found = Some((adapter, o1));
                                break;
                            }
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
                let (adapter, out1) = found?;
                let mut dev = None;
                let mut ctx = None;
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
                .ok()?;
                let dev = dev?;
                let ctx = ctx?;
                let dup = out1.DuplicateOutput(&dev).ok()?;
                let turn = dup.GetDesc().Rotation;
                Some(Self {
                    mon,
                    turn,
                    fresh: true,
                    dev,
                    ctx,
                    dup,
                    staging: None,
                })
            }
        }

        fn next(&mut self, wait_ms: u32) -> Result<Option<RawFrame>, ()> {
            unsafe {
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut res = None;
                match self.dup.AcquireNextFrame(wait_ms, &mut info, &mut res) {
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                    Err(_) => return Err(()),
                    Ok(()) => {}
                }
                let frame = if info.LastPresentTime != 0 || self.fresh {
                    match res.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
                        Some(tex) => self.read_tex(&tex).ok(),
                        None => None,
                    }
                } else {
                    None
                };
                if frame.is_some() {
                    self.fresh = false;
                }
                let _ = self.dup.ReleaseFrame();
                Ok(frame)
            }
        }

        unsafe fn read_tex(&mut self, tex: &ID3D11Texture2D) -> windows::core::Result<RawFrame> {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut d);
            if self
                .staging
                .as_ref()
                .is_none_or(|s| (s.1, s.2) != (d.Width, d.Height))
            {
                let desc = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    MipLevels: 1,
                    ArraySize: 1,
                    ..d
                };
                let mut st = None;
                self.dev.CreateTexture2D(&desc, None, Some(&mut st))?;
                if let Some(st) = st {
                    self.staging = Some((st, d.Width, d.Height));
                }
            }
            let (st, w, h) = self.staging.as_ref().expect("staging created");
            self.ctx.CopyResource(st, tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let row = *w as usize * 4;
            let mut bgra = vec![0u8; row * *h as usize];
            for (y, line) in bgra.chunks_exact_mut(row).enumerate() {
                let src = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
                std::ptr::copy_nonoverlapping(src, line.as_mut_ptr(), row);
            }
            self.ctx.Unmap(st, 0);
            let (bgra, fw, fh) = upright(bgra, *w, *h, self.turn);
            Ok(RawFrame {
                w: fw,
                h: fh,
                bgra,
                x: self.mon.x,
                y: self.mon.y,
                display_id: self.mon.id,
                scale: (self.mon.scale_pct as f64 / 100.0).max(1.0),
                at: Instant::now(),
            })
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let _ = std::thread::Builder::new()
        .name("pi-dive-sayhand-dxgi".into())
        .spawn(move || {
            let gap = Duration::from_millis(1000 / fps.clamp(5, 30) as u64);
            'outer: while !stop_bg.load(Ordering::Relaxed) {
                let mons = list_monitors();
                let Some(mon) = active_monitor(&mons) else {
                    std::thread::sleep(Duration::from_millis(300));
                    continue;
                };
                let Some(mut dup) = DxgiDup::open(mon) else {
                    // Fallback to GDI polling when DXGI is temporarily blocked (UAC/RDP)
                    if let Some(f) = gdi_grab(mon) {
                        store.push(f);
                    }
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                };
                let opened = Instant::now();
                let mut last_mon_check = opened;
                while !stop_bg.load(Ordering::Relaxed) {
                    if last_mon_check.elapsed() > Duration::from_millis(750) {
                        last_mon_check = Instant::now();
                        let now_mons = list_monitors();
                        if active_monitor(&now_mons).is_some_and(|m| m != mon) {
                            continue 'outer;
                        }
                    }
                    let t = Instant::now();
                    match dup.next(50) {
                        Ok(Some(f)) => {
                            store.push(f);
                            let rem = gap.saturating_sub(t.elapsed());
                            if !rem.is_zero() {
                                std::thread::sleep(rem);
                            }
                        }
                        Ok(None) if dup.fresh && opened.elapsed() > Duration::from_millis(140) => {
                            if let Some(f) = gdi_grab(mon) {
                                store.push(f);
                            }
                            dup.fresh = false;
                        }
                        Ok(None) => {
                            // DXGI WAIT_TIMEOUT means zero desktop pixels changed since the
                            // previous frame — refresh the liveness heartbeat so static screens
                            // still reuse this frame without spinning up WGC.
                            store.heartbeat();
                        }
                        Err(()) => continue 'outer,
                    }
                }
            }
        });
    BackgroundCaptureGuard { stop }
}

#[cfg(not(target_os = "windows"))]
pub fn start_windows_dxgi_capture(_store: Arc<FrameStore>, _fps: u32) -> BackgroundCaptureGuard {
    BackgroundCaptureGuard {
        stop: Arc::new(AtomicBool::new(false)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(w: u32, h: u32, v: u8) -> RawFrame {
        RawFrame::new(w, h, vec![v; (w * h * 4) as usize])
    }

    fn paint(f: &mut RawFrame, r: Rect, v: u8) {
        for y in r.y0.max(0)..r.y1.min(f.h as i32) {
            for x in r.x0.max(0)..r.x1.min(f.w as i32) {
                let i = (y as usize * f.w as usize + x as usize) * 4;
                f.bgra[i..i + 4].fill(v);
            }
        }
    }

    #[test]
    fn blinking_caret_is_ignored_while_menu_triggers_change() {
        let a = flat(1280, 720, 200);
        let mut caret = flat(1280, 720, 200);
        paint(&mut caret, Rect { x0: 400, y0: 300, x1: 402, y1: 318 }, 10);
        let td = caret.tile_diff(&a).unwrap();
        assert!(td.iter().map(|&n| n as u32).sum::<u32>() <= caret.threshold());

        let mut menu = flat(1280, 720, 200);
        paint(&mut menu, Rect { x0: 400, y0: 300, x1: 620, y1: 380 }, 20);
        let td2 = menu.tile_diff(&a).unwrap();
        assert!(td2.iter().map(|&n| n as u32).sum::<u32>() > menu.threshold());
    }

    #[test]
    fn drift_distinguishes_static_and_popup_change() {
        let store = FrameStore::default();
        let f1 = flat(800, 600, 200);
        let mut f2 = flat(800, 600, 200);
        paint(&mut f2, Rect { x0: 340, y0: 260, x1: 460, y1: 340 }, 30);
        store.push(f1.clone());
        assert_eq!(store.drift(&f1, &f1, Rect::around(400, 300, 60, 40)), Drift::Same);
        store.push(f2.clone());
        assert_eq!(store.drift(&f1, &f2, Rect::around(400, 300, 60, 40)), Drift::Changed);
        assert_eq!(store.drift(&f1, &f2, Rect::around(100, 100, 60, 40)), Drift::Same);
    }

    #[test]
    fn settle_exits_fast_after_reaction_and_ignores_steady_corner_meter() {
        let store = Arc::new(FrameStore::default());
        store.push(flat(256, 192, 200));
        let stop = Arc::new(AtomicBool::new(false));
        let menu = Arc::new(AtomicBool::new(false));
        let (st2, stop2, menu2) = (store.clone(), stop.clone(), menu.clone());
        let handle = std::thread::spawn(move || {
            let mut flip = false;
            while !stop2.load(Ordering::Relaxed) {
                flip = !flip;
                let mut f = flat(256, 192, 200);
                paint(&mut f, Rect { x0: 0, y0: 0, x1: 60, y1: 24 }, if flip { 20 } else { 140 });
                if menu2.load(Ordering::Relaxed) {
                    paint(&mut f, Rect { x0: 96, y0: 64, x1: 224, y1: 160 }, 40);
                }
                st2.push(f);
                std::thread::sleep(Duration::from_millis(35));
            }
        });
        let wait_corner_restless = |store: &FrameStore| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let ready = {
                    let guard = store.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let now = Instant::now();
                    let fresh = guard
                        .last_alive
                        .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_millis(120));
                    let calm = guard.calm(now);
                    fresh && !calm.blind && calm.restless.first().copied() == Some(true)
                };
                if ready {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "corner meter never registered as steadily restless"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        wait_corner_restless(&store);
        let since = Instant::now();
        let s = Settle {
            first: Duration::from_millis(220),
            quiet: Duration::from_millis(90),
            max: Duration::from_millis(1200),
        };
        // Corner meter alone should NOT count as a reaction
        assert!(!store.settle(since, s, || false));

        // Now trigger a real menu opening 50ms after `since2`
        wait_corner_restless(&store);
        let since2 = Instant::now();
        let menu3 = menu.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            menu3.store(true, Ordering::Relaxed);
        });
        let s2 = Settle {
            first: Duration::from_millis(450),
            quiet: Duration::from_millis(90),
            max: Duration::from_millis(1200),
        };
        let reacted = store.settle(since2, s2, || false);
        assert!(reacted);
        assert!(since2.elapsed() < Duration::from_millis(950));
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    #[test]
    fn latest_if_live_survives_static_screen_via_heartbeat() {
        let store = FrameStore::default();
        assert!(store.latest_if_live(Duration::from_millis(200)).is_none());
        store.push(flat(320, 200, 120));
        assert!(store.latest_if_live(Duration::from_millis(200)).is_some());
        std::thread::sleep(Duration::from_millis(45));
        // Without a heartbeat, a tight freshness window expires:
        assert!(store.latest_if_live(Duration::from_millis(20)).is_none());
        // DXGI WAIT_TIMEOUT confirms static screen -> heartbeat restores liveness:
        store.heartbeat();
        assert!(store.latest_if_live(Duration::from_millis(200)).is_some());
    }
}
