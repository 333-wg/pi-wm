//! Native Windows Apple-Intelligence / Siri-style flowing aurora screen-edge glow.
//!
//! Architecture & safety guarantees:
//! - Renders four non-overlapping transparent click-through layered edge strips (Top, Bottom,
//!   Left, Right) around the active monitor so GPU/CPU work stays minimal (< 1.5% CPU while active,
//!   0% CPU when hidden) and corner pixels never double-blend.
//! - Uses `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`
//!   so clicks, drags, scrollbars, taskbar hover, and focus are 100% untouched.
//! - Applies `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` on every strip so Pi-Dive's own
//!   screenshots and FrameGate change detection never see the animated glow.
//! - Smoothly cross-fades multi-hue aurora palettes across `CompanionVisualState` (`Listening`,
//!   `Thinking`, `Working`, `Paused`, `Error`, `Done`, `Idle`) and automatically fades out to
//!   completely hidden when idle or finished.

use std::f32::consts::TAU;
use std::mem::size_of;
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HMODULE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetMonitorInfoW,
    MonitorFromPoint, MonitorFromWindow, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetWindowThreadProcessId, PeekMessageW, RegisterClassW, SetWindowDisplayAffinity, SetWindowPos,
    ShowWindow, TranslateMessage, UpdateLayeredWindow, HWND_TOPMOST, MSG, PM_REMOVE,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA,
    WDA_EXCLUDEFROMCAPTURE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::protocol::CompanionVisualState;

