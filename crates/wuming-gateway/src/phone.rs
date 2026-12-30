use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State, WebSocketUpgrade},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Json, Response},
    routing::any,
    Router,
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine as _,
};
use chrono::{DateTime, Duration, Utc};
use qrcode::render::svg;
use qrcode::QrCode;
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;
use url::Url;
use wuming_protocol::PhoneDeviceRecord;
use wuming_store::Store;

use crate::compat_http::{get_embedded_web_asset, percent_decode};
use crate::compat_ws::handle_phone_ws;
use crate::phone_tunnel::{validate_cloudflared_executable, PhoneTunnel};
use crate::GatewayState;

pub const PHONE_COOKIE_NAME: &str = "__Host-wuming-phone";
const DEVICE_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const PAIR_TTL_MS: i64 = 5 * 60 * 1000;
const MAX_PHONE_JSON_BYTES: usize = 4096;
const MAX_PHONE_UPLOAD_BYTES: usize = 10 * 1024 * 1024;
const MAX_CONCURRENT_WS_PER_DEVICE: usize = 4;
const DEFAULT_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'self'";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingOffer {
    pub code: String,
    pub expires_at: DateTime<Utc>,
    pub pair_url: String,
    pub qr_svg: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneConfiguration {
    pub mode: String,
    pub origin: String,
    pub port: u16,
    pub executable: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredPhoneDevice {
    pub id: String,
    pub name: String,
    pub owner_id: String,
    pub workspace_ids: Vec<String>,
    #[serde(default)]
    pub workbench: bool,
    pub origin: String,
    pub token_hash: String,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone)]
pub struct PhonePrincipal {
    pub device_id: String,
    pub workbench: bool,
    pub workspace_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PhoneDeviceStoreFile {
    version: u32,
    #[serde(default)]
    devices: Vec<StoredPhoneDevice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    configuration: Option<PhoneConfiguration>,
}

#[derive(Debug, Clone)]
struct PendingPair {
    id: String,
    name: String,
    claim_hash: String,
    expires_at: i64,
    approved: bool,
    workbench: bool,
}

#[derive(Debug, Clone)]
struct ActivePair {
    hash: String,
    expires_at: i64,
}

#[derive(Debug, Clone)]
struct RateBucket {
    count: u32,
    since: i64,
}

struct PhoneAccessInner {
    store_path: Option<PathBuf>,
    // Legacy v1 phone flags (preserved for /api/v1/phone/* compatibility)
    legacy_enabled: bool,
    legacy_pending_codes: HashMap<String, DateTime<Utc>>,
    legacy_public_base_url: Option<String>,
    // Independent phone listener state (1:1 Pi-Wm phone access)
    listener_port: Option<u16>,
    listener_cancel: Option<CancellationToken>,
    listener_task: Option<tokio::task::JoinHandle<()>>,
    cleanup_task: Option<tokio::task::JoinHandle<()>>,
    origin: Option<String>,
    configuration: Option<PhoneConfiguration>,
    devices: Vec<StoredPhoneDevice>,
    pending: HashMap<String, PendingPair>,
    pair: Option<ActivePair>,
    rates: HashMap<String, RateBucket>,
    ws_counts: HashMap<String, usize>,
}

impl Default for PhoneAccessInner {
    fn default() -> Self {
        Self {
            store_path: None,
            legacy_enabled: false,
            legacy_pending_codes: HashMap::new(),
            legacy_public_base_url: None,
            listener_port: None,
            listener_cancel: None,
            listener_task: None,
            cleanup_task: None,
            origin: None,
            configuration: None,
            devices: Vec::new(),
            pending: HashMap::new(),
            pair: None,
            rates: HashMap::new(),
            ws_counts: HashMap::new(),
        }
    }
}

#[derive(Clone)]
pub struct PhoneAccessManager {
    inner: Arc<Mutex<PhoneAccessInner>>,
    control_lock: Arc<AsyncMutex<()>>,
    tunnel: PhoneTunnel,
    revoke_tx: broadcast::Sender<Option<String>>,
    clock_offset_ms: Arc<AtomicI64>,
}

impl Default for PhoneAccessManager {
    fn default() -> Self {
        Self::new()
    }
}

pub struct PhoneWsGuard {
    manager: PhoneAccessManager,
    device_id: String,
}

impl Drop for PhoneWsGuard {
    fn drop(&mut self) {
        let mut g = self.manager.inner.lock().unwrap();
        if let Some(count) = g.ws_counts.get_mut(&self.device_id) {
            if *count <= 1 {
                g.ws_counts.remove(&self.device_id);
            } else {
                *count -= 1;
            }
        }
    }
}

pub fn phone_command_allowed(cmd_type: &str, workbench: bool) -> bool {
    if workbench
        && matches!(
            cmd_type,
            "session.create"
                | "session.rename"
                | "session.archive"
                | "session.model.set"
                | "session.thinking.set"
                | "model.custom.test"
                | "skill.list"
        )
    {
        return true;
    }
    matches!(
        cmd_type,
        "workspace.list"
            | "model.list"
            | "session.list"
            | "session.attach"
            | "session.detach"
            | "session.snapshot.get"
            | "turn.prompt"
            | "turn.abort"
            | "approval.respond"
            | "session.run.list"
            | "team.list"
            | "team.get"
            | "team.pause"
            | "team.resume"
            | "team.stop"
            | "team.review"
            | "team.continue"
    )
}

fn random_secret() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn hash_exact(value: &str) -> String {
    let mut h = Sha256::new();
    h.update(value.as_bytes());
    hex::encode(h.finalize())
}

pub fn hash_token(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(token.trim().as_bytes());
    hex::encode(h.finalize())
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn origin_host(origin: &str) -> Option<String> {
    let u = Url::parse(origin).ok()?;
    let host = u.host_str()?;
    Some(match u.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    })
}

fn fail_json(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": msg.into() })))
}

fn sanitize_device_name(raw: Option<&str>) -> String {
    match raw {
        Some(s) => s
            .chars()
            .filter(|&c| {
                let code = c as u32;
                code >= 0x20 && code != 0x7f
            })
            .take(80)
            .collect(),
        None => "手机浏览器".into(),
    }
}

impl PhoneAccessManager {
    pub fn new() -> Self {
        let (revoke_tx, _) = broadcast::channel(64);
        Self {
            inner: Arc::new(Mutex::new(PhoneAccessInner::default())),
            control_lock: Arc::new(AsyncMutex::new(())),
            tunnel: PhoneTunnel::new(),
            revoke_tx,
            clock_offset_ms: Arc::new(AtomicI64::new(0)),
        }
    }

