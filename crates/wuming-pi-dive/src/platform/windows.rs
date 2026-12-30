//! Full native Windows backend for Pi-Dive with complete `walidboulanouar/freefall` parity:
//! - Per-Monitor DPI Awareness v2 + persistent COM MTA (`CoIncrementMTAUsage`)
//! - Process identity (`WaitForSingleObject(0) == WAIT_TIMEOUT` + `GetProcessTimes`) and
//!   Store app (`ApplicationFrameHost` -> `CoreWindow`) window attribution (`win_core::winlist`)
//! - Primary capture via `Windows.Graphics.Capture` (D3D11 + 3-buffer free-threaded frame pool
//!   + auto-regrow + live monitor refresh + per-window Private-mode compositing + WIC JPEG)
//!   with seamless DPI-aware GDI `BitBlt` fallback when WGC is unavailable (e.g. RDP/Session 0)
//! - Dense 256x160 `FrameGate` luma diff reporting `changed` and `changed_rect` per frame
//! - Password manager blackout before & after grab (respecting transparent/capture-excluded overlays)
//! - Fast single-trip cached UI Automation (`CUIAutomation8` + `IUIAutomation2` 2s timeouts +
//!   `ElementFromHandleBuildCache` subtree) + live element store (`Invoke` / `Toggle` /
//!   `SelectionItem` / `ExpandCollapse` / `LegacyIAccessible.DoDefaultAction` / `ValuePattern`
//!   append with read-only check / `SetFocus`) + dialog text propagation (`IsDialog`/`IsModal`/`#32770`)
//! - Strict Background mode (`win_core::background`): UIA patterns first, then `PostMessageW` with
//!   proper `key_lparam`, `key_target` resolution, explicit refusal of modifier shortcuts, AND
//!   `verify_typed` UIA readback + `SendMessageTimeoutW(WM_NULL)` settle catching silent drops!
//! - Drive mode (`win_core::keys::drive`): `SendInput` tagged with `EVENT_TAG`, pixel-center
//!   `absolute` mapping, `VkKeyScanExW` + `HeldLayout`, 15ms per-char `pace_typing`, mid-typing
//!   `TypingWatch`, UIPI partial-send recovery (`ups_for`), and `Held::let_go_events()` on stop!
//! - Low-level hooks (`WH_KEYBOARD_LL`/`WH_MOUSE_LL`) with `USER_INPUT` atomic counter,
//!   `GetMessageW == -1` fail-safe `hooks_lost`, Esc-twice kill-switch, and Ctrl+Space talk hotkey
//! - Clipboard PNG/DIB copy (`copy X Y W H`) and transparent click-through Guide drawing overlay

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_void, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, BSTR, GUID, IInspectable, Interface, PCWSTR, PWSTR};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{
    CloseHandle, COLORREF, FILETIME, HANDLE, HGLOBAL, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT,
    POINT, RECT, SIZE, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, EnumDisplayMonitors, FillRect,
    GetDC, GetDIBits, GetMonitorInfoW, GetStockObject, InvalidateRect, LineTo, MonitorFromPoint,
    MonitorFromWindow, MoveToEx, Rectangle, ReleaseDC, RoundRect, ScreenToClient, SelectObject,
    SetBkMode, SetTextColor, TextOutW, AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_CALCRECT, DT_LEFT, DT_NOPREFIX, DT_WORDBREAK, FF_SWISS, FW_SEMIBOLD,
    HBITMAP, HBRUSH, HDC, HMONITOR, HOLLOW_BRUSH, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    OUT_DEFAULT_PRECIS, PROOF_QUALITY, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
    IWICBitmapFrameEncode, IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::StructuredStorage::{
    CreateStreamOnHGlobal, IPropertyBag2, PROPBAG2,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoIncrementMTAUsage, CoInitializeEx, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetProcessTimes,
    OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, WaitForSingleObject,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest,
    IUIAutomationElement, IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationSelectionItemPattern,
    IUIAutomationTextPattern, IUIAutomationTogglePattern, IUIAutomationValuePattern,
    TreeScope_Subtree, UIA_ExpandCollapsePatternId, UIA_InvokePatternId,
    UIA_IsPasswordPropertyId, UIA_LegacyIAccessiblePatternId, UIA_PROPERTY_ID,
    UIA_RangeValueValuePropertyId, UIA_SelectionItemIsSelectedPropertyId,
    UIA_SelectionItemPatternId, UIA_TextPatternId, UIA_TogglePatternId,
    UIA_ToggleToggleStatePropertyId, UIA_ValuePatternId, UIA_ValueValuePropertyId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, IsWindowEnabled, MapVirtualKeyW, SendInput, VkKeyScanExW,
    HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    MAPVK_VK_TO_VSC, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, EnumChildWindows, EnumWindows, GetAncestor, GetClassNameW, GetCursorPos,
    GetForegroundWindow, GetGUIThreadInfo, GetMessageW, GetSystemMetrics, GetWindowDisplayAffinity,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsChild,
    IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, PeekMessageW, PostMessageW,
    PostThreadMessageW, RealGetWindowClassW, RegisterClassW, SendMessageTimeoutW, SetCursorPos,
    SetForegroundWindow, SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos,
    SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx, UpdateLayeredWindow,
    WindowFromPoint, CS_HREDRAW, CS_VREDRAW, GA_ROOT, GUITHREADINFO, GWL_EXSTYLE, GWL_STYLE,
    HC_ACTION, HWND_TOPMOST, KBDLLHOOKSTRUCT, LWA_COLORKEY, MONITORINFOF_PRIMARY, MSG,
    MSLLHOOKSTRUCT, PM_REMOVE, SMTO_ABORTIFHUNG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_HIDE, SW_RESTORE, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NULL, WM_PAINT,
    WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
    WM_XBUTTONUP, WNDCLASSW, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::commands::Command;
use crate::draw::DrawShape;
use crate::elements::ElementTable;
use crate::frame_gate::{
    self, Bgra, FrameGate, Held, Layer, Mapping, PlannedEvent, MAX_EDGE,
};
use crate::platform::{
    CapturedFrame, DesktopBackend, OverlaySnapshot, PermissionStatus, PlatformDiagnostics,
};
use crate::pointer_lease::PointerLease;
use crate::privacy::{
    black_out, intersect, mask_outside, plan_capture, CaptureScope, TargetBinding, WindowInfo,
};
use crate::protocol::{AxElement, DisplayInfo, Mode, Platform, Point};
use crate::safety::{UserEvent, UserEventKind, EVENT_TAG};
use crate::win_core::{
    background::{self, Msg},
    hooks::{self, Pumped},
    keys::{self, Record},
    uia::{self, AxAction, Patterns, UiaAct, UiaElement},
    winlist::{self, RawWindow},
};

const TRANSPARENT_KEY_RGB: u32 = 0x00FF_00FF;
const UIA_TIMEOUT_MS: u32 = 450;

const _: () = {
    assert!(UIA_ValueValuePropertyId.0 == uia::property::VALUE_VALUE);
    assert!(UIA_RangeValueValuePropertyId.0 == uia::property::RANGE_VALUE);
    assert!(UIA_SelectionItemIsSelectedPropertyId.0 == uia::property::SELECTION_IS_SELECTED);
    assert!(UIA_ToggleToggleStatePropertyId.0 == uia::property::TOGGLE_STATE);
};
const MAX_ANCESTOR_DEPTH: usize = 40;
const WGC_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const WGC_FIRST_FRAME_WAIT: Duration = Duration::from_secs(2);
const WGC_BUFFERS: i32 = 3;
const WIC_JPEG_QUALITY: f32 = 0.85;
const CF_DIB_FORMAT: u32 = 8;

/// Global non-exclusive pointer lease shared between Drive input execution and the low-level mouse hook.
static POINTER_LEASE: OnceLock<PointerLease> = OnceLock::new();

fn pointer_lease() -> &'static PointerLease {
    POINTER_LEASE.get_or_init(PointerLease::default)
}

fn token_elevated(process: HANDLE) -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token).is_err() {
            return true;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut out_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elev).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut out_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        if ok { elev.TokenIsElevated != 0 } else { true }
    }
}

fn we_are_elevated() -> bool {
    static SELF_ELEVATED: OnceLock<bool> = OnceLock::new();
    *SELF_ELEVATED.get_or_init(|| token_elevated(unsafe { GetCurrentProcess() }))
}

/// True if `pid` runs elevated (a refused OpenProcess from a normal process also indicates higher privilege).
fn process_elevated(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Some(proc_h) = open_proc(pid) else {
        return true;
    };
    token_elevated(proc_h.0)
}

fn window_elevated(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let pid = pid_of(hwnd);
    pid != 0 && process_elevated(pid)
}

fn target_out_of_reach(global_point: Option<(i32, i32)>) -> bool {
    if we_are_elevated() {
        return false;
    }
    unsafe {
        let hwnd = match global_point {
            Some((x, y)) => {
                let w = WindowFromPoint(POINT { x, y });
                let root = GetAncestor(w, GA_ROOT);
                if root.0.is_null() { w } else { root }
            }
            None => GetForegroundWindow(),
        };
        if hwnd.0.is_null() || is_own_or_hud_window(hwnd, pid_of(hwnd)) {
            return false;
        }
        window_elevated(hwnd)
    }
}

/// Wrapper allowing MTA-apartment COM/WinRT objects to live inside a `Mutex` on a `Send + Sync` backend.
struct MtaBox<T>(T);
unsafe impl<T> Send for MtaBox<T> {}

static COM_MTA_KEEPALIVE: OnceLock<()> = OnceLock::new();
static WINDOWS_BUILD_NUMBER: OnceLock<u32> = OnceLock::new();
static HOOK_SINK: OnceLock<Mutex<Option<mpsc::Sender<UserEvent>>>> = OnceLock::new();
static HOOK_CLOCK: OnceLock<Instant> = OnceLock::new();
static HOOK_LOST: AtomicBool = AtomicBool::new(false);
static HOOK_USER_INPUT: AtomicU64 = AtomicU64::new(0);
static HOOK_CTRL_DOWN: AtomicBool = AtomicBool::new(false);
static HOOK_TALK_ACTIVE: AtomicBool = AtomicBool::new(false);
static OVERLAY_STATE: OnceLock<Mutex<OverlaySnapshot>> = OnceLock::new();

fn ensure_com_mta() {
    COM_MTA_KEEPALIVE.get_or_init(|| unsafe {
        // Pin process-wide implicit MTA usage count so WinRT/UIA factories survive across
        // Tokio worker threads without forcing the caller's main UI thread out of STA.
        let _ = CoIncrementMTAUsage();
    });
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// Current Windows OS build number (e.g. 19045 on Windows 10 22H2, 22631 on Windows 11 23H2).
/// Used to gate borderless `Windows.Graphics.Capture`: Windows 10 (< 22000) cannot hide the
/// mandatory yellow system capture frame, so we route Windows 10 cleanly through DXGI / GDI.
pub(crate) fn windows_build_number() -> u32 {
    *WINDOWS_BUILD_NUMBER.get_or_init(|| {
        let mut buf = [0u16; 32];
        let mut bytes = (buf.len() * size_of::<u16>()) as u32;
        let err = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
                w!("CurrentBuildNumber"),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as *mut c_void),
                Some(&mut bytes),
            )
        };
        if err.is_err() {
            return 0;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
            .trim()
            .parse::<u32>()
            .unwrap_or(0)
    })
}

/// True only on Windows 11 21H2+ (build >= 22000) where `GraphicsCaptureSession.IsBorderRequired = false`
/// genuinely suppresses the yellow system capture border.
fn wgc_borderless_supported() -> bool {
    windows_build_number() >= 22_000
}

fn hook_now() -> f64 {
    HOOK_CLOCK.get_or_init(Instant::now).elapsed().as_secs_f64()
}

pub fn user_input_count() -> u64 {
    if HOOK_LOST.load(Ordering::SeqCst) {
        return u64::MAX;
    }
    HOOK_USER_INPUT.load(Ordering::SeqCst)
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn hwnd_from_raw(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

// ============================================================================
// Process & Window Probing (Freefall `win/probe.rs` parity)
// ============================================================================

struct ProcHandle(HANDLE);
impl Drop for ProcHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open_proc(pid: u32) -> Option<ProcHandle> {
    if pid == 0 {
        return None;
    }
    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid) }
        .ok()
        .map(ProcHandle)
}

/// Process creation FILETIME ticks for a LIVE process (`WaitForSingleObject(0) == WAIT_TIMEOUT`).
fn proc_start_time(pid: u32) -> Option<u64> {
    let p = open_proc(pid)?;
    if unsafe { WaitForSingleObject(p.0, 0) } != WAIT_TIMEOUT {
        return None;
    }
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe { GetProcessTimes(p.0, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    let t = winlist::filetime(created.dwLowDateTime, created.dwHighDateTime);
    (t != 0).then_some(t)
}

fn memo_start_time() -> impl Fn(u32) -> Option<u64> {
    let seen = RefCell::new(HashMap::new());
    move |pid| *seen.borrow_mut().entry(pid).or_insert_with(|| proc_start_time(pid))
}

fn proc_image_path(pid: u32) -> Option<String> {
    let p = open_proc(pid)?;
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(p.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
    }
    .ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    pid
}

fn owned_by(h: HWND, target: TargetBinding) -> bool {
    !h.0.is_null()
        && pid_of(h) == target.pid
        && proc_start_time(target.pid) == Some(target.start_time)
}

fn class_name_of(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn real_class_name_of(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { RealGetWindowClassW(h, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

fn title_of(raw: isize) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd_from_raw(raw), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe extern "system" fn collect_hwnd(h: HWND, lparam: LPARAM) -> BOOL {
    let out = &mut *(lparam.0 as *mut Vec<HWND>);
    out.push(h);
    BOOL(1)
}

fn hosted_children(h: HWND, class: &str) -> Vec<(String, u32, isize)> {
    if class != winlist::FRAME_HOST_CLASS {
        return Vec::new();
    }
    let mut children: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumChildWindows(
            Some(h),
            Some(collect_hwnd),
            LPARAM(&mut children as *mut Vec<HWND> as isize),
        );
    }
    children
        .into_iter()
        .map(|c| (class_name_of(c), pid_of(c), c.0 as isize))
        .collect()
}

fn is_frame_host_proc(pid: u32, class: &str) -> bool {
    class == winlist::FRAME_HOST_CLASS
        && proc_image_path(pid).is_some_and(|p| winlist::is_frame_host_image(&p))
}

/// Resolve the real app owner `(pid, root_hwnd)` for a top-level HWND (handling Store apps).
fn owner_of(h: HWND) -> (u32, isize) {
    let class = class_name_of(h);
    let pid = pid_of(h);
    let raw = RawWindow {
        hwnd: h.0 as isize,
        pid,
        hosted: hosted_children(h, &class),
        frame_host: is_frame_host_proc(pid, &class),
        class,
        ..Default::default()
    };
    winlist::owner(&raw)
}

fn raw_window_of(h: HWND) -> RawWindow {
    unsafe {
        let mut cloaked = 0u32;
        let cloaked = DwmGetWindowAttribute(
            h,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            4,
        )
        .is_ok()
            && cloaked != 0;
        let mut r = RECT::default();
        if DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
        .is_err()
        {
            let _ = GetWindowRect(h, &mut r);
        }
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        let class = class_name_of(h);
        let pid = pid_of(h);
        let mut affinity = 0u32;
        let excluded = GetWindowDisplayAffinity(h, &mut affinity).is_err() || affinity != 0;
        RawWindow {
            hwnd: h.0 as isize,
            pid,
            hosted: hosted_children(h, &class),
            frame_host: is_frame_host_proc(pid, &class),
            class,
            visible: IsWindowVisible(h).as_bool(),
            cloaked,
            iconic: IsIconic(h).as_bool(),
            tool: ex & WS_EX_TOOLWINDOW.0 != 0 && ex & WS_EX_APPWINDOW.0 == 0,
            bounds: [r.left, r.top, r.right, r.bottom],
            see_through: ex & (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) != 0,
            excluded_from_capture: excluded,
        }
    }
}

fn enumerate_raw_windows() -> Vec<RawWindow> {
    let mut hwnds: Vec<HWND> = Vec::new();
    unsafe {
        if EnumWindows(
            Some(collect_hwnd),
            LPARAM(&mut hwnds as *mut Vec<HWND> as isize),
        )
        .is_err()
        {
            return Vec::new();
        }
    }
    hwnds.into_iter().map(raw_window_of).collect()
}

fn enumerate_window_infos() -> Vec<(isize, WindowInfo)> {
    let raws = enumerate_raw_windows();
    let start = memo_start_time();
    let exe_cache = RefCell::new(HashMap::new());
    let exe = |pid: u32| {
        exe_cache
            .borrow_mut()
            .entry(pid)
            .or_insert_with(|| proc_image_path(pid))
            .clone()
    };
    winlist::window_infos(&raws, &start, &exe, &title_of)
}

fn password_manager_windows() -> Vec<[f64; 4]> {
    let raws = enumerate_raw_windows();
    let seen = RefCell::new(HashMap::new());
    let exe = |pid: u32| {
        seen.borrow_mut()
            .entry(pid)
            .or_insert_with(|| proc_image_path(pid))
            .clone()
    };
    winlist::password_manager_rects(&raws, &exe, &title_of)
}

/// True if a top-level window belongs to our own Pi-Wm / Jarvis HUD / Overlay process.
fn is_own_or_hud_window(hwnd: HWND, pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    let title = title_of(hwnd.0 as isize);
    title == "Pi-Dive J.A.R.V.I.S."
        || title == "Pi-Dive Overlay"
        || title == "Pi-Dive Edge Glow"
}

/// Find the topmost visible external desktop window (skipping our own Pi-Wm / Jarvis HUD / Overlay,
/// transparent click-through overlays, capture-excluded HUDs, tiny helper windows, and shell windows).
fn topmost_external_window() -> Option<(HWND, TargetBinding, String)> {
    let raws = enumerate_raw_windows();
    let start = memo_start_time();
    for w in &raws {
        if !w.on_screen()
            || w.tool
            || w.see_through
            || w.excluded_from_capture
            || winlist::is_shell_window(&w.class)
        {
            continue;
        }
        let width = w.bounds[2] - w.bounds[0];
        let height = w.bounds[3] - w.bounds[1];
        if width < 60 || height < 40 {
            continue;
        }
        let (pid, _) = winlist::owner(w);
        let hwnd = hwnd_from_raw(w.hwnd);
        if is_own_or_hud_window(hwnd, pid) {
            continue;
        }
        let Some(st) = start(pid) else {
            continue;
        };
        let exe = proc_image_path(pid).unwrap_or_default();
        let stem = exe
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .trim_end_matches(".exe")
            .trim_end_matches(".EXE");
        let name = if !stem.is_empty() {
            stem.to_string()
        } else {
            title_of(w.hwnd)
        };
        return Some((hwnd, TargetBinding { pid, start_time: st }, name));
    }
    None
}

/// Reliably bring a target desktop window (e.g. File Explorer folder or browser) to the foreground
/// even when our process does not currently hold Win32 foreground lock (via brief AttachThreadInput).
fn force_focus_window(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if SetForegroundWindow(hwnd).as_bool() {
            return;
        }
        let fg = GetForegroundWindow();
        let fg_tid = if fg.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        let cur_tid = GetCurrentThreadId();
        let target_tid = GetWindowThreadProcessId(hwnd, None);
        let attached_fg = fg_tid != 0 && fg_tid != cur_tid
            && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        let attached_tgt = target_tid != 0 && target_tid != cur_tid && target_tid != fg_tid
            && AttachThreadInput(cur_tid, target_tid, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if attached_tgt {
            let _ = AttachThreadInput(cur_tid, target_tid, false);
        }
        if attached_fg {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
}

// ============================================================================
// Monitors
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
struct Monitor {
    handle: isize,
    rect: [i32; 4],
}

unsafe extern "system" fn collect_monitor(
    m: HMONITOR,
    _: HDC,
    _: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let out = &mut *(lparam.0 as *mut Vec<(HMONITOR, bool, RECT)>);
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(m, &mut info).as_bool() {
        out.push((m, info.dwFlags & MONITORINFOF_PRIMARY != 0, info.rcMonitor));
    }
    BOOL(1)
}

fn enumerate_monitors() -> Vec<Monitor> {
    let mut found: Vec<(HMONITOR, bool, RECT)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM(&mut found as *mut _ as isize),
        );
    }
    found.sort_by_key(|(_, primary, r)| (!primary, r.left, r.top));
    found
        .into_iter()
        .map(|(h, _, r)| Monitor {
            handle: h.0 as isize,
            rect: [r.left, r.top, r.right, r.bottom],
        })
        .collect()
}

fn monitors_to_displays(monitors: &[Monitor]) -> Vec<DisplayInfo> {
    if monitors.is_empty() {
        return vec![DisplayInfo {
            id: 1,
            width_pt: 1920.0,
            height_pt: 1080.0,
            scale: 1.0,
            origin: [0.0, 0.0],
        }];
    }
    monitors
        .iter()
        .enumerate()
        .map(|(i, m)| DisplayInfo {
            id: (i + 1) as u32,
            width_pt: (m.rect[2] - m.rect[0]).max(1) as f64,
            height_pt: (m.rect[3] - m.rect[1]).max(1) as f64,
            scale: 1.0,
            origin: [m.rect[0] as f64, m.rect[1] as f64],
        })
        .collect()
}

// ============================================================================
// WIC JPEG Encoder (Freefall `win/jpeg.rs` parity, with `image` fallback)
// ============================================================================

struct WicJpeg {
    factory: IWICImagingFactory,
}

impl WicJpeg {
    fn new() -> Result<Self, String> {
        ensure_com_mta();
        let factory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| format!("wic factory: {e}"))?;
        Ok(Self { factory })
    }

    fn encode(&self, img: &Bgra) -> Result<Vec<u8>, String> {
        let (stride, rows) = img.to_bgr24();
        unsafe {
            let stream =
                CreateStreamOnHGlobal(HGLOBAL::default(), true).map_err(|e| format!("wic stream: {e}"))?;
            let encoder = self
                .factory
                .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
                .map_err(|e| format!("wic encoder: {e}"))?;
            encoder
                .Initialize(&stream, WICBitmapEncoderNoCache)
                .map_err(|e| format!("wic init: {e}"))?;
            let mut frame: Option<IWICBitmapFrameEncode> = None;
            let mut props: Option<IPropertyBag2> = None;
            encoder
                .CreateNewFrame(&mut frame, &mut props)
                .map_err(|e| format!("wic frame: {e}"))?;
            let frame = frame.ok_or("wic: no frame")?;
            if let Some(props) = &props {
                let name = w!("ImageQuality");
                let bag = PROPBAG2 {
                    pstrName: PWSTR(name.as_ptr() as *mut u16),
                    ..Default::default()
                };
                let value = VARIANT::from(WIC_JPEG_QUALITY);
                let _ = props.Write(1, &bag, &value);
            }
            frame
                .Initialize(props.as_ref())
                .map_err(|e| format!("wic frame init: {e}"))?;
            frame
                .SetSize(img.width, img.height)
                .map_err(|e| format!("wic size: {e}"))?;
            let mut format: GUID = GUID_WICPixelFormat24bppBGR;
            frame
                .SetPixelFormat(&mut format)
                .map_err(|e| format!("wic format: {e}"))?;
            if format != GUID_WICPixelFormat24bppBGR {
                return Err("wic: encoder refused 24-bit BGR".into());
            }
            frame
                .WritePixels(img.height, stride, &rows)
                .map_err(|e| format!("wic pixels: {e}"))?;
            frame.Commit().map_err(|e| format!("wic frame commit: {e}"))?;
            encoder.Commit().map_err(|e| format!("wic commit: {e}"))?;

            let mut stat = STATSTG::default();
            stream
                .Stat(&mut stat, STATFLAG_NONAME)
                .map_err(|e| format!("wic stat: {e}"))?;
            let len = usize::try_from(stat.cbSize).map_err(|_| "wic: too large".to_string())?;
            stream
                .Seek(0, STREAM_SEEK_SET, None)
                .map_err(|e| format!("wic seek: {e}"))?;
            let mut out = vec![0u8; len];
            let mut read = 0u32;
            let _ = stream.Read(out.as_mut_ptr().cast(), len as u32, Some(&mut read));
            out.truncate(read as usize);
            if out.len() < 4 || out[..2] != [0xFF, 0xD8] {
                return Err("wic: encoder wrote no JPEG".into());
            }
            Ok(out)
        }
    }
}

fn encode_bgra_jpeg(wic: Option<&WicJpeg>, img: &Bgra) -> Result<Vec<u8>, String> {
    if let Some(w) = wic {
        if let Ok(bytes) = w.encode(img) {
            return Ok(bytes);
        }
    }
    let rgb = img.to_rgb24();
    let rgb_img = image::RgbImage::from_raw(img.width, img.height, rgb)
        .ok_or_else(|| "capture: failed to build RGB image".to_string())?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(rgb_img)
        .write_to(&mut cursor, image::ImageFormat::Jpeg)
        .map_err(|e| format!("jpeg encode failed: {e}"))?;
    Ok(cursor.into_inner())
}

// ============================================================================
// Windows.Graphics.Capture Engine (Freefall `win/capture.rs` parity + GDI fallback)
// ============================================================================

struct D3d {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
}

impl D3d {
    fn new() -> Result<Self, String> {
        ensure_com_mta();
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| format!("capture: D3D11 device: {e}"))?;
        let device = device.ok_or("capture: no D3D11 device")?;
        let context = context.ok_or("capture: no D3D11 context")?;
        let guard: ID3D11Multithread = context
            .cast()
            .map_err(|e| format!("capture: D3D11 multithread: {e}"))?;
        unsafe {
            let _ = guard.SetMultithreadProtected(true);
        }
        let dxgi: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("capture: DXGI device: {e}"))?;
        let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|i| i.cast())
            .map_err(|e| format!("capture: WinRT device: {e}"))?;
        Ok(Self {
            device,
            context,
            winrt,
        })
    }

    fn read(&self, texture: &ID3D11Texture2D, size: SizeInt32) -> Result<Bgra, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            let mut staging: Option<ID3D11Texture2D> = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .map_err(|e| format!("capture: staging texture: {e}"))?;
            let staging = staging.ok_or("capture: no staging texture")?;
            self.context.CopyResource(&staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("capture: map: {e}"))?;
            let w = (size.Width.max(1) as u32).min(desc.Width);
            let h = (size.Height.max(1) as u32).min(desc.Height);
            let pitch = mapped.RowPitch as usize;
            let row = w as usize * 4;
            let img = if mapped.pData.is_null() || h == 0 || row == 0 || pitch < row {
                Err("capture: short texture readback".into())
            } else {
                let len = pitch * (h as usize - 1) + row;
                let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, len);
                Bgra::from_rows(w, h, pitch, bytes)
            };
            self.context.Unmap(&staging, 0);
            img
        }
    }
}

