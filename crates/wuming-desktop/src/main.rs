#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod browser;
mod updates;

use browser::{BrowserPreviewManager, BrowserRequest, BrowserState, BrowserTabEvent};
use updates::{DesktopUpdateState, DesktopUpdater};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tao::{
    dpi::{LogicalSize, PhysicalPosition},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget},
    window::{Icon, ResizeDirection, Theme, UserAttentionType, Window, WindowBuilder, WindowId},
};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;
use wry::dpi::{PhysicalPosition as WryPhysicalPosition, PhysicalSize as WryPhysicalSize};
use wry::{Rect, WebContext, WebView, WebViewBuilder};
use wuming_gateway::{generate_auth_token, GatewayState};
use wuming_orchestrator::Orchestrator;
use wuming_store::Store;

const CLOVER_PNG: &[u8] = include_bytes!("../../../assets/wuming-clover.png");

#[cfg(windows)]
fn show_native_error_box(title: &str, message: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            hwnd: *mut std::ffi::c_void,
            lp_text: *const u16,
            lp_caption: *const u16,
            u_type: u32,
        ) -> i32;
    }
    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONERROR: u32 = 0x0000_0010;
    let text_w: Vec<u16> = OsStr::new(message).encode_wide().chain(Some(0)).collect();
    let title_w: Vec<u16> = OsStr::new(title).encode_wide().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text_w.as_ptr(),
            title_w.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(target_os = "macos")]
fn show_native_error_box(title: &str, message: &str) {
    eprintln!("[{title}] {message}");
    let esc = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "")
    };
    let script = format!(
        "display alert \"{}\" message \"{}\" as critical buttons {{\"好\"}} default button \"好\"",
        esc(title),
        esc(message)
    );
    let _ = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .status();
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn show_native_error_box(title: &str, message: &str) {
    eprintln!("[{title}] {message}");
}

#[cfg(target_os = "macos")]
fn enrich_macos_gui_path() {
    // macOS GUI `.app` launches from Finder/Dock inherit a minimal PATH (`/usr/bin:/bin:/usr/sbin:/sbin`),
    // missing Homebrew, Cargo, and local dev CLIs. Prepend standard directories if present.
    let mut extras: Vec<String> = vec![
        "/opt/homebrew/bin".into(),
        "/opt/homebrew/sbin".into(),
        "/usr/local/bin".into(),
    ];
    if let Ok(home) = std::env::var("HOME") {
        extras.push(format!("{home}/.cargo/bin"));
        extras.push(format!("{home}/.local/bin"));
    }
    let current = std::env::var("PATH").unwrap_or_default();
    let existing: Vec<&str> = current.split(':').filter(|s| !s.is_empty()).collect();
    let mut merged: Vec<String> = existing.iter().map(|s| (*s).to_string()).collect();
    for dir in extras {
        if Path::new(&dir).is_dir() && !merged.iter().any(|e| e == &dir) {
            merged.push(dir);
        }
    }
    if !merged.is_empty() {
        std::env::set_var("PATH", merged.join(":"));
    }
}

#[cfg(target_os = "macos")]
fn install_macos_menu_bar() {
    use objc2::{sel, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };

    let app = NSApplication::sharedApplication(mtm);
    let menubar = NSMenu::new(mtm);

    let add_item = |menu: &NSMenu,
                    title: &str,
                    action: Option<objc2::runtime::Sel>,
                    key: &str,
                    mask: Option<NSEventModifierFlags>| {
        let t = NSString::from_str(title);
        let k = NSString::from_str(key);
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &t,
                action,
                &k,
            )
        };
        if let Some(m) = mask {
            item.setKeyEquivalentModifierMask(m);
        }
        menu.addItem(&item);
    };

    // 1. Application Menu (Pi-Wm)
    let app_menu_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Pi-Wm"));
    add_item(&app_menu, "隐藏 Pi-Wm", Some(sel!(hide:)), "h", None);
    add_item(
        &app_menu,
        "隐藏其他",
        Some(sel!(hideOtherApplications:)),
        "h",
        Some(NSEventModifierFlags::Command | NSEventModifierFlags::Option),
    );
    add_item(
        &app_menu,
        "全部显示",
        Some(sel!(unhideAllApplications:)),
        "",
        None,
    );
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(&app_menu, "退出 Pi-Wm", Some(sel!(terminate:)), "q", None);
    app_menu_item.setSubmenu(Some(&app_menu));
    menubar.addItem(&app_menu_item);

    // 2. Edit Menu — enables Cmd+C / Cmd+V / Cmd+X / Cmd+A / Cmd+Z / Shift+Cmd+Z inside WKWebView
    let edit_menu_item = NSMenuItem::new(mtm);
    let edit_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("编辑"));
    add_item(&edit_menu, "撤销", Some(sel!(undo:)), "z", None);
    add_item(
        &edit_menu,
        "重做",
        Some(sel!(redo:)),
        "z",
        Some(NSEventModifierFlags::Command | NSEventModifierFlags::Shift),
    );
    edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(&edit_menu, "剪切", Some(sel!(cut:)), "x", None);
    add_item(&edit_menu, "拷贝", Some(sel!(copy:)), "c", None);
    add_item(&edit_menu, "粘贴", Some(sel!(paste:)), "v", None);
    add_item(&edit_menu, "全选", Some(sel!(selectAll:)), "a", None);
    edit_menu_item.setSubmenu(Some(&edit_menu));
    menubar.addItem(&edit_menu_item);

    // 3. Window Menu
    let win_menu_item = NSMenuItem::new(mtm);
    let win_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("窗口"));
    add_item(
        &win_menu,
        "最小化",
        Some(sel!(performMiniaturize:)),
        "m",
        None,
    );
    add_item(&win_menu, "关闭窗口", Some(sel!(performClose:)), "w", None);
    win_menu_item.setSubmenu(Some(&win_menu));
    menubar.addItem(&win_menu_item);

    app.setMainMenu(Some(&menubar));
}