    pub fn with_store_path(store_path: PathBuf) -> Self {
        let mgr = Self::new();
        {
            let mut g = mgr.inner.lock().unwrap();
            g.store_path = Some(store_path.clone());
            if let Ok(raw) = std::fs::read_to_string(&store_path) {
                if let Ok(parsed) = serde_json::from_str::<PhoneDeviceStoreFile>(&raw) {
                    if parsed.version == 1 && parsed.devices.len() <= 32 {
                        if let Some(c) = parsed.configuration {
                            if c.mode == "proxy" || c.mode == "cloudflare" {
                                g.configuration = Some(c);
                            }
                        }
                        g.devices = parsed
                            .devices
                            .into_iter()
                            .filter(|d| is_valid_sha256_hex(&d.token_hash))
                            .collect();
                    }
                }
            }
        }
        mgr
    }

    pub fn now_ms(&self) -> i64 {
        Utc::now().timestamp_millis() + self.clock_offset_ms.load(Ordering::Relaxed)
    }

    #[doc(hidden)]
    pub fn advance_clock_ms_for_test(&self, delta_ms: i64) {
        self.clock_offset_ms.fetch_add(delta_ms, Ordering::Relaxed);
    }

    pub fn subscribe_revocations(&self) -> broadcast::Receiver<Option<String>> {
        self.revoke_tx.subscribe()
    }