type NewestFrame = Arc<Mutex<Option<Direct3D11CaptureFrame>>>;

struct WgcStream {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    newest: NewestFrame,
    size: SizeInt32,
    last: Option<Bgra>,
    waiting: bool,
    regrown: Option<SizeInt32>,
}

impl WgcStream {
    fn open(d3d: &D3d, item: GraphicsCaptureItem) -> Result<Self, String> {
        let size = item.Size().map_err(|e| format!("capture: item size: {e}"))?;
        let (pool, session, newest) = Self::start(d3d, &item, size)?;
        Ok(Self {
            item,
            pool,
            session,
            newest,
            size,
            last: None,
            waiting: true,
            regrown: None,
        })
    }

    fn start(
        d3d: &D3d,
        item: &GraphicsCaptureItem,
        size: SizeInt32,
    ) -> Result<(Direct3D11CaptureFramePool, GraphicsCaptureSession, NewestFrame), String> {
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &d3d.winrt,
            WGC_FORMAT,
            WGC_BUFFERS,
            size,
        )
        .map_err(|e| format!("capture: frame pool: {e}"))?;
        let newest = NewestFrame::default();
        let slot = newest.clone();
        pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |pool, _| {
                if let Some(pool) = pool.as_ref() {
                    while let Ok(f) = pool.TryGetNextFrame() {
                        if let Some(old) =
                            slot.lock().unwrap_or_else(PoisonError::into_inner).replace(f)
                        {
                            let _ = old.Close();
                        }
                    }
                }
                Ok(())
            },
        ))
        .map_err(|e| format!("capture: frame handler: {e}"))?;
        let session = pool
            .CreateCaptureSession(item)
            .map_err(|e| format!("capture: session: {e}"))?;
        // Refuse to start WGC unless Windows can genuinely hide the ugly yellow system capture border.
        // On Windows 10 (< 22000) or when Windows rejects `SetIsBorderRequired(false)`, abort BEFORE
        // `StartCapture()` so the yellow border never flashes; callers seamlessly use DXGI / GDI
        // alongside our custom aurora edge glow effect.
        if !wgc_borderless_supported() || session.SetIsBorderRequired(false).is_err() {
            let _ = session.Close();
            let _ = pool.Close();
            return Err("capture: borderless WGC is unsupported on this Windows build".into());
        }
        session
            .StartCapture()
            .map_err(|e| format!("capture: start: {e}"))?;
        Ok((pool, session, newest))
    }

    fn take(&self) -> Option<Direct3D11CaptureFrame> {
        self.newest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn read(d3d: &D3d, f: &Direct3D11CaptureFrame) -> Result<Option<(Bgra, SizeInt32)>, String> {
        let content = f
            .ContentSize()
            .map_err(|e| format!("capture: content size: {e}"))?;
        if !frame_gate::has_pixels(content.Width, content.Height) {
            return Ok(None);
        }
        let surface = f.Surface().map_err(|e| format!("capture: surface: {e}"))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|e| format!("capture: surface access: {e}"))?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }
            .map_err(|e| format!("capture: texture: {e}"))?;
        Ok(Some((d3d.read(&texture, content)?, content)))
    }

    fn latest(&mut self, d3d: &D3d) -> Result<&Bgra, String> {
        let mut deadline = Instant::now()
            + if self.last.is_none() {
                WGC_FIRST_FRAME_WAIT
            } else {
                Duration::ZERO
            };
        loop {
            if let Some(f) = self.take() {
                let read = Self::read(d3d, &f);
                let _ = f.Close();
                if let Some((img, content)) = read? {
                    self.last = Some(img);
                    self.waiting = false;
                    let cut_off = frame_gate::cut_off(
                        [content.Width, content.Height],
                        [self.size.Width, self.size.Height],
                    );
                    if cut_off && self.regrown != Some(content) {
                        let (pool, session, newest) = Self::start(d3d, &self.item, content)?;
                        self.close();
                        (self.pool, self.session, self.newest, self.size) =
                            (pool, session, newest, content);
                        self.regrown = Some(content);
                        self.waiting = true;
                        deadline = Instant::now() + WGC_FIRST_FRAME_WAIT;
                    }
                }
            }
            if (self.last.is_some() && !self.waiting) || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.last
            .as_ref()
            .ok_or_else(|| "capture: Windows.Graphics.Capture sent no frame".into())
    }

    fn close(&self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        if let Some(f) = self.take() {
            let _ = f.Close();
        }
    }
}

impl Drop for WgcStream {
    fn drop(&mut self) {
        self.close();
    }
}

struct WinCaptureState {
    d3d: Option<D3d>,
    wic: Option<WicJpeg>,
    monitors: Vec<Monitor>,
    streams: HashMap<isize, WgcStream>,
    gate: FrameGate,
    wgc_checked: bool,
    wgc_ok: bool,
}

impl WinCaptureState {
    fn new() -> Self {
        Self {
            d3d: None,
            wic: None,
            monitors: enumerate_monitors(),
            streams: HashMap::new(),
            gate: FrameGate::default(),
            wgc_checked: false,
            wgc_ok: false,
        }
    }

    fn ensure_wic(&mut self) {
        if self.wic.is_none() {
            ensure_com_mta();
            self.wic = WicJpeg::new().ok();
        }
    }

    fn ensure_wgc(&mut self) -> bool {
        if !self.wgc_checked {
            self.wgc_checked = true;
            ensure_com_mta();
            // Never open a WGC session on Windows 10 (< 22000) where the yellow capture border
            // cannot be hidden — use borderless DXGI Desktop Duplication + GDI instead.
            if wgc_borderless_supported() {
                let mut session = 0u32;
                let sess_opt = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }
                    .ok()
                    .map(|_| session);
                let supported = GraphicsCaptureSession::IsSupported()
                    .map_err(|e| format!("{} ({:#010x})", e.message(), e.code().0));
                if frame_gate::capture_unavailable(sess_opt, supported).is_none() {
                    if let Ok(d3d) = D3d::new() {
                        self.d3d = Some(d3d);
                        self.wgc_ok = true;
                    }
                }
            }
            self.wic = WicJpeg::new().ok();
        }
        self.wgc_ok && self.d3d.is_some()
    }

    fn refresh_layout(&mut self) {
        let fresh = enumerate_monitors();
        if fresh.is_empty() {
            return;
        }
        let old_pairs: Vec<(isize, [i32; 4])> =
            self.monitors.iter().map(|m| (m.handle, m.rect)).collect();
        let new_pairs: Vec<(isize, [i32; 4])> =
            fresh.iter().map(|m| (m.handle, m.rect)).collect();
        for key in winlist::stale_monitor_keys(&old_pairs, &new_pairs) {
            self.streams.remove(&key);
        }
        self.monitors = fresh;
    }

    fn interop() -> Result<IGraphicsCaptureItemInterop, String> {
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("capture: interop: {e}"))
    }

    fn wgc_monitor_image(&mut self, display: u32) -> Result<(Bgra, [i32; 4]), String> {
        let m = *self
            .monitors
            .get(display.wrapping_sub(1) as usize)
            .ok_or("capture: unknown display")?;
        let key = -(display as isize);
        if !self.streams.contains_key(&key) {
            let item: GraphicsCaptureItem =
                unsafe { Self::interop()?.CreateForMonitor(HMONITOR(m.handle as *mut c_void)) }
                    .map_err(|e| format!("capture: monitor item: {e}"))?;
            let d3d = self.d3d.as_ref().ok_or("capture: no D3D11")?;
            self.streams.insert(key, WgcStream::open(d3d, item)?);
        }
        let d3d = self.d3d.as_ref().ok_or("capture: no D3D11")?;
        let img = self.streams.get_mut(&key).unwrap().latest(d3d)?.clone();
        Ok((img, m.rect))
    }

    fn wgc_window_image(&mut self, hwnd: isize) -> Result<Bgra, String> {
        if !self.streams.contains_key(&hwnd) {
            let item: GraphicsCaptureItem =
                unsafe { Self::interop()?.CreateForWindow(hwnd_from_raw(hwnd)) }
                    .map_err(|e| format!("capture: window item: {e}"))?;
            let d3d = self.d3d.as_ref().ok_or("capture: no D3D11")?;
            self.streams.insert(hwnd, WgcStream::open(d3d, item)?);
        }
        let d3d = self.d3d.as_ref().ok_or("capture: no D3D11")?;
        Ok(self.streams.get_mut(&hwnd).unwrap().latest(d3d)?.clone())
    }

    fn gdi_grab_region(region: [f64; 4]) -> Result<Bgra, String> {
        let rx = region[0].round() as i32;
        let ry = region[1].round() as i32;
        let rw = region[2].round().max(1.0) as u32;
        let rh = region[3].round().max(1.0) as u32;
        let mut bgra = vec![0u8; (rw as usize) * (rh as usize) * 4];
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return Err("capture: GetDC failed".into());
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let bmp = CreateCompatibleBitmap(screen_dc, rw as i32, rh as i32);
            let old = SelectObject(mem_dc, bmp.into());
            let blit_ok = BitBlt(
                mem_dc,
                0,
                0,
                rw as i32,
                rh as i32,
                Some(screen_dc),
                rx,
                ry,
                SRCCOPY,
            );
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: rw as i32,
                    biHeight: -(rh as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            if blit_ok.is_ok() {
                let _ = GetDIBits(
                    mem_dc,
                    bmp,
                    0,
                    rh,
                    Some(bgra.as_mut_ptr() as *mut _),
                    &mut bmi,
                    DIB_RGB_COLORS,
                );
            }
            SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            if blit_ok.is_err() {
                return Err("capture: BitBlt failed".into());
            }
        }
        Ok(Bgra {
            width: rw,
            height: rh,
            data: bgra,
        })
    }

    fn grab(
        &mut self,
        scope: &CaptureScope,
        seq: u32,
        hide_password_managers: bool,
        max_width: u32,
        sayhand_raw: Option<Arc<crate::sayhand_frame::RawFrame>>,
    ) -> Result<CapturedFrame, String> {
        ensure_com_mta();
        self.refresh_layout();
        let displays = monitors_to_displays(&self.monitors);
        let display = displays
            .iter()
            .find(|d| d.id == scope.display())
            .or_else(|| displays.first())
            .cloned()
            .ok_or_else(|| "未检测到显示器".to_string())?;

        let win_pairs = enumerate_window_infos();
        let wins_only: Vec<WindowInfo> = win_pairs.iter().map(|(_, w)| w.clone()).collect();
        let mut plan = plan_capture(scope, &display, &wins_only, hide_password_managers)?;
        if hide_password_managers {
            plan.hide = password_manager_windows()
                .into_iter()
                .filter_map(|r| intersect(r, plan.region))
                .collect();
        }
        let windows_count = plan.windows.or_else(|| {
            Some(
                wins_only
                    .iter()
                    .filter(|w| w.on_screen)
                    .count() as u32,
            )
        });

        let mut bgra = if let Some(ref keep) = plan.keep {
            let use_wgc = self.ensure_wgc();
            let target = scope
                .binding()
                .ok_or("capture: Private mode without a bound target")?;
            if use_wgc {
                // Freefall per-window Private-mode compositing (fail-closed, never falls back to monitor).
                let order = winlist::paint_order(&win_pairs, target);
                let mut wanted: Vec<(isize, [f64; 4], [f64; 4])> = Vec::new();
                for (hwnd, rect) in order {
                    let (pid, _) = owner_of(hwnd_from_raw(hwnd));
                    if pid != target.pid || proc_start_time(pid) != Some(target.start_time) {
                        return Err("capture: a window changed owner".into());
                    }
                    for k in keep {
                        if let Some(part) = intersect(rect, *k) {
                            wanted.push((hwnd, rect, part));
                        }
                    }
                }
                if wanted.is_empty() {
                    return Err("capture: no window of the target app on screen".into());
                }
                let live: Vec<isize> = wanted.iter().map(|(h, _, _)| *h).collect();
                self.streams.retain(|k, _| *k < 0 || live.contains(k));
                let mut captured_layers: Vec<(Bgra, [f64; 4], [f64; 4])> = Vec::new();
                for (hwnd, rect, part) in wanted {
                    if let Ok(img) = self.wgc_window_image(hwnd) {
                        // Re-verify process identity after capture (Store frame race guard).
                        let (pid, _) = owner_of(hwnd_from_raw(hwnd));
                        if pid != target.pid || proc_start_time(pid) != Some(target.start_time) {
                            self.streams.remove(&hwnd);
                            continue;
                        }
                        captured_layers.push((img, rect, part));
                    }
                }
                if captured_layers.is_empty() {
                    // Graceful GDI masked fallback if a window refused WGC item creation
                    let mut fallback = Self::gdi_grab_region(plan.region)?;
                    mask_outside(
                        &mut fallback.data,
                        fallback.width,
                        fallback.height,
                        4,
                        plan.region,
                        keep,
                    );
                    fallback
                } else {
                    let layers: Vec<Layer<'_>> = captured_layers
                        .iter()
                        .map(|(image, rect, part)| Layer {
                            image,
                            origin: [rect[0], rect[1]],
                            keep: *part,
                        })
                        .collect();
                    frame_gate::composite(plan.region, &layers)
                }
            } else {
                let mut img = Self::gdi_grab_region(plan.region)?;
                mask_outside(&mut img.data, img.width, img.height, 4, plan.region, keep);
                img
            }
        } else {
            // Full screen capture: prefer Sayhand's continuous DXGI FrameStore when its capture
            // heartbeat is live (even on a completely static screen where DXGI reports no delta),
            // eliminating redundant dual WGC+DXGI GPU capture pipelines and cutting latency 5x!
            if let Some(raw) = sayhand_raw.filter(|f| {
                f.x == display.origin[0].round() as i32
                    && f.y == display.origin[1].round() as i32
                    && f.w == display.width_pt.round() as u32
                    && f.h == display.height_pt.round() as u32
                    && f.w > 0
                    && f.h > 0
            }) {
                let mon_img = Bgra {
                    width: raw.w,
                    height: raw.h,
                    data: raw.bgra.clone(),
                };
                frame_gate::crop(&mon_img, [raw.x as f64, raw.y as f64], plan.region)
                    .unwrap_or(mon_img)
            } else if self.ensure_wgc() {
                match self.wgc_monitor_image(display.id) {
                    Ok((mon_img, rect)) => {
                        frame_gate::crop(&mon_img, [rect[0] as f64, rect[1] as f64], plan.region)
                            .unwrap_or(mon_img)
                    }
                    Err(_) => Self::gdi_grab_region(plan.region)?,
                }
            } else {
                Self::gdi_grab_region(plan.region)?
            }
        };

        // Password manager blackout (before + after grab to eliminate races)
        let mut hide_rects = plan.hide.clone();
        if hide_password_managers {
            hide_rects.extend(
                password_manager_windows()
                    .into_iter()
                    .filter_map(|r| intersect(r, plan.region)),
            );
        }
        let masked_count = hide_rects.len();
        if !hide_rects.is_empty() {
            black_out(
                &mut bgra.data,
                bgra.width,
                bgra.height,
                4,
                plan.region,
                &hide_rects,
            );
        }

        // Fit both portrait and landscape long edge
        let cap_edge = if max_width > 0 {
            max_width.min(MAX_EDGE)
        } else {
            MAX_EDGE
        };
        let fitted = frame_gate::fit(bgra, cap_edge);

        // Dense 256x160 FrameGate luma diff
        let grid = FrameGate::grid_bgra(
            &fitted.data,
            fitted.width,
            fitted.height,
            fitted.width as usize * 4,
        );
        let changed_rect = self.gate.feed(grid, fitted.width, fitted.height);
        let changed = changed_rect.is_some();

        self.ensure_wic();
        let jpeg_bytes = encode_bgra_jpeg(self.wic.as_ref(), &fitted)?;
        Ok(CapturedFrame {
            seq,
            width: fitted.width,
            height: fitted.height,
            display_id: display.id,
            scale: display.scale,
            region: plan.region,
            jpeg_bytes,
            captured_at: chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
            password_windows_masked: masked_count,
            changed,
            changed_rect,
            windows_count,
        })
    }

    /// Lightweight read-only capture for pre-click drift verification: NEVER mutates `FrameGate`
    /// and never walks UIA so click-response change detection stays 100% accurate.
    fn grab_readonly_jpeg(
        &mut self,
        scope: &CaptureScope,
        hide_password_managers: bool,
        max_width: u32,
        sayhand_raw: Option<Arc<crate::sayhand_frame::RawFrame>>,
    ) -> Result<(u32, Vec<u8>), String> {
        ensure_com_mta();
        self.refresh_layout();
        let displays = monitors_to_displays(&self.monitors);
        let display = displays
            .iter()
            .find(|d| d.id == scope.display())
            .or_else(|| displays.first())
            .cloned()
            .ok_or_else(|| "未检测到显示器".to_string())?;
        let region = [
            display.origin[0],
            display.origin[1],
            display.width_pt,
            display.height_pt,
        ];
        let mut bgra = if let Some(raw) = sayhand_raw.filter(|f| {
            f.x == display.origin[0].round() as i32
                && f.y == display.origin[1].round() as i32
                && f.w == display.width_pt.round() as u32
                && f.h == display.height_pt.round() as u32
                && f.w > 0
                && f.h > 0
        }) {
            let mon_img = Bgra {
                width: raw.w,
                height: raw.h,
                data: raw.bgra.clone(),
            };
            frame_gate::crop(&mon_img, [raw.x as f64, raw.y as f64], region).unwrap_or(mon_img)
        } else if self.ensure_wgc() {
            match self.wgc_monitor_image(display.id) {
                Ok((mon_img, rect)) => {
                    frame_gate::crop(&mon_img, [rect[0] as f64, rect[1] as f64], region)
                        .unwrap_or(mon_img)
                }
                Err(_) => Self::gdi_grab_region(region)?,
            }
        } else {
            Self::gdi_grab_region(region)?
        };
        if hide_password_managers {
            let hide_rects: Vec<[f64; 4]> = password_manager_windows()
                .into_iter()
                .filter_map(|r| intersect(r, region))
                .collect();
            if !hide_rects.is_empty() {
                black_out(&mut bgra.data, bgra.width, bgra.height, 4, region, &hide_rects);
            }
        }
        let cap_edge = if max_width > 0 {
            max_width.min(MAX_EDGE)
        } else {
            MAX_EDGE
        };
        let fitted = frame_gate::fit(bgra, cap_edge);
        self.ensure_wic();
        let jpeg_bytes = encode_bgra_jpeg(self.wic.as_ref(), &fitted)?;
        Ok((display.id, jpeg_bytes))
    }
}

