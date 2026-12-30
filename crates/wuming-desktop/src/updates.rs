use chrono::Utc;
use futures::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
#[cfg(windows)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use url::Url;
use wuming_orchestrator::UpdateActivitySnapshot;

pub const DEFAULT_UPDATE_REPOSITORY: &str = "333-wg/pi-wm";
const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
const DEFAULT_GITHUB_WEB_BASE: &str = "https://github.com";
const MAX_RELEASE_NOTES_BYTES: usize = 32_000;
const MAX_SHA256_MANIFEST_BYTES: usize = 512 * 1024;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(150);
const DEFER_DURATION_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    WindowsInstalled,
    WindowsPortable,
    MacOsAppBundle,
    Unsupported,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateActivityCounts {
    #[serde(skip_serializing_if = "is_zero")]
    pub terminals: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub running: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub queued: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub goals: usize,
}

fn is_zero(v: &usize) -> bool {
    *v == 0
}

impl From<UpdateActivitySnapshot> for UpdateActivityCounts {
    fn from(snap: UpdateActivitySnapshot) -> Self {
        Self {
            terminals: snap.terminals,
            running: snap.running,
            queued: snap.queued,
            goals: snap.goals,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopUpdateState {
    pub revision: u64,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    pub current_version: String,
    pub platform: String,
    pub arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<i64>,
    pub auto_check: bool,
    pub deferred_until: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_version: Option<String>,
    pub progress: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transferred: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_per_second: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_unknown: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<UpdateActivityCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_action: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdatePreferences {
    #[serde(default = "default_auto_check")]
    auto_check: bool,
    #[serde(default)]
    deferred_until: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skipped_version: Option<String>,
}

fn default_auto_check() -> bool {
    true
}

impl Default for UpdatePreferences {
    fn default() -> Self {
        Self {
            auto_check: true,
            deferred_until: 0,
            skipped_version: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Debug, Clone)]
struct CandidateRelease {
    version: String,
    asset_name: String,
    asset_url: String,
    asset_size: u64,
    asset_digest_sha256: Option<String>,
    sha256_url: Option<String>,
    install_kind: InstallKind,
}

#[derive(Debug, Clone)]
struct DownloadedUpdate {
    version: String,
    file_path: PathBuf,
    expected_sha256: String,
    install_kind: InstallKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveOp {
    None,
    Checking,
    Downloading,
    Installing,
}

struct UpdaterInner {
    state: DesktopUpdateState,
    op: ActiveOp,
    candidate: Option<CandidateRelease>,
    downloaded: Option<DownloadedUpdate>,
    download_cancel: Option<CancellationToken>,
    cancelling_download: bool,
}

pub type StateCallback = Arc<dyn Fn(DesktopUpdateState) + Send + Sync>;
pub type ActivityFn = Arc<dyn Fn() -> UpdateActivitySnapshot + Send + Sync>;
pub type ConfirmFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type LaunchInstallerFn =
    Arc<dyn Fn(&Path, InstallKind, &str) -> Result<(), &'static str> + Send + Sync>;
pub type QuitFn = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct DesktopUpdater {
    inner: Arc<Mutex<UpdaterInner>>,
    data_dir: PathBuf,
    prefs_path: PathBuf,
    api_base: String,
    web_base: Option<String>,
    allow_insecure_local: bool,
    install_kind: InstallKind,
    on_state: StateCallback,
    activity_fn: ActivityFn,
    confirm_fn: ConfirmFn,
    launch_installer_fn: LaunchInstallerFn,
    on_quit: QuitFn,
}

pub struct DesktopUpdaterConfig {
    pub data_dir: PathBuf,
    pub current_version: String,
    pub platform: String,
    pub arch: String,
    pub install_kind: InstallKind,
    pub repository: Option<String>,
    pub api_base: String,
    pub web_base: Option<String>,
    pub allow_insecure_local: bool,
    pub on_state: StateCallback,
    pub activity_fn: ActivityFn,
    pub confirm_fn: ConfirmFn,
    pub launch_installer_fn: LaunchInstallerFn,
    pub on_quit: QuitFn,
}

pub fn current_platform_label() -> &'static str {
    #[cfg(windows)]
    {
        "win32"
    }
    #[cfg(target_os = "macos")]
    {
        "macOS"
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        std::env::consts::OS
    }
}

pub fn current_arch_label() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

pub fn is_valid_github_repo(value: &str) -> bool {
    let Some((owner, repo)) = value.split_once('/') else {
        return false;
    };
    if repo.contains('/') || owner.is_empty() || repo.is_empty() {
        return false;
    }
    if owner.len() > 39 || repo.len() > 100 {
        return false;
    }
    let owner_bytes = owner.as_bytes();
    if !owner_bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !owner_bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        || !owner_bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        return false;
    }
    if repo == "." || repo == ".." {
        return false;
    }
    repo.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub fn resolve_update_repository(
    runtime_override: Option<&str>,
    compile_override: Option<&str>,
) -> Option<String> {
    let raw = runtime_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| compile_override.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or(DEFAULT_UPDATE_REPOSITORY);
    if raw.eq_ignore_ascii_case("disabled") {
        return None;
    }
    if is_valid_github_repo(raw) {
        Some(raw.to_string())
    } else {
        tracing::warn!(repo = raw, "ignoring invalid WUMING_UPDATE_REPOSITORY value");
        None
    }
}

pub fn parse_stable_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    let no_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let main = no_v.split('+').next().unwrap_or(no_v);
    if main.contains('-') {
        return None;
    }
    let mut parts = main.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn detect_install_kind() -> InstallKind {
    #[cfg(windows)]
    {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                if dir.join("Uninstall Pi-Wm.exe").is_file() {
                    return InstallKind::WindowsInstalled;
                }
                if let Some(reg_dir) = read_windows_install_dir_from_registry() {
                    if paths_equal_case_insensitive(dir, Path::new(&reg_dir)) {
                        return InstallKind::WindowsInstalled;
                    }
                }
            }
        }
        if current_arch_label() == "x64" {
            return InstallKind::WindowsPortable;
        }
        InstallKind::Unsupported
    }
    #[cfg(target_os = "macos")]
    {
        if matches!(current_arch_label(), "arm64" | "x64") {
            return InstallKind::MacOsAppBundle;
        }
        InstallKind::Unsupported
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        InstallKind::Unsupported
    }
}

#[cfg(windows)]
fn paths_equal_case_insensitive(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.canonicalize()
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

#[cfg(windows)]
fn read_windows_install_dir_from_registry() -> Option<String> {
    read_hkcu_reg_sz(r"Software\Pi-Wm", "InstallDir")
}

#[cfg(windows)]
fn read_hkcu_reg_sz(subkey: &str, value_name: &str) -> Option<String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            hkey: isize,
            lp_sub_key: *const u16,
            lp_value: *const u16,
            dw_flags: u32,
            pdw_type: *mut u32,
            pv_data: *mut std::ffi::c_void,
            pcb_data: *mut u32,
        ) -> i32;
    }

    const HKEY_CURRENT_USER: isize = -2147483647; // 0x80000001
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;

    let subkey_w: Vec<u16> = OsStr::new(subkey).encode_wide().chain(Some(0)).collect();
    let val_w: Vec<u16> = OsStr::new(value_name)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut buf = vec![0u16; 1024];
    let mut byte_len = (buf.len() * std::mem::size_of::<u16>()) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            val_w.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut byte_len,
        )
    };
    if rc != 0 || byte_len < 2 {
        return None;
    }
    let u16_len = (byte_len as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..u16_len])
        .trim_end_matches('\0')
        .trim()
        .to_string();
    if s.is_empty() { None } else { Some(s) }
}

#[cfg(windows)]
fn read_hkcu_reg_dword(subkey: &str, value_name: &str) -> Option<u32> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            hkey: isize,
            lp_sub_key: *const u16,
            lp_value: *const u16,
            dw_flags: u32,
            pdw_type: *mut u32,
            pv_data: *mut std::ffi::c_void,
            pcb_data: *mut u32,
        ) -> i32;
    }

    const HKEY_CURRENT_USER: isize = -2147483647;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;

    let subkey_w: Vec<u16> = OsStr::new(subkey).encode_wide().chain(Some(0)).collect();
    let val_w: Vec<u16> = OsStr::new(value_name)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut val: u32 = 0;
    let mut byte_len: u32 = std::mem::size_of::<u32>() as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            val_w.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut val as *mut u32).cast(),
            &mut byte_len,
        )
    };
    if rc == 0 { Some(val) } else { None }
}

fn parse_proxy_url(raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut chosen = trimmed;
    if trimmed.contains('=') && !trimmed.contains("://") {
        let mut https_entry = None;
        let mut http_entry = None;
        for part in trimmed.split(';') {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            match k.trim().to_ascii_lowercase().as_str() {
                "https" => https_entry = Some(v.trim()),
                "http" => http_entry = Some(v.trim()),
                _ => {}
            }
        }
        chosen = https_entry.or(http_entry)?;
    }
    let with_scheme = if chosen.contains("://") {
        chosen.to_string()
    } else {
        format!("http://{chosen}")
    };
    let parsed = Url::parse(&with_scheme).ok()?;
    if matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") {
        Some(parsed)
    } else {
        None
    }
}

fn detect_system_proxy() -> Option<Url> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            if let Some(u) = parse_proxy_url(&val) {
                return Some(u);
            }
        }
    }
    #[cfg(windows)]
    {
        const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
        if read_hkcu_reg_dword(KEY, "ProxyEnable") == Some(1) {
            if let Some(srv) = read_hkcu_reg_sz(KEY, "ProxyServer") {
                if let Some(u) = parse_proxy_url(&srv) {
                    return Some(u);
                }
            }
        }
    }
    None
}

fn build_http_client(
    connect_timeout: Duration,
    total_timeout: Option<Duration>,
    bypass_proxy: bool,
) -> Result<Client, &'static str> {
    let mut builder = Client::builder()
        .connect_timeout(connect_timeout)
        .read_timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::limited(10));
    if let Some(t) = total_timeout {
        builder = builder.timeout(t);
    }
    if bypass_proxy {
        builder = builder.no_proxy();
    } else if let Some(proxy_url) = detect_system_proxy() {
        if let Ok(p) = reqwest::Proxy::all(proxy_url.as_str()) {
            builder = builder.proxy(p);
        }
    }
    builder.build().map_err(|_| "network")
}

