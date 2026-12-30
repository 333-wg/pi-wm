//! Cross-platform OS abstraction for Pi-Dive:
//! - Windows native implementation (`platform/windows.rs`)
//! - macOS native implementation (`platform/macos.rs`)
//! - Fake/simulated offline backend (`FakeDesktopBackend`) for tests & headless demo runs on any OS

#[cfg(target_os = "windows")]
pub mod win_edge_glow;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

use crate::commands::Command;
use crate::draw::DrawShape;
use crate::elements::ElementTable;
use crate::privacy::{CaptureScope, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, CompanionVisualState, DisplayInfo, Mode, Platform, Point};
use crate::safety::UserEvent;

#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub seq: u32,
    pub width: u32,
    pub height: u32,
    pub display_id: u32,
    pub scale: f64,
    pub region: [f64; 4],
    pub jpeg_bytes: Vec<u8>,
    pub captured_at: f64,
    pub password_windows_masked: usize,
    /// True when dense 256x160 luma diff (`FrameGate`) detected a pixel change vs previous frame.
    pub changed: bool,
    /// Bounding box `[x, y, w, h]` in frame pixels of the changed region, when `changed == true`.
    pub changed_rect: Option<[i64; 4]>,
    /// Number of visible target/top-level windows observed during this frame (for `ActOrWait` opening detection).
    pub windows_count: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionStatus {
    pub name: String,
    pub granted: bool,
    pub required_for: String,
    pub fix_hint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformDiagnostics {
    pub platform: String,
    pub native_supported: bool,
    pub displays: Vec<DisplayInfo>,
    pub frontmost_app: Option<String>,
    pub permissions: Vec<PermissionStatus>,
    pub overlay_supported: bool,
    pub monitor_active: bool,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlaySnapshot {
    pub state: CompanionVisualState,
    pub label: String,
    pub target_x: Option<i64>,
    pub target_y: Option<i64>,
    pub shapes: Vec<DrawShape>,
    pub answer_card: Option<String>,
    pub confirm_banner: Option<String>,
    /// Desktop coordinate mapping of the frame the shapes were drawn against (`[x, y, w, h]`).
    #[serde(default)]
    pub frame_region: Option<[f64; 4]>,
    /// Pixel dimensions `[w, h]` of the screenshot the shapes were drawn against.
    #[serde(default)]
    pub frame_size: Option<[u32; 2]>,
}

impl Default for OverlaySnapshot {
    fn default() -> Self {
        Self {
            state: CompanionVisualState::Idle,
            label: String::new(),
            target_x: None,
            target_y: None,
            shapes: Vec::new(),
            answer_card: None,
            confirm_banner: None,
            frame_region: None,
            frame_size: None,
        }
    }
}

/// Unified desktop backend trait implemented natively on Windows and macOS, plus FakeBackend for tests.
pub trait DesktopBackend: Send + Sync {
    fn platform(&self) -> Platform;
    fn displays(&self) -> Vec<DisplayInfo>;
    fn list_windows(&self) -> Vec<WindowInfo>;
    fn frontmost_app(&self) -> Option<String>;
    fn pointer_position(&self) -> Point;
    fn find_target_binding(&self, app_name: &str) -> Result<(TargetBinding, String), String>;

    /// Find an active target app binding, or auto-launch known system apps in Background/Drive mode
    /// (Freefall `clients/windows/src/launch.rs` parity). DryRun/Guide never auto-launch.
    fn find_or_open_target_binding(
        &self,
        app_name: &str,
        _mode: Mode,
    ) -> Result<(TargetBinding, String), String> {
        self.find_target_binding(app_name)
    }

    /// Capture the screen (FullScreen or Private single-app fail-closed) with password manager blackout.
    fn capture_frame(
        &self,
        scope: &CaptureScope,
        seq: u32,
        hide_password_managers: bool,
        max_width: u32,
    ) -> Result<CapturedFrame, String>;

    /// Capture a lightweight read-only JPEG frame without mutating `FrameGate` or walking UIA.
    /// Used for fast pre-click drift verification so FrameGate change detection is never corrupted.
    fn peek_frame_jpeg(
        &self,
        _scope: &CaptureScope,
        _hide_password_managers: bool,
        _max_width: u32,
    ) -> Option<(u32, Vec<u8>)> {
        None
    }

    /// Read accessibility elements of the bound target app (never reading password field values).
    fn read_elements(
        &self,
        target: Option<TargetBinding>,
        region: [f64; 4],
        frame_size: [u32; 2],
        frame_seq: u32,
    ) -> ElementTable;

    /// Execute one validated command in DryRun, Background, Drive, or Guide mode.
    fn execute_command(
        &self,
        cmd: &Command,
        mode: Mode,
        target: Option<TargetBinding>,
        region: [f64; 4],
        frame_size: [u32; 2],
        element: Option<&AxElement>,
        confirmed: bool,
    ) -> Result<String, String>;

    /// Release any held modifier keys or mouse buttons (always runs on stop/error/takeover).
    fn release_all_inputs(&self);

    /// Drain pending user input events from the OS low-level hook / event tap (Esc twice, takeover, talk hotkey).
    fn drain_user_events(&self) -> Vec<UserEvent>;

    /// Start or ensure the low-level input monitor is active.
    fn ensure_monitor(&self) -> Result<(), String>;

    /// Update the native transparent companion & drawing overlay window.
    fn update_overlay(&self, snapshot: &OverlaySnapshot);

    /// Clear all screen overlay drawings immediately (also triggered by a single Esc).
    fn clear_overlay(&self);

    /// Copy an RGBA/PNG cropped region of the latest frame to the OS clipboard (`copy X Y W H`).
    fn copy_image_to_clipboard(&self, _png_bytes: &[u8]) -> Result<(), String> {
        Err("clipboard image copy is not supported on this backend".into())
    }

    /// Before running a Drive-mode keyboard task triggered from our own HUD/window,
    /// restore OS foreground focus to the real desktop window underneath (e.g. Chrome).
    fn focus_last_external_window(&self) -> Option<String> {
        None
    }

    /// 1-based display ID hosting the active foreground desktop window (for multi-monitor follow).
    fn active_display_id(&self) -> u32 {
        1
    }

    /// Opaque identity of the current foreground external window (used to detect sudden focus popups
    /// before clicking and to wait for newly launched apps to appear).
    fn frontmost_window_id(&self) -> u64 {
        0
    }

    /// True if the target window (under `global_point`, or foreground when `None`) runs elevated
    /// as Administrator while this process is not elevated, meaning Windows UIPI will silently drop input.
    fn is_elevated_target(&self, _global_point: Option<(i32, i32)>) -> bool {
        false
    }

    /// Pre-aim the floating capture-excluded AI pointer along a smooth curved human path
    /// WHILE the Vision Brain is still streaming tokens (`sayhand` `Job::Aim` parity).
    /// Bumping `cancel_gen` aborts mid-glide in < 10 ms.
    fn pre_aim_pointer(
        &self,
        _global_x: i32,
        _global_y: i32,
        _cancel_gen: Option<(&std::sync::atomic::AtomicU64, u64)>,
    ) {
    }

    /// Smoothly slide the floating AI pointer off the nearest screen edge when idle.
    fn dismiss_assistant_pointer(&self) {}

    /// Show or hide the floating Sayhand top-screen status & clickable Stop pill bar.
    /// Excluded from screen capture so AI screenshots never see it.
    fn set_status_pill(&self, _text: Option<&str>, _stoppable: bool) {}

    /// Access the continuous local background DXGI frame store (`sayhand/src/frame.rs` parity)
    /// when supported on this OS.
    fn background_frame_store(&self) -> Option<Arc<crate::sayhand_frame::FrameStore>> {
        None
    }

    /// Run platform permission and readiness diagnostics (`pi-dive doctor`).
    fn diagnose(&self) -> PlatformDiagnostics;
}

/// Construct the native platform backend for the current OS (Windows / macOS),
/// falling back to FakeDesktopBackend only on unsupported targets.
pub fn create_native_backend() -> Arc<dyn DesktopBackend> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(windows::WindowsDesktopBackend::new())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::MacosDesktopBackend::new())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Arc::new(FakeDesktopBackend::new())
    }
}