// ============================================================================
// Single-Trip Cached UI Automation Engine (Freefall `win/ax.rs` parity)
// ============================================================================

struct WinAxState {
    uia: Option<IUIAutomation>,
    cache: Option<IUIAutomationCacheRequest>,
    store: Vec<IUIAutomationElement>,
    last: Vec<UiaElement>,
    last_target: Option<TargetBinding>,
}

impl WinAxState {
    fn new() -> Self {
        Self {
            uia: None,
            cache: None,
            store: Vec::new(),
            last: Vec::new(),
            last_target: None,
        }
    }

    fn ensure_init(&mut self) -> Result<(&IUIAutomation, &IUIAutomationCacheRequest), String> {
        ensure_com_mta();
        if self.uia.is_none() {
            let uia: IUIAutomation = unsafe {
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
            }
            .map_err(|e| format!("uia init: {e}"))?;
            if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
                unsafe {
                    let _ = uia2.SetConnectionTimeout(UIA_TIMEOUT_MS);
                    let _ = uia2.SetTransactionTimeout(UIA_TIMEOUT_MS);
                }
            }
            let cache = unsafe {
                let c = uia
                    .CreateCacheRequest()
                    .map_err(|e| format!("uia cache request: {e}"))?;
                for id in uia::property::CACHED {
                    c.AddProperty(UIA_PROPERTY_ID(id))
                        .map_err(|e| format!("uia cache prop: {e}"))?;
                }
                for id in uia::property::DIALOG {
                    let _ = c.AddProperty(UIA_PROPERTY_ID(id));
                }
                for id in uia::property::VALUES {
                    let _ = c.AddProperty(UIA_PROPERTY_ID(id));
                }
                c.SetTreeScope(TreeScope_Subtree)
                    .map_err(|e| format!("uia tree scope: {e}"))?;
                let cond = uia
                    .ControlViewCondition()
                    .map_err(|e| format!("uia control view: {e}"))?;
                c.SetTreeFilter(&cond)
                    .map_err(|e| format!("uia tree filter: {e}"))?;
                c
            };
            self.uia = Some(uia);
            self.cache = Some(cache);
        }
        Ok((self.uia.as_ref().unwrap(), self.cache.as_ref().unwrap()))
    }

    unsafe fn cached_opt_bool(e: &IUIAutomationElement, id: i32) -> Option<bool> {
        e.GetCachedPropertyValue(UIA_PROPERTY_ID(id))
            .ok()
            .and_then(|v| bool::try_from(&v).ok())
    }

    unsafe fn cached_bool(e: &IUIAutomationElement, id: i32) -> bool {
        Self::cached_opt_bool(e, id).unwrap_or(false)
    }

    /// Pure single-trip cached value read (ZERO extra COM IPC calls, 0ms per node!).
    /// Password fields and descendants under passwords are NEVER read.
    fn read_cached_value(
        e: &IUIAutomationElement,
        control_type: i32,
        is_password: bool,
        under_password: bool,
    ) -> Option<String> {
        if is_password || under_password {
            return None;
        }
        unsafe {
            if uia::reads_value(control_type, is_password, under_password) {
                if let Ok(v) = e.GetCachedPropertyValue(UIA_ValueValuePropertyId) {
                    if let Ok(bstr) = BSTR::try_from(&v) {
                        let s = bstr.to_string();
                        if !s.is_empty() {
                            return Some(uia::clip_value(&s));
                        }
                    }
                }
            }
            if control_type == uia::control::CHECK_BOX {
                if let Ok(v) = e.GetCachedPropertyValue(UIA_ToggleToggleStatePropertyId) {
                    if let Ok(st) = i32::try_from(&v) {
                        return Some(match st {
                            1 => "1".into(),
                            2 => "2".into(),
                            _ => "0".into(),
                        });
                    }
                }
            }
            if matches!(
                control_type,
                uia::control::RADIO_BUTTON | uia::control::TAB_ITEM
            ) {
                if let Ok(v) = e.GetCachedPropertyValue(UIA_SelectionItemIsSelectedPropertyId) {
                    if let Ok(sel) = bool::try_from(&v) {
                        return Some(if sel { "1".into() } else { "0".into() });
                    }
                }
            }
            if matches!(control_type, uia::control::SLIDER | uia::control::SPINNER) {
                if let Ok(v) = e.GetCachedPropertyValue(UIA_RangeValueValuePropertyId) {
                    if let Ok(val) = f64::try_from(&v) {
                        let s = if (val - val.round()).abs() < 1e-6 {
                            format!("{}", val.round() as i64)
                        } else {
                            format!("{val:.2}")
                        };
                        return Some(s);
                    }
                }
            }
            None
        }
    }

    fn read_one_node(
        store: &mut Vec<IUIAutomationElement>,
        e: &IUIAutomationElement,
        under_password: bool,
    ) -> UiaElement {
        unsafe {
            let control_type = e.CachedControlType().map(|c| c.0).unwrap_or(0);
            let is_password = e.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(true);
            let r = e.CachedBoundingRectangle().unwrap_or_default();
            let handle = store.len();
            store.push(e.clone());
            UiaElement {
                handle,
                control_type,
                name: e.CachedName().map(|s| s.to_string()).unwrap_or_default(),
                automation_id: e
                    .CachedAutomationId()
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
                help_text: e
                    .CachedHelpText()
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
                value: Self::read_cached_value(e, control_type, is_password, under_password),
                is_enabled: e.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(false),
                is_password,
                has_keyboard_focus: e
                    .CachedHasKeyboardFocus()
                    .map(|b| b.as_bool())
                    .unwrap_or(false),
                native_window: e
                    .CachedNativeWindowHandle()
                    .map(|h| h.0 as isize)
                    .unwrap_or(0),
                process_id: e.CachedProcessId().unwrap_or(0) as u32,
                class_name: e
                    .CachedClassName()
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
                is_dialog: Self::cached_bool(e, uia::property::IS_DIALOG),
                is_modal: Self::cached_bool(e, uia::property::WINDOW_IS_MODAL),
                rect: [
                    r.left as i64,
                    r.top as i64,
                    (r.right - r.left) as i64,
                    (r.bottom - r.top) as i64,
                ],
                ..Default::default()
            }
        }
    }

    fn read_tree(
        store: &mut Vec<IUIAutomationElement>,
        root: &IUIAutomationElement,
        budget: &mut uia::Budget,
    ) -> Option<UiaElement> {
        struct CachedWrap(IUIAutomationElement);
        impl uia::Cached for CachedWrap {
            fn is_offscreen(&self) -> Option<bool> {
                unsafe { WinAxState::cached_opt_bool(&self.0, uia::property::IS_OFFSCREEN) }
            }
            fn is_password(&self) -> bool {
                unsafe {
                    self.0
                        .CachedIsPassword()
                        .map(|b| b.as_bool())
                        .unwrap_or(true)
                }
            }
            fn has_focus(&self) -> bool {
                unsafe {
                    self.0
                        .CachedHasKeyboardFocus()
                        .map(|b| b.as_bool())
                        .unwrap_or(false)
                }
            }
            fn rect(&self) -> [i64; 4] {
                let r = unsafe { self.0.CachedBoundingRectangle().unwrap_or_default() };
                [
                    r.left as i64,
                    r.top as i64,
                    (r.right - r.left) as i64,
                    (r.bottom - r.top) as i64,
                ]
            }
            fn children(&self) -> impl Iterator<Item = Self> {
                let mut out = Vec::new();
                if let Ok(ch) = unsafe { self.0.GetCachedChildren() } {
                    let n = unsafe { ch.Length().unwrap_or(0) };
                    for i in 0..n {
                        if let Ok(el) = unsafe { ch.GetElement(i) } {
                            out.push(CachedWrap(el));
                        }
                    }
                }
                out.into_iter()
            }
        }
        uia::read_subtree(
            &CachedWrap(root.clone()),
            false,
            0,
            None,
            budget,
            &mut |node, under_pw| Self::read_one_node(store, &node.0, under_pw),
        )
    }

    fn map_rects(e: &mut UiaElement, region: [f64; 4], frame: [u32; 2]) {
        let r = e.rect;
        e.rect = uia::frame_rect(
            [r[0] as f64, r[1] as f64, r[2] as f64, r[3] as f64],
            region,
            frame,
        );
        for c in &mut e.children {
            Self::map_rects(c, region, frame);
        }
    }

    fn patterns(e: &IUIAutomationElement) -> Patterns {
        unsafe {
            Patterns {
                invoke: e
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .is_ok(),
                toggle: e
                    .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .is_ok(),
                selection_item: e
                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                    .is_ok(),
                expand_collapse: e
                    .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                    .is_ok(),
                value: e
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .is_ok(),
                default_action: e
                    .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                        UIA_LegacyIAccessiblePatternId,
                    )
                    .and_then(|p| p.CurrentDefaultAction())
                    .is_ok_and(|a| !a.is_empty()),
            }
        }
    }

    fn read_table(
        &mut self,
        target: Option<TargetBinding>,
        region: [f64; 4],
        frame_size: [u32; 2],
        frame_seq: u32,
    ) -> ElementTable {
        self.store.clear();
        self.last.clear();
        self.last_target = None;

        // Resolve which app to inspect: bound target in Private mode, else foreground non-self window!
        let resolved_target = if let Some(b) = target {
            if proc_start_time(b.pid) != Some(b.start_time) {
                return ElementTable::default();
            }
            Some(b)
        } else {
            let fg = unsafe { GetForegroundWindow() };
            if !fg.0.is_null() {
                let (pid, _) = owner_of(fg);
                if !is_own_or_hud_window(fg, pid) {
                    proc_start_time(pid).map(|st| TargetBinding {
                        pid,
                        start_time: st,
                    })
                } else {
                    topmost_external_window().map(|(_, b, _)| b)
                }
            } else {
                topmost_external_window().map(|(_, b, _)| b)
            }
        };
        let Some(binding) = resolved_target else {
            return ElementTable::default();
        };

        let Ok((uia, cache)) = self.ensure_init() else {
            return ElementTable::default();
        };
        let uia = uia.clone();
        let cache = cache.clone();

        let win_pairs = enumerate_window_infos();
        let classes: Vec<(isize, String)> = winlist::paint_order(&win_pairs, binding)
            .into_iter()
            .rev()
            .map(|(hwnd, _)| (hwnd, class_name_of(hwnd_from_raw(hwnd))))
            .collect();
        let class_refs: Vec<(isize, &str)> =
            classes.iter().map(|(h, c)| (*h, c.as_str())).collect();

        // In full-screen mode (target = None), inspect ONLY the single frontmost active window
        // so background folders/browsers owned by the same process (e.g. explorer.exe) never pollute #N!
        let mut hwnds_to_walk = winlist::ax_windows(&class_refs);
        if target.is_none() && hwnds_to_walk.len() > 1 {
            hwnds_to_walk.truncate(1);
        }
        // Strict 300ms budget so giant Chromium/Electron DOMs NEVER hang desktop actions!
        let mut budget = uia::Budget::with_timeout(Duration::from_millis(300));
        for hwnd in hwnds_to_walk {
            if budget.spent() {
                break;
            }
            let (pid, root_raw) = owner_of(hwnd_from_raw(hwnd));
            if pid != binding.pid {
                continue;
            }
            let root_hwnd = hwnd_from_raw(root_raw);
            if unsafe { IsHungAppWindow(root_hwnd).as_bool() } {
                continue;
            }
            let Ok(root_el) = (unsafe { uia.ElementFromHandleBuildCache(root_hwnd, &cache) }) else {
                continue;
            };
            if let Some(mut tree) = Self::read_tree(&mut self.store, &root_el, &mut budget) {
                Self::map_rects(&mut tree, region, frame_size);
                self.last.push(tree);
            }
        }

        if let Ok(focus_h) = focus_window_of(binding) {
            for e in &mut self.last {
                uia::mark_focus_window(e, focus_h.0 as isize);
            }
        }
        self.last_target = Some(binding);
        let app_name = proc_image_path(binding.pid).and_then(|p| {
            p.rsplit(['\\', '/'])
                .next()
                .map(|s| s.trim_end_matches(".exe").trim_end_matches(".EXE").to_string())
                .filter(|s| !s.is_empty())
        });
        let start = memo_start_time();
        let (items, offscreen, truncated) =
            uia::build_element_table_full(&self.last, Some(binding), &start, frame_size);
        ElementTable::from_elements_with_meta(
            format!("win-ax-{frame_seq}"),
            frame_seq,
            frame_size[0] as i64,
            frame_size[1] as i64,
            items,
            offscreen,
            truncated,
            app_name,
        )
    }

    fn act_element(
        &mut self,
        target: Option<TargetBinding>,
        element: &AxElement,
        action: &AxAction,
        background: bool,
    ) -> Result<&'static str, String> {
        ensure_com_mta();
        let effective = target.or(self.last_target);
        let start = memo_start_time();
        let found = uia::locate(&self.last, element, &start, effective)
            .ok_or_else(|| "stale_target: UIA element moved or vanished".to_string())?
            .clone();
        let live = self
            .store
            .get(found.handle)
            .ok_or_else(|| "stale_target: UIA live handle expired".to_string())?
            .clone();
        // Freefall parity: the table is only a hint. Re-read the live UIA
        // element immediately before the mutating call and reject stale role,
        // label, process, enabled state, or geometry. `Current*` reads avoid
        // trusting a cached element that has moved since the screenshot.
        unsafe {
            let current_pid = live
                .CurrentProcessId()
                .map(|v| v as u32)
                .map_err(|_| "stale_target: element process unavailable".to_string())?;
            if current_pid != found.process_id {
                return Err("stale_target: element in another process".into());
            }
            let current_role = live
                .CurrentControlType()
                .map(|v| uia::role(v.0))
                .map_err(|_| "stale_target: element role unavailable".to_string())?;
            if current_role != uia::role(found.control_type) {
                return Err("stale_target: element role changed".into());
            }
            let current_name = live
                .CurrentName()
                .map(|v| v.to_string())
                .unwrap_or_default();
            if current_name != found.name {
                return Err("stale_target: element label changed".into());
            }
            let current_enabled = live
                .CurrentIsEnabled()
                .map(|v| v.as_bool())
                .unwrap_or(false);
            if current_enabled != found.is_enabled {
                return Err("stale_target: element enabled state changed".into());
            }
            let current_rect = live
                .CurrentBoundingRectangle()
                .map_err(|_| "stale_target: element frame unavailable".to_string())?;
            let cached_rect = live
                .CachedBoundingRectangle()
                .map_err(|_| "stale_target: element cached frame unavailable".to_string())?;
            let changed = [
                (current_rect.left - cached_rect.left).abs(),
                (current_rect.top - cached_rect.top).abs(),
                ((current_rect.right - current_rect.left)
                    - (cached_rect.right - cached_rect.left))
                    .abs(),
                ((current_rect.bottom - current_rect.top)
                    - (cached_rect.bottom - cached_rect.top))
                    .abs(),
            ]
            .iter()
            .any(|d| *d > 1);
            if changed {
                return Err("stale_target: element frame changed".into());
            }
        }
        let mut e = found;
        e.patterns = Self::patterns(&live);
        let current = if matches!(action, AxAction::Insert(_)) && !e.is_password {
            unsafe {
                let p = live
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .ok();
                if let Some(ref vp) = p {
                    if vp.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true) {
                        return Err("bad_command: the field is read-only".into());
                    }
                }
                p.and_then(|vp| vp.CurrentValue().ok())
                    .map(|v| v.to_string())
            }
        } else {
            None
        };
        let planned = uia::plan_act(&e, action, current.as_deref(), background)?;
        unsafe {
            match &planned {
                UiaAct::Invoke => live
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .and_then(|p| p.Invoke()),
                UiaAct::Toggle => live
                    .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .and_then(|p| p.Toggle()),
                UiaAct::Select => live
                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                    .and_then(|p| p.Select()),
                UiaAct::Expand => live
                    .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                    .and_then(|p| p.Expand()),
                UiaAct::DefaultAction => live
                    .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                        UIA_LegacyIAccessiblePatternId,
                    )
                    .and_then(|p| p.DoDefaultAction()),
                UiaAct::Focus => live.SetFocus(),
                UiaAct::SetValue(v) => live
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .and_then(|p| p.SetValue(&BSTR::from(v.as_str()))),
            }
        }
        .map_err(|err| format!("uia act: {err}"))?;
        if let UiaAct::SetValue(expected) = &planned {
            let readback_element = live.clone();
            let before = current.as_deref();
            background::verify_set_value(
                before,
                expected,
                &mut || unsafe {
                    readback_element
                        .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        .ok()?
                        .CurrentValue()
                        .ok()
                        .map(|v| v.to_string())
                },
                &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
            )?;
        }
        Ok(planned.via())
    }

    fn types_into_secure(&self, target: Option<TargetBinding>, clicked: Option<(i64, i64)>) -> bool {
        if self.last.is_empty() {
            // Zero-latency (<0.1ms) Win32 password-box check when Drive mode skipped full UIA walk.
            unsafe {
                let fg = GetForegroundWindow();
                if !fg.0.is_null() && !is_own_or_hud_window(fg, pid_of(fg)) {
                    let tid = GetWindowThreadProcessId(fg, None);
                    let mut gui = GUITHREADINFO {
                        cbSize: size_of::<GUITHREADINFO>() as u32,
                        ..Default::default()
                    };
                    if GetGUIThreadInfo(tid, &mut gui).is_ok() && !gui.hwndFocus.0.is_null() {
                        return is_password_style(gui.hwndFocus);
                    }
                }
            }
            return false;
        }
        let effective = target.or(self.last_target);
        let start = memo_start_time();
        uia::types_into_secure(&self.last, effective, &start, clicked)
    }
}

// ============================================================================
// Input Engine (Freefall `win/input.rs` parity: Background + Drive)
// ============================================================================

fn is_text_control(h: HWND) -> bool {
    winlist::is_text_control_class(&class_name_of(h))
        || winlist::is_text_control_class(&real_class_name_of(h))
}

fn edit_style(h: HWND) -> u32 {
    unsafe { GetWindowLongPtrW(h, GWL_STYLE) as u32 }
}

fn is_password_style(h: HWND) -> bool {
    is_text_control(h) && (edit_style(h) & winlist::ES_PASSWORD) != 0
}

fn uia_holds_password(uia: Option<&IUIAutomation>, h: HWND) -> bool {
    let Some(uia) = uia else {
        return true;
    };
    let truth = VARIANT::from(true);
    unsafe {
        let Ok(el) = uia.ElementFromHandle(h) else {
            return true;
        };
        if el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true) {
            return true;
        }
        let Ok(cond) = uia.CreatePropertyCondition(UIA_IsPasswordPropertyId, &truth) else {
            return true;
        };
        match el.FindFirst(TreeScope_Subtree, &cond) {
            Ok(_) => true,
            Err(e) => e.code().is_err(),
        }
    }
}

fn may_be_password(uia: Option<&IUIAutomation>, h: HWND) -> bool {
    is_password_style(h) || uia_holds_password(uia, h)
}

fn focus_window_of(target: TargetBinding) -> Result<HWND, String> {
    let wins = enumerate_window_infos();
    let top = winlist::paint_order(&wins, target)
        .last()
        .map(|(h, _)| hwnd_from_raw(*h))
        .ok_or("off_target_window")?;
    let top = hwnd_from_raw(owner_of(top).1);
    unsafe {
        let thread = GetWindowThreadProcessId(top, None);
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let candidates = if GetGUIThreadInfo(thread, &mut gui).is_ok() {
            [gui.hwndFocus, gui.hwndCaret, gui.hwndActive].map(|h| h.0 as isize)
        } else {
            [0; 3]
        };
        let h = hwnd_from_raw(winlist::first_window(&candidates, top.0 as isize));
        if !owned_by(h, target) {
            return Err("off_target_window".into());
        }
        Ok(h)
    }
}

fn child_windows_of(
    uia: Option<&IUIAutomation>,
    top: HWND,
    target: TargetBinding,
    clicked: Option<isize>,
) -> Vec<winlist::ChildWindow> {
    let mut hwnds: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumChildWindows(
            Some(top),
            Some(collect_hwnd),
            LPARAM(&mut hwnds as *mut Vec<HWND> as isize),
        );
    }
    let clicked_hwnd = clicked.map(hwnd_from_raw);
    hwnds
        .into_iter()
        .filter(|&c| owned_by(c, target))
        .map(|c| {
            let text_control = is_text_control(c);
            let style = edit_style(c);
            let (visible, enabled, rect, under_clicked) = unsafe {
                let mut r = RECT::default();
                let has_rect = GetWindowRect(c, &mut r).is_ok();
                let under = clicked_hwnd.is_some_and(|ch| ch == c || IsChild(ch, c).as_bool());
                (
                    IsWindowVisible(c).as_bool(),
                    IsWindowEnabled(c).as_bool(),
                    if has_rect { r } else { RECT::default() },
                    under,
                )
            };
            let password = if text_control || under_clicked {
                (text_control && (style & winlist::ES_PASSWORD) != 0) || uia_holds_password(uia, c)
            } else {
                true
            };
            winlist::ChildWindow {
                hwnd: c.0 as isize,
                text_control,
                visible,
                enabled,
                has_area: rect.right > rect.left && rect.bottom > rect.top,
                password,
                read_only: text_control && (style & winlist::ES_READONLY) != 0,
                under_clicked,
            }
        })
        .collect()
}