    fn persist_locked(&self, g: &PhoneAccessInner) -> Result<(), String> {
        let Some(ref path) = g.store_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("无法创建手机设备存储目录：{e}"))?;
        }
        let file = PhoneDeviceStoreFile {
            version: 1,
            devices: g.devices.clone(),
            configuration: g.configuration.clone(),
        };
        let bytes = serde_json::to_vec(&file)
            .map_err(|e| format!("序列化手机设备存储失败：{e}"))?;
        let tmp = PathBuf::from(format!("{}.tmp", path.display()));
        std::fs::write(&tmp, bytes).map_err(|e| format!("写入手机设备存储失败：{e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, path).map_err(|e| format!("保存手机设备存储失败：{e}"))?;
        Ok(())
    }

    fn set_origin(&self, value: Option<String>) {
        let changed = {
            let mut g = self.inner.lock().unwrap();
            let changed = g.origin != value;
            if changed {
                g.pair = None;
                g.pending.clear();
            }
            g.origin = value;
            changed
        };
        if changed {
            let _ = self.revoke_tx.send(None);
        }
    }

    fn check_rate_limit(&self, key: &str, maximum: u32) -> Result<(), (StatusCode, String)> {
        let now = self.now_ms();
        let mut g = self.inner.lock().unwrap();
        let entry = g.rates.entry(key.to_string()).or_insert(RateBucket {
            count: 0,
            since: now,
        });
        if now - entry.since >= 60_000 {
            entry.count = 1;
            entry.since = now;
            return Ok(());
        }
        entry.count += 1;
        if entry.count > maximum {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "请求过于频繁，请稍后重试".into(),
            ));
        }
        Ok(())
    }

    pub fn is_device_active(&self, device_id: &str) -> bool {
        let now = self.now_ms();
        let g = self.inner.lock().unwrap();
        g.listener_port.is_some()
            && g.origin.is_some()
            && g.devices.iter().any(|d| {
                d.id == device_id && d.expires_at > now && Some(d.origin.as_str()) == g.origin.as_deref()
            })
    }

    pub fn check_ws_message(&self, device_id: &str) -> Result<(), (u16, &'static str)> {
        if !self.is_device_active(device_id) {
            return Err((1008, "Phone access revoked"));
        }
        if self
            .check_rate_limit(&format!("message:{device_id}"), 180)
            .is_err()
        {
            return Err((1008, "Phone request rate limit"));
        }
        Ok(())
    }

    pub fn register_ws_connection(&self, device_id: &str) -> Result<PhoneWsGuard, StatusCode> {
        let mut g = self.inner.lock().unwrap();
        let count = g.ws_counts.entry(device_id.to_string()).or_insert(0);
        if *count >= MAX_CONCURRENT_WS_PER_DEVICE {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        *count += 1;
        Ok(PhoneWsGuard {
            manager: self.clone(),
            device_id: device_id.to_string(),
        })
    }

    pub fn status_json(&self) -> Value {
        let now = self.now_ms();
        let tunnel = self.tunnel.status();
        let g = self.inner.lock().unwrap();
        let enabled = g.listener_port.is_some();
        let url = g.origin.as_ref().map(|o| format!("{o}/phone"));
        let pending: Vec<Value> = g
            .pending
            .values()
            .filter(|p| p.expires_at > now && !p.approved)
            .map(|p| json!({ "id": p.id, "name": p.name }))
            .collect();
        let devices: Vec<Value> = g
            .devices
            .iter()
            .filter(|d| d.expires_at > now)
            .map(|d| {
                json!({
                    "id": d.id,
                    "name": d.name,
                    "createdAt": d.created_at,
                    "expiresAt": d.expires_at,
                    "origin": d.origin,
                    "workbench": d.workbench,
                })
            })
            .collect();
        let mut obj = json!({
            "enabled": enabled,
            "port": g.listener_port,
            "url": url,
            "tunnel": tunnel,
            "pending": pending,
            "devices": devices,
        });
        if let Some(ref cfg) = g.configuration {
            obj["configuration"] = serde_json::to_value(cfg).unwrap_or(Value::Null);
        }
        obj
    }

    pub async fn control(
        &self,
        state: &GatewayState,
        action: &str,
        input: &Value,
    ) -> Result<Value, (StatusCode, Json<Value>)> {
        let _guard = self.control_lock.lock().await;
        match action {
            "status" => Ok(self.status_json()),
            "disable" => {
                self.close_unlocked().await;
                Ok(self.status_json())
            }
            "revoke" => {
                let id = input
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                {
                    let mut g = self.inner.lock().unwrap();
                    g.devices.retain(|d| d.id != id);
                    self.persist_locked(&g)
                        .map_err(|e| fail_json(StatusCode::INTERNAL_SERVER_ERROR, e))?;
                }
                let _ = state.orchestrator.store().revoke_phone_device(&id);
                let _ = self.revoke_tx.send(Some(id));
                Ok(self.status_json())
            }
            "enable" => {
                if self.inner.lock().unwrap().listener_port.is_some() {
                    return Err(fail_json(
                        StatusCode::CONFLICT,
                        "请先关闭手机访问再更改连接配置",
                    ));
                }
                let port_val = match input.get("port") {
                    None | Some(Value::Null) => 0i64,
                    Some(v) => v
                        .as_i64()
                        .filter(|&p| p == 0 || (1024..=65535).contains(&p))
                        .ok_or_else(|| {
                            fail_json(StatusCode::BAD_REQUEST, "端口必须是 0 或 1024–65535")
                        })?,
                };
                if port_val != 0 && !(1024..=65535).contains(&port_val) {
                    return Err(fail_json(
                        StatusCode::BAD_REQUEST,
                        "端口必须是 0 或 1024–65535",
                    ));
                }
                let port = port_val as u16;
                let mode = input.get("mode").and_then(Value::as_str).unwrap_or("");
                if mode != "proxy" && mode != "cloudflare" {
                    return Err(fail_json(
                        StatusCode::BAD_REQUEST,
                        "请选择固定 HTTPS 入口或 Cloudflare 临时隧道",
                    ));
                }

                let mut origin: Option<String> = None;
                let mut executable = String::new();
                if mode == "proxy" {
                    let raw_origin = input.get("origin").and_then(Value::as_str).unwrap_or("");
                    let parsed = Url::parse(raw_origin).map_err(|_| {
                        fail_json(StatusCode::BAD_REQUEST, "请输入不带路径的 HTTPS 域名")
                    })?;
                    if parsed.scheme() != "https"
                        || !parsed.username().is_empty()
                        || parsed.password().is_some()
                        || parsed.path() != "/"
                        || parsed.query().is_some()
                        || parsed.fragment().is_some()
                        || parsed.host_str().is_none()
                    {
                        return Err(fail_json(
                            StatusCode::BAD_REQUEST,
                            "请输入不带路径的 HTTPS 域名",
                        ));
                    }
                    if port == 0 {
                        return Err(fail_json(
                            StatusCode::BAD_REQUEST,
                            "固定反向代理需要指定本机端口",
                        ));
                    }
                    origin = Some(parsed.origin().ascii_serialization());
                } else {
                    executable = input
                        .get("executable")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    validate_cloudflared_executable(&executable)
                        .map_err(|e| fail_json(StatusCode::BAD_REQUEST, e))?;
                }

                // Verify embedded frontend shell exists before binding listener.
                if get_embedded_web_asset("index.html").is_none() {
                    return Err(fail_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "内置手机前端资源缺失，无法启动手机入口",
                    ));
                }

                let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
                    .await
                    .map_err(|e| {
                        fail_json(
                            StatusCode::BAD_REQUEST,
                            format!("无法监听本机回环端口 {port}：{e}"),
                        )
                    })?;
                let bound_port = listener
                    .local_addr()
                    .map_err(|e| fail_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                    .port();

                let cancel = CancellationToken::new();
                let shutdown_token = cancel.clone();
                let phone_router = build_phone_router(state.clone());
                let server_task = tokio::spawn(async move {
                    let _ = axum::serve(listener, phone_router)
                        .with_graceful_shutdown(async move {
                            shutdown_token.cancelled().await;
                        })
                        .await;
                });

                let cleanup_mgr = self.clone();
                let cleanup_cancel = cancel.clone();
                let cleanup_task = tokio::spawn(async move {
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
                    loop {
                        tokio::select! {
                            _ = cleanup_cancel.cancelled() => break,
                            _ = interval.tick() => {
                                cleanup_mgr.sweep_expired();
                            }
                        }
                    }
                });

                let persist_result = {
                    let mut g = self.inner.lock().unwrap();
                    g.listener_port = Some(bound_port);
                    g.listener_cancel = Some(cancel);
                    g.listener_task = Some(server_task);
                    g.cleanup_task = Some(cleanup_task);
                    g.configuration = Some(PhoneConfiguration {
                        mode: mode.to_string(),
                        origin: origin.clone().unwrap_or_default(),
                        port,
                        executable: executable.clone(),
                    });
                    self.persist_locked(&g)
                };
                if let Err(e) = persist_result {
                    self.close_unlocked().await;
                    return Err(fail_json(StatusCode::INTERNAL_SERVER_ERROR, e));
                }
                self.set_origin(origin);

                if mode == "cloudflare" {
                    let mgr = self.clone();
                    let cb = Arc::new(move |new_url: Option<String>| {
                        mgr.set_origin(new_url);
                    });
                    if let Err(e) = self.tunnel.start(&executable, bound_port, cb) {
                        self.close_unlocked().await;
                        return Err(fail_json(StatusCode::BAD_REQUEST, e));
                    }
                }

                Ok(self.status_json())
            }
            "pairing" => {
                let origin = {
                    let g = self.inner.lock().unwrap();
                    if g.listener_port.is_none() {
                        None
                    } else {
                        g.origin.clone()
                    }
                }
                .ok_or_else(|| fail_json(StatusCode::CONFLICT, "手机入口尚未就绪"))?;

                let value = random_secret();
                let expires_at = self.now_ms() + PAIR_TTL_MS;
                {
                    let mut g = self.inner.lock().unwrap();
                    g.pair = Some(ActivePair {
                        hash: hash_exact(&value),
                        expires_at,
                    });
                }
                Ok(json!({
                    "url": format!("{origin}/phone#pair={value}"),
                    "expiresAt": expires_at,
                }))
            }
            "approve" | "reject" => {
                let ready = {
                    let g = self.inner.lock().unwrap();
                    g.listener_port.is_some() && g.origin.is_some()
                };
                if !ready {
                    return Err(fail_json(StatusCode::CONFLICT, "手机入口尚未就绪"));
                }
                let id = input.get("id").and_then(Value::as_str).unwrap_or("");
                let now = self.now_ms();
                {
                    let mut g = self.inner.lock().unwrap();
                    match g.pending.get_mut(id) {
                        Some(p) if p.expires_at > now => {
                            if action == "approve" {
                                p.approved = true;
                                p.workbench =
                                    input.get("workbench").and_then(Value::as_bool) == Some(true);
                            } else {
                                g.pending.remove(id);
                            }
                        }
                        _ => return Err(fail_json(StatusCode::NOT_FOUND, "配对已过期")),
                    }
                }
                Ok(self.status_json())
            }
            _ => Err(fail_json(StatusCode::NOT_FOUND, "Unknown action")),
        }
    }

    pub async fn close(&self) {
        let _guard = self.control_lock.lock().await;
        self.close_unlocked().await;
    }

    /// Best-effort synchronous cleanup suitable for window exit hooks.
    pub fn close_sync(&self) {
        self.tunnel.stop();
        let (cancel, cleanup_task, listener_task) = {
            let mut g = self.inner.lock().unwrap();
            g.listener_port = None;
            g.origin = None;
            g.pair = None;
            g.pending.clear();
            g.rates.clear();
            (
                g.listener_cancel.take(),
                g.cleanup_task.take(),
                g.listener_task.take(),
            )
        };
        if let Some(c) = cancel {
            c.cancel();
        }
        if let Some(t) = cleanup_task {
            t.abort();
        }
        if let Some(t) = listener_task {
            t.abort();
        }
        let _ = self.revoke_tx.send(None);
    }

    async fn close_unlocked(&self) {
        self.tunnel.stop();
        let (cancel, cleanup_task, listener_task) = {
            let mut g = self.inner.lock().unwrap();
            g.listener_port = None;
            g.origin = None;
            g.pair = None;
            g.pending.clear();
            g.rates.clear();
            (
                g.listener_cancel.take(),
                g.cleanup_task.take(),
                g.listener_task.take(),
            )
        };
        let _ = self.revoke_tx.send(None);
        if let Some(c) = cancel {
            c.cancel();
        }
        if let Some(t) = cleanup_task {
            t.abort();
        }
        if let Some(t) = listener_task {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), t).await;
        }
    }

    fn sweep_expired(&self) {
        let now = self.now_ms();
        let expired_ids: Vec<String> = {
            let mut g = self.inner.lock().unwrap();
            let expired: Vec<String> = g
                .devices
                .iter()
                .filter(|d| d.expires_at <= now)
                .map(|d| d.id.clone())
                .collect();
            g.pending.retain(|_, p| p.expires_at > now);
            g.rates.retain(|_, r| now - r.since <= 60_000);
            expired
        };
        for id in expired_ids {
            let _ = self.revoke_tx.send(Some(id));
        }
    }

    fn authenticate_cookie(&self, headers: &HeaderMap) -> Option<PhonePrincipal> {
        let cookie_header = headers.get(header::COOKIE)?.to_str().ok()?;
        let token = cookie_header
            .split(';')
            .map(str::trim)
            .find_map(|part| part.strip_prefix(&format!("{PHONE_COOKIE_NAME}=")))?;
        if token.is_empty() || token.len() > 128 {
            return None;
        }
        let hashed = hash_exact(token);
        let now = self.now_ms();
        let g = self.inner.lock().unwrap();
        if g.listener_port.is_none() || g.origin.is_none() {
            return None;
        }
        let origin = g.origin.as_deref()?;
        let dev = g.devices.iter().find(|d| {
            d.token_hash == hashed && d.expires_at > now && d.origin == origin
        })?;
        Some(PhonePrincipal {
            device_id: dev.id.clone(),
            workbench: dev.workbench,
            workspace_ids: dev.workspace_ids.clone(),
        })
    }

    fn check_origin(
        &self,
        headers: &HeaderMap,
        require_origin_header: bool,
        shell_navigation: bool,
    ) -> Result<(), (StatusCode, String)> {
        let origin = {
            let g = self.inner.lock().unwrap();
            if g.listener_port.is_none() {
                None
            } else {
                g.origin.clone()
            }
        }
        .ok_or_else(|| (StatusCode::SERVICE_UNAVAILABLE, "手机入口不可用".into()))?;

        let expected_host = origin_host(&origin)
            .ok_or_else(|| (StatusCode::SERVICE_UNAVAILABLE, "手机入口不可用".into()))?;
        let req_host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if req_host != expected_host {
            return Err((StatusCode::FORBIDDEN, "Host rejected".into()));
        }
        if shell_navigation {
            return Ok(());
        }
        let req_origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
        if require_origin_header {
            if req_origin != Some(origin.as_str()) {
                return Err((StatusCode::FORBIDDEN, "Origin rejected".into()));
            }
        } else if let Some(ro) = req_origin {
            if ro != origin.as_str() {
                return Err((StatusCode::FORBIDDEN, "Origin rejected".into()));
            }
        }
        let sec_fetch_site = headers
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if sec_fetch_site == "cross-site" || sec_fetch_site == "same-site" {
            return Err((StatusCode::FORBIDDEN, "Cross-site request rejected".into()));
        }
        Ok(())
    }

    // ---- Legacy /api/v1/phone/* compatibility helpers ----

    pub fn is_enabled(&self) -> bool {
        let g = self.inner.lock().unwrap();
        g.listener_port.is_some() || g.legacy_enabled
    }

    pub fn public_base_url(&self) -> Option<String> {
        let g = self.inner.lock().unwrap();
        g.origin.clone().or_else(|| g.legacy_public_base_url.clone())
    }

    pub fn set_enabled(&self, enabled: bool) {
        let mut g = self.inner.lock().unwrap();
        g.legacy_enabled = enabled;
        if !enabled {
            g.legacy_pending_codes.clear();
            g.legacy_public_base_url = None;
        }
    }

    pub fn create_pairing_offer(&self, base_url: &str) -> Result<PairingOffer, String> {
        let mut g = self.inner.lock().unwrap();
        if !g.legacy_enabled && g.listener_port.is_none() {
            return Err("手机远程访问默认关闭，请先显式开启后再生成配对二维码".into());
        }
        let code_num: u32 = rand::thread_rng().gen_range(100_000..999_999);
        let code = format!("{code_num}");
        let expires_at = Utc::now() + Duration::minutes(5);
        g.legacy_pending_codes.insert(code.clone(), expires_at);

        let effective_base = g
            .origin
            .as_deref()
            .or(g.legacy_public_base_url.as_deref())
            .unwrap_or(base_url)
            .trim_end_matches('/');
        let pair_url = format!("{effective_base}/phone?code={code}");
        let qr_svg = QrCode::new(pair_url.as_bytes())
            .map(|qr| {
                qr.render::<svg::Color>()
                    .min_dimensions(180, 180)
                    .dark_color(svg::Color("#111827"))
                    .light_color(svg::Color("#ffffff"))
                    .build()
            })
            .unwrap_or_default();

        Ok(PairingOffer {
            code,
            expires_at,
            pair_url,
            qr_svg,
        })
    }

    pub fn confirm_pairing(
        &self,
        store: &Store,
        code: &str,
        device_name: &str,
        full_chat_enabled: bool,
    ) -> Result<(PhoneDeviceRecord, String), String> {
        let mut g = self.inner.lock().unwrap();
        if !g.legacy_enabled && g.listener_port.is_none() {
            return Err("手机远程访问未开启".into());
        }
        let Some(exp) = g.legacy_pending_codes.remove(code.trim()) else {
            return Err("配对码无效或已使用".into());
        };
        if Utc::now() > exp {
            return Err("配对码已过期，请重新生成".into());
        }
        drop(g);

        let raw_token = format!("phn_{}", crate::generate_auth_token());
        let token_hash = hash_token(&raw_token);
        let rec = store
            .register_phone_device(device_name, &token_hash, full_chat_enabled)
            .map_err(|e| e.to_string())?;
        Ok((rec, raw_token))
    }

    pub fn verify_phone_token(&self, store: &Store, raw_token: &str) -> Option<PhoneDeviceRecord> {
        if !self.is_enabled() {
            return None;
        }
        let h = hash_token(raw_token);
        store.find_phone_device_by_hash(&h).ok().flatten()
    }
}