fn is_localhost_url(raw: &str) -> bool {
    Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "127.0.0.1" || h == "localhost" || h == "::1" || h == "[::1]")
}

pub fn is_trusted_download_url(raw: &str, api_base: &str, allow_insecure_local: bool) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    let Some(host) = url.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    if allow_insecure_local {
        if let Ok(base) = Url::parse(api_base) {
            if base.host_str().map(|h| h.to_ascii_lowercase()) == Some(host.clone())
                && is_localhost_url(api_base)
            {
                return matches!(url.scheme(), "http" | "https");
            }
        }
    }
    if url.scheme() != "https" {
        return false;
    }
    matches!(
        host.as_str(),
        "github.com"
            | "api.github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
            | "codeload.github.com"
    ) || host.ends_with(".githubusercontent.com")
}

fn extract_sha256_digest(digest: Option<&str>) -> Option<String> {
    let raw = digest?.trim();
    let hex_part = raw
        .strip_prefix("sha256:")
        .or_else(|| raw.strip_prefix("SHA256:"))?;
    normalize_sha256_hex(hex_part)
}

fn normalize_sha256_hex(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

pub fn parse_sha256_manifest(content: &str, target_filename: &str) -> Option<String> {
    let target_name = Path::new(target_filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(target_filename);
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut iter = line.split_whitespace();
        let Some(hash_candidate) = iter.next() else {
            continue;
        };
        let Some(normalized) = normalize_sha256_hex(hash_candidate) else {
            continue;
        };
        let rest = line[hash_candidate.len()..].trim();
        let cleaned = rest
            .trim_start_matches('*')
            .trim_start_matches("./")
            .trim_start_matches(".\\");
        let entry_name = Path::new(cleaned)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(cleaned);
        if entry_name.eq_ignore_ascii_case(target_name) {
            return Some(normalized);
        }
    }
    None
}

fn select_release_asset<'a>(
    assets: &'a [GithubAsset],
    platform: &str,
    arch: &str,
    preferred_kind: InstallKind,
) -> Option<(&'a GithubAsset, Option<&'a GithubAsset>, InstallKind)> {
    let find_sha = |needles: &[&str]| {
        assets.iter().find(|a| {
            let low = a.name.to_ascii_lowercase();
            low.ends_with(".sha256") && needles.iter().all(|n| low.contains(n))
        })
    };

    match (platform, arch) {
        ("win32", "x64") => {
            let setup = assets.iter().find(|a| {
                let low = a.name.to_ascii_lowercase();
                low.ends_with(".exe") && low.contains("setup") && low.contains("x64")
            });
            let portable = assets.iter().find(|a| {
                let low = a.name.to_ascii_lowercase();
                low.ends_with(".zip")
                    && low.contains("windows")
                    && low.contains("x64")
                    && low.contains("portable")
            });
            let sha = find_sha(&["windows", "x64"]).or_else(|| find_sha(&["x64"]));
            match preferred_kind {
                InstallKind::WindowsPortable => {
                    if let Some(p) = portable {
                        Some((p, sha, InstallKind::WindowsPortable))
                    } else {
                        setup.map(|s| (s, sha, InstallKind::WindowsInstalled))
                    }
                }
                _ => {
                    if let Some(s) = setup {
                        Some((s, sha, InstallKind::WindowsInstalled))
                    } else {
                        portable.map(|p| (p, sha, InstallKind::WindowsPortable))
                    }
                }
            }
        }
        ("macOS", "arm64") => {
            let zip = assets.iter().find(|a| {
                let low = a.name.to_ascii_lowercase();
                low.ends_with(".zip")
                    && low.contains("mac")
                    && (low.contains("arm64") || low.contains("aarch64"))
            })?;
            let sha = find_sha(&["mac", "arm64"]).or_else(|| find_sha(&["mac", "aarch64"]));
            Some((zip, sha, InstallKind::MacOsAppBundle))
        }
        ("macOS", "x64") => {
            let zip = assets.iter().find(|a| {
                let low = a.name.to_ascii_lowercase();
                low.ends_with(".zip")
                    && low.contains("mac")
                    && (low.contains("x64") || low.contains("x86_64"))
            })?;
            let sha = find_sha(&["mac", "x64"]).or_else(|| find_sha(&["mac", "x86_64"]));
            Some((zip, sha, InstallKind::MacOsAppBundle))
        }
        _ => None,
    }
}

fn sanitize_asset_filename(name: &str) -> Option<String> {
    let base = Path::new(name).file_name()?.to_str()?.trim();
    if base.is_empty() || base == "." || base == ".." || base.contains(['/', '\\', '\0']) {
        return None;
    }
    Some(base.to_string())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "timeout"
    } else {
        "network"
    }
}

fn classify_io_error(err: &std::io::Error) -> &'static str {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return "permission";
    }
    // Windows ERROR_DISK_FULL (112) / ERROR_HANDLE_DISK_FULL (39), Unix ENOSPC (28) / EDQUOT (122)
    if matches!(err.raw_os_error(), Some(28 | 39 | 112 | 122)) {
        return "disk";
    }
    let lower = err.to_string().to_ascii_lowercase();
    if lower.contains("no space") || lower.contains("disk full") {
        return "disk";
    }
    if lower.contains("access is denied") || lower.contains("permission denied") {
        return "permission";
    }
    "permission"
}

fn compute_file_sha256(path: &Path) -> Result<String, &'static str> {
    let mut file = File::open(path).map_err(|e| classify_io_error(&e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf).map_err(|e| classify_io_error(&e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn read_preferences(path: &Path) -> UpdatePreferences {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<UpdatePreferences>(&raw).ok())
        .unwrap_or_default()
}

fn save_preferences(path: &Path, prefs: &UpdatePreferences) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_string_pretty(prefs).map_err(|e| e.to_string())?;
    fs::write(&tmp, data).map_err(|e| e.to_string())?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn default_confirm_install(next_version: &str) -> bool {
    #[cfg(windows)]
    {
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
        const MB_YESNO: u32 = 0x0000_0004;
        const MB_ICONQUESTION: u32 = 0x0000_0020;
        const MB_DEFBUTTON1: u32 = 0x0000_0000;
        const MB_SETFOREGROUND: u32 = 0x0001_0000;
        const IDYES: i32 = 6;

        let msg = format!(
            "确定现在重启并安装 Pi-Wm v{next_version} 吗？\n\nPi-Wm 将安全关闭本地服务，安装完成后自动重新打开新版（所有聊天记录和配置都会完整保留）。"
        );
        let text_w: Vec<u16> = OsStr::new(&msg).encode_wide().chain(Some(0)).collect();
        let title_w: Vec<u16> = OsStr::new("Pi-Wm 更新").encode_wide().chain(Some(0)).collect();
        let res = unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text_w.as_ptr(),
                title_w.as_ptr(),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON1 | MB_SETFOREGROUND,
            )
        };
        res == IDYES
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display dialog \"确定现在重启并安装 Pi-Wm v{} 吗？\\n\\nPi-Wm 将安全关闭本地服务，更新完成后自动重新打开新版（聊天记录和配置均会保留）。\" with title \"Pi-Wm 更新\" buttons {{\"稍后\", \"重启并安装\"}} default button \"重启并安装\" cancel button \"稍后\"",
            next_version.replace('"', "")
        );
        std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = next_version;
        false
    }
}

pub fn default_launch_installer(
    file_path: &Path,
    kind: InstallKind,
    version: &str,
) -> Result<(), &'static str> {
    #[cfg(windows)]
    {
        launch_windows_installer(file_path, kind, version)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = kind;
        launch_macos_updater(file_path, version)
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = (file_path, kind, version);
        Err("install")
    }
}

#[cfg(windows)]
fn ps_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(windows)]
fn write_utf8_bom_script(path: &Path, body: &str) -> Result<(), &'static str> {
    let mut f = File::create(path).map_err(|e| classify_io_error(&e))?;
    f.write_all(&[0xEF, 0xBB, 0xBF])
        .map_err(|e| classify_io_error(&e))?;
    f.write_all(body.as_bytes())
        .map_err(|e| classify_io_error(&e))?;
    f.flush().map_err(|e| classify_io_error(&e))?;
    Ok(())
}