fn parse_wait_pid_arg() -> Option<u32> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--wait-pid" {
            if let Some(pid_str) = args.next() {
                if let Ok(pid) = pid_str.parse::<u32>() {
                    return Some(pid);
                }
            }
        } else if let Some(rest) = arg.strip_prefix("--wait-pid=") {
            if let Ok(pid) = rest.parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

#[cfg(windows)]
struct SingleInstanceGuard {
    handle: *mut std::ffi::c_void,
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
        }
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(windows)]
fn acquire_single_instance_or_focus_existing(
    _data_dir: &Path,
    wait_pid: Option<u32>,
) -> Option<SingleInstanceGuard> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    if std::env::var("WUMING_RUST_ALLOW_MULTI").as_deref() == Ok("1") {
        return Some(SingleInstanceGuard {
            handle: std::ptr::null_mut(),
        });
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            lp_mutex_attributes: *mut std::ffi::c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> *mut std::ffi::c_void;
        fn GetLastError() -> u32;
        fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(lp_class_name: *const u16, lp_window_name: *const u16) -> *mut std::ffi::c_void;
        fn ShowWindow(hwnd: *mut std::ffi::c_void, n_cmd_show: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut std::ffi::c_void) -> i32;
        fn IsIconic(hwnd: *mut std::ffi::c_void) -> i32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const SW_RESTORE: i32 = 9;
    const SW_SHOW: i32 = 5;

    let name: Vec<u16> = OsStr::new("Local\\PiWmDesktopSingleInstance")
        .encode_wide()
        .chain(Some(0))
        .collect();

    // During UAC elevation restart (`--wait-pid`), give the previous non-elevated instance
    // up to 8 seconds to finish shutting down and release the mutex before giving up.
    let max_attempts = if wait_pid.is_some() { 100 } else { 1 };
    for attempt in 0..max_attempts {
        let handle = unsafe { CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Some(SingleInstanceGuard {
                handle: std::ptr::null_mut(),
            });
        }
        let last_err = unsafe { GetLastError() };
        if last_err != ERROR_ALREADY_EXISTS {
            return Some(SingleInstanceGuard { handle });
        }
        unsafe { CloseHandle(handle) };
        if attempt + 1 < max_attempts {
            std::thread::sleep(std::time::Duration::from_millis(80));
            continue;
        }
    }

    let title: Vec<u16> = OsStr::new("Pi-Wm").encode_wide().chain(Some(0)).collect();
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if !hwnd.is_null() {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_SHOW);
            }
            SetForegroundWindow(hwnd);
        }
    }
    None
}

#[cfg(target_os = "macos")]
struct SingleInstanceGuard {
    _lock_file: Option<fs::File>,
}

#[cfg(target_os = "macos")]
fn acquire_single_instance_or_focus_existing(
    data_dir: &Path,
    _wait_pid: Option<u32>,
) -> Option<SingleInstanceGuard> {
    use std::os::unix::io::AsRawFd;
    if std::env::var("WUMING_RUST_ALLOW_MULTI").as_deref() == Ok("1") {
        return Some(SingleInstanceGuard { _lock_file: None });
    }
    let _ = fs::create_dir_all(data_dir);
    let lock_path = data_dir.join(".desktop.lock");
    let Ok(file) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return Some(SingleInstanceGuard { _lock_file: None });
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let _ = std::process::Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "tell application \"System Events\" to set frontmost of first process whose name is \"wuming-desktop\" or name is \"Pi-Wm\" to true",
            ])
            .status();
        return None;
    }
    Some(SingleInstanceGuard {
        _lock_file: Some(file),
    })
}

#[cfg(all(not(windows), not(target_os = "macos")))]
struct SingleInstanceGuard;

#[cfg(all(not(windows), not(target_os = "macos")))]
fn acquire_single_instance_or_focus_existing(
    _data_dir: &Path,
    _wait_pid: Option<u32>,
) -> Option<SingleInstanceGuard> {
    Some(SingleInstanceGuard)
}

struct SharedLogFile(Arc<Mutex<fs::File>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogFile {
    type Writer = SharedLogWriter;
    fn make_writer(&'a self) -> Self::Writer {
        SharedLogWriter(self.0.clone())
    }
}

struct SharedLogWriter(Arc<Mutex<fs::File>>);

impl Write for SharedLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut f) = self.0.lock() {
            f.write(buf)
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Ok(mut f) = self.0.lock() {
            f.flush()
        } else {
            Ok(())
        }
    }
}

fn append_crash_log(data_dir: &Path, text: &str) -> PathBuf {
    let logs_dir = data_dir.join("logs");
    let _ = fs::create_dir_all(&logs_dir);
    let path = logs_dir.join("crash.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "=== [{ts}] ===\n{text}\n");
    }
    path
}

fn init_logging(data_dir: &Path) {
    let logs_dir = data_dir.join("logs");
    let _ = fs::create_dir_all(&logs_dir);
    let log_path = logs_dir.join("wuming-desktop.log");
    if let Ok(meta) = fs::metadata(&log_path) {
        if meta.len() > 5 * 1024 * 1024 {
            let prev = logs_dir.join("wuming-desktop.prev.log");
            let _ = fs::remove_file(&prev);
            let _ = fs::rename(&log_path, &prev);
        }
    }
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let writer = SharedLogFile(Arc::new(Mutex::new(file)));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_ansi(false)
            .with_writer(writer)
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .try_init();
    }
}

#[cfg(windows)]
fn attach_mic_permission_handler(webview: &WebView) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
        COREWEBVIEW2_PERMISSION_STATE_ALLOW,
    };
    use webview2_com::PermissionRequestedEventHandler;
    use wry::WebViewExtWindows;

    let controller = webview.controller();
    unsafe {
        if let Ok(core) = controller.CoreWebView2() {
            let mut token = 0i64;
            let _ = core.add_PermissionRequested(
                &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                    args.PermissionKind(&mut kind)?;
                    if kind == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE {
                        args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW)?;
                    }
                    Ok(())
                })),
                &mut token,
            );
        }
    }
}

#[cfg(windows)]
fn exclude_window_from_capture(hwnd: isize) {
    #[link(name = "user32")]
    extern "system" {
        fn SetWindowDisplayAffinity(hwnd: *mut std::ffi::c_void, dw_affinity: u32) -> i32;
    }
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    if hwnd != 0 {
        unsafe {
            let _ = SetWindowDisplayAffinity(hwnd as *mut std::ffi::c_void, WDA_EXCLUDEFROMCAPTURE);
        }
    }
}

#[cfg(windows)]
fn show_window_system_menu(window: &Window) {
    use tao::platform::windows::WindowExtWindows;
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn GetCursorPos(lp_point: *mut Point) -> i32;
        fn GetSystemMenu(hwnd: *mut std::ffi::c_void, b_revert: i32) -> *mut std::ffi::c_void;
        fn EnableMenuItem(
            hmenu: *mut std::ffi::c_void,
            u_id_enable_item: u32,
            u_enable: u32,
        ) -> i32;
        fn TrackPopupMenuEx(
            hmenu: *mut std::ffi::c_void,
            u_flags: u32,
            x: i32,
            y: i32,
            hwnd: *mut std::ffi::c_void,
            lptpm: *const std::ffi::c_void,
        ) -> i32;
        fn PostMessageW(
            hwnd: *mut std::ffi::c_void,
            msg: u32,
            wparam: usize,
            lparam: isize,
        ) -> i32;
    }
    const MF_BYCOMMAND: u32 = 0x0000_0000;
    const MF_ENABLED: u32 = 0x0000_0000;
    const MF_GRAYED: u32 = 0x0000_0001;
    const SC_SIZE: u32 = 0xF000;
    const SC_MOVE: u32 = 0xF010;
    const SC_MINIMIZE: u32 = 0xF020;
    const SC_MAXIMIZE: u32 = 0xF030;
    const SC_CLOSE: u32 = 0xF060;
    const SC_RESTORE: u32 = 0xF120;
    const TPM_RIGHTBUTTON: u32 = 0x0002;
    const TPM_RETURNCMD: u32 = 0x0100;
    const WM_SYSCOMMAND: u32 = 0x0112;

    let hwnd = window.hwnd() as *mut std::ffi::c_void;
    if hwnd.is_null() {
        return;
    }
    let maximized = window.is_maximized();
    unsafe {
        let mut pt = Point { x: 0, y: 0 };
        if GetCursorPos(&mut pt) == 0 {
            return;
        }
        let hmenu = GetSystemMenu(hwnd, 0);
        if hmenu.is_null() {
            return;
        }
        let restore_flag = if maximized { MF_ENABLED } else { MF_GRAYED };
        let normal_flag = if maximized { MF_GRAYED } else { MF_ENABLED };
        let _ = EnableMenuItem(hmenu, SC_RESTORE, MF_BYCOMMAND | restore_flag);
        let _ = EnableMenuItem(hmenu, SC_MAXIMIZE, MF_BYCOMMAND | normal_flag);
        let _ = EnableMenuItem(hmenu, SC_MOVE, MF_BYCOMMAND | normal_flag);
        let _ = EnableMenuItem(hmenu, SC_SIZE, MF_BYCOMMAND | normal_flag);
        let _ = EnableMenuItem(hmenu, SC_MINIMIZE, MF_BYCOMMAND | MF_ENABLED);
        let _ = EnableMenuItem(hmenu, SC_CLOSE, MF_BYCOMMAND | MF_ENABLED);
        let cmd = TrackPopupMenuEx(
            hmenu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD,
            pt.x,
            pt.y,
            hwnd,
            std::ptr::null(),
        );
        if cmd > 0 {
            let _ = PostMessageW(hwnd, WM_SYSCOMMAND, cmd as usize, 0);
        }
    }
}