// ---- Independent Phone Listener HTTP + WebSocket Server ----

fn build_phone_router(state: GatewayState) -> Router {
    Router::new()
        .route("/api/ws", axum::routing::get(phone_ws_upgrade))
        .fallback(any(phone_http_handler))
        .layer(DefaultBodyLimit::max(MAX_PHONE_UPLOAD_BYTES + 4096))
        .with_state(state)
}

fn with_security_headers(mut resp: Response, csp: Option<&str>, cache_control: Option<&str>) -> Response {
    let h = resp.headers_mut();
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_str(cache_control.unwrap_or("no-store"))
            .unwrap_or_else(|_| HeaderValue::from_static("no-store")),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(csp.unwrap_or(DEFAULT_CSP))
            .unwrap_or_else(|_| HeaderValue::from_static(DEFAULT_CSP)),
    );
    resp
}

fn json_security_response(status: StatusCode, value: Value, set_cookie: Option<String>) -> Response {
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8");
    if let Some(cookie) = set_cookie {
        builder = builder.header(header::SET_COOKIE, cookie);
    }
    let resp = builder
        .body(Body::from(serde_json::to_vec(&value).unwrap_or_default()))
        .unwrap();
    with_security_headers(resp, None, None)
}

async fn phone_ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if let Err((status, msg)) = state.phone.check_origin(&headers, true, false) {
        return json_security_response(status, json!({ "error": msg }), None);
    }
    let Some(principal) = state.phone.authenticate_cookie(&headers) else {
        return json_security_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Device pairing required" }),
            None,
        );
    };
    if let Err((status, msg)) = state
        .phone
        .check_rate_limit(&format!("ws:{}", principal.device_id), 60)
    {
        return json_security_response(status, json!({ "error": msg }), None);
    }
    let ws_guard = match state.phone.register_ws_connection(&principal.device_id) {
        Ok(g) => g,
        Err(status) => {
            return json_security_response(status, json!({ "error": "Too Many Requests" }), None);
        }
    };

    let wants_v1 = headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(|raw| raw.split(',').map(str::trim).any(|p| p == "wuming.v1"))
        .unwrap_or(false);

    if wants_v1 {
        ws.protocols(["wuming.v1"])
            .on_upgrade(move |socket| handle_phone_ws(socket, state, principal, ws_guard))
            .into_response()
    } else {
        ws.on_upgrade(move |socket| handle_phone_ws(socket, state, principal, ws_guard))
            .into_response()
    }
}