#[cfg(windows)]
fn launch_windows_installer(
    file_path: &Path,
    kind: InstallKind,
    version: &str,
) -> Result<(), &'static str> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let current_exe = std::env::current_exe().map_err(|_| "install")?;
    let install_dir = current_exe.parent().ok_or("install")?;
    let install_dir_str = install_dir
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .trim_end_matches('\\')
        .to_string();
    let installer_str = file_path
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    let updates_dir = file_path.parent().ok_or("install")?;
    let old_pid = std::process::id();

    let script_path = updates_dir.join(format!("apply-update-{old_pid}.ps1"));

    match kind {
        InstallKind::WindowsInstalled => {
            let script = format!(
                r#"$ErrorActionPreference = 'Stop'
$OldPid = {old_pid}
$InstallerPath = {installer_q}
$InstallDir = {install_dir_q}
$SelfScript = $MyInvocation.MyCommand.Path

for ($i = 0; $i -lt 160; $i++) {{
    if (-not (Get-Process -Id $OldPid -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 150
}}
Start-Sleep -Milliseconds 400

$argLine = "/S /D=" + $InstallDir
$proc = Start-Process -FilePath $InstallerPath -ArgumentList $argLine -Wait -PassThru
if ($proc.ExitCode -eq 0) {{
    $exePath = Join-Path $InstallDir 'wuming-desktop.exe'
    if (Test-Path -LiteralPath $exePath) {{
        Start-Process -FilePath $exePath -ArgumentList @('--wait-pid', "$OldPid")
    }}
    Start-Sleep -Milliseconds 800
    Remove-Item -LiteralPath $InstallerPath -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $SelfScript -Force -ErrorAction SilentlyContinue
}} else {{
    # Silent upgrade was blocked or failed; fall back to interactive installer so the user isn't stranded.
    Start-Process -FilePath $InstallerPath
    Remove-Item -LiteralPath $SelfScript -Force -ErrorAction SilentlyContinue
}}
"#,
                old_pid = old_pid,
                installer_q = ps_single_quote(&installer_str),
                install_dir_q = ps_single_quote(&install_dir_str),
            );
            write_utf8_bom_script(&script_path, &script)?;
        }
        InstallKind::WindowsPortable => {
            let staging_root = updates_dir.join(format!("staging-{version}-{old_pid}"));
            let _ = fs::remove_dir_all(&staging_root);
            fs::create_dir_all(&staging_root).map_err(|e| classify_io_error(&e))?;
            let staging_str = staging_root
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string();

            let expand_cmd = format!(
                "Expand-Archive -LiteralPath {} -DestinationPath {} -Force",
                ps_single_quote(&installer_str),
                ps_single_quote(&staging_str)
            );
            let expand_status = Command::new("powershell.exe")
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &expand_cmd])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|_| "install")?;
            if !expand_status.success() {
                let _ = fs::remove_dir_all(&staging_root);
                return Err("install");
            }

            let payload_dir = locate_extracted_dir_with_file(&staging_root, "wuming-desktop.exe")
                .ok_or_else(|| {
                    let _ = fs::remove_dir_all(&staging_root);
                    "metadata"
                })?;
            let payload_str = payload_dir
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string();

            let script = format!(
                r#"$ErrorActionPreference = 'Stop'
$OldPid = {old_pid}
$PayloadDir = {payload_q}
$StagingRoot = {staging_q}
$ZipPath = {zip_q}
$InstallDir = {install_dir_q}
$SelfScript = $MyInvocation.MyCommand.Path

for ($i = 0; $i -lt 160; $i++) {{
    if (-not (Get-Process -Id $OldPid -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 150
}}
Start-Sleep -Milliseconds 400

$targetExe = Join-Path $InstallDir 'wuming-desktop.exe'
$backupExe = Join-Path $InstallDir 'wuming-desktop.exe.bak'
$copied = $false

for ($attempt = 0; $attempt -lt 8; $attempt++) {{
    try {{
        if (Test-Path -LiteralPath $targetExe) {{
            Copy-Item -LiteralPath $targetExe -Destination $backupExe -Force
        }}
        Copy-Item -Path (Join-Path $PayloadDir '*') -Destination $InstallDir -Recurse -Force
        $copied = $true
        break
    }} catch {{
        Start-Sleep -Milliseconds 500
    }}
}}

if (-not $copied -and (Test-Path -LiteralPath $backupExe)) {{
    Move-Item -LiteralPath $backupExe -Destination $targetExe -Force -ErrorAction SilentlyContinue
}} else {{
    Remove-Item -LiteralPath $backupExe -Force -ErrorAction SilentlyContinue
}}

if (Test-Path -LiteralPath $targetExe) {{
    Start-Process -FilePath $targetExe -ArgumentList @('--wait-pid', "$OldPid")
}}
Start-Sleep -Milliseconds 800
Remove-Item -LiteralPath $StagingRoot -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $ZipPath -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $SelfScript -Force -ErrorAction SilentlyContinue
"#,
                old_pid = old_pid,
                payload_q = ps_single_quote(&payload_str),
                staging_q = ps_single_quote(&staging_str),
                zip_q = ps_single_quote(&installer_str),
                install_dir_q = ps_single_quote(&install_dir_str),
            );
            write_utf8_bom_script(&script_path, &script)?;
        }
        _ => return Err("install"),
    }

    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "install")?;

    Ok(())
}

#[cfg(windows)]
fn locate_extracted_dir_with_file(root: &Path, filename: &str) -> Option<PathBuf> {
    if root.join(filename).is_file() {
        return Some(root.to_path_buf());
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() && p.join(filename).is_file() {
            return Some(p);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(target_os = "macos")]
fn find_enclosing_app_bundle(exe: &Path) -> Option<PathBuf> {
    for ancestor in exe.ancestors() {
        if ancestor
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn launch_macos_updater(zip_path: &Path, version: &str) -> Result<(), &'static str> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    let current_exe = std::env::current_exe().map_err(|_| "install")?;
    let app_bundle = find_enclosing_app_bundle(&current_exe).ok_or("install")?;
    let app_parent = app_bundle.parent().ok_or("install")?;

    // Verify target parent directory (e.g. /Applications) is writable before exiting.
    let probe = app_parent.join(format!(".pi-wm-update-probe-{}", std::process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
        }
        Err(e) => return Err(classify_io_error(&e)),
    }

    let updates_dir = zip_path.parent().ok_or("install")?;
    let old_pid = std::process::id();
    let staging_dir = updates_dir.join(format!("staging-{version}-{old_pid}"));
    let _ = fs::remove_dir_all(&staging_dir);
    fs::create_dir_all(&staging_dir).map_err(|e| classify_io_error(&e))?;

    let status = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(zip_path)
        .arg(&staging_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| "install")?;
    if !status.success() {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err("install");
    }

    let staged_app = staging_dir.join("Pi-Wm.app");
    if !staged_app.join("Contents/MacOS/wuming-desktop").is_file() {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err("metadata");
    }

    let _ = Command::new("/usr/bin/xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&staged_app)
        .status();

    let script_path = updates_dir.join(format!("apply-macos-update-{old_pid}.sh"));
    let backup_path = app_parent.join(format!("Pi-Wm.app.old-update-{old_pid}"));
    let script = format!(
        r#"#!/bin/sh
set -u
OLD_PID={old_pid}
APP_PATH={app_q}
BACKUP_PATH={backup_q}
STAGED_APP={staged_q}
STAGING_DIR={staging_q}
ZIP_PATH={zip_q}
SELF_SCRIPT={self_q}

i=0
while [ "$i" -lt 160 ]; do
  if ! kill -0 "$OLD_PID" 2>/dev/null; then
    break
  fi
  sleep 0.15
  i=$((i + 1))
done
sleep 0.4

rm -rf "$BACKUP_PATH"
if mv "$APP_PATH" "$BACKUP_PATH"; then
  if mv "$STAGED_APP" "$APP_PATH"; then
    rm -rf "$BACKUP_PATH"
  else
    mv "$BACKUP_PATH" "$APP_PATH" || true
  fi
fi

/usr/bin/open -n "$APP_PATH" || true
rm -rf "$STAGING_DIR" "$ZIP_PATH" "$SELF_SCRIPT"
"#,
        old_pid = old_pid,
        app_q = sh_single_quote(&app_bundle.to_string_lossy()),
        backup_q = sh_single_quote(&backup_path.to_string_lossy()),
        staged_q = sh_single_quote(&staged_app.to_string_lossy()),
        staging_q = sh_single_quote(&staging_dir.to_string_lossy()),
        zip_q = sh_single_quote(&zip_path.to_string_lossy()),
        self_q = sh_single_quote(&script_path.to_string_lossy()),
    );
    fs::write(&script_path, script).map_err(|e| classify_io_error(&e))?;
    let _ = fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700));

    Command::new("/bin/sh")
        .arg(&script_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "install")?;

    Ok(())
}

pub fn relaunch_self_and_quit(on_quit: &QuitFn) -> Result<(), &'static str> {
    let exe = std::env::current_exe().map_err(|_| "install")?;
    let pid = std::process::id().to_string();
    std::process::Command::new(exe)
        .args(["--wait-pid", &pid])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|_| "install")?;
    on_quit();
    Ok(())
}

impl DesktopUpdater {
    pub fn new(config: DesktopUpdaterConfig) -> Self {
        let prefs_path = config.data_dir.join("desktop-updates.json");
        let prefs = read_preferences(&prefs_path);
        let supported_platform = matches!(
            (config.platform.as_str(), config.arch.as_str()),
            ("win32", "x64") | ("macOS", "arm64") | ("macOS", "x64")
        ) && config.install_kind != InstallKind::Unsupported;

        let disabled_reason = if !supported_platform {
            Some("platform".to_string())
        } else if config.repository.is_none() {
            Some("unconfigured".to_string())
        } else {
            None
        };

        let status = if disabled_reason.is_some() {
            "disabled".to_string()
        } else {
            "idle".to_string()
        };

        let state = DesktopUpdateState {
            revision: 1,
            status,
            disabled_reason,
            current_version: config.current_version,
            platform: config.platform,
            arch: config.arch,
            repository: config.repository,
            next_version: None,
            release_notes: None,
            release_date: None,
            last_checked_at: None,
            auto_check: prefs.auto_check,
            deferred_until: prefs.deferred_until,
            skipped_version: prefs.skipped_version,
            progress: 0.0,
            transferred: None,
            total: None,
            bytes_per_second: None,
            busy: None,
            activity_unknown: None,
            activity: None,
            error: None,
            retry_action: None,
        };

        Self {
            inner: Arc::new(Mutex::new(UpdaterInner {
                state,
                op: ActiveOp::None,
                candidate: None,
                downloaded: None,
                download_cancel: None,
                cancelling_download: false,
            })),
            data_dir: config.data_dir,
            prefs_path,
            api_base: config.api_base.trim_end_matches('/').to_string(),
            web_base: config
                .web_base
                .map(|s| s.trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty()),
            allow_insecure_local: config.allow_insecure_local,
            install_kind: config.install_kind,
            on_state: config.on_state,
            activity_fn: config.activity_fn,
            confirm_fn: config.confirm_fn,
            launch_installer_fn: config.launch_installer_fn,
            on_quit: config.on_quit,
        }
    }