/// Offline simulated desktop backend for deterministic testing, CI, and zero-permission onboarding dry-runs.
pub struct FakeDesktopBackend {
    pub executed: Mutex<Vec<String>>,
    pub overlay: Mutex<OverlaySnapshot>,
    pub user_events: Mutex<Vec<UserEvent>>,
    pub frontmost: Mutex<Option<String>>,
    pub elements: Mutex<Vec<AxElement>>,
}

impl Default for FakeDesktopBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeDesktopBackend {
    pub fn new() -> Self {
        Self {
            executed: Mutex::new(Vec::new()),
            overlay: Mutex::new(OverlaySnapshot::default()),
            user_events: Mutex::new(Vec::new()),
            frontmost: Mutex::new(Some("FixtureApp".into())),
            elements: Mutex::new(vec![
                AxElement {
                    n: Some(1),
                    role: "field".into(),
                    title: Some("Search".into()),
                    x: 100,
                    y: 60,
                    w: 280,
                    h: 36,
                    ..Default::default()
                },
                AxElement {
                    n: Some(2),
                    role: "button".into(),
                    title: Some("Search".into()),
                    x: 396,
                    y: 60,
                    w: 96,
                    h: 36,
                    ..Default::default()
                },
                AxElement {
                    n: Some(3),
                    role: "password".into(),
                    title: Some("Password".into()),
                    x: 100,
                    y: 120,
                    w: 280,
                    h: 36,
                    ..Default::default()
                },
            ]),
        }
    }

    pub fn push_user_event(&self, ev: UserEvent) {
        if let Ok(mut q) = self.user_events.lock() {
            q.push(ev);
        }
    }
}