#[cfg(windows)]
fn open_external_url(url: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }
    const SW_SHOWNORMAL: i32 = 1;
    let op: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = OsStr::new(url).encode_wide().chain(Some(0)).collect();
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(target_os = "macos")]
fn open_external_url(url: &str) {
    let _ = std::process::Command::new("open").arg(url).spawn();
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_external_url(url: &str) {
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

fn is_external_http_url(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

fn is_same_app_origin(url: &str, app_origin: &str) -> bool {
    if url == app_origin {
        return true;
    }
    let Some(rest) = url.strip_prefix(app_origin) else {
        return false;
    };
    rest.starts_with('/') || rest.starts_with('?') || rest.starts_with('#')
}

enum UserEvent {
    SetTheme(String),
    OpenExternal(String),
    NotifyAttention,
    WindowMinimize,
    WindowToggleMaximize,
    WindowClose,
    WindowStartDrag,
    WindowStartResize(ResizeDirection),
    WindowSyncState,
    WindowShowSystemMenu,
    JarvisSetVisible(bool),
    JarvisResize { width: f64, height: f64 },
    JarvisStartDrag,
    ShowMainWindow,
    BrowserInvoke {
        req_id: String,
        request: BrowserRequest,
    },
    BrowserInvokeError {
        req_id: String,
        error: String,
    },
    BrowserEvent(BrowserTabEvent),
    UpdateState(DesktopUpdateState),
    UpdateReply {
        req_id: String,
        state: Option<DesktopUpdateState>,
        error: Option<String>,
    },
    QuitForUpdate,
}

fn dispatch_window_state(main_webview: &WebView, maximized: bool) {
    let flag = if maximized { "true" } else { "false" };
    let script = format!(
        "window.__wumingWindowStateDispatch && window.__wumingWindowStateDispatch({{ maximized: {flag} }});"
    );
    let _ = main_webview.evaluate_script(&script);
}

fn dispatch_update_message(main_webview: &WebView, payload: serde_json::Value) {
    if let Ok(json) = serde_json::to_string(&payload) {
        let script = format!(
            "window.__wumingUpdatesDispatch && window.__wumingUpdatesDispatch({json});"
        );
        let _ = main_webview.evaluate_script(&script);
    }
}

fn dispatch_browser_message(main_webview: &WebView, payload: serde_json::Value) {
    if let Ok(json) = serde_json::to_string(&payload) {
        let script = format!(
            "window.__wumingBrowserDispatch && window.__wumingBrowserDispatch({json});"
        );
        let _ = main_webview.evaluate_script(&script);
    }
}

fn dispatch_browser_state(main_webview: &WebView, state: &BrowserState) {
    dispatch_browser_message(
        main_webview,
        serde_json::json!({
            "type": "state",
            "state": state,
        }),
    );
}

fn resolve_data_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("WUMING_RUST_DATA_DIR") {
        if !explicit.trim().is_empty() {
            return PathBuf::from(explicit);
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        return PathBuf::from(home).join(".wuming-rust");
    }
    PathBuf::from(".wuming-rust-data")
}

fn load_window_icon() -> Option<Icon> {
    let img = image::load_from_memory(CLOVER_PNG).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Icon::from_rgba(img.into_raw(), width, height).ok()
}

fn build_desktop_bridge_script(token: &str, ws_url: &str, is_jarvis_widget: bool) -> String {
    let token_json = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".into());
    let ws_json = serde_json::to_string(ws_url).unwrap_or_else(|_| "\"\"".into());
    let jarvis_widget_flag = if is_jarvis_widget { "true" } else { "false" };
    let jarvis_host_flag = if is_jarvis_widget { "false" } else { "true" };
    let custom_window_chrome = cfg!(windows) && !is_jarvis_widget;
    let window_chrome_flag = if custom_window_chrome { "true" } else { "false" };
    let window_controls_js = if custom_window_chrome {
        r#"(() => {
      let maximized = false;
      const listeners = new Set();
      window.__wumingWindowStateDispatch = (state) => {
        if (!state || typeof state !== "object") return;
        const next = Boolean(state.maximized);
        if (next === maximized) return;
        maximized = next;
        for (const cb of listeners) { try { cb(next); } catch (_) {} }
      };
      return {
        minimize: () => {
          try { window.ipc.postMessage(JSON.stringify({ type: "window_minimize" })); } catch (_) {}
          return Promise.resolve();
        },
        toggleMaximize: () => {
          try { window.ipc.postMessage(JSON.stringify({ type: "window_toggle_maximize" })); } catch (_) {}
          return Promise.resolve();
        },
        close: () => {
          try { window.ipc.postMessage(JSON.stringify({ type: "window_close" })); } catch (_) {}
          return Promise.resolve();
        },
        isMaximized: () => maximized,
        syncState: () => {
          try { window.ipc.postMessage(JSON.stringify({ type: "window_sync_state" })); } catch (_) {}
          return Promise.resolve();
        },
        onMaximizedChange: (cb) => {
          listeners.add(cb);
          return () => listeners.delete(cb);
        },
        startDrag: () => {
          try { window.ipc.postMessage(JSON.stringify({ type: "window_drag" })); } catch (_) {}
          return Promise.resolve();
        },
        startResize: (direction) => {
          try { window.ipc.postMessage(JSON.stringify({ type: "window_resize", direction })); } catch (_) {}
          return Promise.resolve();
        },
        showSystemMenu: () => {
          try { window.ipc.postMessage(JSON.stringify({ type: "window_system_menu" })); } catch (_) {}
          return Promise.resolve();
        }
      };
    })()"#
    } else {
        "undefined"
    };

    format!(
        r#"
(function() {{
  if (window.wumingDesktop) return;
  const origWindowOpen = typeof window.open === "function" ? window.open.bind(window) : null;
  window.open = function(url, target, features) {{
    if (typeof url === "string" && (url.startsWith("https://") || url.startsWith("http://"))) {{
      try {{
        window.ipc.postMessage(JSON.stringify({{ type: "external", url }}));
        return null;
      }} catch (_) {{}}
    }}
    return origWindowOpen ? origWindowOpen(url, target, features) : null;
  }};
  const CONN = {{ token: {token_json}, websocketUrl: {ws_json} }};
  const noopUnsub = () => () => {{}};
  const dropPathResolvers = new Map();
  let dropPathSeq = 1;
  if (window.chrome && window.chrome.webview && typeof window.chrome.webview.addEventListener === "function") {{
    window.chrome.webview.addEventListener("message", (event) => {{
      const data = event && event.data;
      if (!data || typeof data !== "object" || data.type !== "resolve_drop_path_result") return;
      const resolve = dropPathResolvers.get(data.reqId);
      if (!resolve) return;
      dropPathResolvers.delete(data.reqId);
      resolve(typeof data.path === "string" && data.path ? data.path : undefined);
    }});
  }}
  window.wumingDesktop = {{
    connect: () => Promise.resolve(CONN),
    openExternal: (url) => {{
      if (typeof url === "string" && (url.startsWith("https://") || url.startsWith("http://"))) {{
        try {{ window.ipc.postMessage(JSON.stringify({{ type: "external", url }})); }} catch (_) {{}}
      }}
    }},
    resolvePathForObject: async (...candidates) => {{
      if (
        !window.chrome ||
        !window.chrome.webview ||
        typeof window.chrome.webview.postMessageWithAdditionalObjects !== "function"
      ) {{
        return undefined;
      }}
      for (const obj of candidates) {{
        if (!obj) continue;
        const resolved = await new Promise((resolve) => {{
          const reqId = `drop_${{dropPathSeq++}}`;
          const finish = (val) => {{
            clearTimeout(timer);
            dropPathResolvers.delete(reqId);
            resolve(val);
          }};
          const timer = setTimeout(() => finish(undefined), 3000);
          dropPathResolvers.set(reqId, finish);
          try {{
            window.chrome.webview.postMessageWithAdditionalObjects(
              JSON.stringify({{ type: "resolve_drop_path", reqId }}),
              [obj]
            );
          }} catch (_) {{
            finish(undefined);
          }}
        }});
        if (resolved) return resolved;
      }}
      return undefined;
    }},
    windowChrome: {window_chrome_flag},
    windowControls: {window_controls_js},
    jarvisHost: {jarvis_host_flag},
    jarvisWidget: {jarvis_widget_flag},
    setJarvisVisible: (visible) => {{
      try {{ window.ipc.postMessage(JSON.stringify({{ type: "jarvis_visible", visible: Boolean(visible) }})); }} catch (_) {{}}
    }},
    resizeJarvis: (width, height) => {{
      try {{ window.ipc.postMessage(JSON.stringify({{ type: "jarvis_resize", width, height }})); }} catch (_) {{}}
    }},
    dragJarvis: () => {{
      try {{ window.ipc.postMessage(JSON.stringify({{ type: "jarvis_drag" }})); }} catch (_) {{}}
    }},
    showMainWindow: () => {{
      try {{ window.ipc.postMessage(JSON.stringify({{ type: "show_main" }})); }} catch (_) {{}}
    }},
    openMenu: () => Promise.resolve(),
    setWindowTheme: (theme) => {{
      try {{ window.ipc.postMessage(JSON.stringify({{ type: "theme", theme }})); }} catch (_) {{}}
      return Promise.resolve();
    }},
    notifications: {{
      show: () => {{
        try {{ window.ipc.postMessage(JSON.stringify({{ type: "notify" }})); }} catch (_) {{}}
        return Promise.resolve(true);
      }},
      onOpen: noopUnsub
    }},
    updates: (() => {{
      const pending = new Map();
      const stateListeners = new Set();
      const openListeners = new Set();
      let reqSeq = 1;
      window.__wumingUpdatesDispatch = (msg) => {{
        if (!msg || typeof msg !== "object") return;
        if (msg.type === "reply") {{
          const entry = pending.get(msg.reqId);
          if (!entry) return;
          pending.delete(msg.reqId);
          if (entry.timer) clearTimeout(entry.timer);
          if (msg.error) entry.reject(new Error(String(msg.error)));
          else entry.resolve(msg.state);
          return;
        }}
        if (msg.type === "state" && msg.state) {{
          for (const cb of stateListeners) {{ try {{ cb(msg.state); }} catch (_) {{}} }}
          return;
        }}
        if (msg.type === "open") {{
          for (const cb of openListeners) {{ try {{ cb(); }} catch (_) {{}} }}
        }}
      }};
      return {{
        invoke: (action, value) => new Promise((resolve, reject) => {{
          const reqId = `upd_${{reqSeq++}}`;
          const timeoutMs = action === "install" ? 0 : action === "check" ? 65000 : 15000;
          const timer = timeoutMs > 0 ? setTimeout(() => {{
            pending.delete(reqId);
            reject(new Error("更新服务响应超时"));
          }}, timeoutMs) : 0;
          pending.set(reqId, {{ resolve, reject, timer }});
          try {{
            window.ipc.postMessage(JSON.stringify({{ type: "updates_invoke", reqId, action, value }}));
          }} catch (err) {{
            if (timer) clearTimeout(timer);
            pending.delete(reqId);
            reject(err);
          }}
        }}),
        onState: (cb) => {{
          stateListeners.add(cb);
          return () => stateListeners.delete(cb);
        }},
        onOpen: (cb) => {{
          openListeners.add(cb);
          return () => openListeners.delete(cb);
        }}
      }};
    }})(),
    browser: (() => {{
      const pending = new Map();
      const listeners = new Set();
      const focusListeners = new Set();
      let reqSeq = 1;
      window.__wumingBrowserDispatch = (msg) => {{
        if (!msg || typeof msg !== "object") return;
        if (msg.type === "reply") {{
          const entry = pending.get(msg.reqId);
          if (!entry) return;
          pending.delete(msg.reqId);
          clearTimeout(entry.timer);
          if (msg.error) entry.reject(new Error(String(msg.error)));
          else entry.resolve(msg.state);
          return;
        }}
        if (msg.type === "state" && msg.state) {{
          for (const cb of listeners) {{ try {{ cb(msg.state); }} catch (_) {{}} }}
          return;
        }}
        if (msg.type === "focus" && msg.owner) {{
          for (const cb of focusListeners) {{ try {{ cb(msg.owner); }} catch (_) {{}} }}
        }}
      }};
      return {{
        invoke: (req) => new Promise((resolve, reject) => {{
          const reqId = `br_${{reqSeq++}}`;
          const timer = setTimeout(() => {{
            pending.delete(reqId);
            reject(new Error("内置浏览器响应超时"));
          }}, 12000);
          pending.set(reqId, {{ resolve, reject, timer }});
          try {{
            window.ipc.postMessage(JSON.stringify({{ type: "browser_invoke", reqId, request: req }}));
          }} catch (err) {{
            clearTimeout(timer);
            pending.delete(reqId);
            reject(err);
          }}
        }}),
        onFocusAddress: (cb) => {{
          focusListeners.add(cb);
          return () => focusListeners.delete(cb);
        }},
        onState: (cb) => {{
          listeners.add(cb);
          return () => listeners.delete(cb);
        }}
      }};
    }})()
  }};
}})();
"#
    )
}

fn create_jarvis_host(
    event_loop: &EventLoopWindowTarget<UserEvent>,
    main_window: &Window,
    web_context: &mut WebContext,
    proxy: &EventLoopProxy<UserEvent>,
    app_origin: &str,
    jarvis_url: &str,
    jarvis_bridge_js: &str,
    init_w: f64,
    init_h: f64,
) -> Result<(Window, WebView), Box<dyn std::error::Error>> {
    #[allow(unused_mut)]
    let mut jb = WindowBuilder::new()
        .with_title("Pi-Dive J.A.R.V.I.S.")
        .with_inner_size(LogicalSize::new(init_w, init_h))
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_resizable(false)
        .with_visible(false);
    #[cfg(windows)]
    {
        use tao::platform::windows::WindowBuilderExtWindows;
        jb = jb.with_skip_taskbar(true).with_undecorated_shadow(false);
    }
    let jarvis_window = jb.build(event_loop)?;
    #[cfg(windows)]
    {
        use tao::platform::windows::WindowExtWindows;
        exclude_window_from_capture(jarvis_window.hwnd());
    }

    if let Some(mon) = main_window
        .primary_monitor()
        .or_else(|| main_window.current_monitor())
    {
        let scale = mon.scale_factor();
        let msize = mon.size();
        let mpos = mon.position();
        let px_w = (init_w * scale).round() as i32;
        let px_h = (init_h * scale).round() as i32;
        let margin_x = (28.0 * scale).round() as i32;
        let margin_y = (76.0 * scale).round() as i32;
        let x = mpos.x + (msize.width as i32 - px_w - margin_x).max(16);
        let y = mpos.y + (msize.height as i32 - px_h - margin_y).max(16);
        jarvis_window.set_outer_position(PhysicalPosition::new(x, y));
    }

    let proxy_j_ipc = proxy.clone();
    let proxy_j_nav = proxy.clone();
    let j_origin = app_origin.to_string();
    let jarvis_webview = WebViewBuilder::with_web_context(web_context)
        .with_transparent(true)
        .with_background_color((0, 0, 0, 0))
        .with_url(jarvis_url)
        .with_initialization_script(jarvis_bridge_js)
        .with_navigation_handler(move |url| {
            if is_same_app_origin(&url, &j_origin)
                || url == "about:blank"
                || url.starts_with("blob:")
                || url.starts_with("data:")
            {
                true
            } else {
                if is_external_http_url(&url) {
                    let _ = proxy_j_nav.send_event(UserEvent::OpenExternal(url));
                }
                false
            }
        })
        .with_ipc_handler(move |req| {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(req.body()) {
                match val.get("type").and_then(|v| v.as_str()) {
                    Some("jarvis_visible") => {
                        let vis = val.get("visible").and_then(|v| v.as_bool()).unwrap_or(false);
                        let _ = proxy_j_ipc.send_event(UserEvent::JarvisSetVisible(vis));
                    }
                    Some("jarvis_resize") => {
                        if let (Some(w), Some(h)) = (
                            val.get("width").and_then(|v| v.as_f64()),
                            val.get("height").and_then(|v| v.as_f64()),
                        ) {
                            let _ = proxy_j_ipc.send_event(UserEvent::JarvisResize { width: w, height: h });
                        }
                    }
                    Some("jarvis_drag") => {
                        let _ = proxy_j_ipc.send_event(UserEvent::JarvisStartDrag);
                    }
                    Some("show_main") => {
                        let _ = proxy_j_ipc.send_event(UserEvent::ShowMainWindow);
                    }
                    _ => {}
                }
            }
        })
        .build(&jarvis_window)?;

    #[cfg(windows)]
    attach_mic_permission_handler(&jarvis_webview);

    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSWindowCollectionBehavior, NSWindowSharingType};
        use wry::WebViewExtMacOS;

        let ns_win = jarvis_webview.ns_window();
        ns_win.setSharingType(NSWindowSharingType::None);
        ns_win.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
    }

    Ok((jarvis_window, jarvis_webview))
}