fn resolve_key_target(
    uia: Option<&IUIAutomation>,
    target: TargetBinding,
    last_clicked: Option<(TargetBinding, isize)>,
) -> Result<winlist::KeyTarget, String> {
    let wins = enumerate_window_infos();
    let top = winlist::paint_order(&wins, target)
        .last()
        .map(|(h, _)| hwnd_from_raw(*h))
        .ok_or("off_target_window")?;
    let top = hwnd_from_raw(owner_of(top).1);
    unsafe {
        let thread_id = GetWindowThreadProcessId(top, None);
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let thread = if GetGUIThreadInfo(thread_id, &mut gui).is_ok() {
            let tag = |h: HWND| (h.0 as isize, !h.0.is_null() && owned_by(h, target));
            winlist::ThreadFocus {
                focus: tag(gui.hwndFocus),
                caret: tag(gui.hwndCaret),
                active: tag(gui.hwndActive),
            }
        } else {
            winlist::ThreadFocus::default()
        };
        let last_click = match last_clicked.filter(|(b, _)| *b == target) {
            None => winlist::LastClick::None,
            Some((_, raw)) => {
                let h = hwnd_from_raw(raw);
                if IsWindow(Some(h)).as_bool()
                    && owned_by(h, target)
                    && (h == top || IsChild(top, h).as_bool())
                {
                    winlist::LastClick::Window(raw)
                } else {
                    winlist::LastClick::Lost
                }
            }
        };
        let clicked = match last_click {
            winlist::LastClick::Window(h) => Some(h),
            _ => None,
        };
        let uia_opt = if IsHungAppWindow(top).as_bool() {
            None
        } else {
            uia
        };
        let children = if thread.focus.0 == 0 && thread.caret.0 == 0 {
            child_windows_of(uia_opt, top, target, clicked)
        } else {
            Vec::new()
        };
        let chosen = winlist::background_key_target(thread, last_click, &children, top.0 as isize)?;
        let h = hwnd_from_raw(chosen.hwnd());
        if !owned_by(h, target) {
            return Err("off_target_window".into());
        }
        if matches!(
            chosen,
            winlist::KeyTarget::ClickedText(_)
                | winlist::KeyTarget::UniqueText(_)
                | winlist::KeyTarget::Clicked(_)
        ) && may_be_password(uia_opt, h)
        {
            return Err(winlist::MAY_BE_PASSWORD.into());
        }
        Ok(chosen)
    }
}

#[derive(Clone, Copy)]
enum TextSource {
    TextPattern,
    ValuePattern,
}

struct Readback {
    hwnd: HWND,
    element: IUIAutomationElement,
    source: TextSource,
    before: background::FieldSnapshot,
}

fn is_password_or_under(uia: &IUIAutomation, el: &IUIAutomationElement, pid: u32) -> bool {
    unsafe {
        if el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true) {
            return true;
        }
        let Ok(walker) = uia.RawViewWalker() else {
            return true;
        };
        let mut cur = el.clone();
        for _ in 0..MAX_ANCESTOR_DEPTH {
            let Ok(parent) = walker.GetParentElement(&cur) else {
                return false;
            };
            let Ok(parent_pid) = parent.CurrentProcessId() else {
                return true;
            };
            if parent_pid as u32 != pid {
                return false;
            }
            if parent.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true) {
                return true;
            }
            cur = parent;
        }
        true
    }
}

fn read_text_pattern(tp: &IUIAutomationTextPattern) -> Option<(String, Option<String>)> {
    let cap = (background::MAX_READBACK_CHARS + 1) as i32;
    unsafe {
        let doc = tp.DocumentRange().ok()?;
        let doc_text = doc.GetText(cap).ok()?.to_string();
        if doc_text.encode_utf16().count() > background::MAX_READBACK_CHARS {
            return None;
        }
        let selection = match tp.GetSelection() {
            Ok(arr) if arr.Length().ok() == Some(1) => {
                let sel = arr.GetElement(0).ok()?.GetText(cap).ok()?.to_string();
                if sel.encode_utf16().count() > background::MAX_READBACK_CHARS {
                    return None;
                }
                Some(sel)
            }
            _ => None,
        };
        Some((doc_text, selection))
    }
}

fn read_value_pattern(el: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let vp = el
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok()?;
        let val = vp.CurrentValue().ok()?.to_string();
        (val.encode_utf16().count() <= background::MAX_READBACK_CHARS).then_some(val)
    }
}

impl Readback {
    fn thread_answers(&self) -> bool {
        unsafe {
            SendMessageTimeoutW(
                self.hwnd,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                background::SETTLE_TIMEOUT_MS,
                None,
            )
            .0 != 0
        }
    }

    fn read_after(&self, uia: &IUIAutomation, target: TargetBinding) -> Option<String> {
        unsafe {
            if !IsWindow(Some(self.hwnd)).as_bool()
                || !owned_by(self.hwnd, target)
                || is_password_style(self.hwnd)
            {
                return None;
            }
            let pid = self.element.CurrentProcessId().ok()? as u32;
            if pid != target.pid || proc_start_time(pid) != Some(target.start_time) {
                return None;
            }
            if is_password_or_under(uia, &self.element, pid) {
                return None;
            }
        }
        match self.source {
            TextSource::TextPattern => {
                let tp = unsafe {
                    self.element
                        .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                }
                .ok()?;
                read_text_pattern(&tp).map(|(text, _)| text)
            }
            TextSource::ValuePattern => read_value_pattern(&self.element),
        }
    }
}

fn record_to_input(r: &Record) -> Option<INPUT> {
    Some(match *r {
        Record::Mouse {
            dx,
            dy,
            data,
            flags,
        } => INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: MOUSE_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: EVENT_TAG as usize,
                },
            },
        },
        Record::Key { vk, scan, flags } => {
            // Always populate real Win32 hardware scan codes for virtual keys (`sayhand` parity)
            // so games, Electron, IMEs, and DirectUI apps never ignore synthetic keystrokes!
            let eff_scan = if scan == 0 && (flags & keys::KEYEVENTF_UNICODE) == 0 && vk != 0 {
                unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16 }
            } else {
                scan
            };
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: eff_scan,
                        dwFlags: KEYBD_EVENT_FLAGS(flags),
                        time: 0,
                        dwExtraInfo: EVENT_TAG as usize,
                    },
                },
            }
        }
        Record::Sleep { .. } => return None,
    })
}

fn send_records(records: &[Record]) -> usize {
    let inputs: Vec<INPUT> = records.iter().filter_map(record_to_input).collect();
    if inputs.is_empty() {
        return records.len();
    }
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) as usize }
}

/// Send records and, when the batch is a pure absolute cursor move, poll `GetCursorPos` until
/// Windows finishes delivering the pointer to the target pixel (up to 20ms, `sayhand` parity).
fn send_records_verified(records: &[Record], screen: keys::VirtualScreen) -> usize {
    let sent = send_records(records);
    if sent == records.len() && records.len() == 1 {
        if let Record::Mouse { dx, dy, flags, .. } = records[0] {
            if (flags & keys::MOUSEEVENTF_MOVE) != 0
                && (flags & keys::MOUSEEVENTF_ABSOLUTE) != 0
                && (flags & (0x0002 | 0x0004 | 0x0008 | 0x0010 | 0x0020 | 0x0040)) == 0
            {
                let target_x = screen[0] + ((dx as i64 * screen[2] as i64) / 65536) as i32;
                let target_y = screen[1] + ((dy as i64 * screen[3] as i64) / 65536) as i32;
                let wait_t0 = Instant::now();
                let mut cur = POINT::default();
                while wait_t0.elapsed() < Duration::from_millis(20) {
                    if unsafe { GetCursorPos(&mut cur) }.is_ok()
                        && (cur.x - target_x).abs() <= 1
                        && (cur.y - target_y).abs() <= 1
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
    sent
}

fn screen_and_layout() -> (keys::VirtualScreen, isize) {
    unsafe {
        let screen = [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ];
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let hkl = GetKeyboardLayout(thread);
        (screen, hkl.0 as isize)
    }
}

fn layout_lookup(hkl_raw: isize) -> impl Fn(char) -> Option<i16> {
    let hkl = HKL(hkl_raw as *mut c_void);
    move |c| {
        let mut units = [0u16; 2];
        (c.encode_utf16(&mut units).len() == 1).then(|| unsafe { VkKeyScanExW(units[0], hkl) })
    }
}

struct WinInputState {
    held: Held,
    held_layout: keys::HeldLayout<isize>,
    uia: Option<IUIAutomation>,
    last_clicked: Option<(TargetBinding, isize)>,
    last_clicked_px: Option<(i64, i64)>,
}

impl Default for WinInputState {
    fn default() -> Self {
        Self {
            held: Held::default(),
            held_layout: keys::HeldLayout::default(),
            uia: None,
            last_clicked: None,
            last_clicked_px: None,
        }
    }
}

impl WinInputState {
    fn uia(&mut self) -> Option<&IUIAutomation> {
        ensure_com_mta();
        if self.uia.is_none() {
            self.uia = unsafe {
                CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
            }
            .ok();
            if let Some(Ok(uia2)) = self.uia.as_ref().map(|u| u.cast::<IUIAutomation2>()) {
                unsafe {
                    let _ = uia2.SetConnectionTimeout(UIA_TIMEOUT_MS);
                    let _ = uia2.SetTransactionTimeout(UIA_TIMEOUT_MS);
                }
            }
        }
        self.uia.as_ref()
    }

    fn begin_readback(&mut self, h: HWND, target: TargetBinding) -> Option<Readback> {
        if is_password_style(h) {
            return None;
        }
        let uia = self.uia()?;
        let el = unsafe { uia.ElementFromHandle(h) }.ok()?;
        let pid = unsafe { el.CurrentProcessId() }.ok()? as u32;
        if pid != target.pid || proc_start_time(pid) != Some(target.start_time) {
            return None;
        }
        let control_type = unsafe { el.CurrentControlType() }.ok()?.0;
        if !background::reads_back_control(control_type) || is_password_or_under(uia, &el, pid) {
            return None;
        }
        if let Ok(tp) =
            unsafe { el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
        {
            let (text, selection) = read_text_pattern(&tp)?;
            return Some(Readback {
                hwnd: h,
                element: el,
                source: TextSource::TextPattern,
                before: background::FieldSnapshot { text, selection },
            });
        }
        let text = read_value_pattern(&el)?;
        Some(Readback {
            hwnd: h,
            element: el,
            source: TextSource::ValuePattern,
            before: background::FieldSnapshot {
                text,
                selection: None,
            },
        })
    }

    fn post_background(
        &mut self,
        events: &[PlannedEvent],
        target: TargetBinding,
    ) -> Result<&'static str, String> {
        let msgs = background::messages(events)?;
        let expected = background::readback_target(events);
        let has_unicode = background::has_unicode_text(events);
        let click_batch = background::is_click_batch(events);
        let takes_keys = msgs
            .iter()
            .any(|m| matches!(m, Msg::Key { .. } | Msg::Char { .. }));
        let uia_cloned = if takes_keys {
            self.uia().cloned()
        } else {
            None
        };
        let uia_ref = uia_cloned.as_ref();
        let mut focus: Option<HWND> = None;
        let mut readback: Option<Readback> = None;
        let mut clicked_now: Option<isize> = None;
        let last_clicked = self.last_clicked;

        let resolve_focus = |focus: &mut Option<HWND>, reject_ambiguous: bool| -> Result<HWND, String> {
            if let Some(h) = *focus {
                return Ok(h);
            }
            let chosen = resolve_key_target(uia_ref, target, last_clicked)?;
            if reject_ambiguous && matches!(chosen, winlist::KeyTarget::AmbiguousText(_)) {
                return Err(
                    "type_not_delivered: target window has multiple text fields; click one first"
                        .into(),
                );
            }
            Ok(*focus.insert(hwnd_from_raw(chosen.hwnd())))
        };

        if has_unicode && expected.is_some() {
            let h = resolve_focus(&mut focus, true)?;
            readback = self.begin_readback(h, target);
        }

        for m in msgs {
            match m {
                Msg::Mouse {
                    msg,
                    x,
                    y,
                    wparam,
                } => {
                    let screen = POINT {
                        x: x.floor() as i32,
                        y: y.floor() as i32,
                    };
                    let h = unsafe { WindowFromPoint(screen) };
                    if !owned_by(h, target) {
                        return Err("off_target_window".into());
                    }
                    if matches!(
                        msg,
                        background::WM_LBUTTONDOWN
                            | background::WM_RBUTTONDOWN
                            | background::WM_MBUTTONDOWN
                    ) {
                        if click_batch {
                            clicked_now = Some(h.0 as isize);
                        }
                        focus = None;
                    }
                    let mut client = screen;
                    unsafe {
                        let _ = ScreenToClient(h, &mut client);
                        PostMessageW(
                            Some(h),
                            msg,
                            WPARAM(wparam),
                            LPARAM(background::point_lparam(client.x, client.y)),
                        )
                        .map_err(|e| format!("input: post mouse: {e}"))?;
                    }
                }
                Msg::Wheel { msg, x, y, delta } => {
                    let screen = POINT {
                        x: x.floor() as i32,
                        y: y.floor() as i32,
                    };
                    let h = unsafe { WindowFromPoint(screen) };
                    if !owned_by(h, target) {
                        return Err("off_target_window".into());
                    }
                    unsafe {
                        PostMessageW(
                            Some(h),
                            msg,
                            WPARAM(((delta as u16) as usize) << 16),
                            LPARAM(background::point_lparam(screen.x, screen.y)),
                        )
                        .map_err(|e| format!("input: post wheel: {e}"))?;
                    }
                }
                Msg::Key { msg, vk } => {
                    let h = resolve_focus(&mut focus, has_unicode)?;
                    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) };
                    let extended = keys::EXTENDED_VKS.contains(&vk);
                    unsafe {
                        PostMessageW(
                            Some(h),
                            msg,
                            WPARAM(vk as usize),
                            LPARAM(background::key_lparam(msg, scan, extended)),
                        )
                        .map_err(|e| format!("input: post key: {e}"))?;
                    }
                }
                Msg::Char { unit } => {
                    let h = resolve_focus(&mut focus, true)?;
                    unsafe {
                        PostMessageW(Some(h), background::WM_CHAR, WPARAM(unit as usize), LPARAM(1))
                            .map_err(|e| format!("input: post char: {e}"))?;
                    }
                }
                Msg::Sleep { ms } => std::thread::sleep(Duration::from_millis(ms)),
            }
        }

        if let Some(h) = clicked_now {
            self.last_clicked = Some((target, h));
        }
        if let (Some(expected), Some(rb), Some(uia)) =
            (expected.as_deref(), readback, self.uia.as_ref())
        {
            background::verify_typed(
                &rb.before,
                expected,
                &mut || rb.read_after(uia, target),
                &mut || rb.thread_answers(),
                &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
            )?;
        }
        Ok("pid-events")
    }

    fn post_drive(
        &mut self,
        events: &[PlannedEvent],
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        keys::modifier_guard(
            &|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0,
            &keys::held_vks(&self.held),
        )?;

        if let Some(target) = target {
            let mut cursor = POINT::default();
            let (cursor, front) = unsafe {
                let _ = GetCursorPos(&mut cursor);
                (cursor, GetForegroundWindow())
            };
            let on_target = |x: f64, y: f64| {
                owned_by(
                    unsafe {
                        WindowFromPoint(POINT {
                            x: x.floor() as i32,
                            y: y.floor() as i32,
                        })
                    },
                    target,
                )
            };
            keys::require_on_target(
                events,
                (cursor.x as f64, cursor.y as f64),
                &on_target,
                owned_by(front, target),
            )?;
        } else {
            // In full-screen Drive mode, if a keyboard/typing event is about to run while our own
            // Jarvis HUD / Pi-Wm window holds foreground focus, hand focus back to the real desktop window first!
            let has_keys = events.iter().any(|e| {
                matches!(
                    e,
                    PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. }
                )
            });
            if has_keys {
                let fg = unsafe { GetForegroundWindow() };
                if !fg.0.is_null() && is_own_or_hud_window(fg, pid_of(fg)) {
                    if let Some((ext_hwnd, _, _)) = topmost_external_window() {
                        force_focus_window(ext_hwnd);
                        std::thread::sleep(Duration::from_millis(55));
                    }
                }
            }
        }

        let has_pointer_action = events.iter().any(|e| {
            matches!(
                e,
                PlannedEvent::MouseMove { .. }
                    | PlannedEvent::MouseDown { .. }
                    | PlannedEvent::MouseUp { .. }
                    | PlannedEvent::Scroll { .. }
            )
        });
        let is_hover_only =
            events.len() == 1 && matches!(events[0], PlannedEvent::MouseMove { .. });
        let is_right_click = events.iter().any(|e| {
            matches!(
                e,
                PlannedEvent::MouseDown {
                    button: frame_gate::Button::Right
                }
            )
        });
        let has_click_press = events.iter().any(|e| matches!(e, PlannedEvent::MouseDown { .. }));
        let first_pointer_target = events.iter().find_map(|e| match e {
            PlannedEvent::MouseMove { x, y } => Some((x.round() as i32, y.round() as i32)),
            _ => None,
        });
        let drag_end_target = if events
            .iter()
            .filter(|e| matches!(e, PlannedEvent::MouseMove { .. }))
            .count()
            >= 2
        {
            events.iter().rev().find_map(|e| match e {
                PlannedEvent::MouseMove { x, y } => Some((x.round() as i32, y.round() as i32)),
                _ => None,
            })
        } else {
            None
        };
        let leaves_button_held = events.iter().any(|e| matches!(e, PlannedEvent::MouseDown { .. }))
            && !events.iter().any(|e| matches!(e, PlannedEvent::MouseUp { .. }));
        let should_lease = has_pointer_action && !leaves_button_held && !self.held.has_button();

        // Smoothly glide Pi-Dive's own glowing AI cursor to the target BEFORE borrowing the real mouse
        // (Sayhand overlay pointer parity: silky-smooth visible trail + click ripple without stealing user's mouse!).
        // `arrive_for_click` coordinates with any in-flight streaming `pre_aim_pointer` so there is ZERO
        // concurrent jitter or double-glide!
        if let Some((tx, ty)) = first_pointer_target {
            if let Some(ptr) = assistant_pointer() {
                ptr.arrive_for_click(tx, ty);
                if has_click_press {
                    ptr.press();
                }
            }
        }

        let (screen, front_layout) = screen_and_layout();
        let lease = pointer_lease();
        // If a previous `move X Y` left the cursor parked and now we run a non-pointer step, return home first.
        if !has_pointer_action && !self.held.has_button() {
            if let Some(home) = lease.end() {
                let back_rec = keys::mouse_move_record(home.0 as f64, home.1 as f64, screen);
                let _ = send_records(&[back_rec]);
            }
        }
        if should_lease {
            // Wait briefly for the user's physical mouse to come to rest before borrowing it (sayhand style).
            let wait_t0 = Instant::now();
            while lease.user_moving(Duration::from_millis(50))
                && wait_t0.elapsed() < Duration::from_millis(1200)
            {
                std::thread::sleep(Duration::from_millis(8));
            }
            let max_loan = if events.len() > 6 {
                Duration::from_millis(2500)
            } else {
                Duration::from_millis(900)
            };
            lease.begin(
                || {
                    let mut p = POINT::default();
                    let _ = unsafe { GetCursorPos(&mut p) };
                    (p.x, p.y)
                },
                max_loan,
            );
        }

        let layout = self.held_layout.for_batch(front_layout);
        let modifiers = |held: &Held| {
            keys::modifier_guard(
                &|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0,
                &keys::held_vks(held),
            )
        };
        let front = || unsafe { GetForegroundWindow() }.0 as isize;
        let on_target = |w: isize| target.is_none_or(|t| owned_by(hwnd_from_raw(w), t));
        let mut watch = keys::TypingWatch::new(&user_input_count, &modifiers, &front, &on_target);

        let driven = keys::drive(
            events,
            screen,
            &layout_lookup(layout),
            &mut self.held,
            &mut |recs| send_records_verified(recs, screen),
            &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
            &mut |ms, held| {
                std::thread::sleep(Duration::from_millis(ms));
                watch.check(held)
            },
        );
        if let Some((ex, ey)) = drag_end_target {
            if let Some(ptr) = assistant_pointer() {
                ptr.glide_to(ex, ey, None);
            }
        }
        self.held_layout.after_batch(&self.held, layout);

        if should_lease {
            if is_hover_only && driven.is_ok() {
                // Keep hover cursor parked at target until the user moves their mouse or the next step runs!
                lease.park();
            } else {
                // Give controls & context menus time to read cursor position before returning home.
                let stay_ms = if is_right_click { 45 } else { 22 };
                std::thread::sleep(Duration::from_millis(stay_ms));
                if let Some(home) = lease.home() {
                    let back_rec = keys::mouse_move_record(home.0 as f64, home.1 as f64, screen);
                    let _ = send_records(&[back_rec]);
                    if let Some(final_home) = lease.end().filter(|q| *q != home) {
                        let back_rec2 =
                            keys::mouse_move_record(final_home.0 as f64, final_home.1 as f64, screen);
                        let _ = send_records(&[back_rec2]);
                    }
                } else {
                    let _ = lease.end();
                }
            }
        }
        driven?;
        Ok("hid-events")
    }

    fn release(&mut self, back_to_press: bool) -> Vec<String> {
        if self.held.is_empty() {
            return Vec::new();
        }
        let names = self.held.names();
        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.for_release(front_layout);
        let records = if back_to_press {
            keys::let_go_records(&self.held, screen, &layout_lookup(layout))
        } else {
            keys::release_records(&self.held, screen, &layout_lookup(layout))
        };
        self.held.clear();
        if !records.is_empty() {
            let _ = send_records(&records);
        }
        names
    }
}

// ============================================================================
// Low-level Hook Monitor (Freefall `win/monitor.rs` parity)
// ============================================================================

fn emit_hook_event(ev: UserEvent) {
    if hooks::counts_as_user_input(&ev) {
        HOOK_USER_INPUT.fetch_add(1, Ordering::SeqCst);
    }
    if let Some(cell) = HOOK_SINK.get() {
        if let Ok(guard) = cell.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(ev);
            }
        }
    }
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let tag = kb.dwExtraInfo as i64;
        let msg = wparam.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        let vk = kb.vkCode;
        let t = hook_now();

        if tag != EVENT_TAG {
            if vk == 0xA2 || vk == 0xA3 || vk == 0x11 {
                HOOK_CTRL_DOWN.store(is_down, Ordering::SeqCst);
                if is_up && HOOK_TALK_ACTIVE.swap(false, Ordering::SeqCst) {
                    emit_hook_event(UserEvent {
                        kind: UserEventKind::TalkHotkey { pressed: false },
                        tag,
                        t,
                    });
                }
            } else if vk == 0x20 {
                if is_down && HOOK_CTRL_DOWN.load(Ordering::SeqCst) {
                    if !HOOK_TALK_ACTIVE.swap(true, Ordering::SeqCst) {
                        emit_hook_event(UserEvent {
                            kind: UserEventKind::TalkHotkey { pressed: true },
                            tag,
                            t,
                        });
                    }
                } else if is_up && HOOK_TALK_ACTIVE.swap(false, Ordering::SeqCst) {
                    emit_hook_event(UserEvent {
                        kind: UserEventKind::TalkHotkey { pressed: false },
                        tag,
                        t,
                    });
                }
            }
        }

        if is_down {
            emit_hook_event(UserEvent {
                kind: UserEventKind::KeyDown { escape: vk == 0x1B },
                tag,
                t,
            });
        } else if is_up {
            emit_hook_event(UserEvent {
                kind: UserEventKind::KeyUp,
                tag,
                t,
            });
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn ll_mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let tag = ms.dwExtraInfo as i64;
        let msg = wparam.0 as u32;
        let is_real = tag != EVENT_TAG;

        if is_real {
            let lease = pointer_lease();
            let now = Instant::now();
            match msg {
                WM_MOUSEMOVE => {
                    let mut cur = POINT::default();
                    let _ = GetCursorPos(&mut cur);
                    let verdict = lease.on_user_move((ms.pt.x - cur.x, ms.pt.y - cur.y), now);
                    if let Some((wx, wy)) = verdict.warp_to {
                        let _ = SetCursorPos(wx, wy);
                    }
                    if verdict.swallow {
                        return LRESULT(1);
                    }
                }
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                    // Sayhand Stop Pill hit-test: clicking the floating top-screen red Stop button
                    // swallows the click (so underlying windows aren't disturbed) and triggers KillAll in < 10 ms!
                    if msg == WM_LBUTTONDOWN && stop_pill_hit_test(ms.pt.x, ms.pt.y) {
                        emit_hook_event(UserEvent {
                            kind: UserEventKind::StopPillClicked,
                            tag,
                            t: hook_now(),
                        });
                        return LRESULT(1);
                    }
                    let verdict = lease.on_user_press(now);
                    if let Some((wx, wy)) = verdict.warp_to {
                        let _ = SetCursorPos(wx, wy);
                    }
                    let kind = if matches!(msg, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
                        UserEventKind::Scroll
                    } else {
                        UserEventKind::MouseDown
                    };
                    emit_hook_event(UserEvent {
                        kind,
                        tag,
                        t: hook_now(),
                    });
                    if verdict.swallow {
                        return LRESULT(1);
                    }
                    return CallNextHookEx(None, code, wparam, lparam);
                }
                _ => {}
            }
        }

        let kind = match msg {
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
                Some(UserEventKind::MouseDown)
            }
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => {
                Some(UserEventKind::MouseUp)
            }
            WM_MOUSEMOVE => Some(UserEventKind::MouseMove),
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => Some(UserEventKind::Scroll),
            _ => None,
        };
        if let Some(k) = kind {
            emit_hook_event(UserEvent {
                kind: k,
                tag,
                t: hook_now(),
            });
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

struct HookMonitor {
    rx: mpsc::Receiver<UserEvent>,
    thread_id: u32,
}

impl HookMonitor {
    fn start() -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let cell = HOOK_SINK.get_or_init(|| Mutex::new(None));
        *cell.lock().map_err(|_| "hook sink poisoned")? = Some(tx);
        HOOK_LOST.store(false, Ordering::SeqCst);
        hook_now();

        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        std::thread::Builder::new()
            .name("pi-dive-win-hooks".into())
            .spawn(move || unsafe {
                let hmod = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
                let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0);
                let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), hmod, 0);
                let (kb, ms) = match (kb, ms) {
                    (Ok(kb), Ok(ms)) => (kb, ms),
                    (kb, ms) => {
                        if let Ok(h) = kb {
                            let _ = UnhookWindowsHookEx(h);
                        }
                        if let Ok(h) = ms {
                            let _ = UnhookWindowsHookEx(h);
                        }
                        let _ = ready_tx.send(Err("无法安装 Windows 全局输入监听钩子".into()));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(GetCurrentThreadId()));
                let mut msg = MSG::default();
                loop {
                    match hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) {
                        Pumped::Message => {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        Pumped::Quit => break,
                        Pumped::Failed => {
                            HOOK_LOST.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
                let _ = UnhookWindowsHookEx(kb);
                let _ = UnhookWindowsHookEx(ms);
            })
            .map_err(|e| format!("spawn hook thread: {e}"))?;

        let thread_id = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "hook thread timeout".to_string())??;
        Ok(Self { rx, thread_id })
    }

    fn drain(&self) -> Vec<UserEvent> {
        let mut events: Vec<UserEvent> = self.rx.try_iter().collect();
        if HOOK_LOST.swap(false, Ordering::SeqCst) {
            events.extend(hooks::hooks_lost(hook_now()));
        }
        events
    }
}