fn synthetic_jpeg(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        let r = ((x * 255) / w.max(1)) as u8;
        let g = ((y * 255) / h.max(1)) as u8;
        image::Rgb([r / 4 + 20, g / 4 + 28, 42])
    });
    let mut cursor = std::io::Cursor::new(Vec::new());
    let _ = image::DynamicImage::ImageRgb8(img).write_to(&mut cursor, image::ImageFormat::Jpeg);
    cursor.into_inner()
}

impl DesktopBackend for FakeDesktopBackend {
    fn platform(&self) -> Platform {
        Platform::host()
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: 1,
            width_pt: 1280.0,
            height_pt: 720.0,
            scale: 1.0,
            origin: [0.0, 0.0],
        }]
    }

    fn list_windows(&self) -> Vec<WindowInfo> {
        vec![WindowInfo {
            owner: TargetBinding { pid: 4242, start_time: 1001 },
            exe_name: "FixtureApp".into(),
            title: "FixtureApp".into(),
            rect: [40.0, 40.0, 960.0, 620.0],
            on_screen: true,
        }]
    }

    fn frontmost_app(&self) -> Option<String> {
        self.frontmost.lock().ok().and_then(|g| g.clone())
    }

    fn pointer_position(&self) -> Point {
        Point { x: 640.0, y: 360.0 }
    }

    fn find_target_binding(&self, app_name: &str) -> Result<(TargetBinding, String), String> {
        Ok((
            TargetBinding { pid: 4242, start_time: 1001 },
            app_name.to_string(),
        ))
    }

    fn capture_frame(
        &self,
        _scope: &CaptureScope,
        seq: u32,
        _hide_password_managers: bool,
        _max_width: u32,
    ) -> Result<CapturedFrame, String> {
        Ok(CapturedFrame {
            seq,
            width: 1280,
            height: 720,
            display_id: 1,
            scale: 1.0,
            region: [0.0, 0.0, 1280.0, 720.0],
            jpeg_bytes: synthetic_jpeg(320, 180),
            captured_at: chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
            password_windows_masked: 0,
            changed: true,
            changed_rect: Some([0, 0, 1280, 720]),
            windows_count: Some(1),
        })
    }

    fn read_elements(
        &self,
        _target: Option<TargetBinding>,
        _region: [f64; 4],
        frame_size: [u32; 2],
        frame_seq: u32,
    ) -> ElementTable {
        let items = self.elements.lock().map(|g| g.clone()).unwrap_or_default();
        ElementTable::from_elements(
            format!("fake-{frame_seq}"),
            frame_seq,
            frame_size[0] as i64,
            frame_size[1] as i64,
            items,
            false,
        )
    }

    fn execute_command(
        &self,
        cmd: &Command,
        mode: Mode,
        _target: Option<TargetBinding>,
        _region: [f64; 4],
        _frame_size: [u32; 2],
        element: Option<&AxElement>,
        confirmed: bool,
    ) -> Result<String, String> {
        if mode == Mode::Guide && !cmd.is_guide_allowed() {
            return Err("guide mode refuses acting commands".into());
        }
        if matches!(cmd.verb.as_str(), "type" | "el_type")
            && element.is_some_and(|e| e.is_password())
            && !confirmed
        {
            return Err("secure_field: refused typing into password field without explicit confirmation".into());
        }
        if let Ok(mut log) = self.executed.lock() {
            log.push(format!("[{}] {}", mode.as_str(), cmd.raw));
        }
        Ok(match mode {
            Mode::DryRun => format!("dry-run planned: {}", cmd.raw),
            Mode::Guide => format!("guide overlay: {}", cmd.raw),
            Mode::Background => format!("background-ax: {}", cmd.raw),
            Mode::Drive => format!("drive-input: {}", cmd.raw),
        })
    }

    fn release_all_inputs(&self) {}

    fn drain_user_events(&self) -> Vec<UserEvent> {
        self.user_events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    fn ensure_monitor(&self) -> Result<(), String> {
        Ok(())
    }

    fn update_overlay(&self, snapshot: &OverlaySnapshot) {
        if let Ok(mut g) = self.overlay.lock() {
            *g = snapshot.clone();
        }
    }

    fn clear_overlay(&self) {
        if let Ok(mut g) = self.overlay.lock() {
            g.shapes.clear();
            g.answer_card = None;
        }
    }

    fn diagnose(&self) -> PlatformDiagnostics {
        PlatformDiagnostics {
            platform: self.platform().as_str().into(),
            native_supported: true,
            displays: self.displays(),
            frontmost_app: self.frontmost_app(),
            permissions: vec![PermissionStatus {
                name: "Simulated Desktop".into(),
                granted: true,
                required_for: "offline demo & tests".into(),
                fix_hint: String::new(),
            }],
            overlay_supported: true,
            monitor_active: true,
            problems: Vec::new(),
        }
    }
}