fn main() {
    #[cfg(target_os = "macos")]
    enrich_macos_gui_path();

    let wait_pid = parse_wait_pid_arg();
    let data_dir = resolve_data_dir();
    init_logging(&data_dir);

    let crash_dir = data_dir.clone();
    std::panic::set_hook(Box::new(move |info| {
        let msg = format!("Pi-Wm 发生意外错误：{info}");
        let log_path = append_crash_log(&crash_dir, &msg);
        show_native_error_box(
            "Pi-Wm 运行异常",
            &format!(
                "Pi-Wm 遇到了意外问题已安全退出。\n\n错误摘要：{info}\n\n诊断日志已保存到：\n{}",
                log_path.display()
            ),
        );
    }));

    let Some(_single_instance) = acquire_single_instance_or_focus_existing(&data_dir, wait_pid)
    else {
        return;
    };

    if let Err(err) = run_app(data_dir.clone(), wait_pid.is_some()) {
        let err_str = err.to_string();
        let log_path = append_crash_log(&data_dir, &format!("Startup failure: {err_str}"));
        let lower = err_str.to_ascii_lowercase();
        let friendly = if cfg!(windows)
            && (lower.contains("webview") || lower.contains("edge") || lower.contains("0x80070002"))
        {
            format!(
                "Pi-Wm 启动失败：未检测到 Microsoft Edge WebView2 运行环境。\n\n请先安装 Microsoft Edge WebView2 Runtime 后重新打开本程序。\n\n技术详情：{err_str}\n日志位置：{}",
                log_path.display()
            )
        } else {
            format!(
                "Pi-Wm 启动失败：{err_str}\n\n请检查数据目录权限或关闭占用端口的程序后重试。\n日志位置：{}",
                log_path.display()
            )
        };
        show_native_error_box("Pi-Wm 启动失败", &friendly);
        std::process::exit(1);
    }
}