impl Drop for HookMonitor {
    fn drop(&mut self) {
        if let Some(cell) = HOOK_SINK.get() {
            if let Ok(mut g) = cell.lock() {
                *g = None;
            }
        }
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

// ============================================================================
// Smooth-Gliding AI Assistant Pointer (Sayhand `overlay.rs` + `executor::path` parity)
// Dedicated click-through, capture-excluded glowing pointer that glides along a
// gentle quintic curve and ripples on every click — without hijacking user's mouse.
// ============================================================================

const PTR_RIPPLE: Duration = Duration::from_millis(280);
const PTR_LEAVING: Duration = Duration::from_millis(360);
const PTR_REST: Duration = Duration::from_millis(3500);
const PTR_ARROW: [(f32, f32); 4] = [(0.0, 0.0), (0.94, 0.40), (0.53, 0.53), (0.40, 0.94)];
// Sleek Jarvis electric-cyan fill (B, G, R) with crisp white rim & glowing ripple ring
const PTR_FILL_BGR: [f32; 3] = [245.0, 198.0, 38.0];
const PTR_RING_BGR: [f32; 3] = [255.0, 224.0, 64.0];
const PTR_AROUND: f32 = 0.85;

fn ptr_distance(p: (f32, f32), poly: &[(f32, f32)]) -> f32 {
    let (mut d, mut inside) = (f32::MAX, false);
    for i in 0..poly.len() {
        let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
        let (e, v) = ((b.0 - a.0, b.1 - a.1), (p.0 - a.0, p.1 - a.1));
        let denom = (e.0 * e.0 + e.1 * e.1).max(1e-6);
        let t = ((v.0 * e.0 + v.1 * e.1) / denom).clamp(0.0, 1.0);
        d = d.min((v.0 - e.0 * t).hypot(v.1 - e.1 * t));
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
    }
    if inside { -d } else { d }
}

fn ptr_sides(size: f32) -> (usize, f32) {
    let tip = (size * PTR_AROUND).ceil() + 3.0;
    ((tip * 2.0 + size).ceil() as usize, tip)
}

fn ptr_draw_bitmap(size: f32, ripple: Option<f32>) -> Vec<u8> {
    let (side, tip) = ptr_sides(size);
    let grow = size * if ripple.is_some_and(|r| r < 0.45) { 0.88 } else { 1.0 };
    let arrow = PTR_ARROW.map(|(x, y)| (x * grow, y * grow));
    let line = (size / 14.0).max(1.25);
    let mut out = vec![0u8; side * side * 4];
    for i in 0..(side * side) {
        let p = ((i % side) as f32 + 0.5 - tip, (i / side) as f32 + 0.5 - tip);
        let cover = |d: f32| (0.5 - d).clamp(0.0, 1.0);
        let d = ptr_distance(p, &arrow);
        let fill = cover(d);
        let edge = cover(d - line);
        let ring = ripple.map_or(0.0, |r| {
            let rad = size * (0.16 + 0.62 * r);
            cover((p.0.hypot(p.1) - rad).abs() - line * 0.85) * (1.0 - r) * 0.92
        });
        let off = i * 4;
        for c in 0..3 {
            let arrow_c = 255.0 * (edge - edge * fill) + PTR_FILL_BGR[c] * fill;
            let val = arrow_c + PTR_RING_BGR[c] * ring * (1.0 - edge);
            out[off + c] = val.round().clamp(0.0, 255.0) as u8;
        }
        let alpha = (edge + ring * (1.0 - edge)).clamp(0.0, 1.0);
        out[off + 3] = (255.0 * alpha).round().clamp(0.0, 255.0) as u8;
    }
    out
}

fn ptr_monitor_rect(at: (i32, i32)) -> [i32; 4] {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let _ = unsafe {
        GetMonitorInfoW(
            MonitorFromPoint(POINT { x: at.0, y: at.1 }, MONITOR_DEFAULTTONEAREST),
            &mut info,
        )
    };
    [
        info.rcMonitor.left,
        info.rcMonitor.top,
        info.rcMonitor.right,
        info.rcMonitor.bottom,
    ]
}

fn ptr_monitor_scale(at: (i32, i32)) -> f32 {
    let (mut x, mut y) = (96u32, 96u32);
    let _ = unsafe {
        GetDpiForMonitor(
            MonitorFromPoint(POINT { x: at.0, y: at.1 }, MONITOR_DEFAULTTONEAREST),
            MDT_EFFECTIVE_DPI,
            &mut x,
            &mut y,
        )
    };
    (x as f32 / 96.0).clamp(1.0, 3.0)
}

fn ptr_nearest_edge(at: (i32, i32), on: [i32; 4]) -> ((i32, i32), i32) {
    let all = [
        ((-1, 0), at.0 - on[0]),
        ((0, -1), at.1 - on[1]),
        ((1, 0), on[2] - at.0),
        ((0, 1), on[3] - at.1),
    ];
    let (e, d) = all.into_iter().min_by_key(|e| e.1).unwrap_or(((-1, 0), 0));
    (e, d.max(0))
}

fn ptr_way_in(to: (i32, i32), on: [i32; 4]) -> (i32, i32) {
    const FAR: i32 = 240;
    let (edge, d) = ptr_nearest_edge(to, on);
    let d = d.min(FAR).max(90);
    (to.0 + edge.0 * d, to.1 + edge.1 * d)
}

/// Slightly curved quintic smoothstep trajectory from `from` to `to` (Sayhand `executor::path` parity).
fn assistant_glide_path(from: (i32, i32), to: (i32, i32)) -> (Vec<(i32, i32)>, Duration) {
    let (dx, dy) = ((to.0 - from.0) as f64, (to.1 - from.1) as f64);
    let dist = dx.hypot(dy);
    if dist < 4.0 {
        return (vec![to], Duration::ZERO);
    }
    // Snappy yet clearly visible human glide: 75ms base + 120ms per 1000px, capped at 220ms
    let ms = (75.0 + 120.0 * dist / 1000.0).min(220.0);
    let n = (ms / 8.0).ceil().clamp(6.0, 28.0) as usize;
    let bend = (dist * 0.065).min(26.0) * if (from.0 ^ to.1) & 1 == 0 { 1.0 } else { -1.0 };
    let pts = (1..=n)
        .map(|i| {
            let t = i as f64 / n as f64;
            let s = t * t * t * (10.0 - 15.0 * t + 6.0 * t * t);
            let off = bend * (std::f64::consts::PI * s).sin();
            if i == n {
                to
            } else {
                let x = from.0 as f64 + dx * s - dy / dist * off;
                let y = from.1 as f64 + dy * s + dx / dist * off;
                (x.round() as i32, y.round() as i32)
            }
        })
        .collect();
    (pts, Duration::from_secs_f64(ms / 1000.0))
}

unsafe extern "system" fn assistant_ptr_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

struct AssistantPtrWindow {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    bits: *mut u8,
    base: u32,
    scale: f32,
    size: f32,
    side: usize,
    tip: f32,
    at: (i32, i32),
}

impl AssistantPtrWindow {
    fn new(base: u32, scale: f32) -> Result<Self, String> {
        unsafe {
            let module = GetModuleHandleW(None).map_err(|e| format!("ptr module: {e}"))?;
            let class = w!("PiDiveAssistantPointer");
            let _ = RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(assistant_ptr_wnd_proc),
                hInstance: module.into(),
                lpszClassName: class,
                ..Default::default()
            });
            let ex = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW;
            let hwnd = CreateWindowExW(
                ex,
                class,
                w!("Pi-Dive Assistant Pointer"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(module.into()),
                None,
            )
            .map_err(|e| format!("ptr create: {e}"))?;
            // Exclude from screen capture so AI screenshots & FrameGate never see the cursor overlay!
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let size = base as f32 * scale;
            let (side, tip) = ptr_sides(size);
            let head = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: side as i32,
                biHeight: -(side as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let dc = CreateCompatibleDC(None);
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
            .map_err(|e| format!("ptr dib: {e}"))?;
            SelectObject(dc, bitmap.into());
            Ok(Self {
                hwnd,
                dc,
                bitmap,
                bits: bits.cast(),
                base,
                scale,
                size,
                side,
                tip,
                at: (0, 0),
            })
        }
    }

    fn corner(&self) -> POINT {
        POINT {
            x: self.at.0 - self.tip as i32,
            y: self.at.1 - self.tip as i32,
        }
    }

    fn paint(&self, ripple: Option<f32>, alpha: f32) {
        let px = ptr_draw_bitmap(self.size, ripple);
        let sz = SIZE {
            cx: self.side as i32,
            cy: self.side as i32,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (255.0 * alpha.clamp(0.0, 1.0)) as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            std::ptr::copy_nonoverlapping(px.as_ptr(), self.bits, px.len());
            let corner = self.corner();
            let origin = POINT::default();
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&corner),
                Some(&sz),
                Some(self.dc),
                Some(&origin),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    fn place(&self, show: bool) {
        let p = self.corner();
        let flags = SWP_NOSIZE | SWP_NOACTIVATE | if show { SWP_SHOWWINDOW } else { SWP_NOZORDER };
        let _ = unsafe { SetWindowPos(self.hwnd, Some(HWND_TOPMOST), p.x, p.y, 0, 0, flags) };
    }

    fn hide(&self) {
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
    }
}

impl Drop for AssistantPtrWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

enum AssistantPtrCmd {
    At(i32, i32),
    Press,
    Leave,
}

struct AssistantPtrLeaving(Instant, (i32, i32), (i32, i32));

impl AssistantPtrLeaving {
    fn new(at: (i32, i32), size: f32) -> Self {
        let (e, d) = ptr_nearest_edge(at, ptr_monitor_rect(at));
        let d = (d + size.ceil() as i32 + 4).min(260);
        Self(Instant::now(), at, (at.0 + e.0 * d, at.1 + e.1 * d))
    }

    fn now(&self) -> (f32, (i32, i32)) {
        let t = (self.0.elapsed().as_secs_f32() / PTR_LEAVING.as_secs_f32()).min(1.0);
        let s = t * t;
        let (a, b) = (self.1, self.2);
        (
            t,
            (
                a.0 + ((b.0 - a.0) as f32 * s) as i32,
                a.1 + ((b.1 - a.1) as f32 * s) as i32,
            ),
        )
    }
}

fn serve_assistant_pointer(mut w: AssistantPtrWindow, rx: mpsc::Receiver<AssistantPtrCmd>) {
    let mut shown = false;
    let mut busy = Instant::now();
    let mut ripple: Option<Instant> = None;
    let mut leaving: Option<AssistantPtrLeaving> = None;

    loop {
        let wait_ms = if ripple.is_some() || leaving.is_some() {
            10
        } else if shown {
            80
        } else {
            350
        };
        let mut next = match rx.recv_timeout(Duration::from_millis(wait_ms)) {
            Ok(c) => Some(c),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let mut moved = false;
        let mut leave = false;
        while let Some(c) = next {
            match c {
                AssistantPtrCmd::At(x, y) => {
                    busy = Instant::now();
                    if leaving.take().is_some() {
                        shown = false;
                    }
                    w.at = (x, y);
                    moved = true;
                    leave = false;
                }
                AssistantPtrCmd::Press => {
                    busy = Instant::now();
                    ripple = Some(busy);
                }
                AssistantPtrCmd::Leave => leave = true,
            }
            next = rx.try_recv().ok();
        }
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if moved {
            let scale = ptr_monitor_scale(w.at);
            if (scale - w.scale).abs() > 0.05 {
                if let Ok(new_w) = AssistantPtrWindow::new(w.base, scale) {
                    w = AssistantPtrWindow { at: w.at, ..new_w };
                    shown = false;
                }
            }
            if !shown {
                w.paint(None, 1.0);
            }
            w.place(!shown);
            shown = true;
        }
        let r = ripple.map(|t| t.elapsed().as_secs_f32() / PTR_RIPPLE.as_secs_f32());
        if let Some(rv) = r {
            if rv >= 1.0 {
                ripple = None;
            }
        }
        if shown && leaving.is_none() && (leave || busy.elapsed() > PTR_REST) {
            leaving = Some(AssistantPtrLeaving::new(w.at, w.size));
        }
        if let Some(ref l) = leaving {
            let (t, at) = l.now();
            w.at = at;
            w.paint(r.filter(|rv| *rv < 1.0), (1.0 - t) * 2.2);
            if t >= 1.0 {
                w.hide();
                shown = false;
                leaving = None;
            }
        } else if let Some(rv) = r {
            w.paint((rv < 1.0).then_some(rv), 1.0);
        }
    }
}

#[derive(Default)]
struct ActiveGlide {
    target: Option<(i32, i32)>,
    seq: u64,
    active: bool,
}

struct AssistantPointer {
    tx: mpsc::Sender<AssistantPtrCmd>,
    last: Mutex<Option<(i32, i32, Instant)>>,
    glide_seq: AtomicU64,
    glide_state: Mutex<ActiveGlide>,
    glide_cv: Condvar,
}

impl AssistantPointer {
    fn start() -> Option<Self> {
        let (tx, rx) = mpsc::channel::<AssistantPtrCmd>();
        let (up_tx, up_rx) = mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("pi-dive-ai-pointer".into())
            .spawn(move || match AssistantPtrWindow::new(24, ptr_monitor_scale((0, 0))) {
                Ok(w) => {
                    let _ = up_tx.send(Ok(()));
                    serve_assistant_pointer(w, rx);
                }
                Err(e) => {
                    let _ = up_tx.send(Err(e));
                }
            })
            .ok()?;
        up_rx.recv_timeout(Duration::from_secs(3)).ok()?.ok()?;
        Some(Self {
            tx,
            last: Mutex::new(None),
            glide_seq: AtomicU64::new(1),
            glide_state: Mutex::new(ActiveGlide::default()),
            glide_cv: Condvar::new(),
        })
    }

    /// Coordinate with any in-flight `pre_aim_pointer` glide so the cursor follows ONE smooth,
    /// uninterrupted curve without two threads ever racing on the pointer window!
    fn arrive_for_click(&self, tx: i32, ty: i32) {
        if self.is_already_at(tx, ty) {
            return;
        }
        // If a pre-aim thread is ALREADY gliding to this exact target (within 8px), wait briefly
        // for it to finish smoothly instead of launching a conflicting second glide.
        let mut waited_same = false;
        if let Ok(mut st) = self.glide_state.lock() {
            if st.active
                && st
                    .target
                    .is_some_and(|(ax, ay)| (ax - tx).abs() <= 8 && (ay - ty).abs() <= 8)
            {
                waited_same = true;
                let deadline = Instant::now() + Duration::from_millis(450);
                while st.active && Instant::now() < deadline {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let (guard, _) = self
                        .glide_cv
                        .wait_timeout(st, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    st = guard;
                }
            }
        }
        if waited_same && self.is_already_at(tx, ty) {
            return;
        }
        // Otherwise supersede any older pre-aim immediately and glide cleanly from current position.
        self.glide_to(tx, ty, None);
    }

    fn glide_to(
        &self,
        tx: i32,
        ty: i32,
        cancel_gen: Option<(&AtomicU64, u64)>,
    ) {
        let my_seq = self.glide_seq.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut st) = self.glide_state.lock() {
            st.target = Some((tx, ty));
            st.seq = my_seq;
            st.active = true;
        }
        let from = {
            let guard = self.last.lock().ok();
            match guard.and_then(|g| *g) {
                Some((lx, ly, ts)) if ts.elapsed() < PTR_REST => (lx, ly),
                _ => ptr_way_in((tx, ty), ptr_monitor_rect((tx, ty))),
            }
        };
        let (pts, dur) = assistant_glide_path(from, (tx, ty));
        let n = pts.len().max(1);
        let t0 = Instant::now();
        let mut aborted = false;
        for (idx, (px, py)) in pts.into_iter().enumerate() {
            if self.glide_seq.load(Ordering::SeqCst) != my_seq {
                aborted = true;
                break;
            }
            if let Some((gen_atom, expected)) = cancel_gen {
                if gen_atom.load(Ordering::Relaxed) != expected {
                    aborted = true;
                    break;
                }
            }
            let _ = self.tx.send(AssistantPtrCmd::At(px, py));
            if let Ok(mut g) = self.last.lock() {
                *g = Some((px, py, Instant::now()));
            }
            if !dur.is_zero() && idx + 1 < n {
                let target_t = dur.mul_f64((idx + 1) as f64 / n as f64);
                if let Some(rem) = target_t.checked_sub(t0.elapsed()) {
                    if !rem.is_zero() {
                        std::thread::sleep(rem);
                    }
                }
            }
        }
        if !aborted {
            if let Ok(mut g) = self.last.lock() {
                *g = Some((tx, ty, Instant::now()));
            }
        }
        if let Ok(mut st) = self.glide_state.lock() {
            if st.seq == my_seq {
                st.active = false;
            }
            self.glide_cv.notify_all();
        }
    }

    fn is_already_at(&self, tx: i32, ty: i32) -> bool {
        self.last
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|(lx, ly, ts)| {
                ts.elapsed() < Duration::from_millis(2500)
                    && (lx - tx).abs() <= 8
                    && (ly - ty).abs() <= 8
            })
    }

    fn press(&self) {
        let _ = self.tx.send(AssistantPtrCmd::Press);
    }

    fn leave(&self) {
        let _ = self.tx.send(AssistantPtrCmd::Leave);
    }
}

static ASSISTANT_POINTER: OnceLock<Option<AssistantPointer>> = OnceLock::new();

fn assistant_pointer() -> Option<&'static AssistantPointer> {
    ASSISTANT_POINTER
        .get_or_init(AssistantPointer::start)
        .as_ref()
}

// ============================================================================
// Sayhand Floating Top-Screen Status & Clickable Stop Pill (WDA_EXCLUDEFROMCAPTURE)
// ============================================================================

static STOP_PILL_RECT: OnceLock<Mutex<Option<[i32; 4]>>> = OnceLock::new();

fn set_stop_pill_rect(rect: Option<[i32; 4]>) {
    if let Ok(mut g) = STOP_PILL_RECT.get_or_init(|| Mutex::new(None)).lock() {
        *g = rect;
    }
}

fn stop_pill_hit_test(x: i32, y: i32) -> bool {
    STOP_PILL_RECT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| *g)
        .is_some_and(|[x0, y0, x1, y1]| (x0..x1).contains(&x) && (y0..y1).contains(&y))
}

enum StatusPillCmd {
    Show { text: String, stoppable: bool },
    Hide,
}

unsafe extern "system" fn status_pill_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn draw_rounded_box_bgra(
    buf: &mut [u8],
    stride_w: usize,
    stride_h: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    bgra: [u8; 4],
    border_bgra: Option<[u8; 4]>,
) {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = ((x1 - x0) * 0.5 - radius).max(0.0);
    let hy = ((y1 - y0) * 0.5 - radius).max(0.0);
    let ix0 = (x0.floor() as i32).max(0) as usize;
    let iy0 = (y0.floor() as i32).max(0) as usize;
    let ix1 = (x1.ceil() as i32).min(stride_w as i32) as usize;
    let iy1 = (y1.ceil() as i32).min(stride_h as i32) as usize;
    for y in iy0..iy1 {
        for x in ix0..ix1 {
            let px = (x as f32 + 0.5 - cx).abs() - hx;
            let py = (y as f32 + 0.5 - cy).abs() - hy;
            let d = px.max(0.0).hypot(py.max(0.0)) + px.max(py).min(0.0) - radius;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.001 {
                continue;
            }
            let src = if let Some(border) = border_bgra {
                if d > -1.4 {
                    border
                } else {
                    bgra
                }
            } else {
                bgra
            };
            let sa = (src[3] as f32 / 255.0) * cov;
            let inv = 1.0 - sa;
            let off = (y * stride_w + x) * 4;
            for c in 0..3 {
                let pm = src[c] as f32 * sa;
                buf[off + c] = (pm + buf[off + c] as f32 * inv).min(255.0) as u8;
            }
            buf[off + 3] = (255.0 * sa + buf[off + 3] as f32 * inv).min(255.0) as u8;
        }
    }
}

fn draw_circle_bgra(
    buf: &mut [u8],
    stride_w: usize,
    stride_h: usize,
    cx: f32,
    cy: f32,
    r: f32,
    bgra: [u8; 4],
) {
    let ix0 = ((cx - r - 1.5).floor() as i32).max(0) as usize;
    let iy0 = ((cy - r - 1.5).floor() as i32).max(0) as usize;
    let ix1 = ((cx + r + 1.5).ceil() as i32).min(stride_w as i32) as usize;
    let iy1 = ((cy + r + 1.5).ceil() as i32).min(stride_h as i32) as usize;
    for y in iy0..iy1 {
        for x in ix0..ix1 {
            let d = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy) - r;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.001 {
                continue;
            }
            let sa = (bgra[3] as f32 / 255.0) * cov;
            let inv = 1.0 - sa;
            let off = (y * stride_w + x) * 4;
            for c in 0..3 {
                buf[off + c] = (bgra[c] as f32 * sa + buf[off + c] as f32 * inv).min(255.0) as u8;
            }
            buf[off + 3] = (255.0 * sa + buf[off + 3] as f32 * inv).min(255.0) as u8;
        }
    }
}