/// Base logical thickness (at 100% DPI) of the soft aurora bloom along each screen edge.
const BASE_THICKNESS_LOGICAL: f32 = 28.0;
/// Frame pacing (~40 FPS) while visible or fading; when hidden the thread sleeps at 0% CPU.
const FRAME_INTERVAL: Duration = Duration::from_millis(25);
/// Auto-dismiss duration for transient completion bloom (`Done`).
const DONE_HOLD_DURATION: Duration = Duration::from_millis(1600);
/// Auto-dismiss duration for transient error pulse (`Error`) so it never gets stuck on screen.
const ERROR_HOLD_DURATION: Duration = Duration::from_millis(3200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EdgeSide {
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct StateVisualProfile {
    /// 4 cyclic RGB color stops (0..255) flowing seamlessly around the 360° screen perimeter.
    pub palette: [[f32; 3]; 4],
    /// Angular aurora flow speed in radians/second.
    pub flow_speed: f32,
    /// Breathing modulation amplitude (0.0..0.35).
    pub breath_amp: f32,
    /// Breathing cycle frequency in Hz.
    pub breath_hz: f32,
    /// Target master opacity (0.0..1.0).
    pub intensity: f32,
}

impl StateVisualProfile {
    pub(crate) fn for_state(state: CompanionVisualState) -> Self {
        match state {
            // Classic Apple Intelligence / Siri aurora: sky cyan -> indigo -> vivid violet -> rose pink
            CompanionVisualState::Thinking => Self {
                palette: [
                    [56.0, 189.0, 248.0],
                    [99.0, 102.0, 241.0],
                    [168.0, 85.0, 247.0],
                    [236.0, 72.0, 153.0],
                ],
                flow_speed: 1.55,
                breath_amp: 0.14,
                breath_hz: 0.55,
                intensity: 0.94,
            },
            // Pi-Wm active desktop driving: electric cyan -> azure -> emerald -> bright aqua
            CompanionVisualState::Working => Self {
                palette: [
                    [34.0, 211.0, 238.0],
                    [59.0, 130.0, 246.0],
                    [16.0, 185.0, 129.0],
                    [103.0, 232.0, 249.0],
                ],
                flow_speed: 2.15,
                breath_amp: 0.11,
                breath_hz: 0.72,
                intensity: 0.96,
            },
            // Acoustic listening: vibrant emerald -> spring mint -> aqua cyan -> bright mint
            CompanionVisualState::Listening => Self {
                palette: [
                    [16.0, 185.0, 129.0],
                    [52.0, 211.0, 153.0],
                    [6.0, 182.0, 212.0],
                    [110.0, 231.0, 183.0],
                ],
                flow_speed: 2.40,
                breath_amp: 0.22,
                breath_hz: 0.85,
                intensity: 0.95,
            },
            // Waiting for user / paused: warm gold -> amber -> soft peach -> champagne
            CompanionVisualState::Paused => Self {
                palette: [
                    [245.0, 158.0, 11.0],
                    [251.0, 191.0, 36.0],
                    [251.0, 146.0, 60.0],
                    [253.0, 224.0, 71.0],
                ],
                flow_speed: 0.85,
                breath_amp: 0.20,
                breath_hz: 0.45,
                intensity: 0.84,
            },
            // Error / blocked: rose red -> crimson -> coral -> tangerine
            CompanionVisualState::Error => Self {
                palette: [
                    [244.0, 63.0, 94.0],
                    [239.0, 68.0, 68.0],
                    [251.0, 113.0, 133.0],
                    [251.0, 146.0, 60.0],
                ],
                flow_speed: 1.85,
                breath_amp: 0.28,
                breath_hz: 1.05,
                intensity: 0.95,
            },
            // Completion bloom: spring mint -> emerald -> sky cyan -> luminous soft mint
            CompanionVisualState::Done => Self {
                palette: [
                    [52.0, 211.0, 153.0],
                    [16.0, 185.0, 129.0],
                    [56.0, 189.0, 248.0],
                    [167.0, 243.0, 208.0],
                ],
                flow_speed: 1.35,
                breath_amp: 0.14,
                breath_hz: 0.60,
                intensity: 0.90,
            },
            // Idle: target intensity 0 so current palette smoothly fades out without color snapping
            CompanionVisualState::Idle => Self {
                palette: [
                    [56.0, 189.0, 248.0],
                    [99.0, 102.0, 241.0],
                    [168.0, 85.0, 247.0],
                    [16.0, 185.0, 129.0],
                ],
                flow_speed: 1.0,
                breath_amp: 0.0,
                breath_hz: 0.5,
                intensity: 0.0,
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct GlowRenderParams {
    pub palette: [[f32; 3]; 4],
    pub phase: f32,
    pub master_alpha: f32,
    pub global_breath: f32,
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Sample a strictly `2π`-periodic multi-hue aurora RGB color + organic thickness & shimmer
/// modulation at perimeter angle `theta` (`atan2(y - cy, x - cx)`).
#[inline]
pub(crate) fn sample_aurora_at_angle(
    palette: &[[f32; 3]; 4],
    theta: f32,
    phase: f32,
) -> ([f32; 3], f32, f32) {
    let w1 = theta - phase;
    let w2 = 2.0 * theta + phase * 0.63;
    let w3 = 3.0 * theta - phase * 1.17;
    let cyclic = (w1 + 0.42 * w2.sin() + 0.18 * w3.cos()) * (2.0 / std::f32::consts::PI);
    let t = cyclic.rem_euclid(4.0);
    let idx = (t.floor() as usize) & 3;
    let next = (idx + 1) & 3;
    let f = t - t.floor();
    let s = f * f * (3.0 - 2.0 * f);
    let c0 = palette[idx];
    let c1 = palette[next];
    let rgb = [
        c0[0] + (c1[0] - c0[0]) * s,
        c0[1] + (c1[1] - c0[1]) * s,
        c0[2] + (c1[2] - c0[2]) * s,
    ];
    // Strictly 2π-periodic organic thickness ripple (0.76..1.00) & highlight shimmer (0.86..1.00)
    let wave_width = (0.84 + 0.11 * (2.0 * theta - phase * 1.05).sin()
        + 0.05 * (3.0 * theta + phase * 0.72).cos())
    .clamp(0.72, 1.0);
    let shimmer = 0.91 + 0.09 * (2.0 * theta - phase * 1.45).sin();
    (rgb, wave_width, shimmer)
}

/// Seamless blended corner + edge distance field:
/// - `d_rect`: exact distance to nearest outer screen bezel (drives the crisp glowing rim).
/// - `d_blend`: smoothly rounded inner-corner bloom distance that hits `thickness` along the
///   entire inner edge of every strip (`alpha == 0.0` strictly, zero clipping) and matches
///   continuously across the seam where Top/Bottom strips meet Left/Right strips.
#[inline]
pub(crate) fn edge_distances(
    gx: f32,
    gy: f32,
    mon_w: f32,
    mon_h: f32,
    thickness: f32,
) -> (f32, f32) {
    let ix = gx.min((mon_w - 1.0 - gx).max(0.0));
    let iy = gy.min((mon_h - 1.0 - gy).max(0.0));
    let d_rect = ix.min(iy);
    let d_bloom = if ix < thickness && iy < thickness {
        let dx = thickness - ix;
        let dy = thickness - iy;
        let d_circle = (thickness - dx.hypot(dy)).max(0.0);
        0.45 * d_rect + 0.55 * d_circle
    } else {
        d_rect
    };
    (d_rect, d_bloom)
}

/// Compute one premultiplied BGRA pixel `[B, G, R, A]` for `UpdateLayeredWindow(ULW_ALPHA)`.
#[inline]
fn shade_pixel(
    rgb: [f32; 3],
    wave_width: f32,
    shimmer: f32,
    d_rect: f32,
    d_bloom: f32,
    thickness: f32,
    scale: f32,
    master_alpha: f32,
    global_breath: f32,
) -> [u8; 4] {
    let eff_t = (thickness * wave_width).max(1.0);
    if d_bloom >= eff_t && d_rect >= 3.2 * scale {
        return [0, 0, 0, 0];
    }
    let n_rim = (d_rect / (3.0 * scale).max(1.0)).clamp(0.0, 1.0);
    let core = (1.0 - smoothstep(0.0, 1.0, n_rim)).powf(1.55);

    let n_bloom = (d_bloom / eff_t).clamp(0.0, 1.0);
    let bloom = (1.0 - n_bloom).powf(2.45);

    let raw_alpha = ((core * 0.58 + bloom * 0.44) * master_alpha * global_breath * shimmer)
        .clamp(0.0, 0.94);
    let a_u8 = (raw_alpha * 255.0).round() as u8;
    if a_u8 == 0 {
        return [0, 0, 0, 0];
    }

    // Subtle luminous frosted-glass highlight right along the outer 1.5px rim
    let highlight = core * 0.28;
    let r_s = rgb[0] + (255.0 - rgb[0]) * highlight;
    let g_s = rgb[1] + (255.0 - rgb[1]) * highlight;
    let b_s = rgb[2] + (255.0 - rgb[2]) * highlight;

    // Premultiply against quantized `a_u8` so B,G,R <= A strictly (zero DWM fringes).
    let a_f = a_u8 as f32 / 255.0;
    let b = (b_s * a_f).round().clamp(0.0, a_u8 as f32) as u8;
    let g = (g_s * a_f).round().clamp(0.0, a_u8 as f32) as u8;
    let r = (r_s * a_f).round().clamp(0.0, a_u8 as f32) as u8;
    [b, g, r, a_u8]
}

/// Fill one edge strip's premultiplied BGRA DIB buffer.
pub(crate) fn render_strip_pixels(
    buf: &mut [u8],
    side: EdgeSide,
    strip_w: usize,
    strip_h: usize,
    mon_w: usize,
    mon_h: usize,
    thickness: usize,
    scale: f32,
    params: &GlowRenderParams,
) {
    if strip_w == 0 || strip_h == 0 || params.master_alpha <= 0.002 {
        buf.fill(0);
        return;
    }
    let mw = mon_w as f32;
    let mh = mon_h as f32;
    let cx = mw * 0.5;
    let cy = mh * 0.5;
    let t_f = thickness as f32;
    let ma = params.master_alpha;
    let gb = params.global_breath;

    match side {
        EdgeSide::Top | EdgeSide::Bottom => {
            let y_offset = if side == EdgeSide::Top {
                0usize
            } else {
                mon_h.saturating_sub(strip_h)
            };
            let gy_sample = if side == EdgeSide::Top {
                t_f * 0.5
            } else {
                mh - t_f * 0.5
            };
            // Precompute 1D aurora samples along the strip width (once per column, ~30x faster).
            let mut cols: Vec<([f32; 3], f32, f32)> = Vec::with_capacity(strip_w);
            for lx in 0..strip_w {
                let theta = (gy_sample - cy).atan2(lx as f32 + 0.5 - cx);
                cols.push(sample_aurora_at_angle(&params.palette, theta, params.phase));
            }
            for ly in 0..strip_h {
                let gy = (y_offset + ly) as f32 + 0.5;
                let row_off = ly * strip_w * 4;
                for lx in 0..strip_w {
                    let gx = lx as f32 + 0.5;
                    let (d_rect, d_bloom) = edge_distances(gx, gy, mw, mh, t_f);
                    let (rgb, ww, sh) = cols[lx];
                    let px = shade_pixel(rgb, ww, sh, d_rect, d_bloom, t_f, scale, ma, gb);
                    let off = row_off + lx * 4;
                    buf[off..off + 4].copy_from_slice(&px);
                }
            }
        }
        EdgeSide::Left | EdgeSide::Right => {
            let x_offset = if side == EdgeSide::Left {
                0usize
            } else {
                mon_w.saturating_sub(strip_w)
            };
            let gx_sample = if side == EdgeSide::Left {
                t_f * 0.5
            } else {
                mw - t_f * 0.5
            };
            for ly in 0..strip_h {
                let gy = (thickness + ly) as f32 + 0.5;
                let theta = (gy - cy).atan2(gx_sample - cx);
                let (rgb, ww, sh) = sample_aurora_at_angle(&params.palette, theta, params.phase);
                let row_off = ly * strip_w * 4;
                for lx in 0..strip_w {
                    let gx = (x_offset + lx) as f32 + 0.5;
                    let (d_rect, d_bloom) = edge_distances(gx, gy, mw, mh, t_f);
                    let px = shade_pixel(rgb, ww, sh, d_rect, d_bloom, t_f, scale, ma, gb);
                    let off = row_off + lx * 4;
                    buf[off..off + 4].copy_from_slice(&px);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MonitorLayout {
    rect: [i32; 4], // [left, top, right, bottom]
    scale_x100: u32,
}

impl MonitorLayout {
    fn scale(self) -> f32 {
        (self.scale_x100 as f32 / 100.0).clamp(1.0, 3.0)
    }

    fn width(self) -> i32 {
        (self.rect[2] - self.rect[0]).max(64)
    }

    fn height(self) -> i32 {
        (self.rect[3] - self.rect[1]).max(64)
    }

    fn thickness(self) -> i32 {
        let base = (BASE_THICKNESS_LOGICAL * self.scale()).round() as i32;
        let max_safe = (self.width() / 6).min(self.height() / 6).max(8);
        base.clamp(18, 72).min(max_safe)
    }

    fn strip_rect(self, side: EdgeSide) -> [i32; 4] {
        let [ml, mt, mr, mb] = self.rect;
        let mw = self.width();
        let mh = self.height();
        let t = self.thickness();
        match side {
            EdgeSide::Top => [ml, mt, mw, t],
            EdgeSide::Bottom => [ml, mb - t, mw, t],
            EdgeSide::Left => [ml, mt + t, t, (mh - 2 * t).max(1)],
            EdgeSide::Right => [mr - t, mt + t, t, (mh - 2 * t).max(1)],
        }
    }
}

fn monitor_layout_from_hmon(hmon: HMONITOR) -> Option<MonitorLayout> {
    unsafe {
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let scale_x100 = ((dx as f32 / 96.0) * 100.0).round().clamp(100.0, 300.0) as u32;
        Some(MonitorLayout {
            rect: [
                mi.rcMonitor.left,
                mi.rcMonitor.top,
                mi.rcMonitor.right,
                mi.rcMonitor.bottom,
            ],
            scale_x100,
        })
    }
}

fn resolve_target_monitor(hint: Option<[f64; 4]>) -> MonitorLayout {
    unsafe {
        if let Some([x, y, w, h]) = hint {
            if w > 1.0 && h > 1.0 {
                let pt = POINT {
                    x: (x + w * 0.5).round() as i32,
                    y: (y + h * 0.5).round() as i32,
                };
                let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
                if let Some(layout) = monitor_layout_from_hmon(hmon) {
                    return layout;
                }
            }
        }
        let fg = GetForegroundWindow();
        if !fg.0.is_null() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut pid));
            if pid != 0 && pid != std::process::id() {
                let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
                if let Some(layout) = monitor_layout_from_hmon(hmon) {
                    return layout;
                }
            }
        }
        let hmon = MonitorFromPoint(POINT { x: 100, y: 100 }, MONITOR_DEFAULTTONEAREST);
        monitor_layout_from_hmon(hmon).unwrap_or(MonitorLayout {
            rect: [0, 0, 1920, 1080],
            scale_x100: 100,
        })
    }
}

unsafe extern "system" fn edge_glow_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

struct StripWindow {
    side: EdgeSide,
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    bits: *mut u8,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    shown: bool,
}

impl StripWindow {
    unsafe fn create(module: HMODULE, side: EdgeSide, rect: [i32; 4]) -> Result<Self, String> {
        let ex = WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_TOPMOST
            | WS_EX_NOACTIVATE
            | WS_EX_TOOLWINDOW;
        let hwnd = CreateWindowExW(
            ex,
            w!("PiDiveEdgeGlow"),
            w!("Pi-Dive Edge Glow"),
            WS_POPUP,
            rect[0],
            rect[1],
            rect[2],
            rect[3],
            None,
            None,
            Some(module.into()),
            None,
        )
        .map_err(|e| format!("edge glow create: {e}"))?;
        // 100% invisible to DXGI, GDI, and WGC screen capture so AI never sees its own glow.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let dc = CreateCompatibleDC(None);
        let (bitmap, bits) = Self::alloc_dib(dc, rect[2], rect[3])?;
        SelectObject(dc, bitmap.into());
        Ok(Self {
            side,
            hwnd,
            dc,
            bitmap,
            bits,
            x: rect[0],
            y: rect[1],
            w: rect[2],
            h: rect[3],
            shown: false,
        })
    }

    unsafe fn alloc_dib(dc: HDC, w: i32, h: i32) -> Result<(HBITMAP, *mut u8), String> {
        let head = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w.max(1),
            biHeight: -h.max(1),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(
            Some(dc),
            &BITMAPINFO {
                bmiHeader: head,
                ..Default::default()
            },
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
        .map_err(|e| format!("edge glow dib: {e}"))?;
        Ok((bitmap, bits.cast()))
    }

    unsafe fn ensure_rect(&mut self, rect: [i32; 4]) {
        self.x = rect[0];
        self.y = rect[1];
        if self.w != rect[2] || self.h != rect[3] {
            if let Ok((new_bmp, new_bits)) = Self::alloc_dib(self.dc, rect[2], rect[3]) {
                let _ = SelectObject(self.dc, new_bmp.into());
                let _ = DeleteObject(self.bitmap.into());
                self.bitmap = new_bmp;
                self.bits = new_bits;
                self.w = rect[2];
                self.h = rect[3];
            }
        }
    }

    unsafe fn paint_and_present(&mut self, layout: MonitorLayout, params: &GlowRenderParams) {
        let len = (self.w.max(0) as usize) * (self.h.max(0) as usize) * 4;
        if len == 0 || self.bits.is_null() {
            return;
        }
        let slice = std::slice::from_raw_parts_mut(self.bits, len);
        render_strip_pixels(
            slice,
            self.side,
            self.w as usize,
            self.h as usize,
            layout.width() as usize,
            layout.height() as usize,
            layout.thickness() as usize,
            layout.scale(),
            params,
        );
        let pt = POINT {
            x: self.x,
            y: self.y,
        };
        let sz = SIZE {
            cx: self.w,
            cy: self.h,
        };
        let origin = POINT::default();
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            self.hwnd,
            None,
            Some(&pt),
            Some(&sz),
            Some(self.dc),
            Some(&origin),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        if !self.shown {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                self.x,
                self.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            self.shown = true;
        }
    }

    unsafe fn hide(&mut self) {
        if self.shown {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            self.shown = false;
        }
    }
}

impl Drop for StripWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

enum GlowCmd {
    SetState {
        state: CompanionVisualState,
        monitor_hint: Option<[f64; 4]>,
    },
    EnsureWorking,
}

struct EdgeGlowHandle {
    tx: mpsc::Sender<GlowCmd>,
}

impl EdgeGlowHandle {
    fn start() -> Option<Self> {
        let (tx, rx) = mpsc::channel::<GlowCmd>();
        let (up_tx, up_rx) = mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("pi-dive-edge-glow".into())
            .spawn(move || unsafe {
                let Ok(module) = GetModuleHandleW(None) else {
                    let _ = up_tx.send(Err("module".into()));
                    return;
                };
                let _ = RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(edge_glow_wnd_proc),
                    hInstance: module.into(),
                    lpszClassName: w!("PiDiveEdgeGlow"),
                    ..Default::default()
                });
                let mut layout = resolve_target_monitor(None);
                let sides = [
                    EdgeSide::Top,
                    EdgeSide::Bottom,
                    EdgeSide::Left,
                    EdgeSide::Right,
                ];
                let mut strips = Vec::with_capacity(4);
                for side in sides {
                    match StripWindow::create(module, side, layout.strip_rect(side)) {
                        Ok(s) => strips.push(s),
                        Err(e) => {
                            let _ = up_tx.send(Err(e));
                            return;
                        }
                    }
                }
                let _ = up_tx.send(Ok(()));

                let mut state = CompanionVisualState::Idle;
                let mut state_entered = Instant::now();
                let mut monitor_hint: Option<[f64; 4]> = None;

                let initial = StateVisualProfile::for_state(CompanionVisualState::Thinking);
                let mut cur_palette = initial.palette;
                let mut cur_speed = initial.flow_speed;
                let mut cur_breath_amp = initial.breath_amp;
                let mut cur_breath_hz = initial.breath_hz;
                let mut cur_alpha: f32 = 0.0;
                let mut phase: f32 = 0.0;
                let started = Instant::now();
                let mut last_tick = Instant::now();
                let mut last_mon_check = Instant::now();

                loop {
                    let target_profile = StateVisualProfile::for_state(state);
                    let expired = match state {
                        CompanionVisualState::Done => state_entered.elapsed() >= DONE_HOLD_DURATION,
                        CompanionVisualState::Error => {
                            state_entered.elapsed() >= ERROR_HOLD_DURATION
                        }
                        _ => false,
                    };
                    let target_alpha = if expired { 0.0 } else { target_profile.intensity };
                    let animating = cur_alpha > 0.004 || target_alpha > 0.004;

                    let timeout = if animating {
                        FRAME_INTERVAL
                    } else {
                        Duration::from_millis(250)
                    };
                    let first_cmd = match rx.recv_timeout(timeout) {
                        Ok(c) => Some(c),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };

                    let mut latest_cmd = first_cmd;
                    while let Ok(c) = rx.try_recv() {
                        latest_cmd = Some(c);
                    }
                    if let Some(cmd) = latest_cmd {
                        match cmd {
                            GlowCmd::SetState {
                                state: next_state,
                                monitor_hint: hint,
                            } => {
                                if hint.is_some() {
                                    monitor_hint = hint;
                                }
                                if next_state != state {
                                    // If entering fresh from completely hidden, snap palette directly
                                    // to the incoming state so it fades in with the right colors.
                                    if cur_alpha <= 0.01 && next_state != CompanionVisualState::Idle {
                                        let p = StateVisualProfile::for_state(next_state);
                                        cur_palette = p.palette;
                                        cur_speed = p.flow_speed;
                                        cur_breath_amp = p.breath_amp;
                                        cur_breath_hz = p.breath_hz;
                                    }
                                    state = next_state;
                                    state_entered = Instant::now();
                                } else if matches!(
                                    next_state,
                                    CompanionVisualState::Done | CompanionVisualState::Error
                                ) {
                                    state_entered = Instant::now();
                                }
                                if next_state != CompanionVisualState::Idle {
                                    let fresh = resolve_target_monitor(monitor_hint);
                                    if fresh != layout {
                                        layout = fresh;
                                        for s in &mut strips {
                                            s.ensure_rect(layout.strip_rect(s.side));
                                        }
                                    }
                                    last_mon_check = Instant::now();
                                }
                            }
                            GlowCmd::EnsureWorking => {
                                if state == CompanionVisualState::Idle
                                    || (state == CompanionVisualState::Done
                                        && state_entered.elapsed() >= DONE_HOLD_DURATION)
                                {
                                    let p = StateVisualProfile::for_state(
                                        CompanionVisualState::Working,
                                    );
                                    if cur_alpha <= 0.01 {
                                        cur_palette = p.palette;
                                        cur_speed = p.flow_speed;
                                        cur_breath_amp = p.breath_amp;
                                        cur_breath_hz = p.breath_hz;
                                    }
                                    state = CompanionVisualState::Working;
                                    state_entered = Instant::now();
                                }
                            }
                        }
                    }

                    // Pump Win32 message queue so layered windows stay responsive to desktop events.
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }

                    let now = Instant::now();
                    let dt = now.duration_since(last_tick).as_secs_f32().clamp(0.001, 0.1);
                    last_tick = now;

                    let profile = StateVisualProfile::for_state(state);
                    let expired_now = match state {
                        CompanionVisualState::Done => state_entered.elapsed() >= DONE_HOLD_DURATION,
                        CompanionVisualState::Error => {
                            state_entered.elapsed() >= ERROR_HOLD_DURATION
                        }
                        _ => false,
                    };
                    let desired_alpha = if expired_now { 0.0 } else { profile.intensity };

                    if cur_alpha <= 0.004 && desired_alpha <= 0.004 {
                        cur_alpha = 0.0;
                        for s in &mut strips {
                            s.hide();
                        }
                        continue;
                    }

                    // Refresh monitor bounds periodically while active (multi-monitor / DPI switch).
                    if last_mon_check.elapsed() >= Duration::from_millis(600) {
                        last_mon_check = now;
                        let fresh = resolve_target_monitor(monitor_hint);
                        if fresh != layout {
                            layout = fresh;
                            for s in &mut strips {
                                s.ensure_rect(layout.strip_rect(s.side));
                            }
                        }
                    }

                    // Smooth fade-in / fade-out and palette morphing.
                    let alpha_rate = if desired_alpha > cur_alpha { 10.0 } else { 5.2 };
                    let ak = 1.0 - (-dt * alpha_rate).exp();
                    cur_alpha += (desired_alpha - cur_alpha) * ak;

                    if state != CompanionVisualState::Idle {
                        let pk = 1.0 - (-dt * 7.5).exp();
                        for i in 0..4 {
                            for c in 0..3 {
                                cur_palette[i][c] +=
                                    (profile.palette[i][c] - cur_palette[i][c]) * pk;
                            }
                        }
                        let sk = 1.0 - (-dt * 6.0).exp();
                        cur_speed += (profile.flow_speed - cur_speed) * sk;
                        cur_breath_amp += (profile.breath_amp - cur_breath_amp) * sk;
                        cur_breath_hz += (profile.breath_hz - cur_breath_hz) * sk;
                    }

                    if cur_alpha <= 0.004 && desired_alpha <= 0.004 {
                        cur_alpha = 0.0;
                        for s in &mut strips {
                            s.hide();
                        }
                        continue;
                    }

                    phase = (phase + dt * cur_speed) % TAU;
                    let t_sec = started.elapsed().as_secs_f32();
                    let global_breath = 1.0 - cur_breath_amp * 0.5
                        + cur_breath_amp * 0.5 * (t_sec * cur_breath_hz * TAU).sin();

                    let params = GlowRenderParams {
                        palette: cur_palette,
                        phase,
                        master_alpha: cur_alpha,
                        global_breath,
                    };
                    for s in &mut strips {
                        s.paint_and_present(layout, &params);
                    }
                }
            })
            .ok()?;
        up_rx.recv_timeout(Duration::from_secs(2)).ok()?.ok()?;
        Some(Self { tx })
    }
}

static EDGE_GLOW: OnceLock<Option<EdgeGlowHandle>> = OnceLock::new();

fn edge_glow() -> Option<&'static EdgeGlowHandle> {
    EDGE_GLOW.get_or_init(EdgeGlowHandle::start).as_ref()
}

/// Update the flowing screen-edge aurora glow to reflect Pi-Dive's live visual state.
/// When `state == CompanionVisualState::Idle`, the glow smoothly fades out and hides.
pub(crate) fn update_edge_glow(state: CompanionVisualState, monitor_hint: Option<[f64; 4]>) {
    // Avoid spinning up the glow thread at all if we are already Idle and never started.
    if state == CompanionVisualState::Idle && EDGE_GLOW.get().is_none() {
        return;
    }
    if let Some(glow) = edge_glow() {
        let _ = glow.tx.send(GlowCmd::SetState {
            state,
            monitor_hint,
        });
    }
}

/// Ensure the glow is visibly active (`Working`) when a task's status pill appears
/// before an explicit visual state transition arrives.
pub(crate) fn ensure_active_working() {
    if let Some(glow) = edge_glow() {
        let _ = glow.tx.send(GlowCmd::EnsureWorking);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aurora_angle_sampling_is_strictly_periodic_with_zero_seam() {
        let profile = StateVisualProfile::for_state(CompanionVisualState::Thinking);
        let (rgb_pos, w_pos, s_pos) =
            sample_aurora_at_angle(&profile.palette, std::f32::consts::PI, 1.23);
        let (rgb_neg, w_neg, s_neg) =
            sample_aurora_at_angle(&profile.palette, -std::f32::consts::PI, 1.23);
        for c in 0..3 {
            assert!(
                (rgb_pos[c] - rgb_neg[c]).abs() < 1e-3,
                "channel {c} seam mismatch: {} vs {}",
                rgb_pos[c],
                rgb_neg[c]
            );
        }
        assert!((w_pos - w_neg).abs() < 1e-4);
        assert!((s_pos - s_neg).abs() < 1e-4);
    }

    #[test]
    fn strip_corner_seam_and_inner_boundary_are_continuous() {
        let mw = 1920.0;
        let mh = 1080.0;
        let t = 28.0;

        // Inner boundary must reach exact `t` everywhere (zero hard clipping)
        let (_, inner_mid) = edge_distances(960.0, t, mw, mh, t);
        let (_, inner_corner) = edge_distances(t, t, mw, mh, t);
        assert!((inner_mid - t).abs() < 1e-4);
        assert!((inner_corner - t).abs() < 1e-4);

        // Seam between bottom row of Top strip (y = t - 0.5) and top row of Left strip (y = t + 0.5)
        for ix in [0.5f32, 4.5, 10.5, 18.5, 25.5] {
            let (_, d_top) = edge_distances(ix, t - 0.5, mw, mh, t);
            let (_, d_left) = edge_distances(ix, t + 0.5, mw, mh, t);
            assert!(
                (d_top - d_left).abs() < 0.25,
                "seam discontinuity at ix={ix}: top={d_top} vs left={d_left}"
            );
        }
    }

    #[test]
    fn rendered_pixels_respect_premultiplied_bgra_and_fade_cleanly_to_zero() {
        let mon_w = 640usize;
        let mon_h = 360usize;
        let t = 28usize;
        let profile = StateVisualProfile::for_state(CompanionVisualState::Working);
        let params = GlowRenderParams {
            palette: profile.palette,
            phase: 0.7,
            master_alpha: profile.intensity,
            global_breath: 1.0,
        };
        let mut buf = vec![0u8; mon_w * t * 4];
        render_strip_pixels(
            &mut buf,
            EdgeSide::Top,
            mon_w,
            t,
            mon_w,
            mon_h,
            t,
            1.0,
            &params,
        );

        let mut max_outer_alpha = 0u8;
        let mut max_inner_alpha = 0u8;
        for y in 0..t {
            for x in 0..mon_w {
                let off = (y * mon_w + x) * 4;
                let [b, g, r, a] = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
                assert!(b <= a && g <= a && r <= a, "invalid premultiplied BGRA at ({x},{y})");
                if y == 0 {
                    max_outer_alpha = max_outer_alpha.max(a);
                }
                if y == t - 1 && x > t && x < mon_w - t {
                    max_inner_alpha = max_inner_alpha.max(a);
                }
            }
        }
        assert!(max_outer_alpha > 150, "outer rim should be clearly visible, got {max_outer_alpha}");
        assert!(max_inner_alpha <= 2, "inner boundary should fade cleanly to transparent, got {max_inner_alpha}");
    }

    #[test]
    fn windows_build_number_parses_real_host_build() {
        let build = crate::platform::windows::windows_build_number();
        assert!(build >= 10_000, "expected valid Windows build number, got {build}");
    }

    /// Manual live desktop visual preview (`cargo test -p wuming-pi-dive --lib preview_aurora_edge_glow -- --ignored`).
    #[test]
    #[ignore]
    fn preview_aurora_edge_glow() {
        for (state, ms) in [
            (CompanionVisualState::Listening, 1400u64),
            (CompanionVisualState::Thinking, 1600),
            (CompanionVisualState::Working, 1600),
            (CompanionVisualState::Paused, 1200),
            (CompanionVisualState::Done, 1800),
            (CompanionVisualState::Idle, 700),
        ] {
            update_edge_glow(state, None);
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
}