fn run_app(data_dir: PathBuf, wait_for_port: bool) -> Result<(), Box<dyn std::error::Error>> {
    let rt = Runtime::new()?;
    let (store, _recovery) = Store::open(&data_dir)?;
    let _ = store.ensure_default_workspace();
    let orch = Orchestrator::new(store);
    let orch_for_exit = orch.clone();
    let orch_for_updates = orch.clone();
    let shutdown = CancellationToken::new();

    let (_poller, _team_scheduler) = {
        let _enter = rt.enter();
        (
            orch.spawn_automation_poller(std::time::Duration::from_secs(15), shutdown.clone()),
            orch.spawn_team_scheduler(shutdown.clone()),
        )
    };

    let requested_port: Option<u16> = std::env::var("WUMING_RUST_PORT")
        .ok()
        .and_then(|s| s.parse().ok());
    let token = generate_auth_token();

    let (bound_addr, listener) = rt.block_on(async {
        let listener = match requested_port {
            Some(p) => TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], p))).await?,
            None => {
                let mut bound = None;
                let retries = if wait_for_port { 15 } else { 1 };
                for i in 0..retries {
                    if let Ok(l) = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 18923))).await
                    {
                        bound = Some(l);
                        break;
                    }
                    if i + 1 < retries {
                        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                    }
                }
                match bound {
                    Some(l) => l,
                    None => TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?,
                }
            }
        };
        let local = listener.local_addr()?;
        Ok::<(SocketAddr, TcpListener), std::io::Error>((local, listener))
    })?;

    let gateway_state = GatewayState::new(orch, token.clone(), bound_addr.port());
    let phone_for_exit = gateway_state.phone.clone();
    let router = wuming_gateway::build_router(gateway_state);
    rt.spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let app_url = format!("http://{bound_addr}/");
    let jarvis_url = format!("http://{bound_addr}/?jarvis_widget=1");
    let ws_url = format!("ws://{bound_addr}/api/ws");
    let bridge_js = build_desktop_bridge_script(&token, &ws_url, false);
    let jarvis_bridge_js = build_desktop_bridge_script(&token, &ws_url, true);

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    install_macos_menu_bar();
    let proxy = event_loop.create_proxy();

    let proxy_for_update_state = proxy.clone();
    let proxy_for_update_quit = proxy.clone();
    let desktop_updater = DesktopUpdater::from_runtime_env(
        data_dir.clone(),
        Arc::new(move |state| {
            let _ = proxy_for_update_state.send_event(UserEvent::UpdateState(state));
        }),
        Arc::new(move || orch_for_updates.update_activity_snapshot()),
        Arc::new(move || {
            let _ = proxy_for_update_quit.send_event(UserEvent::QuitForUpdate);
        }),
    );
    {
        let _enter = rt.enter();
        desktop_updater.spawn_background_scheduler(shutdown.clone());
    }
    let rt_handle_ipc = rt.handle().clone();
    let updater_for_ipc = desktop_updater.clone();

    let mut wb = WindowBuilder::new()
        .with_title("Pi-Wm")
        .with_inner_size(LogicalSize::new(1320.0, 860.0))
        .with_min_inner_size(LogicalSize::new(920.0, 620.0));
    #[cfg(windows)]
    {
        use tao::platform::windows::WindowBuilderExtWindows;
        wb = wb.with_decorations(false).with_undecorated_shadow(true);
    }
    if let Some(icon) = load_window_icon() {
        wb = wb.with_window_icon(Some(icon));
    }
    let window = wb.build(&event_loop)?;
    let main_window_id = window.id();

    let jarvis_init_w: f64 = 228.0;
    let jarvis_init_h: f64 = 232.0;
    let mut jarvis_host: Option<(Window, WebView)> = None;
    let mut jarvis_window_id: Option<WindowId> = None;

    let webview_data_dir = data_dir.join("webview2");
    let _ = std::fs::create_dir_all(&webview_data_dir);
    let mut web_context = WebContext::new(Some(webview_data_dir));

    let preview_data_dir = data_dir.join("webview2-preview");
    let _ = std::fs::create_dir_all(&preview_data_dir);
    let mut preview_web_context = WebContext::new(Some(preview_data_dir));
    let mut browser_preview = BrowserPreviewManager::new(UserEvent::BrowserEvent);

    let app_origin = format!("http://{bound_addr}");
    let proxy_ipc = proxy.clone();
    let proxy_new_window = proxy.clone();
    let proxy_nav = proxy.clone();
    let nav_origin = app_origin.clone();

    let init_size = window.inner_size();
    let main_webview = WebViewBuilder::with_web_context(&mut web_context)
        .with_bounds(Rect {
            position: WryPhysicalPosition::new(0, 0).into(),
            size: WryPhysicalSize::new(init_size.width, init_size.height).into(),
        })
        .with_background_color((247, 248, 246, 255))
        .with_url(&app_url)
        .with_initialization_script(&bridge_js)
        .with_new_window_req_handler(move |url| {
            if is_external_http_url(&url) {
                let _ = proxy_new_window.send_event(UserEvent::OpenExternal(url));
            }
            false
        })
        .with_navigation_handler(move |url| {
            if is_same_app_origin(&url, &nav_origin)
                || url == "about:blank"
                || url.starts_with("blob:")
                || url.starts_with("data:")
            {
                true
            } else {
                if is_external_http_url(&url) {
                    let _ = proxy_nav.send_event(UserEvent::OpenExternal(url));
                }
                false
            }
        })
        .with_ipc_handler(move |req| {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(req.body()) {
                match val.get("type").and_then(|v| v.as_str()) {
                    Some("theme") => {
                        if let Some(t) = val.get("theme").and_then(|v| v.as_str()) {
                            let _ = proxy_ipc.send_event(UserEvent::SetTheme(t.to_string()));
                        }
                    }
                    Some("external") => {
                        if let Some(u) = val.get("url").and_then(|v| v.as_str()) {
                            let _ = proxy_ipc.send_event(UserEvent::OpenExternal(u.to_string()));
                        }
                    }
                    Some("notify") => {
                        let _ = proxy_ipc.send_event(UserEvent::NotifyAttention);
                    }
                    Some("window_minimize") => {
                        let _ = proxy_ipc.send_event(UserEvent::WindowMinimize);
                    }
                    Some("window_toggle_maximize") => {
                        let _ = proxy_ipc.send_event(UserEvent::WindowToggleMaximize);
                    }
                    Some("window_close") => {
                        let _ = proxy_ipc.send_event(UserEvent::WindowClose);
                    }
                    Some("window_drag") => {
                        let _ = proxy_ipc.send_event(UserEvent::WindowStartDrag);
                    }
                    Some("window_resize") => {
                        let dir = match val.get("direction").and_then(|v| v.as_str()) {
                            Some("North") => Some(ResizeDirection::North),
                            Some("NorthWest") => Some(ResizeDirection::NorthWest),
                            Some("NorthEast") => Some(ResizeDirection::NorthEast),
                            _ => None,
                        };
                        if let Some(direction) = dir {
                            let _ = proxy_ipc.send_event(UserEvent::WindowStartResize(direction));
                        }
                    }
                    Some("window_sync_state") => {
                        let _ = proxy_ipc.send_event(UserEvent::WindowSyncState);
                    }
                    Some("window_system_menu") => {
                        let _ = proxy_ipc.send_event(UserEvent::WindowShowSystemMenu);
                    }
                    Some("jarvis_visible") => {
                        let vis = val.get("visible").and_then(|v| v.as_bool()).unwrap_or(false);
                        let _ = proxy_ipc.send_event(UserEvent::JarvisSetVisible(vis));
                    }
                    Some("jarvis_resize") => {
                        if let (Some(w), Some(h)) = (
                            val.get("width").and_then(|v| v.as_f64()),
                            val.get("height").and_then(|v| v.as_f64()),
                        ) {
                            let _ = proxy_ipc.send_event(UserEvent::JarvisResize { width: w, height: h });
                        }
                    }
                    Some("jarvis_drag") => {
                        let _ = proxy_ipc.send_event(UserEvent::JarvisStartDrag);
                    }
                    Some("show_main") => {
                        let _ = proxy_ipc.send_event(UserEvent::ShowMainWindow);
                    }
                    Some("browser_invoke") => {
                        if let Some(req_id) = val.get("reqId").and_then(|v| v.as_str()) {
                            let req_val = val.get("request").cloned().unwrap_or(serde_json::Value::Null);
                            match serde_json::from_value::<BrowserRequest>(req_val) {
                                Ok(request) => {
                                    let _ = proxy_ipc.send_event(UserEvent::BrowserInvoke {
                                        req_id: req_id.to_string(),
                                        request,
                                    });
                                }
                                Err(err) => {
                                    let _ = proxy_ipc.send_event(UserEvent::BrowserInvokeError {
                                        req_id: req_id.to_string(),
                                        error: format!("无效的浏览器请求参数：{err}"),
                                    });
                                }
                            }
                        }
                    }
                    Some("updates_invoke") => {
                        if let (Some(req_id), Some(action)) = (
                            val.get("reqId").and_then(|v| v.as_str()),
                            val.get("action").and_then(|v| v.as_str()),
                        ) {
                            let req_id = req_id.to_string();
                            let action = action.to_string();
                            let value = val.get("value").and_then(|v| v.as_bool());
                            let upd = updater_for_ipc.clone();
                            let prx = proxy_ipc.clone();
                            rt_handle_ipc.spawn(async move {
                                match upd.dispatch(&action, value).await {
                                    Ok(state) => {
                                        let _ = prx.send_event(UserEvent::UpdateReply {
                                            req_id,
                                            state: Some(state),
                                            error: None,
                                        });
                                    }
                                    Err(err) => {
                                        let _ = prx.send_event(UserEvent::UpdateReply {
                                            req_id,
                                            state: None,
                                            error: Some(err),
                                        });
                                    }
                                }
                            });
                        }
                    }
                    _ => {}
                }
            }
        })
        .build_as_child(&window)?;

    #[cfg(windows)]
    {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2File, ICoreWebView2FileSystemHandle,
            ICoreWebView2WebMessageReceivedEventArgs2,
        };
        use webview2_com::{take_pwstr, WebMessageReceivedEventHandler};
        use windows_core::{Interface, HSTRING, PWSTR};
        use wry::WebViewExtWindows;

        attach_mic_permission_handler(&main_webview);

        // Resolve native filesystem paths for dropped folders/files sent via WebView2
        // `chrome.webview.postMessageWithAdditionalObjects`, keeping HTML5 drag-and-drop intact.
        let drop_origin = app_origin.clone();
        let main_controller = main_webview.controller();
        unsafe {
            if let Ok(core) = main_controller.CoreWebView2() {
                let mut msg_token = 0i64;
                let _ = core.add_WebMessageReceived(
                    &WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
                        let (Some(webview), Some(args)) = (sender, args) else {
                            return Ok(());
                        };
                        let mut source_pwstr = PWSTR::null();
                        if args.Source(&mut source_pwstr).is_err() {
                            return Ok(());
                        }
                        let source_url = take_pwstr(source_pwstr);
                        if !is_same_app_origin(&source_url, &drop_origin) {
                            return Ok(());
                        }
                        let mut raw_msg = PWSTR::null();
                        if args.TryGetWebMessageAsString(&mut raw_msg).is_err() {
                            return Ok(());
                        }
                        let msg_text = take_pwstr(raw_msg);
                        let Ok(val) = serde_json::from_str::<serde_json::Value>(&msg_text) else {
                            return Ok(());
                        };
                        if val.get("type").and_then(|v| v.as_str()) != Some("resolve_drop_path") {
                            return Ok(());
                        }
                        let Some(req_id) = val.get("reqId").and_then(|v| v.as_str()) else {
                            return Ok(());
                        };
                        let mut resolved_path: Option<String> = None;
                        if let Ok(args2) = args.cast::<ICoreWebView2WebMessageReceivedEventArgs2>() {
                            if let Ok(collection) = args2.AdditionalObjects() {
                                let mut count = 0u32;
                                if collection.Count(&mut count).is_ok() {
                                    for i in 0..count {
                                        let Ok(obj) = collection.GetValueAtIndex(i) else {
                                            continue;
                                        };
                                        if let Ok(handle) =
                                            obj.cast::<ICoreWebView2FileSystemHandle>()
                                        {
                                            let mut p = PWSTR::null();
                                            if handle.Path(&mut p).is_ok() {
                                                let s = take_pwstr(p);
                                                if !s.trim().is_empty() {
                                                    resolved_path = Some(s);
                                                    break;
                                                }
                                            }
                                        }
                                        if let Ok(file) = obj.cast::<ICoreWebView2File>() {
                                            let mut p = PWSTR::null();
                                            if file.Path(&mut p).is_ok() {
                                                let s = take_pwstr(p);
                                                if !s.trim().is_empty() {
                                                    resolved_path = Some(s);
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        let payload = serde_json::json!({
                            "type": "resolve_drop_path_result",
                            "reqId": req_id,
                            "path": resolved_path,
                        })
                        .to_string();
                        let hjson = HSTRING::from(payload);
                        let _ = webview.PostWebMessageAsJson(&hjson);
                        Ok(())
                    })),
                    &mut msg_token,
                );
            }
        }
    }

    let mut applied_theme: Option<String> = None;
    let mut last_maximized = window.is_maximized();
    let mut jarvis_cur_w = jarvis_init_w;
    let mut jarvis_cur_h = jarvis_init_h;

    let event_proxy = proxy.clone();
    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Resized(size),
                ..
            } if window_id == main_window_id => {
                if size.width > 0 && size.height > 0 {
                    let _ = main_webview.set_bounds(Rect {
                        position: WryPhysicalPosition::new(0, 0).into(),
                        size: WryPhysicalSize::new(size.width, size.height).into(),
                    });
                    let now_maximized = window.is_maximized();
                    if now_maximized != last_maximized {
                        last_maximized = now_maximized;
                        dispatch_window_state(&main_webview, now_maximized);
                    }
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::ScaleFactorChanged { new_inner_size, .. },
                ..
            } if window_id == main_window_id => {
                if new_inner_size.width > 0 && new_inner_size.height > 0 {
                    let _ = main_webview.set_bounds(Rect {
                        position: WryPhysicalPosition::new(0, 0).into(),
                        size: WryPhysicalSize::new(new_inner_size.width, new_inner_size.height)
                            .into(),
                    });
                    let now_maximized = window.is_maximized();
                    if now_maximized != last_maximized {
                        last_maximized = now_maximized;
                        dispatch_window_state(&main_webview, now_maximized);
                    }
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Moved(_),
                ..
            } if window_id == main_window_id => {
                #[cfg(windows)]
                {
                    use wry::WebViewExtWindows;
                    unsafe {
                        let _ = main_webview
                            .controller()
                            .NotifyParentWindowPositionChanged();
                    }
                }
                browser_preview.notify_parent_moved();
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if jarvis_window_id == Some(window_id) {
                    if let Some((jw, _)) = &jarvis_host {
                        jw.set_visible(false);
                    }
                } else if window_id == main_window_id {
                    browser_preview.hide_all();
                    shutdown.cancel();
                    orch_for_exit.shutdown();
                    phone_for_exit.close_sync();
                    if let Some((jw, _)) = &jarvis_host {
                        jw.set_visible(false);
                    }
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::BrowserInvokeError { req_id, error }) => {
                dispatch_browser_message(
                    &main_webview,
                    serde_json::json!({
                        "type": "reply",
                        "reqId": req_id,
                        "error": error,
                    }),
                );
            }
            Event::UserEvent(UserEvent::BrowserInvoke { req_id, request }) => {
                match browser_preview.handle_invoke(
                    &window,
                    &mut preview_web_context,
                    &event_proxy,
                    request,
                    |url| {
                        if is_external_http_url(url) {
                            open_external_url(url);
                        }
                    },
                ) {
                    Ok(state) => {
                        dispatch_browser_message(
                            &main_webview,
                            serde_json::json!({
                                "type": "reply",
                                "reqId": req_id,
                                "state": state,
                            }),
                        );
                    }
                    Err(error) => {
                        dispatch_browser_message(
                            &main_webview,
                            serde_json::json!({
                                "type": "reply",
                                "reqId": req_id,
                                "error": error,
                            }),
                        );
                    }
                }
            }
            Event::UserEvent(UserEvent::BrowserEvent(tab_event)) => {
                let outcome = browser_preview.handle_tab_event(
                    &window,
                    &mut preview_web_context,
                    &event_proxy,
                    tab_event,
                );
                if let Some(state) = outcome.state {
                    dispatch_browser_state(&main_webview, &state);
                }
                if let Some((workspace_id, session_id)) = outcome.focus_owner {
                    let _ = main_webview.focus();
                    dispatch_browser_message(
                        &main_webview,
                        serde_json::json!({
                            "type": "focus",
                            "owner": {
                                "workspaceId": workspace_id,
                                "sessionId": session_id,
                            },
                        }),
                    );
                }
            }
            Event::UserEvent(UserEvent::SetTheme(theme)) => {
                if applied_theme.as_deref() != Some(theme.as_str()) {
                    applied_theme = Some(theme.clone());
                    let t = if theme == "dark" {
                        Some(Theme::Dark)
                    } else {
                        Some(Theme::Light)
                    };
                    window.set_theme(t);
                }
            }
            Event::UserEvent(UserEvent::NotifyAttention) => {
                if !window.is_focused() {
                    window.request_user_attention(Some(UserAttentionType::Informational));
                }
            }
            Event::UserEvent(UserEvent::WindowMinimize) => {
                window.set_minimized(true);
            }
            Event::UserEvent(UserEvent::WindowToggleMaximize) => {
                let next = !window.is_maximized();
                window.set_maximized(next);
                let now_maximized = window.is_maximized();
                if now_maximized != last_maximized {
                    last_maximized = now_maximized;
                    dispatch_window_state(&main_webview, now_maximized);
                }
            }
            Event::UserEvent(UserEvent::WindowClose) => {
                browser_preview.hide_all();
                shutdown.cancel();
                orch_for_exit.shutdown();
                phone_for_exit.close_sync();
                if let Some((jw, _)) = &jarvis_host {
                    jw.set_visible(false);
                }
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::WindowStartDrag) => {
                let _ = window.drag_window();
            }
            Event::UserEvent(UserEvent::WindowStartResize(direction)) => {
                if !window.is_maximized() {
                    let _ = window.drag_resize_window(direction);
                }
            }
            Event::UserEvent(UserEvent::WindowSyncState) => {
                let now_maximized = window.is_maximized();
                last_maximized = now_maximized;
                dispatch_window_state(&main_webview, now_maximized);
            }
            Event::UserEvent(UserEvent::WindowShowSystemMenu) => {
                #[cfg(windows)]
                show_window_system_menu(&window);
            }
            Event::UserEvent(UserEvent::OpenExternal(url)) => {
                if is_external_http_url(&url) {
                    open_external_url(&url);
                }
            }
            Event::UserEvent(UserEvent::JarvisSetVisible(vis)) => {
                if vis && jarvis_host.is_none() {
                    match create_jarvis_host(
                        target,
                        &window,
                        &mut web_context,
                        &event_proxy,
                        &app_origin,
                        &jarvis_url,
                        &jarvis_bridge_js,
                        jarvis_init_w,
                        jarvis_init_h,
                    ) {
                        Ok((jw, jwv)) => {
                            jarvis_window_id = Some(jw.id());
                            jarvis_host = Some((jw, jwv));
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "failed to lazily create Jarvis window");
                        }
                    }
                }
                if let Some((jw, _)) = &jarvis_host {
                    jw.set_visible(vis);
                    if vis {
                        jw.set_always_on_top(true);
                    }
                }
            }
            Event::UserEvent(UserEvent::JarvisResize { width, height }) => {
                let Some((jw, _)) = &jarvis_host else {
                    return;
                };
                let target_w = width.clamp(160.0, 520.0);
                let target_h = height.clamp(180.0, 620.0);
                if (target_w - jarvis_cur_w).abs() > 1.0 || (target_h - jarvis_cur_h).abs() > 1.0 {
                    let scale = jw.scale_factor();
                    let dw = ((target_w - jarvis_cur_w) * scale).round() as i32;
                    let dh = ((target_h - jarvis_cur_h) * scale).round() as i32;
                    if let Ok(cur_pos) = jw.outer_position() {
                        let (min_x, min_y) = jw
                            .current_monitor()
                            .or_else(|| jw.primary_monitor())
                            .map(|m| (m.position().x + 8, m.position().y + 8))
                            .unwrap_or((8, 8));
                        let nx = (cur_pos.x - dw).max(min_x);
                        let ny = (cur_pos.y - dh).max(min_y);
                        jw.set_outer_position(PhysicalPosition::new(nx, ny));
                    }
                    jw.set_inner_size(LogicalSize::new(target_w, target_h));
                    jarvis_cur_w = target_w;
                    jarvis_cur_h = target_h;
                }
            }
            Event::UserEvent(UserEvent::JarvisStartDrag) => {
                if let Some((jw, _)) = &jarvis_host {
                    let _ = jw.drag_window();
                }
            }
            Event::UserEvent(UserEvent::ShowMainWindow) => {
                window.set_minimized(false);
                window.set_visible(true);
                window.set_focus();
            }
            Event::UserEvent(UserEvent::UpdateState(state)) => {
                dispatch_update_message(
                    &main_webview,
                    serde_json::json!({
                        "type": "state",
                        "state": state,
                    }),
                );
            }
            Event::UserEvent(UserEvent::UpdateReply {
                req_id,
                state,
                error,
            }) => {
                dispatch_update_message(
                    &main_webview,
                    serde_json::json!({
                        "type": "reply",
                        "reqId": req_id,
                        "state": state,
                        "error": error,
                    }),
                );
            }
            Event::UserEvent(UserEvent::QuitForUpdate) => {
                browser_preview.hide_all();
                shutdown.cancel();
                orch_for_exit.shutdown();
                phone_for_exit.close_sync();
                if let Some((jw, _)) = &jarvis_host {
                    jw.set_visible(false);
                }
                window.set_visible(false);
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}