struct StatusPill {
    tx: mpsc::Sender<StatusPillCmd>,
}

impl StatusPill {
    fn start() -> Option<Self> {
        let (tx, rx) = mpsc::channel::<StatusPillCmd>();
        let (up_tx, up_rx) = mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("pi-dive-status-pill".into())
            .spawn(move || unsafe {
                let Ok(module) = GetModuleHandleW(None) else {
                    let _ = up_tx.send(Err("module".into()));
                    return;
                };
                let class = w!("PiDiveStatusPill");
                let _ = RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(status_pill_wnd_proc),
                    hInstance: module.into(),
                    lpszClassName: class,
                    ..Default::default()
                });
                let ex = WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW;
                let Ok(hwnd) = CreateWindowExW(
                    ex,
                    class,
                    w!("Pi-Dive Status"),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(module.into()),
                    None,
                ) else {
                    let _ = up_tx.send(Err("create".into()));
                    return;
                };
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                let _ = up_tx.send(Ok(()));

                let mut shown = false;
                loop {
                    let cmd = match rx.recv_timeout(Duration::from_millis(if shown { 80 } else { 300 })) {
                        Ok(c) => Some(c),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    let mut latest = cmd;
                    while let Ok(c) = rx.try_recv() {
                        latest = Some(c);
                    }
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let Some(cmd) = latest else { continue };
                    match cmd {
                        StatusPillCmd::Hide => {
                            set_stop_pill_rect(None);
                            if shown {
                                let _ = ShowWindow(hwnd, SW_HIDE);
                                shown = false;
                            }
                        }
                        StatusPillCmd::Show { text, stoppable } => {
                            // Place centered at the top edge of the monitor hosting the active desktop window
                            let mon = {
                                let fg = GetForegroundWindow();
                                let target_hwnd = if !fg.0.is_null() && !is_own_or_hud_window(fg, pid_of(fg)) {
                                    Some(fg)
                                } else {
                                    topmost_external_window().map(|(h, _, _)| h)
                                };
                                if let Some(h) = target_hwnd {
                                    let hmon = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
                                    let mut mi = MONITORINFO {
                                        cbSize: size_of::<MONITORINFO>() as u32,
                                        ..Default::default()
                                    };
                                    if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                                        [mi.rcMonitor.left, mi.rcMonitor.top, mi.rcMonitor.right, mi.rcMonitor.bottom]
                                    } else {
                                        ptr_monitor_rect((100, 100))
                                    }
                                } else {
                                    ptr_monitor_rect((100, 100))
                                }
                            };
                            let scale = ptr_monitor_scale((mon[0] + 64, mon[1] + 64));
                            let clean_text: String = text.trim().chars().take(26).collect();
                            let display_text = if clean_text.is_empty() {
                                "Pi-Dive 执行中".to_string()
                            } else {
                                clean_text
                            };
                            let text_px = (display_text.chars().map(|c| if c.is_ascii() { 9.0 } else { 15.0 }).sum::<f32>() * scale)
                                .clamp(76.0 * scale, 340.0 * scale);
                            let pad_x = 16.0 * scale;
                            let dot_w = 18.0 * scale;
                            let stop_w = if stoppable { 62.0 * scale } else { 0.0 };
                            let gap = if stoppable { 10.0 * scale } else { 0.0 };
                            let w = (pad_x + dot_w + text_px + gap + stop_w + pad_x).ceil() as i32;
                            let h = (38.0 * scale).ceil() as i32;
                            let left = mon[0] + ((mon[2] - mon[0]) - w) / 2;
                            let top = mon[1] + (10.0 * scale).round() as i32;

                            let dc = CreateCompatibleDC(None);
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
                            if let Ok(bmp) = CreateDIBSection(
                                Some(dc),
                                &BITMAPINFO {
                                    bmiHeader: head,
                                    ..Default::default()
                                },
                                DIB_RGB_COLORS,
                                &mut bits,
                                None,
                                0,
                            ) {
                                let old_bmp = SelectObject(dc, bmp.into());
                                let px = std::slice::from_raw_parts_mut(
                                    bits as *mut u8,
                                    (w as usize) * (h as usize) * 4,
                                );
                                px.fill(0);
                                // Dark slate pill + cyan border
                                draw_rounded_box_bgra(
                                    px,
                                    w as usize,
                                    h as usize,
                                    1.0,
                                    1.0,
                                    (w - 1) as f32,
                                    (h - 1) as f32,
                                    (h as f32) * 0.5 - 1.0,
                                    [34, 24, 15, 238], // BGRA dark navy
                                    Some([238, 211, 34, 200]), // BGRA cyan edge
                                );
                                // Glowing cyan indicator dot
                                draw_circle_bgra(
                                    px,
                                    w as usize,
                                    h as usize,
                                    pad_x + 5.0 * scale,
                                    h as f32 * 0.5,
                                    4.6 * scale,
                                    [245, 220, 40, 255],
                                );
                                // Red Stop button pill on the right
                                let stop_x0 = w as f32 - pad_x - stop_w;
                                let stop_y0 = 6.0 * scale;
                                let stop_x1 = w as f32 - pad_x + 4.0 * scale;
                                let stop_y1 = h as f32 - 6.0 * scale;
                                if stoppable {
                                    draw_rounded_box_bgra(
                                        px,
                                        w as usize,
                                        h as usize,
                                        stop_x0,
                                        stop_y0,
                                        stop_x1,
                                        stop_y1,
                                        (stop_y1 - stop_y0) * 0.5,
                                        [68, 68, 239, 250], // BGRA bright red
                                        None,
                                    );
                                    set_stop_pill_rect(Some([
                                        left + stop_x0.floor() as i32 - 4,
                                        top + stop_y0.floor() as i32 - 4,
                                        left + stop_x1.ceil() as i32 + 4,
                                        top + stop_y1.ceil() as i32 + 4,
                                    ]));
                                } else {
                                    set_stop_pill_rect(None);
                                }

                                // Rasterize crisp white text onto a separate black scratch DIB using ANTIALIASED_QUALITY
                                // (never letting GDI ClearType corrupt premultiplied BGRA alpha on the main layered surface!),
                                // then alpha-composite cleanly onto our premultiplied pill buffer.
                                let mask_dc = CreateCompatibleDC(None);
                                let mask_head = BITMAPINFOHEADER {
                                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                                    biWidth: w,
                                    biHeight: -h,
                                    biPlanes: 1,
                                    biBitCount: 32,
                                    biCompression: BI_RGB.0,
                                    ..Default::default()
                                };
                                let mut mask_bits = std::ptr::null_mut();
                                if let Ok(mask_bmp) = CreateDIBSection(
                                    Some(mask_dc),
                                    &BITMAPINFO {
                                        bmiHeader: mask_head,
                                        ..Default::default()
                                    },
                                    DIB_RGB_COLORS,
                                    &mut mask_bits,
                                    None,
                                    0,
                                ) {
                                    let old_mb = SelectObject(mask_dc, mask_bmp.into());
                                    let mask_px = std::slice::from_raw_parts_mut(
                                        mask_bits as *mut u8,
                                        (w as usize) * (h as usize) * 4,
                                    );
                                    mask_px.fill(0);
                                    let font_face = to_wide("Microsoft YaHei UI");
                                    let font = CreateFontW(
                                        -(14.0 * scale).round() as i32,
                                        0,
                                        0,
                                        0,
                                        FW_SEMIBOLD.0 as i32,
                                        0,
                                        0,
                                        0,
                                        DEFAULT_CHARSET,
                                        OUT_DEFAULT_PRECIS,
                                        CLIP_DEFAULT_PRECIS,
                                        ANTIALIASED_QUALITY,
                                        (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                                        PCWSTR(font_face.as_ptr()),
                                    );
                                    let old_f = SelectObject(mask_dc, font.into());
                                    SetBkMode(mask_dc, TRANSPARENT);
                                    SetTextColor(mask_dc, COLORREF(0x00FF_FFFF));
                                    let mut wtext: Vec<u16> = OsStr::new(&display_text).encode_wide().collect();
                                    let mut trc = RECT {
                                        left: (pad_x + dot_w).round() as i32,
                                        top: (9.0 * scale).round() as i32,
                                        right: (pad_x + dot_w + text_px + 4.0).round() as i32,
                                        bottom: h - (4.0 * scale).round() as i32,
                                    };
                                    let _ = DrawTextW(mask_dc, &mut wtext, &mut trc, DT_LEFT | DT_NOPREFIX);
                                    if stoppable {
                                        let mut s_txt: Vec<u16> = OsStr::new("停止").encode_wide().collect();
                                        let mut src = RECT {
                                            left: (stop_x0 + 14.0 * scale).round() as i32,
                                            top: (9.0 * scale).round() as i32,
                                            right: stop_x1.round() as i32,
                                            bottom: h - (4.0 * scale).round() as i32,
                                        };
                                        let _ = DrawTextW(mask_dc, &mut s_txt, &mut src, DT_LEFT | DT_NOPREFIX);
                                    }
                                    SelectObject(mask_dc, old_f);
                                    let _ = DeleteObject(font.into());

                                    // Porter-Duff source-over composite crisp white glyphs onto premultiplied BGRA pill
                                    for (dst, m) in px.chunks_exact_mut(4).zip(mask_px.chunks_exact(4)) {
                                        let cov = m[1].max(m[0]).max(m[2]) as f32 / 255.0;
                                        if cov <= 0.004 {
                                            continue;
                                        }
                                        let inv = 1.0 - cov;
                                        dst[0] = (252.0 * cov + dst[0] as f32 * inv).min(255.0) as u8;
                                        dst[1] = (250.0 * cov + dst[1] as f32 * inv).min(255.0) as u8;
                                        dst[2] = (254.0 * cov + dst[2] as f32 * inv).min(255.0) as u8;
                                        dst[3] = (255.0 * cov + dst[3] as f32 * inv).min(255.0) as u8;
                                    }
                                    SelectObject(mask_dc, old_mb);
                                    let _ = DeleteObject(mask_bmp.into());
                                }
                                let _ = DeleteDC(mask_dc);

                                let pt = POINT { x: left, y: top };
                                let sz = SIZE { cx: w, cy: h };
                                let origin = POINT::default();
                                let blend = BLENDFUNCTION {
                                    BlendOp: AC_SRC_OVER as u8,
                                    BlendFlags: 0,
                                    SourceConstantAlpha: 255,
                                    AlphaFormat: AC_SRC_ALPHA as u8,
                                };
                                let _ = UpdateLayeredWindow(
                                    hwnd,
                                    None,
                                    Some(&pt),
                                    Some(&sz),
                                    Some(dc),
                                    Some(&origin),
                                    COLORREF(0),
                                    Some(&blend),
                                    ULW_ALPHA,
                                );
                                let _ = SetWindowPos(
                                    hwnd,
                                    Some(HWND_TOPMOST),
                                    left,
                                    top,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                                );
                                shown = true;
                                SelectObject(dc, old_bmp);
                                let _ = DeleteObject(bmp.into());
                            }
                            let _ = DeleteDC(dc);
                        }
                    }
                }
                set_stop_pill_rect(None);
                let _ = DestroyWindow(hwnd);
            })
            .ok()?;
        up_rx.recv_timeout(Duration::from_secs(2)).ok()?.ok()?;
        Some(Self { tx })
    }

    fn set(&self, text: Option<&str>, stoppable: bool) {
        let cmd = match text {
            Some(t) => StatusPillCmd::Show {
                text: t.to_string(),
                stoppable,
            },
            None => StatusPillCmd::Hide,
        };
        let _ = self.tx.send(cmd);
    }
}

static STATUS_PILL: OnceLock<Option<StatusPill>> = OnceLock::new();

fn status_pill() -> Option<&'static StatusPill> {
    STATUS_PILL.get_or_init(StatusPill::start).as_ref()
}

// ============================================================================
// Transparent Click-Through Guide Drawing Overlay
// ============================================================================

fn hex_to_colorref(hex: &str) -> COLORREF {
    let h = hex.trim_start_matches('#');
    if h.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&h[0..2], 16),
            u8::from_str_radix(&h[2..4], 16),
            u8::from_str_radix(&h[4..6], 16),
        ) {
            return COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16));
        }
    }
    COLORREF(0x002B_6BFF)
}

unsafe fn draw_overlay_text_box(
    hdc: HDC,
    x: i32,
    y: i32,
    text: &str,
    color: COLORREF,
    max_width: i32,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let font_face = to_wide("Microsoft YaHei UI");
    let font = CreateFontW(
        -15,
        0,
        0,
        0,
        FW_SEMIBOLD.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        PROOF_QUALITY,
        (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
        PCWSTR(font_face.as_ptr()),
    );
    let old_font = SelectObject(hdc, font.into());

    let mut wide: Vec<u16> = OsStr::new(trimmed).encode_wide().collect();
    let pad_x = 14;
    let pad_y = 10;
    let inner_max = (max_width - pad_x * 2).max(120);
    let mut calc = RECT {
        left: 0,
        top: 0,
        right: inner_max,
        bottom: 0,
    };
    let _ = DrawTextW(
        hdc,
        &mut wide,
        &mut calc,
        DT_CALCRECT | DT_WORDBREAK | DT_LEFT | DT_NOPREFIX,
    );

    let box_w = (calc.right - calc.left + pad_x * 2).clamp(80, max_width);
    let box_h = (calc.bottom - calc.top + pad_y * 2).clamp(32, 360);

    let bg_brush = CreateSolidBrush(COLORREF(0x001E_120B));
    let pen = CreatePen(PS_SOLID, 2, color);
    let old_b = SelectObject(hdc, bg_brush.into());
    let old_p = SelectObject(hdc, pen.into());
    let _ = RoundRect(hdc, x, y, x + box_w, y + box_h, 12, 12);

    let mut draw_rc = RECT {
        left: x + pad_x,
        top: y + pad_y,
        right: x + box_w - pad_x,
        bottom: y + box_h - pad_y,
    };
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, COLORREF(0x00F8_FAF8));
    let _ = DrawTextW(
        hdc,
        &mut wide,
        &mut draw_rc,
        DT_WORDBREAK | DT_LEFT | DT_NOPREFIX,
    );

    SelectObject(hdc, old_b);
    SelectObject(hdc, old_p);
    SelectObject(hdc, old_font);
    let _ = DeleteObject(bg_brush.into());
    let _ = DeleteObject(pen.into());
    let _ = DeleteObject(font.into());
}