    pub fn from_runtime_env(
        data_dir: PathBuf,
        on_state: StateCallback,
        activity_fn: ActivityFn,
        on_quit: QuitFn,
    ) -> Self {
        let runtime_repo = std::env::var("WUMING_UPDATE_REPOSITORY").ok();
        let repository =
            resolve_update_repository(runtime_repo.as_deref(), option_env!("WUMING_UPDATE_REPOSITORY"));
        let custom_api = std::env::var("WUMING_UPDATE_API_BASE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let custom_web = std::env::var("WUMING_UPDATE_WEB_BASE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let allow_insecure_local = custom_api.as_deref().is_some_and(is_localhost_url)
            || custom_web.as_deref().is_some_and(is_localhost_url);
        let web_base = match (&custom_api, custom_web) {
            (_, Some(w)) => Some(w),
            (None, None) => Some(DEFAULT_GITHUB_WEB_BASE.to_string()),
            (Some(_), None) => None,
        };
        let api_base = custom_api.unwrap_or_else(|| DEFAULT_GITHUB_API_BASE.to_string());

        Self::new(DesktopUpdaterConfig {
            data_dir,
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            platform: current_platform_label().to_string(),
            arch: current_arch_label().to_string(),
            install_kind: detect_install_kind(),
            repository,
            api_base,
            web_base,
            allow_insecure_local,
            on_state,
            activity_fn,
            confirm_fn: Arc::new(default_confirm_install),
            launch_installer_fn: Arc::new(default_launch_installer),
            on_quit,
        })
    }

    pub fn snapshot(&self) -> DesktopUpdateState {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .clone()
    }

    fn mutate_and_emit<F>(&self, f: F) -> DesktopUpdateState
    where
        F: FnOnce(&mut UpdaterInner),
    {
        let snapshot = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut guard);
            guard.state.revision += 1;
            guard.state.clone()
        };
        (self.on_state)(snapshot.clone());
        snapshot
    }

    /// Start periodic background auto-checks (3s after launch, then every 6 hours)
    /// when updates are enabled and `auto_check` is on.
    pub fn spawn_background_scheduler(&self, shutdown: CancellationToken) {
        let snap = self.snapshot();
        if snap.status == "disabled" {
            return;
        }
        let updater = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            }
            loop {
                let s = updater.snapshot();
                if s.auto_check
                    && matches!(s.status.as_str(), "idle" | "latest" | "available" | "error")
                    && s.error.as_deref() != Some("install")
                {
                    let _ = updater.check().await;
                }
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(6 * 60 * 60)) => {}
                }
            }
        });
    }

    pub async fn dispatch(
        &self,
        action: &str,
        value: Option<bool>,
    ) -> Result<DesktopUpdateState, String> {
        match action {
            "state" => Ok(self.snapshot()),
            "activity" => Ok(self.refresh_activity()),
            "check" => Ok(self.check().await),
            "download" => Ok(self.start_download()),
            "cancel" => Ok(self.cancel_download()),
            "defer" => self.set_deferred(),
            "skip" => self.set_skipped_version(),
            "auto-check" => {
                let enabled = value.ok_or_else(|| "Invalid preference".to_string())?;
                self.set_auto_check(enabled)
            }
            "install" => Ok(self.install().await),
            "restart" => self.restart_after_install_error(),
            _ => Err(format!("Unsupported update action: {action}")),
        }
    }

    pub fn refresh_activity(&self) -> DesktopUpdateState {
        let snap = (self.activity_fn)();
        self.mutate_and_emit(|inner| {
            inner.state.busy = Some(snap.busy);
            inner.state.activity_unknown = Some(false);
            inner.state.activity = Some(UpdateActivityCounts::from(snap));
            if matches!(inner.state.error.as_deref(), Some("service" | "busy")) {
                inner.state.error = None;
            }
        })
    }

    fn set_deferred(&self) -> Result<DesktopUpdateState, String> {
        let until = Utc::now().timestamp_millis() + DEFER_DURATION_MS;
        let prefs = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            UpdatePreferences {
                auto_check: guard.state.auto_check,
                deferred_until: until,
                skipped_version: guard.state.skipped_version.clone(),
            }
        };
        save_preferences(&self.prefs_path, &prefs)?;
        Ok(self.mutate_and_emit(|inner| {
            inner.state.deferred_until = until;
        }))
    }

    fn set_skipped_version(&self) -> Result<DesktopUpdateState, String> {
        let (target_version, prefs) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let target = guard
                .state
                .next_version
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(ToOwned::to_owned);
            let next_skipped = target.clone().or_else(|| guard.state.skipped_version.clone());
            (
                next_skipped.clone(),
                UpdatePreferences {
                    auto_check: guard.state.auto_check,
                    deferred_until: guard.state.deferred_until,
                    skipped_version: next_skipped,
                },
            )
        };
        save_preferences(&self.prefs_path, &prefs)?;
        Ok(self.mutate_and_emit(|inner| {
            inner.state.skipped_version = target_version;
        }))
    }

    fn set_auto_check(&self, auto_check: bool) -> Result<DesktopUpdateState, String> {
        let prefs = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.state.status == "disabled" {
                return Ok(guard.state.clone());
            }
            UpdatePreferences {
                auto_check,
                deferred_until: guard.state.deferred_until,
                skipped_version: guard.state.skipped_version.clone(),
            }
        };
        save_preferences(&self.prefs_path, &prefs)?;
        Ok(self.mutate_and_emit(|inner| {
            inner.state.auto_check = auto_check;
        }))
    }

    pub async fn check(&self) -> DesktopUpdateState {
        let (repo, current_version, platform, arch) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.state.status == "disabled"
                || guard.op != ActiveOp::None
                || guard.state.error.as_deref() == Some("install")
                || matches!(guard.state.status.as_str(), "ready" | "installing")
            {
                return guard.state.clone();
            }
            let Some(repo) = guard.state.repository.clone() else {
                return guard.state.clone();
            };
            guard.op = ActiveOp::Checking;
            guard.candidate = None;
            guard.state.status = "checking".to_string();
            guard.state.error = None;
            guard.state.retry_action = None;
            guard.state.next_version = None;
            guard.state.release_notes = None;
            guard.state.release_date = None;
            guard.state.last_checked_at = Some(Utc::now().timestamp_millis());
            guard.state.progress = 0.0;
            guard.state.transferred = None;
            guard.state.total = None;
            guard.state.bytes_per_second = None;
            guard.state.revision += 1;
            let snap = guard.state.clone();
            let cv = guard.state.current_version.clone();
            let plat = guard.state.platform.clone();
            let ar = guard.state.arch.clone();
            drop(guard);
            (self.on_state)(snap);
            (repo, cv, plat, ar)
        };

        let bypass_proxy = is_localhost_url(&self.api_base);
        let mut result = self
            .fetch_latest_release(&repo, &current_version, &platform, &arch, bypass_proxy)
            .await;

        // Shared proxy exit IPs frequently exhaust GitHub's 60 req/hr unauthenticated REST API quota.
        // Fall back transparently to the rate-limit-free `github.com/{repo}/releases/latest` redirect
        // + `.sha256` manifest path whenever the REST API returns rate-limit.
        if matches!(result, Err("rate-limit")) {
            if let Some(ref web_base) = self.web_base {
                let web_bypass = is_localhost_url(web_base);
                result = self
                    .fetch_latest_release_via_web(
                        web_base,
                        &repo,
                        &current_version,
                        &platform,
                        &arch,
                        web_bypass,
                    )
                    .await;
            }
        }

        match result {
            Ok(Some((candidate, notes, published_at))) => self.mutate_and_emit(|inner| {
                inner.op = ActiveOp::None;
                inner.state.status = "available".to_string();
                inner.state.next_version = Some(candidate.version.clone());
                inner.state.release_notes = notes;
                inner.state.release_date = published_at;
                inner.state.progress = 0.0;
                inner.state.error = None;
                inner.state.retry_action = None;
                inner.candidate = Some(candidate);
            }),
            Ok(None) => self.mutate_and_emit(|inner| {
                inner.op = ActiveOp::None;
                inner.state.status = "latest".to_string();
                inner.state.next_version = None;
                inner.state.release_notes = None;
                inner.state.release_date = None;
                inner.state.error = None;
                inner.state.retry_action = None;
                inner.candidate = None;
            }),
            Err(err_code) => self.mutate_and_emit(|inner| {
                inner.op = ActiveOp::None;
                inner.state.status = "error".to_string();
                inner.state.error = Some(err_code.to_string());
                inner.state.retry_action = Some("check".to_string());
                inner.candidate = None;
            }),
        }
    }

    async fn fetch_latest_release(
        &self,
        repo: &str,
        current_version: &str,
        platform: &str,
        arch: &str,
        bypass_proxy: bool,
    ) -> Result<Option<(CandidateRelease, Option<String>, Option<String>)>, &'static str> {
        let client = build_http_client(
            Duration::from_secs(15),
            Some(Duration::from_secs(30)),
            bypass_proxy,
        )?;
        let url = format!("{}/repos/{repo}/releases/latest", self.api_base);
        let resp = client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", format!("Pi-Wm/{current_version}"))
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|e| classify_reqwest_error(&e))?;

        let status = resp.status();
        if status.as_u16() == 404 {
            return Err("no-release");
        }
        if status.as_u16() == 429 {
            return Err("rate-limit");
        }
        if status.as_u16() == 401 {
            return Err("access");
        }
        if status.as_u16() == 403 {
            let rl_zero = resp
                .headers()
                .get("x-ratelimit-remaining")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.trim() == "0");
            let body_low = resp.text().await.unwrap_or_default().to_ascii_lowercase();
            if rl_zero || body_low.contains("rate limit") {
                return Err("rate-limit");
            }
            return Err("access");
        }
        if !status.is_success() {
            return Err("network");
        }

        let release: GithubRelease = resp.json().await.map_err(|_| "metadata")?;
        if release.draft || release.prerelease {
            return Err("no-release");
        }
        let Some(remote_ver) = parse_stable_semver(&release.tag_name) else {
            return Err("metadata");
        };
        let current_ver = parse_stable_semver(current_version).unwrap_or((0, 0, 0));
        if remote_ver <= current_ver {
            return Ok(None);
        }

        let version_str = format!("{}.{}.{}", remote_ver.0, remote_ver.1, remote_ver.2);
        let (asset, sha_asset, resolved_kind) =
            select_release_asset(&release.assets, platform, arch, self.install_kind)
                .ok_or("metadata")?;

        if !is_trusted_download_url(
            &asset.browser_download_url,
            &self.api_base,
            self.allow_insecure_local,
        ) {
            return Err("metadata");
        }
        if let Some(sha) = sha_asset {
            if !is_trusted_download_url(
                &sha.browser_download_url,
                &self.api_base,
                self.allow_insecure_local,
            ) {
                return Err("metadata");
            }
        }

        let safe_name = sanitize_asset_filename(&asset.name).ok_or("metadata")?;
        let candidate = CandidateRelease {
            version: version_str,
            asset_name: safe_name,
            asset_url: asset.browser_download_url.clone(),
            asset_size: asset.size,
            asset_digest_sha256: extract_sha256_digest(asset.digest.as_deref()),
            sha256_url: sha_asset.map(|a| a.browser_download_url.clone()),
            install_kind: resolved_kind,
        };
        let notes = release
            .body
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8(s, MAX_RELEASE_NOTES_BYTES));
        let published_at = release.published_at.filter(|s| !s.trim().is_empty());

        Ok(Some((candidate, notes, published_at)))
    }

    async fn fetch_latest_release_via_web(
        &self,
        web_base: &str,
        repo: &str,
        current_version: &str,
        platform: &str,
        arch: &str,
        bypass_proxy: bool,
    ) -> Result<Option<(CandidateRelease, Option<String>, Option<String>)>, &'static str> {
        let mut builder = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        if bypass_proxy {
            builder = builder.no_proxy();
        } else if let Some(proxy_url) = detect_system_proxy() {
            if let Ok(p) = reqwest::Proxy::all(proxy_url.as_str()) {
                builder = builder.proxy(p);
            }
        }
        let no_redirect_client = builder.build().map_err(|_| "network")?;

        let latest_url = format!("{web_base}/{repo}/releases/latest");
        let resp = no_redirect_client
            .get(&latest_url)
            .header("User-Agent", format!("Pi-Wm/{current_version}"))
            .send()
            .await
            .map_err(|e| classify_reqwest_error(&e))?;

        let status = resp.status();
        if status.as_u16() == 404 {
            return Err("no-release");
        }
        if status.as_u16() == 429 {
            return Err("rate-limit");
        }
        if matches!(status.as_u16(), 401 | 403) {
            return Err("access");
        }
        if !status.is_redirection() {
            return Err("no-release");
        }

        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or("no-release")?;
        let Some((_, tag_part)) = location.rsplit_once("/releases/tag/") else {
            return Err("no-release");
        };
        let tag = tag_part
            .split(['?', '#'])
            .next()
            .unwrap_or(tag_part)
            .trim();
        let Some(remote_ver) = parse_stable_semver(tag) else {
            return Err("metadata");
        };
        let current_ver = parse_stable_semver(current_version).unwrap_or((0, 0, 0));
        if remote_ver <= current_ver {
            return Ok(None);
        }

        let version_str = format!("{}.{}.{}", remote_ver.0, remote_ver.1, remote_ver.2);
        let dl_prefix = format!("{web_base}/{repo}/releases/download/{tag}");
        let (sha_name, primary_candidates): (String, Vec<(String, InstallKind)>) =
            match (platform, arch) {
                ("win32", "x64") => {
                    let setup = (
                        format!("Pi-Wm-{version_str}-Setup-x64.exe"),
                        InstallKind::WindowsInstalled,
                    );
                    let portable = (
                        format!("Pi-Wm-{version_str}-windows-x64-portable.zip"),
                        InstallKind::WindowsPortable,
                    );
                    let ordered = if self.install_kind == InstallKind::WindowsPortable {
                        vec![portable, setup]
                    } else {
                        vec![setup, portable]
                    };
                    (format!("Pi-Wm-{version_str}-windows-x64.sha256"), ordered)
                }
                ("macOS", "arm64") => (
                    format!("Pi-Wm-{version_str}-mac-arm64.sha256"),
                    vec![(
                        format!("Pi-Wm-{version_str}-mac-arm64.zip"),
                        InstallKind::MacOsAppBundle,
                    )],
                ),
                ("macOS", "x64") => (
                    format!("Pi-Wm-{version_str}-mac-x64.sha256"),
                    vec![(
                        format!("Pi-Wm-{version_str}-mac-x64.zip"),
                        InstallKind::MacOsAppBundle,
                    )],
                ),
                _ => return Err("metadata"),
            };

        let sha_url = format!("{dl_prefix}/{sha_name}");
        if !is_trusted_download_url(&sha_url, web_base, self.allow_insecure_local) {
            return Err("metadata");
        }

        let dl_client = build_http_client(
            Duration::from_secs(20),
            Some(Duration::from_secs(40)),
            bypass_proxy,
        )?;
        let sha_resp = dl_client
            .get(&sha_url)
            .header("User-Agent", format!("Pi-Wm/{current_version}"))
            .send()
            .await
            .map_err(|e| classify_reqwest_error(&e))?;
        if sha_resp.status().as_u16() == 404 {
            return Err("metadata");
        }
        if !sha_resp.status().is_success() {
            return Err("network");
        }
        let sha_text = sha_resp
            .text()
            .await
            .map_err(|e| classify_reqwest_error(&e))?;

        let (chosen_name, chosen_kind, verified_hash) = primary_candidates
            .into_iter()
            .find_map(|(name, kind)| {
                parse_sha256_manifest(&sha_text, &name).map(|hash| (name, kind, hash))
            })
            .ok_or("metadata")?;

        let asset_url = format!("{dl_prefix}/{chosen_name}");
        if !is_trusted_download_url(&asset_url, web_base, self.allow_insecure_local) {
            return Err("metadata");
        }

        let candidate = CandidateRelease {
            version: version_str,
            asset_name: chosen_name,
            asset_url,
            asset_size: 0,
            asset_digest_sha256: Some(verified_hash),
            sha256_url: None,
            install_kind: chosen_kind,
        };
        Ok(Some((candidate, None, None)))
    }

    pub fn start_download(&self) -> DesktopUpdateState {
        let (candidate, token, snap, cleared_skip) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.state.status == "disabled" || guard.op != ActiveOp::None {
                return guard.state.clone();
            }
            if !matches!(guard.state.status.as_str(), "available" | "error") {
                return guard.state.clone();
            }
            if guard.state.status == "error" && guard.state.retry_action.as_deref() != Some("download") {
                return guard.state.clone();
            }
            let Some(candidate) = guard.candidate.clone() else {
                return guard.state.clone();
            };
            let cancel = CancellationToken::new();
            guard.op = ActiveOp::Downloading;
            guard.cancelling_download = false;
            guard.download_cancel = Some(cancel.clone());
            guard.downloaded = None;
            guard.state.status = "downloading".to_string();
            guard.state.error = None;
            guard.state.retry_action = None;
            guard.state.progress = 0.0;
            guard.state.transferred = Some(0);
            guard.state.total = (candidate.asset_size > 0).then_some(candidate.asset_size);
            guard.state.bytes_per_second = Some(0.0);
            let cleared_skip = if guard.state.skipped_version.as_deref() == Some(candidate.version.as_str()) {
                guard.state.skipped_version = None;
                Some(UpdatePreferences {
                    auto_check: guard.state.auto_check,
                    deferred_until: guard.state.deferred_until,
                    skipped_version: None,
                })
            } else {
                None
            };
            guard.state.revision += 1;
            let snap = guard.state.clone();
            (candidate, cancel, snap, cleared_skip)
        };

        if let Some(prefs) = cleared_skip {
            let _ = save_preferences(&self.prefs_path, &prefs);
        }

        (self.on_state)(snap.clone());

        let updater = self.clone();
        tokio::spawn(async move {
            updater.run_download_task(candidate, token).await;
        });

        snap
    }

    async fn run_download_task(&self, candidate: CandidateRelease, cancel: CancellationToken) {
        let result = self.download_and_verify(&candidate, &cancel).await;
        match result {
            Ok(downloaded) => {
                let activity = (self.activity_fn)();
                self.mutate_and_emit(|inner| {
                    inner.op = ActiveOp::None;
                    inner.download_cancel = None;
                    inner.cancelling_download = false;
                    inner.downloaded = Some(downloaded);
                    inner.state.status = "ready".to_string();
                    inner.state.progress = 100.0;
                    inner.state.error = None;
                    inner.state.retry_action = None;
                    inner.state.deferred_until = 0;
                    inner.state.busy = Some(activity.busy);
                    inner.state.activity_unknown = Some(false);
                    inner.state.activity = Some(UpdateActivityCounts::from(activity));
                });
            }
            Err("cancelled") => {
                self.mutate_and_emit(|inner| {
                    inner.op = ActiveOp::None;
                    inner.download_cancel = None;
                    inner.cancelling_download = false;
                    inner.state.status = "available".to_string();
                    inner.state.progress = 0.0;
                    inner.state.transferred = None;
                    inner.state.total = None;
                    inner.state.bytes_per_second = None;
                    inner.state.error = None;
                    inner.state.retry_action = None;
                });
            }
            Err(err_code) => {
                let retry_action = if err_code == "metadata" {
                    "check"
                } else {
                    "download"
                };
                self.mutate_and_emit(|inner| {
                    inner.op = ActiveOp::None;
                    inner.download_cancel = None;
                    inner.cancelling_download = false;
                    inner.state.status = "error".to_string();
                    inner.state.error = Some(err_code.to_string());
                    inner.state.retry_action = Some(retry_action.to_string());
                });
            }
        }
    }

    async fn download_and_verify(
        &self,
        candidate: &CandidateRelease,
        cancel: &CancellationToken,
    ) -> Result<DownloadedUpdate, &'static str> {
        let bypass_proxy = is_localhost_url(&self.api_base);
        let expected_sha256 = self
            .resolve_expected_sha256(candidate, bypass_proxy, cancel)
            .await?;

        let updates_dir = self.data_dir.join("updates");
        fs::create_dir_all(&updates_dir).map_err(|e| classify_io_error(&e))?;
        let final_path = updates_dir.join(&candidate.asset_name);

        // Reuse already-downloaded file if its SHA-256 matches exactly.
        if final_path.is_file() {
            if let Ok(existing_hash) = compute_file_sha256(&final_path) {
                if existing_hash == expected_sha256 {
                    let size = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
                    self.mutate_and_emit(|inner| {
                        if inner.state.status == "downloading" {
                            inner.state.progress = 100.0;
                            inner.state.transferred = Some(size);
                            inner.state.total = Some(size);
                        }
                    });
                    return Ok(DownloadedUpdate {
                        version: candidate.version.clone(),
                        file_path: final_path,
                        expected_sha256,
                        install_kind: candidate.install_kind,
                    });
                }
            }
            let _ = fs::remove_file(&final_path);
        }

        let part_path = updates_dir.join(format!("{}.part", candidate.asset_name));
        let _ = fs::remove_file(&part_path);

        let client = build_http_client(Duration::from_secs(20), None, bypass_proxy)?;
        let req_fut = client
            .get(&candidate.asset_url)
            .header("User-Agent", format!("Pi-Wm/{}", env!("CARGO_PKG_VERSION")))
            .send();

        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled"),
            res = req_fut => res.map_err(|e| classify_reqwest_error(&e))?,
        };

        let status = resp.status();
        if status.as_u16() == 404 {
            return Err("metadata");
        }
        if status.as_u16() == 429 {
            return Err("rate-limit");
        }
        if matches!(status.as_u16(), 401 | 403) {
            return Err("access");
        }
        if !status.is_success() {
            return Err("network");
        }

        // Verify post-redirect URL stayed on HTTPS (unless local mock test).
        if !self.allow_insecure_local && resp.url().scheme() != "https" {
            return Err("integrity");
        }

        let total = resp
            .content_length()
            .filter(|&n| n > 0)
            .or_else(|| (candidate.asset_size > 0).then_some(candidate.asset_size));

        let mut file = tokio::fs::File::create(&part_path)
            .await
            .map_err(|e| classify_io_error(&e))?;
        let mut hasher = Sha256::new();
        let mut stream = resp.bytes_stream();
        let mut transferred: u64 = 0;
        let started_at = Instant::now();
        let mut last_emit = Instant::now() - PROGRESS_EMIT_INTERVAL;

        loop {
            let next_chunk = tokio::select! {
                _ = cancel.cancelled() => {
                    drop(file);
                    let _ = fs::remove_file(&part_path);
                    return Err("cancelled");
                }
                chunk = stream.next() => chunk,
            };

            let Some(chunk_res) = next_chunk else {
                break;
            };
            let chunk = match chunk_res {
                Ok(bytes) => bytes,
                Err(e) => {
                    drop(file);
                    let _ = fs::remove_file(&part_path);
                    return Err(classify_reqwest_error(&e));
                }
            };

            if let Err(e) = file.write_all(&chunk).await {
                drop(file);
                let _ = fs::remove_file(&part_path);
                return Err(classify_io_error(&e));
            }
            hasher.update(&chunk);
            transferred += chunk.len() as u64;

            if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
                last_emit = Instant::now();
                let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
                let bps = transferred as f64 / elapsed;
                let pct = match total {
                    Some(t) if t > 0 => ((transferred as f64 / t as f64) * 100.0).clamp(0.0, 99.9),
                    _ => 0.0,
                };
                self.mutate_and_emit(|inner| {
                    if inner.state.status == "downloading" {
                        inner.state.progress = pct;
                        inner.state.transferred = Some(transferred);
                        inner.state.total = total;
                        inner.state.bytes_per_second = Some(bps);
                    }
                });
            }
        }

        if let Err(e) = file.flush().await {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Err(classify_io_error(&e));
        }
        drop(file);

        let actual_sha256 = hex::encode(hasher.finalize());
        if actual_sha256 != expected_sha256 {
            let _ = fs::remove_file(&part_path);
            tracing::error!(
                expected = %expected_sha256,
                actual = %actual_sha256,
                file = %candidate.asset_name,
                "update SHA-256 verification failed"
            );
            return Err("integrity");
        }

        if final_path.exists() {
            let _ = fs::remove_file(&final_path);
        }
        fs::rename(&part_path, &final_path).map_err(|e| {
            let _ = fs::remove_file(&part_path);
            classify_io_error(&e)
        })?;

        Ok(DownloadedUpdate {
            version: candidate.version.clone(),
            file_path: final_path,
            expected_sha256,
            install_kind: candidate.install_kind,
        })
    }

    async fn resolve_expected_sha256(
        &self,
        candidate: &CandidateRelease,
        bypass_proxy: bool,
        cancel: &CancellationToken,
    ) -> Result<String, &'static str> {
        let mut from_manifest: Option<String> = None;

        if let Some(ref sha_url) = candidate.sha256_url {
            let client = build_http_client(
                Duration::from_secs(20),
                Some(Duration::from_secs(40)),
                bypass_proxy,
            )?;
            let req = client
                .get(sha_url)
                .header("User-Agent", format!("Pi-Wm/{}", env!("CARGO_PKG_VERSION")))
                .send();
            let resp = tokio::select! {
                _ = cancel.cancelled() => return Err("cancelled"),
                res = req => res.map_err(|e| classify_reqwest_error(&e))?,
            };
            let status = resp.status();
            if status.as_u16() == 404 {
                return Err("metadata");
            }
            if status.as_u16() == 429 {
                return Err("rate-limit");
            }
            if matches!(status.as_u16(), 401 | 403) {
                return Err("access");
            }
            if !status.is_success() {
                return Err("network");
            }
            if resp.content_length().is_some_and(|n| n as usize > MAX_SHA256_MANIFEST_BYTES) {
                return Err("metadata");
            }
            let text = resp.text().await.map_err(|e| classify_reqwest_error(&e))?;
            from_manifest = parse_sha256_manifest(&text, &candidate.asset_name);
        }

        match (from_manifest, candidate.asset_digest_sha256.clone()) {
            (Some(m), Some(d)) => {
                if m != d {
                    Err("integrity")
                } else {
                    Ok(m)
                }
            }
            (Some(m), None) => Ok(m),
            (None, Some(d)) => Ok(d),
            (None, None) => Err("metadata"),
        }
    }

    pub fn cancel_download(&self) -> DesktopUpdateState {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.op == ActiveOp::Downloading {
            guard.cancelling_download = true;
            if let Some(ref token) = guard.download_cancel {
                token.cancel();
            }
            guard.state.status = "available".to_string();
            guard.state.progress = 0.0;
            guard.state.transferred = None;
            guard.state.total = None;
            guard.state.bytes_per_second = None;
            guard.state.error = None;
            guard.state.retry_action = None;
            guard.state.revision += 1;
            let snap = guard.state.clone();
            drop(guard);
            (self.on_state)(snap.clone());
            return snap;
        }
        guard.state.clone()
    }

    pub async fn install(&self) -> DesktopUpdateState {
        let downloaded = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.op != ActiveOp::None || guard.state.status != "ready" {
                return guard.state.clone();
            }
            let Some(dl) = guard.downloaded.clone() else {
                return guard.state.clone();
            };
            guard.op = ActiveOp::Installing;
            dl
        };

        // 1. Pre-confirmation live activity check
        let pre = (self.activity_fn)();
        if pre.busy {
            return self.mutate_and_emit(|inner| {
                inner.op = ActiveOp::None;
                inner.state.busy = Some(true);
                inner.state.activity_unknown = Some(false);
                inner.state.activity = Some(UpdateActivityCounts::from(pre));
                inner.state.error = Some("busy".to_string());
            });
        }

        // 2. Ask user to confirm on a blocking thread so the tokio runtime stays responsive.
        let confirm_fn = self.confirm_fn.clone();
        let next_ver = downloaded.version.clone();
        let confirmed = tokio::task::spawn_blocking(move || confirm_fn(&next_ver))
            .await
            .unwrap_or(false);
        if !confirmed {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.op = ActiveOp::None;
            return guard.state.clone();
        }

        // 3. Atomic post-confirmation activity re-check
        let post = (self.activity_fn)();
        if post.busy {
            return self.mutate_and_emit(|inner| {
                inner.op = ActiveOp::None;
                inner.state.busy = Some(true);
                inner.state.activity_unknown = Some(false);
                inner.state.activity = Some(UpdateActivityCounts::from(post));
                inner.state.error = Some("busy".to_string());
            });
        }

        // 4. Re-verify downloaded installer integrity right before launching
        let file_path = downloaded.file_path.clone();
        let expected_hash = downloaded.expected_sha256.clone();
        let verify_res = tokio::task::spawn_blocking(move || compute_file_sha256(&file_path))
            .await
            .unwrap_or(Err("integrity"));
        match verify_res {
            Ok(actual) if actual == expected_hash => {}
            _ => {
                let _ = fs::remove_file(&downloaded.file_path);
                return self.mutate_and_emit(|inner| {
                    inner.op = ActiveOp::None;
                    inner.downloaded = None;
                    inner.state.status = "error".to_string();
                    inner.state.error = Some("integrity".to_string());
                    inner.state.retry_action = Some("download".to_string());
                });
            }
        }

        // 5. Transition to installing and launch detached platform updater
        self.mutate_and_emit(|inner| {
            inner.state.status = "installing".to_string();
            inner.state.busy = Some(false);
            inner.state.error = None;
            inner.state.retry_action = None;
        });

        let launcher = self.launch_installer_fn.clone();
        let path_for_launch = downloaded.file_path.clone();
        let kind = downloaded.install_kind;
        let ver = downloaded.version.clone();
        let launch_res =
            tokio::task::spawn_blocking(move || launcher(&path_for_launch, kind, &ver))
                .await
                .unwrap_or(Err("install"));

        match launch_res {
            Ok(()) => {
                (self.on_quit)();
                self.snapshot()
            }
            Err(code) => {
                let is_perm = code == "permission";
                self.mutate_and_emit(|inner| {
                    inner.op = ActiveOp::None;
                    inner.state.status = "error".to_string();
                    inner.state.error = Some(code.to_string());
                    inner.state.retry_action =
                        Some(if is_perm { "check" } else { "restart" }.to_string());
                })
            }
        }
    }

    fn restart_after_install_error(&self) -> Result<DesktopUpdateState, String> {
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.state.error.as_deref() != Some("install") {
                return Err("Restart is only available after an install failure".to_string());
            }
        }
        relaunch_self_and_quit(&self.on_quit).map_err(|e| e.to_string())?;
        Ok(self.snapshot())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::get, Router};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn validates_github_repositories() {
        assert!(is_valid_github_repo("333-wg/pi-wm"));
        assert!(is_valid_github_repo("octocat/hello.world_1-2"));
        assert!(!is_valid_github_repo("https://github.com/333-wg/pi-wm"));
        assert!(!is_valid_github_repo("333-wg/pi-wm/extra"));
        assert!(!is_valid_github_repo("333-wg/.."));
        assert!(!is_valid_github_repo("-bad/repo"));
        assert!(!is_valid_github_repo("token@333-wg/pi-wm"));

        assert_eq!(
            resolve_update_repository(None, None).as_deref(),
            Some("333-wg/pi-wm")
        );
        assert_eq!(resolve_update_repository(Some("disabled"), None), None);
        assert_eq!(
            resolve_update_repository(Some("foo/bar"), None).as_deref(),
            Some("foo/bar")
        );
    }

    #[test]
    fn parses_stable_semver_and_rejects_prerelease() {
        assert_eq!(parse_stable_semver("v0.2.1"), Some((0, 2, 1)));
        assert_eq!(parse_stable_semver("0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_stable_semver("V1.10.3+build1"), Some((1, 10, 3)));
        assert_eq!(parse_stable_semver("v0.2.1-rc.1"), None);
        assert_eq!(parse_stable_semver("0.2"), None);
        assert!(parse_stable_semver("v0.2.1") > parse_stable_semver("0.2.0"));
    }

    #[test]
    fn parses_sha256_manifest_formats() {
        let h1 = "a".repeat(64);
        let h2 = "B".repeat(64);
        let manifest = format!(
            "# comment\n{h1}  Pi-Wm-0.2.1-Setup-x64.exe\n{h2} *Pi-Wm-0.2.1-windows-x64-portable.zip\n"
        );
        assert_eq!(
            parse_sha256_manifest(&manifest, "Pi-Wm-0.2.1-Setup-x64.exe"),
            Some(h1)
        );
        assert_eq!(
            parse_sha256_manifest(&manifest, "pi-wm-0.2.1-windows-x64-portable.zip"),
            Some("b".repeat(64))
        );
        assert_eq!(parse_sha256_manifest(&manifest, "missing.exe"), None);
    }

    #[test]
    fn selects_expected_platform_assets() {
        let assets = vec![
            GithubAsset {
                name: "Pi-Wm-0.2.1-Setup-x64.exe".into(),
                browser_download_url: "https://github.com/333-wg/pi-wm/releases/download/v0.2.1/Pi-Wm-0.2.1-Setup-x64.exe".into(),
                size: 14_000_000,
                digest: None,
            },
            GithubAsset {
                name: "Pi-Wm-0.2.1-windows-x64-portable.zip".into(),
                browser_download_url: "https://github.com/333-wg/pi-wm/releases/download/v0.2.1/Pi-Wm-0.2.1-windows-x64-portable.zip".into(),
                size: 15_000_000,
                digest: None,
            },
            GithubAsset {
                name: "Pi-Wm-0.2.1-windows-x64.sha256".into(),
                browser_download_url: "https://github.com/333-wg/pi-wm/releases/download/v0.2.1/Pi-Wm-0.2.1-windows-x64.sha256".into(),
                size: 180,
                digest: None,
            },
            GithubAsset {
                name: "Pi-Wm-0.2.1-mac-arm64.zip".into(),
                browser_download_url: "https://github.com/333-wg/pi-wm/releases/download/v0.2.1/Pi-Wm-0.2.1-mac-arm64.zip".into(),
                size: 13_000_000,
                digest: None,
            },
            GithubAsset {
                name: "Pi-Wm-0.2.1-mac-arm64.sha256".into(),
                browser_download_url: "https://github.com/333-wg/pi-wm/releases/download/v0.2.1/Pi-Wm-0.2.1-mac-arm64.sha256".into(),
                size: 160,
                digest: None,
            },
        ];

        let (a, sha, kind) =
            select_release_asset(&assets, "win32", "x64", InstallKind::WindowsInstalled).unwrap();
        assert_eq!(a.name, "Pi-Wm-0.2.1-Setup-x64.exe");
        assert_eq!(sha.unwrap().name, "Pi-Wm-0.2.1-windows-x64.sha256");
        assert_eq!(kind, InstallKind::WindowsInstalled);

        let (a2, _, kind2) =
            select_release_asset(&assets, "win32", "x64", InstallKind::WindowsPortable).unwrap();
        assert_eq!(a2.name, "Pi-Wm-0.2.1-windows-x64-portable.zip");
        assert_eq!(kind2, InstallKind::WindowsPortable);

        let (a3, sha3, kind3) =
            select_release_asset(&assets, "macOS", "arm64", InstallKind::MacOsAppBundle).unwrap();
        assert_eq!(a3.name, "Pi-Wm-0.2.1-mac-arm64.zip");
        assert_eq!(sha3.unwrap().name, "Pi-Wm-0.2.1-mac-arm64.sha256");
        assert_eq!(kind3, InstallKind::MacOsAppBundle);
    }

    async fn spawn_mock_server(router: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}")
    }

    fn make_test_updater(
        dir: &Path,
        api_base: String,
        busy: Arc<AtomicBool>,
        launched: Arc<AtomicBool>,
        quitted: Arc<AtomicBool>,
    ) -> DesktopUpdater {
        make_test_updater_with_web(dir, api_base, None, busy, launched, quitted)
    }

    fn make_test_updater_with_web(
        dir: &Path,
        api_base: String,
        web_base: Option<String>,
        busy: Arc<AtomicBool>,
        launched: Arc<AtomicBool>,
        quitted: Arc<AtomicBool>,
    ) -> DesktopUpdater {
        DesktopUpdater::new(DesktopUpdaterConfig {
            data_dir: dir.to_path_buf(),
            current_version: "0.2.0".to_string(),
            platform: "win32".to_string(),
            arch: "x64".to_string(),
            install_kind: InstallKind::WindowsInstalled,
            repository: Some("333-wg/pi-wm".to_string()),
            api_base,
            web_base,
            allow_insecure_local: true,
            on_state: Arc::new(|_| {}),
            activity_fn: Arc::new(move || {
                let is_busy = busy.load(Ordering::SeqCst);
                UpdateActivitySnapshot {
                    busy: is_busy,
                    terminals: if is_busy { 1 } else { 0 },
                    running: 0,
                    queued: 0,
                    goals: 0,
                }
            }),
            confirm_fn: Arc::new(|_| true),
            launch_installer_fn: Arc::new(move |_, _, _| {
                launched.store(true, Ordering::SeqCst);
                Ok(())
            }),
            on_quit: Arc::new(move || {
                quitted.store(true, Ordering::SeqCst);
            }),
        })
    }

    #[tokio::test]
    async fn full_update_lifecycle_check_download_verify_and_install() {
        let payload = b"fake-pi-wm-installer-binary-payload-v0.2.1".to_vec();
        let expected_sha = hex::encode(Sha256::digest(&payload));
        let manifest = format!("{expected_sha}  Pi-Wm-0.2.1-Setup-x64.exe\n");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_for_json = base.clone();
        let payload_for_route = payload.clone();
        let manifest_for_route = manifest.clone();

        let router = Router::new()
            .route(
                "/repos/333-wg/pi-wm/releases/latest",
                get(move || {
                    let b = base_for_json.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "tag_name": "v0.2.1",
                            "draft": false,
                            "prerelease": false,
                            "body": "### 新特性\n- 支持应用内自动更新",
                            "published_at": "2026-12-29T01:00:00Z",
                            "assets": [
                                {
                                    "name": "Pi-Wm-0.2.1-Setup-x64.exe",
                                    "size": payload.len(),
                                    "browser_download_url": format!("{b}/dl/Pi-Wm-0.2.1-Setup-x64.exe")
                                },
                                {
                                    "name": "Pi-Wm-0.2.1-windows-x64.sha256",
                                    "size": manifest.len(),
                                    "browser_download_url": format!("{b}/dl/Pi-Wm-0.2.1-windows-x64.sha256")
                                }
                            ]
                        }))
                    }
                }),
            )
            .route(
                "/dl/Pi-Wm-0.2.1-Setup-x64.exe",
                get(move || {
                    let bytes = payload_for_route.clone();
                    async move { bytes }
                }),
            )
            .route(
                "/dl/Pi-Wm-0.2.1-windows-x64.sha256",
                get(move || {
                    let m = manifest_for_route.clone();
                    async move { m }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let busy = Arc::new(AtomicBool::new(true));
        let launched = Arc::new(AtomicBool::new(false));
        let quitted = Arc::new(AtomicBool::new(false));
        let updater = make_test_updater(
            tmp.path(),
            base,
            busy.clone(),
            launched.clone(),
            quitted.clone(),
        );

        // 1. Check finds v0.2.1
        let checked = updater.dispatch("check", None).await.unwrap();
        assert_eq!(checked.status, "available");
        assert_eq!(checked.next_version.as_deref(), Some("0.2.1"));
        assert!(checked
            .release_notes
            .as_deref()
            .unwrap()
            .contains("应用内自动更新"));

        // 2. Download streams and verifies SHA-256 -> ready
        let dl_start = updater.dispatch("download", None).await.unwrap();
        assert!(matches!(dl_start.status.as_str(), "downloading" | "ready"));
        let mut ready = updater.snapshot();
        for _ in 0..40 {
            if ready.status == "ready" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            ready = updater.snapshot();
        }
        assert_eq!(ready.status, "ready");
        assert_eq!(ready.progress, 100.0);

        // 3. Install blocked while terminal is busy
        let blocked = updater.dispatch("install", None).await.unwrap();
        assert_eq!(blocked.status, "ready");
        assert_eq!(blocked.error.as_deref(), Some("busy"));
        assert!(!launched.load(Ordering::SeqCst));

        // 4. Clear busy -> install succeeds and triggers quit
        busy.store(false, Ordering::SeqCst);
        let installing = updater.dispatch("install", None).await.unwrap();
        assert_eq!(installing.status, "installing");
        assert!(launched.load(Ordering::SeqCst));
        assert!(quitted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn corrupted_download_is_rejected_with_integrity_error() {
        let good_sha = "a".repeat(64);
        let manifest = format!("{good_sha}  Pi-Wm-0.2.1-Setup-x64.exe\n");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_json = base.clone();

        let router = Router::new()
            .route(
                "/repos/333-wg/pi-wm/releases/latest",
                get(move || {
                    let b = base_json.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "tag_name": "v0.2.1",
                            "draft": false,
                            "prerelease": false,
                            "assets": [
                                {
                                    "name": "Pi-Wm-0.2.1-Setup-x64.exe",
                                    "size": 10,
                                    "browser_download_url": format!("{b}/dl/setup.exe")
                                },
                                {
                                    "name": "Pi-Wm-0.2.1-windows-x64.sha256",
                                    "size": manifest.len(),
                                    "browser_download_url": format!("{b}/dl/sha")
                                }
                            ]
                        }))
                    }
                }),
            )
            .route("/dl/setup.exe", get(|| async { b"corrupted!".to_vec() }))
            .route("/dl/sha", get(move || {
                let m = format!("{good_sha}  Pi-Wm-0.2.1-Setup-x64.exe\n");
                async move { m }
            }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let updater = make_test_updater(
            tmp.path(),
            base,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let _ = updater.dispatch("check", None).await.unwrap();
        let _ = updater.dispatch("download", None).await.unwrap();
        let mut cur = updater.snapshot();
        for _ in 0..40 {
            if cur.status == "error" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            cur = updater.snapshot();
        }
        assert_eq!(cur.status, "error");
        assert_eq!(cur.error.as_deref(), Some("integrity"));
        assert!(!tmp.path().join("updates/Pi-Wm-0.2.1-Setup-x64.exe").exists());
    }

    #[tokio::test]
    async fn classifies_no_release_and_latest_and_persists_preferences() {
        let base_404 = spawn_mock_server(Router::new().route(
            "/repos/333-wg/pi-wm/releases/latest",
            get(|| async { StatusCode::NOT_FOUND }),
        ))
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let updater = make_test_updater(
            tmp.path(),
            base_404,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let res = updater.dispatch("check", None).await.unwrap();
        assert_eq!(res.status, "error");
        assert_eq!(res.error.as_deref(), Some("no-release"));

        // Toggle auto-check off and defer -> persists across restarts
        let s1 = updater.dispatch("auto-check", Some(false)).await.unwrap();
        assert!(!s1.auto_check);
        let s2 = updater.dispatch("defer", None).await.unwrap();
        assert!(s2.deferred_until > Utc::now().timestamp_millis());

        let reloaded = make_test_updater(
            tmp.path(),
            "http://127.0.0.1:1".into(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let snap = reloaded.snapshot();
        assert!(!snap.auto_check);
        assert_eq!(snap.deferred_until, s2.deferred_until);
    }

    #[tokio::test]
    async fn same_version_reports_latest_and_digest_fallback_verifies() {
        let base_same = spawn_mock_server(Router::new().route(
            "/repos/333-wg/pi-wm/releases/latest",
            get(|| async {
                axum::Json(serde_json::json!({
                    "tag_name": "v0.2.0",
                    "draft": false,
                    "prerelease": false,
                    "assets": []
                }))
            }),
        ))
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let updater = make_test_updater(
            tmp.path(),
            base_same,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let latest = updater.dispatch("check", None).await.unwrap();
        assert_eq!(latest.status, "latest");
        assert!(latest.next_version.is_none());

        // Digest fallback (no .sha256 file uploaded, only GitHub asset.digest)
        let payload = b"portable-or-setup-with-github-digest".to_vec();
        let digest_hex = hex::encode(Sha256::digest(&payload));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_digest = format!("http://{addr}");
        let base_json = base_digest.clone();
        let payload_len = payload.len();
        let digest_field = format!("sha256:{digest_hex}");

        let router = Router::new()
            .route(
                "/repos/333-wg/pi-wm/releases/latest",
                get(move || {
                    let b = base_json.clone();
                    let d = digest_field.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "tag_name": "v0.3.0",
                            "draft": false,
                            "prerelease": false,
                            "assets": [
                                {
                                    "name": "Pi-Wm-0.3.0-Setup-x64.exe",
                                    "size": payload_len,
                                    "digest": d,
                                    "browser_download_url": format!("{b}/dl/setup.exe")
                                }
                            ]
                        }))
                    }
                }),
            )
            .route("/dl/setup.exe", get(move || {
                let p = payload.clone();
                async move { p }
            }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let tmp2 = tempfile::tempdir().unwrap();
        let updater2 = make_test_updater(
            tmp2.path(),
            base_digest,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(updater2.dispatch("check", None).await.unwrap().status, "available");
        let _ = updater2.dispatch("download", None).await.unwrap();
        let mut ready = updater2.snapshot();
        for _ in 0..40 {
            if ready.status == "ready" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            ready = updater2.snapshot();
        }
        assert_eq!(ready.status, "ready");
    }

    #[tokio::test]
    async fn classifies_rate_limit_and_access_errors() {
        let base_rl = spawn_mock_server(Router::new().route(
            "/repos/333-wg/pi-wm/releases/latest",
            get(|| async {
                (
                    StatusCode::FORBIDDEN,
                    [("x-ratelimit-remaining", "0")],
                    "API rate limit exceeded",
                )
            }),
        ))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let updater = make_test_updater(
            tmp.path(),
            base_rl,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let res = updater.dispatch("check", None).await.unwrap();
        assert_eq!(res.status, "error");
        assert_eq!(res.error.as_deref(), Some("rate-limit"));

        let base_access = spawn_mock_server(Router::new().route(
            "/repos/333-wg/pi-wm/releases/latest",
            get(|| async { (StatusCode::FORBIDDEN, "Private repository") }),
        ))
        .await;
        let tmp2 = tempfile::tempdir().unwrap();
        let updater2 = make_test_updater(
            tmp2.path(),
            base_access,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let res2 = updater2.dispatch("check", None).await.unwrap();
        assert_eq!(res2.status, "error");
        assert_eq!(res2.error.as_deref(), Some("access"));
    }

    #[tokio::test]
    async fn falls_back_to_github_web_release_when_api_is_rate_limited() {
        let payload = b"web-fallback-setup-binary-v0.2.2".to_vec();
        let expected_sha = hex::encode(Sha256::digest(&payload));
        let manifest = format!("{expected_sha}  Pi-Wm-0.2.2-Setup-x64.exe\n");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_redirect = base.clone();
        let payload_route = payload.clone();

        let router = Router::new()
            .route(
                "/repos/333-wg/pi-wm/releases/latest",
                get(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        [("x-ratelimit-remaining", "0")],
                        "API rate limit exceeded",
                    )
                }),
            )
            .route(
                "/333-wg/pi-wm/releases/latest",
                get(move || {
                    let loc = format!("{base_redirect}/333-wg/pi-wm/releases/tag/v0.2.2");
                    async move { (StatusCode::FOUND, [(reqwest::header::LOCATION, loc)]) }
                }),
            )
            .route(
                "/333-wg/pi-wm/releases/download/v0.2.2/Pi-Wm-0.2.2-windows-x64.sha256",
                get(move || {
                    let m = manifest.clone();
                    async move { m }
                }),
            )
            .route(
                "/333-wg/pi-wm/releases/download/v0.2.2/Pi-Wm-0.2.2-Setup-x64.exe",
                get(move || {
                    let p = payload_route.clone();
                    async move { p }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let updater = make_test_updater_with_web(
            tmp.path(),
            base.clone(),
            Some(base),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );

        let checked = updater.dispatch("check", None).await.unwrap();
        assert_eq!(checked.status, "available");
        assert_eq!(checked.next_version.as_deref(), Some("0.2.2"));

        let _ = updater.dispatch("download", None).await.unwrap();
        let mut cur = updater.snapshot();
        for _ in 0..40 {
            if cur.status == "ready" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            cur = updater.snapshot();
        }
        assert_eq!(cur.status, "ready");
        assert_eq!(cur.progress, 100.0);
    }

    #[tokio::test]
    async fn skip_version_persists_across_restarts_and_clears_on_download() {
        let payload = b"skip-test-binary".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));
        let manifest = format!("{sha}  Pi-Wm-0.2.2-Setup-x64.exe\n");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_json = base.clone();
        let payload_len = payload.len();

        let router = Router::new()
            .route(
                "/repos/333-wg/pi-wm/releases/latest",
                get(move || {
                    let b = base_json.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "tag_name": "v0.2.2",
                            "draft": false,
                            "prerelease": false,
                            "body": "### Highlights\n- Startup modal",
                            "assets": [
                                {
                                    "name": "Pi-Wm-0.2.2-Setup-x64.exe",
                                    "size": payload_len,
                                    "browser_download_url": format!("{b}/dl/setup.exe")
                                },
                                {
                                    "name": "Pi-Wm-0.2.2-windows-x64.sha256",
                                    "size": manifest.len(),
                                    "browser_download_url": format!("{b}/dl/sha")
                                }
                            ]
                        }))
                    }
                }),
            )
            .route("/dl/setup.exe", get(move || {
                let p = payload.clone();
                async move { p }
            }))
            .route("/dl/sha", get(move || {
                let m = format!("{sha}  Pi-Wm-0.2.2-Setup-x64.exe\n");
                async move { m }
            }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let updater = make_test_updater(
            tmp.path(),
            base.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );

        let checked = updater.dispatch("check", None).await.unwrap();
        assert_eq!(checked.status, "available");
        assert_eq!(checked.next_version.as_deref(), Some("0.2.2"));
        assert!(checked.skipped_version.is_none());

        let skipped = updater.dispatch("skip", None).await.unwrap();
        assert_eq!(skipped.skipped_version.as_deref(), Some("0.2.2"));

        // Reloading from disk preserves skipped_version
        let reloaded = make_test_updater(
            tmp.path(),
            base,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(reloaded.snapshot().skipped_version.as_deref(), Some("0.2.2"));

        // Starting a manual download clears skipped_version
        let _ = reloaded.dispatch("check", None).await.unwrap();
        let dl = reloaded.dispatch("download", None).await.unwrap();
        assert!(dl.skipped_version.is_none());
    }
}