async fn phone_http_handler(
    State(state): State<GatewayState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let pathname = uri.path();
    let is_get_or_head = method == Method::GET || method == Method::HEAD;
    let sec_mode = headers
        .get("sec-fetch-mode")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let sec_dest = headers
        .get("sec-fetch-dest")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let shell_navigation = is_get_or_head
        && (pathname == "/" || pathname == "/phone")
        && sec_mode == "navigate"
        && sec_dest == "document";

    if let Err((status, msg)) =
        state
            .phone
            .check_origin(&headers, !is_get_or_head, shell_navigation)
    {
        return json_security_response(status, json!({ "error": msg }), None);
    }

    // 1. /api/phone/* pairing & session lifecycle endpoints
    if pathname.starts_with("/api/phone/") {
        if let Err((status, msg)) = state.phone.check_rate_limit("pairing", 180) {
            return json_security_response(status, json!({ "error": msg }), None);
        }
        if pathname == "/api/phone/session" && method == Method::GET {
            let principal = state.phone.authenticate_cookie(&headers);
            return json_security_response(
                StatusCode::OK,
                json!({
                    "authenticated": principal.is_some(),
                    "workbench": principal.map(|p| p.workbench).unwrap_or(false),
                }),
                None,
            );
        }
        if method != Method::POST {
            return json_security_response(
                StatusCode::METHOD_NOT_ALLOWED,
                json!({ "error": "Method not allowed" }),
                None,
            );
        }
        if body.len() > MAX_PHONE_JSON_BYTES {
            return json_security_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": "Request too large" }),
                None,
            );
        }
        let input: Value = if body.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice::<Value>(&body) {
                Ok(v) if v.is_object() => v,
                _ => {
                    return json_security_response(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "Invalid JSON" }),
                        None,
                    );
                }
            }
        };

        if pathname == "/api/phone/pair" {
            if let Err((status, msg)) = state.phone.check_rate_limit("pair-attempt", 20) {
                return json_security_response(status, json!({ "error": msg }), None);
            }
            let now = state.phone.now_ms();
            let secret = input.get("secret").and_then(Value::as_str);
            let mut g = state.phone.inner.lock().unwrap();
            let valid_secret = match (&g.pair, secret) {
                (Some(active), Some(s)) if active.expires_at > now => hash_exact(s) == active.hash,
                _ => false,
            };
            if !valid_secret {
                return json_security_response(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "二维码已过期或已使用，请在电脑上重新生成" }),
                    None,
                );
            }
            let active_device_count = g.devices.iter().filter(|d| d.expires_at > now).count();
            if g.pending.len() >= 8 || active_device_count >= 32 {
                return json_security_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({ "error": "设备或待处理请求数量已达上限" }),
                    None,
                );
            }
            let expires_at = g.pair.take().map(|p| p.expires_at).unwrap_or(now + PAIR_TTL_MS);
            let id = random_secret();
            let claim = random_secret();
            let name = sanitize_device_name(input.get("name").and_then(Value::as_str));
            g.pending.insert(
                id.clone(),
                PendingPair {
                    id: id.clone(),
                    name,
                    claim_hash: hash_exact(&claim),
                    expires_at,
                    approved: false,
                    workbench: false,
                },
            );
            return json_security_response(
                StatusCode::OK,
                json!({ "id": id, "claim": claim }),
                None,
            );
        }

        if pathname == "/api/phone/claim" {
            let id = input.get("id").and_then(Value::as_str).unwrap_or("");
            let claim = input.get("claim").and_then(Value::as_str);
            let now = state.phone.now_ms();

            // Collect current workspaces before locking phone state to avoid lock ordering issues.
            let workspace_ids: Vec<String> = state
                .orchestrator
                .store()
                .list_workspaces()
                .unwrap_or_default()
                .into_iter()
                .map(|w| w.id)
                .collect();

            let mut g = state.phone.inner.lock().unwrap();
            let valid = match (g.pending.get(id), claim) {
                (Some(p), Some(c)) if p.expires_at > now && hash_exact(c) == p.claim_hash => {
                    Some((p.approved, p.workbench, p.name.clone()))
                }
                _ => None,
            };
            let Some((approved, workbench, name)) = valid else {
                return json_security_response(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "配对已过期或被拒绝" }),
                    None,
                );
            };
            if !approved {
                return json_security_response(
                    StatusCode::OK,
                    json!({ "approved": false }),
                    None,
                );
            }
            let Some(origin) = g.origin.clone() else {
                return json_security_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({ "error": "手机入口不可用" }),
                    None,
                );
            };
            let token = random_secret();
            g.devices.retain(|d| d.expires_at > now);
            g.devices.push(StoredPhoneDevice {
                id: id.to_string(),
                name,
                owner_id: "local".into(),
                workspace_ids,
                workbench,
                origin,
                token_hash: hash_exact(&token),
                created_at: now,
                expires_at: now + DEVICE_TTL_MS,
            });
            g.pending.remove(id);
            if let Err(e) = state.phone.persist_locked(&g) {
                return json_security_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e }),
                    None,
                );
            }
            let max_age = DEVICE_TTL_MS / 1000;
            let cookie = format!(
                "{PHONE_COOKIE_NAME}={token}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age={max_age}"
            );
            return json_security_response(
                StatusCode::OK,
                json!({ "approved": true, "workbench": workbench }),
                Some(cookie),
            );
        }

        if pathname == "/api/phone/logout" {
            if let Some(principal) = state.phone.authenticate_cookie(&headers) {
                {
                    let mut g = state.phone.inner.lock().unwrap();
                    g.devices.retain(|d| d.id != principal.device_id);
                    let _ = state.phone.persist_locked(&g);
                }
                let _ = state.phone.revoke_tx.send(Some(principal.device_id));
            }
            let clear_cookie =
                format!("{PHONE_COOKIE_NAME}=; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=0");
            return json_security_response(StatusCode::OK, json!({}), Some(clear_cookie));
        }

        return json_security_response(StatusCode::NOT_FOUND, json!({ "error": "Not found" }), None);
    }

    // 2. Scoped /api/* endpoints (artifact download & workbench upload only)
    if pathname.starts_with("/api/") {
        let Some(principal) = state.phone.authenticate_cookie(&headers) else {
            return json_security_response(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "请先配对设备" }),
                None,
            );
        };
        if let Err((status, msg)) = state
            .phone
            .check_rate_limit(&format!("api:{}", principal.device_id), 600)
        {
            return json_security_response(status, json!({ "error": msg }), None);
        }

        // GET /api/artifacts/{id}
        if method == Method::GET {
            if let Some(rest) = pathname.strip_prefix("/api/artifacts/") {
                if !rest.is_empty() && !rest.contains('/') {
                    let artifact_id = percent_decode(rest);
                    match state.orchestrator.store().read_artifact(&artifact_id) {
                        Ok((meta, bytes)) => {
                            if !principal.workspace_ids.iter().any(|w| w == &meta.workspace_id) {
                                return json_security_response(
                                    StatusCode::FORBIDDEN,
                                    json!({ "error": "此项目未授权给该手机设备" }),
                                    None,
                                );
                            }
                            let resp = Response::builder()
                                .status(StatusCode::OK)
                                .header(header::CONTENT_TYPE, meta.mime_type)
                                .body(Body::from(bytes))
                                .unwrap();
                            return with_security_headers(resp, None, Some("no-store"));
                        }
                        Err(e) => {
                            return json_security_response(
                                StatusCode::NOT_FOUND,
                                json!({ "error": e.to_string() }),
                                None,
                            );
                        }
                    }
                }
            }
        }

        // POST /api/workspaces/{id}/artifacts (requires workbench grant)
        if method == Method::POST && principal.workbench {
            if let Some(rest) = pathname.strip_prefix("/api/workspaces/") {
                if let Some(ws_raw) = rest.strip_suffix("/artifacts") {
                    if !ws_raw.is_empty() && !ws_raw.contains('/') {
                        let ws_id = percent_decode(ws_raw);
                        if !principal.workspace_ids.iter().any(|w| w == &ws_id) {
                            return json_security_response(
                                StatusCode::FORBIDDEN,
                                json!({ "error": "此项目未授权给该手机设备" }),
                                None,
                            );
                        }
                        if let Err((status, msg)) = state
                            .phone
                            .check_rate_limit(&format!("upload:{}", principal.device_id), 30)
                        {
                            return json_security_response(status, json!({ "error": msg }), None);
                        }
                        if body.len() > MAX_PHONE_UPLOAD_BYTES {
                            return json_security_response(
                                StatusCode::PAYLOAD_TOO_LARGE,
                                json!({ "error": "单个附件不能超过 10 MB" }),
                                None,
                            );
                        }
                        if state.orchestrator.store().get_workspace(&ws_id).is_err() {
                            return json_security_response(
                                StatusCode::NOT_FOUND,
                                json!({ "error": "项目不存在" }),
                                None,
                            );
                        }
                        let raw_name = headers
                            .get("x-wuming-file-name")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("upload.bin");
                        let name = percent_decode(raw_name);
                        let mime = headers
                            .get(header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("application/octet-stream");
                        match state
                            .orchestrator
                            .store()
                            .save_artifact(&ws_id, &name, mime, &body)
                        {
                            Ok(meta) => {
                                let kind = if meta.mime_type.starts_with("image/") {
                                    "image"
                                } else {
                                    "file"
                                };
                                return json_security_response(
                                    StatusCode::CREATED,
                                    json!({
                                        "artifact": {
                                            "id": meta.id,
                                            "name": meta.filename,
                                            "mimeType": meta.mime_type,
                                            "size": meta.size_bytes,
                                            "sizeBytes": meta.size_bytes,
                                            "sha256": meta.sha256,
                                            "kind": kind,
                                        }
                                    }),
                                    None,
                                );
                            }
                            Err(e) => {
                                return json_security_response(
                                    StatusCode::BAD_REQUEST,
                                    json!({ "error": e.to_string() }),
                                    None,
                                );
                            }
                        }
                    }
                }
            }
        }

        return json_security_response(
            StatusCode::FORBIDDEN,
            json!({ "error": "此能力仅限电脑端" }),
            None,
        );
    }

    // 3. Static phone shell & hashed assets
    if !is_get_or_head {
        return json_security_response(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": "Method not allowed" }),
            None,
        );
    }

    if pathname == "/" {
        let resp = Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, "/phone")
            .body(Body::empty())
            .unwrap();
        return with_security_headers(resp, None, Some("no-store"));
    }

    if pathname == "/phone" {
        let Some(html_bytes) = get_embedded_web_asset("index.html") else {
            return json_security_response(
                StatusCode::NOT_FOUND,
                json!({ "error": "Not found" }),
                None,
            );
        };
        let html_str = String::from_utf8_lossy(&html_bytes);
        let csp = compute_inline_script_csp(&html_str);
        let resp = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(if method == Method::HEAD {
                Body::empty()
            } else {
                Body::from(html_bytes)
            })
            .unwrap();
        return with_security_headers(resp, Some(&csp), Some("no-store"));
    }

    if let Some(asset_name) = pathname.strip_prefix("/assets/") {
        if !asset_name.is_empty()
            && !asset_name.contains('/')
            && !asset_name.contains("..")
            && asset_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        {
            if let Some(content) = get_embedded_web_asset(&format!("assets/{asset_name}")) {
                let content_type = asset_content_type(asset_name);
                let cache = if is_hashed_static_asset(asset_name) {
                    "public, max-age=31536000, immutable"
                } else {
                    "no-store"
                };
                let resp = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, content_type)
                    .body(if method == Method::HEAD {
                        Body::empty()
                    } else {
                        Body::from(content)
                    })
                    .unwrap();
                return with_security_headers(resp, None, Some(cache));
            }
        }
    }

    json_security_response(StatusCode::NOT_FOUND, json!({ "error": "Not found" }), None)
}