unsafe fn draw_overlay_text(hdc: HDC, x: i32, y: i32, text: &str, color: COLORREF) {
    draw_overlay_text_box(hdc, x, y, text, color, 420);
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_PAINT {
        let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
        let hdc = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rc);
        let full = RECT {
            left: 0,
            top: 0,
            right: rc.right - rc.left,
            bottom: rc.bottom - rc.top,
        };
        let key_brush = CreateSolidBrush(COLORREF(TRANSPARENT_KEY_RGB));
        FillRect(hdc, &full, key_brush);
        let _ = DeleteObject(key_brush.into());

        let snap = OVERLAY_STATE
            .get()
            .and_then(|m| m.lock().ok().map(|g| g.clone()))
            .unwrap_or_default();
        let hollow = HBRUSH(GetStockObject(HOLLOW_BRUSH).0);

        // Map screenshot coordinates (e.g. 1920x1200) -> physical virtual desktop overlay coords (e.g. 2560x1600).
        let vx = rc.left as f64;
        let vy = rc.top as f64;
        let (ox, oy, sx, sy) = match (snap.frame_region, snap.frame_size) {
            (Some(reg), Some([fw, fh])) if fw > 0 && fh > 0 => (
                reg[0] - vx,
                reg[1] - vy,
                reg[2] / fw as f64,
                reg[3] / fh as f64,
            ),
            _ => (0.0, 0.0, 1.0, 1.0),
        };
        let mx = |px: i64| (ox + px as f64 * sx).round() as i32;
        let my = |py: i64| (oy + py as f64 * sy).round() as i32;
        let mw = |pw: i64| (pw as f64 * sx).round().max(1.0) as i32;
        let mh = |ph: i64| (ph as f64 * sy).round().max(1.0) as i32;
        let mr = |pr: i64| (pr as f64 * ((sx + sy) * 0.5)).round().max(4.0) as i32;

        for shape in &snap.shapes {
            match shape {
                DrawShape::Box { x, y, w, h, label, style } => {
                    let (dx, dy, dw, dh) = (mx(*x), my(*y), mw(*w), mh(*h));
                    let c = hex_to_colorref(&style.color);
                    let pen = CreatePen(PS_SOLID, style.width.round() as i32, c);
                    let old_p = SelectObject(hdc, pen.into());
                    let old_b = SelectObject(hdc, hollow.into());
                    let _ = Rectangle(hdc, dx, dy, dx + dw, dy + dh);
                    SelectObject(hdc, old_p);
                    SelectObject(hdc, old_b);
                    let _ = DeleteObject(pen.into());
                    if let Some(l) = label {
                        draw_overlay_text(hdc, dx, (dy - 36).max(4), l, c);
                    }
                }
                DrawShape::Circle { x, y, r, label, style } => {
                    let (dx, dy, dr) = (mx(*x), my(*y), mr(*r));
                    let c = hex_to_colorref(&style.color);
                    let pen = CreatePen(PS_SOLID, style.width.round() as i32, c);
                    let old_p = SelectObject(hdc, pen.into());
                    let old_b = SelectObject(hdc, hollow.into());
                    let _ = Ellipse(hdc, dx - dr, dy - dr, dx + dr, dy + dr);
                    SelectObject(hdc, old_p);
                    SelectObject(hdc, old_b);
                    let _ = DeleteObject(pen.into());
                    if let Some(l) = label {
                        draw_overlay_text(hdc, dx - dr, (dy - dr - 36).max(4), l, c);
                    }
                }
                DrawShape::Ellipse { x, y, w, h, label, style } => {
                    let (dx, dy, dw, dh) = (mx(*x), my(*y), mw(*w), mh(*h));
                    let c = hex_to_colorref(&style.color);
                    let pen = CreatePen(PS_SOLID, style.width.round() as i32, c);
                    let old_p = SelectObject(hdc, pen.into());
                    let old_b = SelectObject(hdc, hollow.into());
                    let _ = Ellipse(hdc, dx, dy, dx + dw, dy + dh);
                    SelectObject(hdc, old_p);
                    SelectObject(hdc, old_b);
                    let _ = DeleteObject(pen.into());
                    if let Some(l) = label {
                        draw_overlay_text(hdc, dx, (dy - 36).max(4), l, c);
                    }
                }
                DrawShape::Arrow { x1, y1, x2, y2, label, style } => {
                    let (ax1, ay1, ax2, ay2) = (mx(*x1), my(*y1), mx(*x2), my(*y2));
                    let c = hex_to_colorref(&style.color);
                    let pen = CreatePen(PS_SOLID, style.width.round().max(3.0) as i32, c);
                    let old_p = SelectObject(hdc, pen.into());
                    let _ = MoveToEx(hdc, ax1, ay1, None);
                    let _ = LineTo(hdc, ax2, ay2);
                    let dx = (ax2 - ax1) as f64;
                    let dy = (ay2 - ay1) as f64;
                    let ang = dy.atan2(dx);
                    let head = 18.0;
                    for delta in [2.6f64, -2.6f64] {
                        let hx = ax2 as f64 + head * (ang + delta).cos();
                        let hy = ay2 as f64 + head * (ang + delta).sin();
                        let _ = MoveToEx(hdc, ax2, ay2, None);
                        let _ = LineTo(hdc, hx.round() as i32, hy.round() as i32);
                    }
                    SelectObject(hdc, old_p);
                    let _ = DeleteObject(pen.into());
                    if let Some(l) = label {
                        draw_overlay_text(hdc, (ax1 + ax2) / 2, (ay1 + ay2) / 2, l, c);
                    }
                }
                DrawShape::Step { number, x, y, label, style } => {
                    let (dx, dy) = (mx(*x), my(*y));
                    let c = hex_to_colorref(&style.color);
                    let brush = CreateSolidBrush(c);
                    let old_b = SelectObject(hdc, brush.into());
                    let _ = Ellipse(hdc, dx - 18, dy - 18, dx + 18, dy + 18);
                    SelectObject(hdc, old_b);
                    let _ = DeleteObject(brush.into());
                    let num_w: Vec<u16> = OsStr::new(&number.to_string()).encode_wide().collect();
                    SetBkMode(hdc, TRANSPARENT);
                    SetTextColor(hdc, COLORREF(0x00FF_FFFF));
                    let _ = TextOutW(hdc, dx - 5, dy - 8, &num_w);
                    if let Some(l) = label {
                        draw_overlay_text(hdc, dx + 22, dy - 14, l, c);
                    }
                }
                DrawShape::Label { x, y, text, style } | DrawShape::Card { x, y, text, style } => {
                    let c = hex_to_colorref(&style.color);
                    draw_overlay_text(hdc, mx(*x), my(*y), text, c);
                }
                DrawShape::Line { x1, y1, x2, y2, style } => {
                    let c = hex_to_colorref(&style.color);
                    let pen = CreatePen(PS_SOLID, style.width.round() as i32, c);
                    let old_p = SelectObject(hdc, pen.into());
                    let _ = MoveToEx(hdc, mx(*x1), my(*y1), None);
                    let _ = LineTo(hdc, mx(*x2), my(*y2));
                    SelectObject(hdc, old_p);
                    let _ = DeleteObject(pen.into());
                }
                DrawShape::Stroke { points, marker, style } => {
                    if points.len() >= 2 {
                        let c = hex_to_colorref(&style.color);
                        let w = if *marker { 10 } else { style.width.round().max(2.0) as i32 };
                        let pen = CreatePen(PS_SOLID, w, c);
                        let old_p = SelectObject(hdc, pen.into());
                        let _ = MoveToEx(hdc, mx(points[0][0]), my(points[0][1]), None);
                        for pt in points.iter().skip(1) {
                            let _ = LineTo(hdc, mx(pt[0]), my(pt[1]));
                        }
                        SelectObject(hdc, old_p);
                        let _ = DeleteObject(pen.into());
                    }
                }
                DrawShape::Point { x, y, label, style } => {
                    let (dx, dy) = (mx(*x), my(*y));
                    let c = hex_to_colorref(&style.color);
                    let pen = CreatePen(PS_SOLID, 4, c);
                    let old_p = SelectObject(hdc, pen.into());
                    let old_b = SelectObject(hdc, hollow.into());
                    let _ = Ellipse(hdc, dx - 20, dy - 20, dx + 20, dy + 20);
                    SelectObject(hdc, old_p);
                    SelectObject(hdc, old_b);
                    let _ = DeleteObject(pen.into());
                    if let Some(l) = label {
                        draw_overlay_text(hdc, dx + 24, dy - 14, l, c);
                    }
                }
                DrawShape::Answer { .. } | DrawShape::Erase { .. } | DrawShape::Clear => {}
            }
        }

        let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

struct OverlayWindow {
    hwnd: isize,
}

impl OverlayWindow {
    fn start() -> Option<Self> {
        let (tx, rx) = mpsc::channel::<Option<isize>>();
        std::thread::Builder::new()
            .name("pi-dive-win-overlay".into())
            .spawn(move || unsafe {
                let class_name = to_wide("PiDiveOverlayClass");
                let hinst = GetModuleHandleW(None)
                    .ok()
                    .map(|m| HINSTANCE(m.0))
                    .unwrap_or_default();
                let wc = WNDCLASSW {
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(overlay_wnd_proc),
                    hInstance: hinst,
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
                let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1280);
                let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(720);
                let Ok(hwnd) = CreateWindowExW(
                    WS_EX_LAYERED
                        | WS_EX_TRANSPARENT
                        | WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW
                        | WS_EX_NOACTIVATE,
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(to_wide("Pi-Dive Overlay").as_ptr()),
                    WS_POPUP,
                    vx,
                    vy,
                    vw,
                    vh,
                    None,
                    None,
                    Some(hinst),
                    None,
                ) else {
                    let _ = tx.send(None);
                    return;
                };
                let _ = SetLayeredWindowAttributes(
                    hwnd,
                    COLORREF(TRANSPARENT_KEY_RGB),
                    0,
                    LWA_COLORKEY,
                );
                // Exclude overlay from screen capture so companion indicators never pollute AI screenshots.
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                let _ = ShowWindow(hwnd, SW_HIDE);
                let _ = tx.send(Some(hwnd.0 as isize));

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .ok()?;
        let hwnd = rx.recv_timeout(Duration::from_secs(2)).ok().flatten()?;
        Some(Self { hwnd })
    }

    fn refresh(&self, visible: bool) {
        let hwnd = hwnd_from_raw(self.hwnd);
        unsafe {
            let _ = ShowWindow(hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
            if visible {
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
        }
    }
}

// ============================================================================
// WindowsDesktopBackend
// ============================================================================

pub struct WindowsDesktopBackend {
    capture: Mutex<MtaBox<WinCaptureState>>,
    ax: Mutex<MtaBox<WinAxState>>,
    input: Mutex<MtaBox<WinInputState>>,
    monitor: Mutex<Option<HookMonitor>>,
    overlay: OnceLock<Option<OverlayWindow>>,
    sayhand_store: OnceLock<(Arc<crate::sayhand_frame::FrameStore>, crate::sayhand_frame::BackgroundCaptureGuard)>,
}

impl Default for WindowsDesktopBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsDesktopBackend {
    pub fn new() -> Self {
        // IMPORTANT: Do NOT call CoInitializeEx(COINIT_MULTITHREADED) here!
        // `wuming-desktop` constructs the backend on the main GUI thread before `tao`/`wry`
        // calls `OleInitialize` (which requires STA and panics with `RPC_E_CHANGED_MODE` if
        // the main thread was already initialized as MTA). COM/WinRT initializes lazily on
        // worker threads when capture/UIA actually runs.
        Self {
            capture: Mutex::new(MtaBox(WinCaptureState::new())),
            ax: Mutex::new(MtaBox(WinAxState::new())),
            input: Mutex::new(MtaBox(WinInputState::default())),
            monitor: Mutex::new(None),
            overlay: OnceLock::new(),
            sayhand_store: OnceLock::new(),
        }
    }

    fn shell_execute(target: &str, mode: Mode) -> Result<(), isize> {
        let op = to_wide("open");
        let file = to_wide(target);
        let show = if mode == Mode::Background {
            SW_SHOWNOACTIVATE
        } else {
            SW_SHOWNORMAL
        };
        let res = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(op.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                show,
            )
        };
        if (res.0 as isize) <= 32 {
            Err(res.0 as isize)
        } else {
            Ok(())
        }
    }

    fn normalize_app_key(s: &str) -> String {
        s.trim()
            .to_ascii_lowercase()
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_' && *c != '.')
            .collect()
    }

    fn collect_shortcuts(dir: &std::path::Path, depth: usize, out: &mut Vec<std::path::PathBuf>) {
        if depth == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                Self::collect_shortcuts(&path, depth - 1, out);
            } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if ext.eq_ignore_ascii_case("lnk") || ext.eq_ignore_ascii_case("url") {
                    out.push(path);
                }
            }
        }
    }

    fn find_windows_shortcut(candidates: &[String]) -> Option<std::path::PathBuf> {
        let mut roots: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(profile) = std::env::var("USERPROFILE") {
            roots.push(std::path::PathBuf::from(&profile).join("Desktop"));
            roots.push(std::path::PathBuf::from(&profile).join("桌面"));
        }
        if let Ok(pub_dir) = std::env::var("PUBLIC") {
            roots.push(std::path::PathBuf::from(pub_dir).join("Desktop"));
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            roots.push(
                std::path::PathBuf::from(appdata)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs"),
            );
        }
        if let Ok(prog_data) = std::env::var("ProgramData") {
            roots.push(
                std::path::PathBuf::from(prog_data)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs"),
            );
        }

        let mut all_links = Vec::new();
        for r in roots {
            if r.exists() {
                Self::collect_shortcuts(&r, 4, &mut all_links);
            }
        }
        if all_links.is_empty() {
            return None;
        }

        let norm_cands: Vec<String> = candidates
            .iter()
            .map(|c| Self::normalize_app_key(c))
            .filter(|c| !c.is_empty())
            .collect();

        for link in &all_links {
            let stem = link.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let norm_stem = Self::normalize_app_key(stem);
            if norm_cands.iter().any(|c| norm_stem == *c) {
                return Some(link.clone());
            }
        }
        for link in &all_links {
            let stem = link.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let norm_stem = Self::normalize_app_key(stem);
            if norm_cands.iter().any(|c| norm_stem.starts_with(c)) {
                return Some(link.clone());
            }
        }
        for link in &all_links {
            let stem = link.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let norm_stem = Self::normalize_app_key(stem);
            if norm_cands
                .iter()
                .any(|c| c.chars().count() >= 2 && norm_stem.contains(c))
            {
                return Some(link.clone());
            }
        }
        None
    }

    fn find_registry_app_path(candidates: &[String]) -> Option<String> {
        for cand in candidates {
            let clean = cand.trim().trim_end_matches(".exe").trim_end_matches(".EXE");
            if clean.is_empty() || clean.contains(['\\', '/', ':', '*']) {
                continue;
            }
            let subkey = format!(
                "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{clean}.exe"
            );
            let subkey_w = to_wide(&subkey);
            for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
                let mut buf = [0u16; 1024];
                let mut size = (buf.len() * size_of::<u16>()) as u32;
                let ok = unsafe {
                    RegGetValueW(
                        hive,
                        PCWSTR(subkey_w.as_ptr()),
                        PCWSTR::null(),
                        RRF_RT_REG_SZ,
                        None,
                        Some(buf.as_mut_ptr() as *mut c_void),
                        Some(&mut size),
                    )
                    .is_ok()
                };
                if ok && size >= 2 {
                    let len = (size as usize / 2).saturating_sub(1);
                    let path = String::from_utf16_lossy(&buf[..len])
                        .trim()
                        .trim_matches('"')
                        .to_string();
                    if !path.is_empty() && std::path::Path::new(&path).exists() {
                        return Some(path);
                    }
                }
            }
        }
        None
    }

    fn open_target(
        target: &str,
        mode: Mode,
        bound: Option<TargetBinding>,
    ) -> Result<String, String> {
        let raw = target.trim();
        if mode == Mode::Guide {
            return Err("guide mode refuses open".into());
        }
        if raw.is_empty() {
            return Err("打开目标不能为空".into());
        }

        let lower = raw.to_ascii_lowercase();
        let is_safe_win_settings = lower == "ms-settings:"
            || lower.starts_with("ms-settings:")
            || lower == "ms-screenclip:"
            || lower.starts_with("windowsdefender:");
        if !is_safe_win_settings {
            if let Some(reason) = crate::links::link_error(raw) {
                return Err(format!("bad_command: {reason}"));
            }
        }

        let is_url =
            lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:");

        // Private single-app mode restriction: never open unrelated apps, folders, settings, or arbitrary URLs
        if let Some(b) = bound {
            if is_safe_win_settings || lower.starts_with("mailto:") {
                return Err("off_target_app: Private mode only opens the shared app".into());
            }
            if is_url {
                return Err(
                    "off_target_app: Private mode refuses opening external URLs outside the shared app"
                        .into(),
                );
            }
            let bound_matches = enumerate_window_infos().into_iter().any(|(_, w)| {
                if w.owner.pid != b.pid {
                    return false;
                }
                let stem = w
                    .exe_name
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or("")
                    .trim_end_matches(".exe")
                    .trim_end_matches(".EXE");
                let norm_raw = Self::normalize_app_key(raw);
                !norm_raw.is_empty()
                    && (Self::normalize_app_key(stem).contains(&norm_raw)
                        || Self::normalize_app_key(&w.title).contains(&norm_raw))
            });
            if !bound_matches {
                return Err("off_target_app: Private mode only opens the shared app".into());
            }
        }

        if mode == Mode::DryRun {
            return Ok(format!("dry-run would open {raw}"));
        }

        if is_url || is_safe_win_settings {
            Self::shell_execute(raw, mode)
                .map_err(|code| format!("无法打开 '{raw}' (ShellExecute code {code})"))?;
            return Ok(format!("opened {raw}"));
        }

        // Only allow direct filesystem open for existing folders (never arbitrary executables/scripts)
        let raw_path = std::path::Path::new(raw);
        if raw_path.is_dir() {
            Self::shell_execute(raw, mode)
                .map_err(|code| format!("无法打开文件夹 '{raw}' (ShellExecute code {code})"))?;
            return Ok(format!("opened folder {raw}"));
        }
        if raw_path.exists() {
            return Err(
                "bad_command: open only supports app names, folders, or safe http(s)/mailto links"
                    .into(),
            );
        }

        let cleaned = raw
            .trim_end_matches(['。', '！', '!', '?', '？'])
            .trim_end_matches("一下")
            .trim_end_matches("软件")
            .trim_end_matches("应用")
            .trim_end_matches("客户端")
            .trim_end_matches("程序")
            .trim();
        let norm = Self::normalize_app_key(cleaned);

        if let Ok(profile) = std::env::var("USERPROFILE") {
            let folder = match norm.as_str() {
                "桌面" | "desktop" => Some(std::path::PathBuf::from(&profile).join("Desktop")),
                "下载" | "downloads" => Some(std::path::PathBuf::from(&profile).join("Downloads")),
                "文档" | "documents" => Some(std::path::PathBuf::from(&profile).join("Documents")),
                "图片" | "pictures" => Some(std::path::PathBuf::from(&profile).join("Pictures")),
                "音乐" | "music" => Some(std::path::PathBuf::from(&profile).join("Music")),
                "视频" | "videos" | "movies" => Some(std::path::PathBuf::from(&profile).join("Videos")),
                _ => None,
            };
            if let Some(p) = folder {
                if p.exists() {
                    Self::shell_execute(&p.to_string_lossy(), mode).map_err(|code| {
                        format!("无法打开文件夹 '{}' (code {code})", p.display())
                    })?;
                    return Ok(format!("opened folder {}", p.display()));
                }
            }
        }

        // Direct Windows Settings / Defender / system utility URIs & well-known sites
        let direct_sys: Option<&str> = match norm.as_str() {
            "记事本" | "notepad" => Some("notepad.exe"),
            "计算器" | "calc" | "calculator" => Some("calc.exe"),
            "画图" | "paint" | "mspaint" => Some("mspaint.exe"),
            "资源管理器" | "文件资源管理器" | "我的电脑" | "此电脑" | "explorer" | "fileexplorer" => {
                Some("explorer.exe")
            }
            "设置" | "系统设置" | "settings" | "systemsettings" => Some("ms-settings:"),
            "防火墙" | "windows防火墙" | "防火墙和网络保护" | "firewall" => {
                Some("windowsdefender://network")
            }
            "windows安全中心" | "安全中心" | "windowssecurity" | "defender" => {
                Some("windowsdefender://home")
            }
            "蓝牙" | "蓝牙设置" | "bluetooth" => Some("ms-settings:bluetooth"),
            "wifi" | "无线网络" | "网络设置" | "wifisettings" => Some("ms-settings:network-wifi"),
            "声音设置" | "音量设置" | "soundsettings" => Some("ms-settings:sound"),
            "显示设置" | "屏幕设置" | "displaysettings" => Some("ms-settings:display"),
            "个性化" | "主题设置" | "深色模式" | "colorsettings" => Some("ms-settings:colors"),
            "应用设置" | "卸载程序" | "appssettings" => Some("ms-settings:appsfeatures"),
            "windows更新" | "系统更新" | "windowsupdate" => Some("ms-settings:windowsupdate"),
            "时间和语言" | "日期和时间" => Some("ms-settings:dateandtime"),
            "任务管理器" | "taskmgr" | "taskmanager" => Some("taskmgr.exe"),
            "命令行" | "cmd" => Some("cmd.exe"),
            "终端" | "terminal" | "powershell" => Some("powershell.exe"),
            "截图" | "截图工具" | "snippingtool" => Some("ms-screenclip:"),
            "qq邮箱" | "qqmail" => Some("https://mail.qq.com"),
            "网易邮箱" | "163邮箱" => Some("https://mail.163.com"),
            "百度" | "baidu" => Some("https://www.baidu.com"),
            "b站" | "哔哩哔哩" | "bilibili" => Some("https://www.bilibili.com"),
            "知乎" | "zhihu" => Some("https://www.zhihu.com"),
            "淘宝" | "taobao" => Some("https://www.taobao.com"),
            "京东" | "jd" => Some("https://www.jd.com"),
            "抖音" | "douyin" => Some("https://www.douyin.com"),
            "微博" | "weibo" => Some("https://weibo.com"),
            "小红书" => Some("https://www.xiaohongshu.com"),
            "github" => Some("https://github.com"),
            "youtube" | "油管" => Some("https://www.youtube.com"),
            "gmail" => Some("https://mail.google.com"),
            "googledrive" => Some("https://drive.google.com"),
            "googledocs" => Some("https://docs.google.com"),
            "googlemaps" => Some("https://maps.google.com"),
            "wikipedia" | "维基百科" => Some("https://wikipedia.org"),
            "reddit" => Some("https://reddit.com"),
            "linkedin" | "领英" => Some("https://linkedin.com"),
            "deepseek" => Some("https://chat.deepseek.com"),
            _ => None,
        };
        if let Some(sys_cmd) = direct_sys {
            if Self::shell_execute(sys_cmd, mode).is_ok() {
                return Ok(format!("opened {cleaned} ({sys_cmd})"));
            }
        }

        let mut candidates: Vec<String> = vec![cleaned.to_string()];
        let extra: &[&str] = match norm.as_str() {
            "微信" | "wechat" => &["微信", "WeChat", "Weixin"],
            "qq" | "腾讯qq" => &["QQ", "腾讯QQ", "TIM"],
            "qq音乐" | "qqmusic" => &["QQ音乐", "QQMusic"],
            "qq游戏" | "qq游戏大厅" | "qqgame" => &["QQ游戏", "QQGame"],
            "edge" | "edge浏览器" | "微软浏览器" | "microsoftedge" | "msedge" => {
                &["Microsoft Edge", "msedge"]
            }
            "谷歌浏览器" | "谷歌" | "chrome" | "chrome浏览器" | "googlechrome" => {
                &["Google Chrome", "chrome"]
            }
            "网页" | "上网" | "浏览器" => {
                &["Microsoft Edge", "msedge", "Google Chrome", "chrome"]
            }
            "vscode" | "code" | "visualstudiocode" => &["Visual Studio Code", "Code"],
            "网易云" | "网易云音乐" => &["网易云音乐", "CloudMusic"],
            "飞书" | "feishu" | "lark" => &["飞书", "Feishu", "Lark"],
            "钉钉" | "dingtalk" => &["钉钉", "DingTalk"],
            "wps" | "wpsoffice" => &["WPS Office", "WPS", "WPS PDF"],
            "剪映" | "jianying" => &["剪映专业版", "剪映"],
            "chatgpt" => &["ChatGPT"],
            "antigravity" => &["Antigravity"],
            "clash" | "clashverge" => &["Clash Verge", "Clash"],
            _ => &[],
        };
        for &e in extra {
            if !candidates.iter().any(|c| c.eq_ignore_ascii_case(e)) {
                candidates.push(e.to_string());
            }
        }

        // 1. Focus an already-running visible/minimized window FIRST (instant, avoids duplicate instances
        //    and uses `force_focus_window` so Windows Foreground Lock never blocks activation!).
        let norm_cands: Vec<String> = candidates
            .iter()
            .map(|c| Self::normalize_app_key(c))
            .collect();
        for (raw_hwnd, w) in enumerate_window_infos() {
            let exe_stem = w
                .exe_name
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or("")
                .trim_end_matches(".exe")
                .trim_end_matches(".EXE");
            let norm_exe = Self::normalize_app_key(exe_stem);
            let norm_title = Self::normalize_app_key(&w.title);
            if norm_cands
                .iter()
                .any(|c| !c.is_empty() && (norm_exe == *c || (c.chars().count() >= 2 && norm_title.contains(c))))
            {
                let hwnd = hwnd_from_raw(raw_hwnd);
                if mode == Mode::Drive {
                    force_focus_window(hwnd);
                }
                return Ok(format!("focused running app {}", w.title));
            }
        }

        // 2. Desktop / Start Menu shortcuts (`.lnk` / `.url`)
        if let Some(shortcut_path) = Self::find_windows_shortcut(&candidates) {
            let pstr = shortcut_path.to_string_lossy().to_string();
            if Self::shell_execute(&pstr, mode).is_ok() {
                let stem = shortcut_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(cleaned);
                return Ok(format!("opened {stem} ({pstr})"));
            }
        }

        // 3. Windows Registry `App Paths` (finds installed apps even without a Desktop/Start Menu shortcut)
        if let Some(reg_path) = Self::find_registry_app_path(&candidates) {
            if Self::shell_execute(&reg_path, mode).is_ok() {
                return Ok(format!("opened {cleaned} ({reg_path})"));
            }
        }

        // 4. Direct ShellExecute by candidate name (PATH / registered protocols)
        for cand in &candidates {
            if Self::shell_execute(cand, mode).is_ok() {
                return Ok(format!("opened {cand}"));
            }
        }

        // 5. Drive-mode fallback: ONLY use Start menu search for genuine short app names (<= 10 chars,
        //    never full sentences!) AND verify a real new non-Start-Menu window actually opened!
        let looks_like_short_app_name = !cleaned.is_empty()
            && cleaned.chars().count() <= 10
            && !cleaned.contains(['\\', '/', ':', '，', ',', '。', '？', '?'])
            && ![
                "更换", "切换", "修改", "调整", "设置界面", "模型", "语音", "声音", "窗口", "关闭",
                "退出", "查找", "搜索", "点击",
            ]
            .iter()
            .any(|kw| cleaned.contains(kw));
        if mode == Mode::Drive && looks_like_short_app_name {
            let prev_fg = unsafe { GetForegroundWindow() }.0 as isize;
            let (screen, layout) = screen_and_layout();
            let mut held = Held::default();
            let open_win = vec![
                PlannedEvent::KeyDown { key: "cmd".into() },
                PlannedEvent::Sleep { ms: 30 },
                PlannedEvent::KeyUp { key: "cmd".into() },
                PlannedEvent::Sleep { ms: 420 },
                PlannedEvent::Unicode {
                    text: cleaned.to_string(),
                },
                PlannedEvent::Sleep { ms: 550 },
                PlannedEvent::KeyDown {
                    key: "return".into(),
                },
                PlannedEvent::Sleep { ms: 30 },
                PlannedEvent::KeyUp {
                    key: "return".into(),
                },
            ];
            let mut no_watch = |ms: u64, _: &Held| {
                std::thread::sleep(Duration::from_millis(ms));
                Ok(())
            };
            if keys::drive(
                &open_win,
                screen,
                &layout_lookup(layout),
                &mut held,
                &mut send_records,
                &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
                &mut no_watch,
            )
            .is_ok()
            {
                // ONLY claim success if a real non-Start-Menu, non-SearchHost window actually came forward!
                let wait_t0 = Instant::now();
                while wait_t0.elapsed() < Duration::from_millis(1200) {
                    let fg = unsafe { GetForegroundWindow() }.0 as isize;
                    if fg != 0 && fg != prev_fg {
                        let hwnd = hwnd_from_raw(fg);
                        let cls = class_name_of(hwnd);
                        let (pid, _) = owner_of(hwnd);
                        let exe_low = proc_image_path(pid)
                            .unwrap_or_default()
                            .to_ascii_lowercase();
                        let is_start_ui = cls == "Windows.UI.Core.CoreWindow"
                            || exe_low.contains("searchhost")
                            || exe_low.contains("startmenuexperiencehost");
                        if !is_start_ui && !is_own_or_hud_window(hwnd, pid) {
                            return Ok(format!("opened {cleaned}"));
                        }
                    }
                    std::thread::sleep(Duration::from_millis(80));
                }
                // Nothing opened — dismiss Start menu with Esc and return Err so the Vision Planner takes over!
                let esc = vec![
                    PlannedEvent::KeyDown { key: "escape".into() },
                    PlannedEvent::Sleep { ms: 20 },
                    PlannedEvent::KeyUp { key: "escape".into() },
                ];
                let _ = keys::drive(
                    &esc,
                    screen,
                    &layout_lookup(layout),
                    &mut held,
                    &mut send_records,
                    &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
                    &mut no_watch,
                );
            }
        }

        Err(format!(
            "在桌面、开始菜单、注册表和系统路径中都未找到「{cleaned}」，请确认该软件已安装或直接说出它的快捷方式名称"
        ))
    }
}

impl DesktopBackend for WindowsDesktopBackend {
    fn platform(&self) -> Platform {
        Platform::Windows
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        monitors_to_displays(&enumerate_monitors())
    }

    fn list_windows(&self) -> Vec<WindowInfo> {
        enumerate_window_infos()
            .into_iter()
            .map(|(_, w)| w)
            .collect()
    }

    fn frontmost_app(&self) -> Option<String> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if !hwnd.0.is_null() {
                let (pid, _) = owner_of(hwnd);
                if !is_own_or_hud_window(hwnd, pid) {
                    let exe = proc_image_path(pid).unwrap_or_default();
                    let stem = exe
                        .rsplit(['\\', '/'])
                        .next()
                        .unwrap_or("")
                        .trim_end_matches(".exe")
                        .trim_end_matches(".EXE");
                    if !stem.is_empty() {
                        return Some(stem.to_string());
                    }
                    let title = title_of(hwnd.0 as isize);
                    if !title.is_empty() {
                        return Some(title);
                    }
                }
            }
        }
        // When user interacts via our floating Jarvis HUD, report the real desktop window underneath!
        topmost_external_window().map(|(_, _, name)| name)
    }

    fn pointer_position(&self) -> Point {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        Point {
            x: pt.x as f64,
            y: pt.y as f64,
        }
    }

    fn find_target_binding(&self, app_name: &str) -> Result<(TargetBinding, String), String> {
        if let Some(refused) = winlist::refusal(app_name) {
            return Err(refused);
        }
        let q = app_name.trim().to_ascii_lowercase();
        let wins = enumerate_window_infos();
        // Pass 1: exact exe stem match (Freefall `winlist::exe_matches`)
        for (_, w) in &wins {
            if w.on_screen && winlist::exe_matches(&w.exe_name, app_name) {
                let stem = w
                    .exe_name
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or(&w.exe_name)
                    .trim_end_matches(".exe")
                    .trim_end_matches(".EXE")
                    .to_string();
                return Ok((w.owner, stem));
            }
        }
        // Pass 2: friendly substring fallback on exe/title
        for (_, w) in &wins {
            if !w.on_screen {
                continue;
            }
            let exe_stem = w
                .exe_name
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if exe_stem.contains(&q) || w.title.to_ascii_lowercase().contains(&q) {
                let display = exe_stem.trim_end_matches(".exe").to_string();
                return Ok((
                    w.owner,
                    if display.is_empty() {
                        w.title.clone()
                    } else {
                        display
                    },
                ));
            }
        }
        Err(format!("未找到正在运行的应用窗口 '{app_name}'"))
    }

    fn find_or_open_target_binding(
        &self,
        app_name: &str,
        mode: Mode,
    ) -> Result<(TargetBinding, String), String> {
        if let Some(refused) = winlist::refusal(app_name) {
            return Err(refused);
        }
        let win_dir = crate::win_core::launch::windows_dir(std::env::var_os("SystemRoot"));
        let mut find_fn = |name: &str| self.find_target_binding(name);
        let mut folder_fn = || {
            let raws = enumerate_raw_windows();
            let pid = crate::win_core::launch::folder_owner(&raws, &proc_image_path)?;
            let start = proc_start_time(pid)?;
            Some((TargetBinding { pid, start_time: start }, "explorer".to_string()))
        };
        let mut start_fn =
            |l: &crate::win_core::launch::Launch| crate::win_core::launch::start_detached(l, &win_dir);
        crate::win_core::launch::find_or_open(
            app_name,
            mode,
            &win_dir,
            &mut find_fn,
            &mut folder_fn,
            &mut start_fn,
            crate::win_core::launch::OPEN_WAIT,
            crate::win_core::launch::OPEN_POLL,
        )
    }

    fn capture_frame(
        &self,
        scope: &CaptureScope,
        seq: u32,
        hide_password_managers: bool,
        max_width: u32,
    ) -> Result<CapturedFrame, String> {
        let sayhand_raw = self
            .sayhand_store
            .get()
            .and_then(|(st, _)| st.latest_if_live(Duration::from_millis(600)));
        let mut cap = self
            .capture
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cap.0
            .grab(scope, seq, hide_password_managers, max_width, sayhand_raw)
    }

    fn peek_frame_jpeg(
        &self,
        scope: &CaptureScope,
        hide_password_managers: bool,
        max_width: u32,
    ) -> Option<(u32, Vec<u8>)> {
        let sayhand_raw = self
            .sayhand_store
            .get()
            .and_then(|(st, _)| st.latest_if_live(Duration::from_millis(600)));
        let mut cap = self
            .capture
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cap.0
            .grab_readonly_jpeg(scope, hide_password_managers, max_width, sayhand_raw)
            .ok()
    }

    fn read_elements(
        &self,
        target: Option<TargetBinding>,
        region: [f64; 4],
        frame_size: [u32; 2],
        frame_seq: u32,
    ) -> ElementTable {
        let mut ax = self.ax.lock().unwrap_or_else(PoisonError::into_inner);
        ax.0.read_table(target, region, frame_size, frame_seq)
    }

    fn execute_command(
        &self,
        cmd: &Command,
        mode: Mode,
        target: Option<TargetBinding>,
        region: [f64; 4],
        frame_size: [u32; 2],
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
            return Err(
                "secure_field: refused typing into password field without confirmation".into(),
            );
        }

        if cmd.verb == "wait" {
            let ms = cmd.int("ms").clamp(0, 10_000) as u64;
            std::thread::sleep(Duration::from_millis(ms));
            return Ok(format!("waited {ms}ms"));
        }
        if cmd.verb == "open" {
            return Self::open_target(cmd.str_arg("target").unwrap_or(""), mode, target);
        }
        if mode == Mode::DryRun {
            return Ok(format!("dry-run planned: {}", cmd.raw));
        }
        if mode == Mode::Guide {
            return Ok(format!("guide overlay: {}", cmd.raw));
        }
        if cmd.verb == "release" && cmd.str_arg("key") == Some("all") {
            let mut inp = self.input.lock().unwrap_or_else(PoisonError::into_inner);
            let rel = inp.0.release(false);
            return Ok(format!("released all ({:?})", rel));
        }

        let map = Mapping {
            region,
            frame: frame_size,
        };

        // Fail-closed password field guard before raw typing/submitting without explicit confirmation
        if !confirmed && matches!(cmd.verb.as_str(), "type") {
            let clicked_px = self
                .input
                .lock()
                .ok()
                .and_then(|g| g.0.last_clicked_px);
            let ax = self.ax.lock().unwrap_or_else(PoisonError::into_inner);
            if ax.0.types_into_secure(target, clicked_px) {
                return Err(
                    "secure_field: focused or clicked control is a password field; confirmation required"
                        .into(),
                );
            }
        }

        // Element commands (`press #N`, `type #N`, `focus #N`):
        // - In Background mode: use Windows UIA patterns (`Invoke`/`SetValue`/`Focus`) without moving cursor.
        // - In Drive mode (Sayhand parity!): ALWAYS glide the visible AI cursor and send REAL hardware
        //   `SendInput` clicks at the element's center! Win11 Explorer XAML titlebar buttons & Chromium/WeChat
        //   controls frequently return `S_OK` on UIA `Invoke()` while doing NOTHING!
        if matches!(cmd.verb.as_str(), "el_press" | "el_type" | "el_focus") {
            let el = element.ok_or_else(|| "missing element metadata".to_string())?;
            if mode == Mode::Background {
                let action = match cmd.verb.as_str() {
                    "el_press" => AxAction::Press,
                    "el_focus" => AxAction::Focus,
                    "el_type" => AxAction::Insert(cmd.str_arg("text").unwrap_or("").to_string()),
                    _ => unreachable!(),
                };
                let mut ax = self.ax.lock().unwrap_or_else(PoisonError::into_inner);
                let via = ax.0.act_element(target, el, &action, true)?;
                return Ok(format!("{via} ({})", cmd.verb));
            }
            let (cx, cy) = el.center();
            let (gx, gy) = map.to_global(cx, cy)?;
            if target_out_of_reach(Some((gx.round() as i32, gy.round() as i32))) {
                return Err(
                    "admin_window: 目标窗口以管理员身份运行，本程序无权限向其发送点击或按键；请以管理员身份启动程序，或由用户手动点击该窗口"
                        .into(),
                );
            }
            let mut evs = vec![
                PlannedEvent::MouseMove { x: gx, y: gy },
                PlannedEvent::MouseDown {
                    button: frame_gate::Button::Left,
                },
                PlannedEvent::MouseUp {
                    button: frame_gate::Button::Left,
                },
            ];
            if cmd.verb == "el_type" {
                evs.push(PlannedEvent::Sleep { ms: 40 });
                evs.push(PlannedEvent::Unicode {
                    text: cmd.str_arg("text").unwrap_or("").to_string(),
                });
            }
            let mut inp = self.input.lock().unwrap_or_else(PoisonError::into_inner);
            let via = inp.0.post_drive(&evs, target)?;
            inp.0.last_clicked_px = Some((cx, cy));
            return Ok(format!("{via} (drive-click {})", cmd.verb));
        }

        // Raw pixel/keyboard lines -> planned OS-neutral events
        if cmd.verb == "type"
            && mode == Mode::Drive
            && cmd.str_arg("text").unwrap_or("").chars().count() > keys::WINDOWS_DRIVE_TYPE_CHARS
        {
            return Err(format!(
                "bad_command: Windows Drive type is capped at {} chars per line",
                keys::WINDOWS_DRIVE_TYPE_CHARS
            ));
        }

        let events = frame_gate::plan_command(cmd, &map)?;

        if mode == Mode::Background {
            let effective_target = target
                .or_else(|| {
                    self.ax
                        .lock()
                        .ok()
                        .and_then(|g| g.0.last_target)
                })
                .or_else(|| topmost_external_window().map(|(_, b, _)| b))
                .ok_or_else(|| {
                    "no_target_app: 后台模式未找到可操控的桌面窗口，请先打开目标软件或切换到驾驶模式"
                        .to_string()
                })?;
            let mut inp = self.input.lock().unwrap_or_else(PoisonError::into_inner);
            let via = inp.0.post_background(&events, effective_target)?;
            if matches!(cmd.verb.as_str(), "click" | "double") {
                inp.0.last_clicked_px = Some((cmd.int("x"), cmd.int("y")));
            }
            return Ok(format!("{via}: {}", cmd.verb));
        }

        // Pre-flight Windows UIPI check: detect Administrator windows before SendInput silently drops events.
        if mode == Mode::Drive {
            let global_pt = if matches!(cmd.verb.as_str(), "click" | "double" | "move" | "scroll") {
                map.to_global(cmd.int("x"), cmd.int("y"))
                    .ok()
                    .map(|(gx, gy)| (gx.round() as i32, gy.round() as i32))
            } else if cmd.verb == "drag" {
                map.to_global(cmd.int("x1"), cmd.int("y1"))
                    .ok()
                    .map(|(gx, gy)| (gx.round() as i32, gy.round() as i32))
            } else {
                None
            };
            let is_input_cmd = matches!(
                cmd.verb.as_str(),
                "click" | "double" | "move" | "drag" | "scroll" | "type" | "press" | "hold"
            );
            if is_input_cmd && target_out_of_reach(global_pt) {
                return Err(
                    "admin_window: 目标窗口以管理员身份运行，本程序无权限向其发送点击或按键；请以管理员身份启动程序，或由用户手动点击该窗口"
                        .into(),
                );
            }
        }

        // Drive mode: real SendInput through Freefall's `keys::drive` + non-exclusive PointerLease
        let mut inp = self.input.lock().unwrap_or_else(PoisonError::into_inner);
        let via = inp.0.post_drive(&events, target)?;
        if matches!(cmd.verb.as_str(), "click" | "double") {
            inp.0.last_clicked_px = Some((cmd.int("x"), cmd.int("y")));
        }
        // When `press win` opens the Windows Start menu, wait briefly so a chained `type "..."`
        // in the same turn lands cleanly in the Start search box instead of racing it!
        if cmd.verb == "press" {
            let ks = cmd.keys_arg();
            if ks.len() == 1 && matches!(ks[0].as_str(), "cmd" | "win") {
                drop(inp);
                std::thread::sleep(Duration::from_millis(320));
            }
        }
        Ok(format!("{via}: {}", cmd.verb))
    }

    fn release_all_inputs(&self) {
        if let Ok(mut inp) = self.input.lock() {
            let _ = inp.0.release(true);
        }
        if let Some(ptr) = assistant_pointer() {
            ptr.leave();
        }
    }

    fn drain_user_events(&self) -> Vec<UserEvent> {
        self.monitor
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|m| m.drain()))
            .unwrap_or_default()
    }

    fn ensure_monitor(&self) -> Result<(), String> {
        let mut guard = self.monitor.lock().map_err(|_| "monitor lock poisoned")?;
        if guard.is_none() {
            *guard = Some(HookMonitor::start()?);
        }
        Ok(())
    }

    fn update_overlay(&self, snapshot: &OverlaySnapshot) {
        crate::platform::win_edge_glow::update_edge_glow(snapshot.state, snapshot.frame_region);
        let cell = OVERLAY_STATE.get_or_init(|| Mutex::new(OverlaySnapshot::default()));
        if let Ok(mut g) = cell.lock() {
            *g = snapshot.clone();
        }
        let visible = snapshot.shapes.iter().any(|s| {
            !matches!(
                s,
                DrawShape::Answer { .. } | DrawShape::Clear | DrawShape::Erase { .. }
            )
        });
        if visible || self.overlay.get().is_some() {
            if let Some(win) = self.overlay.get_or_init(OverlayWindow::start) {
                win.refresh(visible);
            }
        }
    }

    fn clear_overlay(&self) {
        self.update_overlay(&OverlaySnapshot::default());
    }

    fn copy_image_to_clipboard(&self, png_bytes: &[u8]) -> Result<(), String> {
        let img = image::load_from_memory(png_bytes)
            .map_err(|e| format!("clipboard decode png: {e}"))?
            .to_rgba8();
        let (w, h) = img.dimensions();
        let row_bytes = (w as usize * 3).div_ceil(4) * 4;
        let pixel_bytes = row_bytes * h as usize;
        let hdr_size = size_of::<BITMAPINFOHEADER>();
        let total = hdr_size + pixel_bytes;

        let hdr = BITMAPINFOHEADER {
            biSize: hdr_size as u32,
            biWidth: w as i32,
            biHeight: h as i32, // bottom-up DIB for maximum clipboard compatibility
            biPlanes: 1,
            biBitCount: 24,
            biCompression: BI_RGB.0,
            biSizeImage: pixel_bytes as u32,
            ..Default::default()
        };

        unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, total)
                .map_err(|e| format!("clipboard alloc: {e}"))?;
            let ptr = GlobalLock(hmem) as *mut u8;
            if ptr.is_null() {
                return Err("clipboard lock failed".into());
            }
            std::ptr::copy_nonoverlapping(
                &hdr as *const BITMAPINFOHEADER as *const u8,
                ptr,
                hdr_size,
            );
            let dst = std::slice::from_raw_parts_mut(ptr.add(hdr_size), pixel_bytes);
            dst.fill(0);
            for y in 0..h as usize {
                let dst_y = (h as usize - 1) - y;
                for x in 0..w as usize {
                    let px = img.get_pixel(x as u32, y as u32);
                    let off = dst_y * row_bytes + x * 3;
                    dst[off] = px[2];
                    dst[off + 1] = px[1];
                    dst[off + 2] = px[0];
                }
            }
            let _ = GlobalUnlock(hmem);

            OpenClipboard(None).map_err(|e| format!("OpenClipboard: {e}"))?;
            let _ = EmptyClipboard();
            let set_res = SetClipboardData(CF_DIB_FORMAT, Some(HANDLE(hmem.0)));
            let _ = CloseClipboard();
            set_res.map_err(|e| format!("SetClipboardData: {e}"))?;
        }
        Ok(())
    }

    fn focus_last_external_window(&self) -> Option<String> {
        let fg = unsafe { GetForegroundWindow() };
        if !fg.0.is_null() && !is_own_or_hud_window(fg, pid_of(fg)) {
            return self.frontmost_app();
        }
        let (hwnd, _, name) = topmost_external_window()?;
        force_focus_window(hwnd);
        std::thread::sleep(Duration::from_millis(55));
        Some(name)
    }

    fn active_display_id(&self) -> u32 {
        let monitors = enumerate_monitors();
        if monitors.len() <= 1 {
            return 1;
        }
        let target_hwnd = unsafe {
            let fg = GetForegroundWindow();
            if !fg.0.is_null() && !is_own_or_hud_window(fg, pid_of(fg)) {
                Some(fg)
            } else {
                topmost_external_window().map(|(h, _, _)| h)
            }
        };
        let Some(hwnd) = target_hwnd else {
            return 1;
        };
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        monitors
            .iter()
            .position(|m| m.handle == hmon.0 as isize)
            .map(|idx| (idx + 1) as u32)
            .unwrap_or(1)
    }

    fn frontmost_window_id(&self) -> u64 {
        unsafe {
            let fg = GetForegroundWindow();
            if !fg.0.is_null() && !is_own_or_hud_window(fg, pid_of(fg)) {
                return fg.0 as u64;
            }
        }
        topmost_external_window()
            .map(|(h, _, _)| h.0 as u64)
            .unwrap_or(0)
    }

    fn is_elevated_target(&self, global_point: Option<(i32, i32)>) -> bool {
        target_out_of_reach(global_point)
    }

    fn pre_aim_pointer(
        &self,
        global_x: i32,
        global_y: i32,
        cancel_gen: Option<(&AtomicU64, u64)>,
    ) {
        if let Some(ptr) = assistant_pointer() {
            if !ptr.is_already_at(global_x, global_y) {
                ptr.glide_to(global_x, global_y, cancel_gen);
            }
        }
    }

    fn dismiss_assistant_pointer(&self) {
        if let Some(ptr) = assistant_pointer() {
            ptr.leave();
        }
    }

    fn set_status_pill(&self, text: Option<&str>, stoppable: bool) {
        if text.is_some() {
            crate::platform::win_edge_glow::ensure_active_working();
        }
        if let Some(pill) = status_pill() {
            pill.set(text, stoppable);
        }
    }

    fn background_frame_store(&self) -> Option<Arc<crate::sayhand_frame::FrameStore>> {
        let (store, _) = self.sayhand_store.get_or_init(|| {
            let st = Arc::new(crate::sayhand_frame::FrameStore::default());
            let guard = crate::sayhand_frame::start_windows_dxgi_capture(st.clone(), 20);
            (st, guard)
        });
        Some(store.clone())
    }

    fn diagnose(&self) -> PlatformDiagnostics {
        let displays = self.displays();
        let monitor_active = self.monitor.lock().map(|g| g.is_some()).unwrap_or(false);
        let wgc_supported =
            wgc_borderless_supported() && GraphicsCaptureSession::IsSupported().unwrap_or(false);
        PlatformDiagnostics {
            platform: "windows".into(),
            native_supported: true,
            displays,
            frontmost_app: self.frontmost_app(),
            permissions: vec![
                PermissionStatus {
                    name: if wgc_supported {
                        "Windows 屏幕捕获 (DXGI + 无边框 WGC + D3D11)".into()
                    } else {
                        "Windows 屏幕捕获 (DXGI + GDI 无黄框模式)".into()
                    },
                    granted: true,
                    required_for: "持续画面感知、FrameGate 像素变化检测与单应用隐私遮挡".into(),
                    fix_hint: String::new(),
                },
                PermissionStatus {
                    name: "Windows UI Automation (单次子树缓存 + Pattern 执行)".into(),
                    granted: true,
                    required_for: "控件树识别 (#N) 与后台模式无干扰填表/点击及回读校验".into(),
                    fix_hint: String::new(),
                },
                PermissionStatus {
                    name: "全局急停与接管钩子 (连按两次 Esc / Ctrl+Space / TypingWatch)".into(),
                    granted: true,
                    required_for: "随时急停、打字中途让权与按住说话".into(),
                    fix_hint: "如需控制以管理员身份运行的软件，请以管理员身份启动 Pi-Wm。".into(),
                },
            ],
            overlay_supported: true,
            monitor_active,
            problems: Vec::new(),
        }
    }
}