fn asset_content_type(filename: &str) -> &'static str {
    if filename.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if filename.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else if filename.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if filename.ends_with(".png") {
        "image/png"
    } else if filename.ends_with(".woff2") {
        "font/woff2"
    } else {
        "application/octet-stream"
    }
}

fn is_hashed_static_asset(filename: &str) -> bool {
    let stem = filename
        .strip_suffix(".js")
        .or_else(|| filename.strip_suffix(".css"))
        .or_else(|| filename.strip_suffix(".png"))
        .or_else(|| filename.strip_suffix(".woff2"));
    let Some(stem) = stem else {
        return false;
    };
    for (idx, b) in stem.bytes().enumerate() {
        if b == b'-' && idx > 0 {
            let suffix = &stem[idx + 1..];
            if suffix.len() >= 8
                && suffix
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            {
                return true;
            }
        }
    }
    false
}

fn compute_inline_script_csp(html: &str) -> String {
    let mut hashes = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0;
    while let Some(rel_start) = lower[cursor..].find("<script") {
        let start = cursor + rel_start;
        let after_tag = start + 7;
        if let Some(b) = lower.as_bytes().get(after_tag) {
            if b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-' {
                cursor = after_tag;
                continue;
            }
        }
        let Some(rel_gt) = lower[after_tag..].find('>') else {
            break;
        };
        let content_start = after_tag + rel_gt + 1;
        let Some(rel_end) = lower[content_start..].find("</script>") else {
            break;
        };
        let content_end = content_start + rel_end;
        let script_body = &html[content_start..content_end];
        if !script_body.trim().is_empty() {
            let mut h = Sha256::new();
            h.update(script_body.as_bytes());
            let digest = STANDARD.encode(h.finalize());
            hashes.push(format!("'sha256-{digest}'"));
        }
        cursor = content_end + "</script>".len();
    }
    let script_src = if hashes.is_empty() {
        "'self'".to_string()
    } else {
        format!("'self' {}", hashes.join(" "))
    };
    format!(
        "default-src 'self'; script-src {script_src}; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'self'"
    )
}
