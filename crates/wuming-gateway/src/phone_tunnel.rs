use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
struct TunnelStrategy {
    protocol: &'static str,
    ip: &'static str,
    label: &'static str,
}

// Keep OS routing/DNS intact. Alternate transports before trying IPv4-only paths.
const STRATEGIES: [TunnelStrategy; 4] = [
    TunnelStrategy {
        protocol: "http2",
        ip: "auto",
        label: "HTTP/2 · TCP 7844 · 自动 IP",
    },
    TunnelStrategy {
        protocol: "quic",
        ip: "auto",
        label: "QUIC · UDP 7844 · 自动 IP",
    },
    TunnelStrategy {
        protocol: "http2",
        ip: "4",
        label: "HTTP/2 · TCP 7844 · IPv4",
    },
    TunnelStrategy {
        protocol: "quic",
        ip: "4",
        label: "QUIC · UDP 7844 · IPv4",
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelStatus {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub stage: String,
    pub attempt: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<i64>,
}

impl Default for TunnelStatus {
    fn default() -> Self {
        Self {
            state: "off".into(),
            error: None,
            stage: "未启动".into(),
            attempt: 0,
            next_retry_at: None,
        }
    }
}

struct TunnelInner {
    run_id: u64,
    cancel: Option<CancellationToken>,
    config_dir: Option<PathBuf>,
    url: Option<String>,
    status: TunnelStatus,
}

impl Default for TunnelInner {
    fn default() -> Self {
        Self {
            run_id: 0,
            cancel: None,
            config_dir: None,
            url: None,
            status: TunnelStatus::default(),
        }
    }
}

#[derive(Clone, Default)]
pub struct PhoneTunnel {
    inner: Arc<Mutex<TunnelInner>>,
}

pub fn validate_cloudflared_executable(executable: &str) -> Result<PathBuf, String> {
    let trimmed = executable.trim();
    let path = Path::new(trimmed);
    let valid_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|n| n.eq_ignore_ascii_case("cloudflared") || n.eq_ignore_ascii_case("cloudflared.exe"))
        .unwrap_or(false);
    if !path.is_absolute() || !valid_name {
        return Err("请选择已安装 cloudflared 程序的绝对路径".into());
    }
    if !path.is_file() {
        return Err("找不到指定的 cloudflared 程序，请确认路径和文件存在".into());
    }
    Ok(path.to_path_buf())
}

pub fn extract_trycloudflare_url(line: &str) -> Option<String> {
    let mut rest = line;
    while let Some(pos) = rest.find("https://") {
        let after = &rest[pos + 8..];
        let host_len = after
            .bytes()
            .take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'.')
            .count();
        let host = &after[..host_len];
        let next_byte = after.as_bytes().get(host_len).copied();
        let word_boundary = next_byte
            .map(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
            .unwrap_or(true);
        if word_boundary {
            if let Some(sub) = host.strip_suffix(".trycloudflare.com") {
                if !sub.is_empty()
                    && sub
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                {
                    return Some(format!("https://{host}"));
                }
            }
        }
        rest = &rest[pos + 8..];
    }
    None
}

enum LineClass {
    None,
    PermanentFlagError(&'static str),
    Error(String, bool), // (message, is_transport_failure)
}

fn classify_tunnel_line(line: &str, strategy_label: &str) -> LineClass {
    let lower = line.to_ascii_lowercase();
    if lower.contains("flag provided but not defined")
        || lower.contains("unknown flag")
        || lower.contains("incorrect usage")
    {
        return LineClass::PermanentFlagError(
            "cloudflared 不支持所需启动参数，请更新官方版本后重新开启",
        );
    }
    if lower.contains("no such host")
        || lower.contains("failed to resolve")
        || (lower.contains("dns") && lower.contains("failed"))
        || (lower.contains("lookup ")
            && (lower.contains("timeout") || lower.contains("server misbehaving")))
    {
        return LineClass::Error(
            "DNS 解析失败，请检查系统 DNS 与代理 Fake-IP/TUN 兼容性；不会自动更改系统 DNS".into(),
            false,
        );
    }
    if lower.contains("failed to request quick tunnel")
        || lower.contains("quick tunnel provisioning failed")
        || lower.contains("failed to unmarshal quick tunnel")
    {
        return LineClass::Error(
            "Cloudflare 临时入口申请失败，请检查 api.trycloudflare.com 的 HTTPS 连接或稍后重试"
                .into(),
            false,
        );
    }
    if lower.contains("x509")
        || lower.contains("unknown authority")
        || (lower.contains("certificate")
            && (lower.contains("invalid")
                || lower.contains("expired")
                || lower.contains("unknown")))
    {
        return LineClass::Error(
            "隧道 TLS 证书校验失败，请检查系统时间及 HTTPS 检查代理；不会关闭证书校验".into(),
            false,
        );
    }
    if lower.contains("tls handshake")
        || lower.contains("connection reset")
        || lower.contains("forcibly closed")
        || lower.contains("unexpected eof")
    {
        return LineClass::Error(
            format!("TLS/连接被中断（{strategy_label}），请检查代理线路与 TUN 路由"),
            true,
        );
    }
    if lower.contains("timeout")
        || lower.contains("connection refused")
        || lower.contains("failed to dial")
        || lower.contains("network is unreachable")
    {
        return LineClass::Error(
            format!("网络连接失败（{strategy_label}），请检查代理路由及出站端口"),
            true,
        );
    }
    LineClass::None
}

impl PhoneTunnel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn status(&self) -> TunnelStatus {
        self.inner.lock().unwrap().status.clone()
    }

    pub fn url(&self) -> Option<String> {
        self.inner.lock().unwrap().url.clone()
    }

    pub fn start(
        &self,
        executable: &str,
        port: u16,
        on_url: Arc<dyn Fn(Option<String>) + Send + Sync>,
    ) -> Result<(), String> {
        let exe_path = validate_cloudflared_executable(executable)?;
        if port == 0 {
            return Err("手机上游端口无效".into());
        }

        self.stop();

        let config_dir =
            std::env::temp_dir().join(format!("wuming-phone-tunnel-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&config_dir)
            .map_err(|e| format!("无法创建隧道临时配置目录：{e}"))?;
        let config_file = config_dir.join("config.yml");
        std::fs::write(&config_file, "{}\n")
            .map_err(|e| format!("无法写入隧道隔离配置：{e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&config_file, std::fs::Permissions::from_mode(0o600));
        }

        let cancel = CancellationToken::new();
        let run_id = {
            let mut guard = self.inner.lock().unwrap();
            guard.run_id += 1;
            guard.cancel = Some(cancel.clone());
            guard.config_dir = Some(config_dir.clone());
            guard.url = None;
            guard.status = TunnelStatus {
                state: "connecting".into(),
                error: None,
                stage: format!(
                    "申请临时入口（{}；本轮最多等待 20 秒）",
                    STRATEGIES[0].label
                ),
                attempt: 0,
                next_retry_at: None,
            };
            guard.run_id
        };

        let inner = self.inner.clone();
        tokio::spawn(async move {
            run_tunnel_supervisor(
                inner,
                run_id,
                exe_path,
                config_file,
                config_dir,
                port,
                cancel,
                on_url,
            )
            .await;
        });

        Ok(())
    }

    pub fn stop(&self) {
        let (cancel, config_dir) = {
            let mut guard = self.inner.lock().unwrap();
            guard.run_id += 1;
            let c = guard.cancel.take();
            let d = guard.config_dir.take();
            guard.url = None;
            guard.status = TunnelStatus::default();
            (c, d)
        };
        if let Some(c) = cancel {
            c.cancel();
        }
        if let Some(dir) = config_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_tunnel_supervisor(
    inner: Arc<Mutex<TunnelInner>>,
    run_id: u64,
    exe_path: PathBuf,
    config_file: PathBuf,
    config_dir: PathBuf,
    port: u16,
    cancel: CancellationToken,
    on_url: Arc<dyn Fn(Option<String>) + Send + Sync>,
) {
    let mut strategy_idx: usize = 0;
    let mut consecutive_failures: u32 = 0;

    let is_current = |inner: &Arc<Mutex<TunnelInner>>| -> bool {
        let g = inner.lock().unwrap();
        g.run_id == run_id && !cancel.is_cancelled()
    };

    loop {
        if !is_current(&inner) {
            break;
        }
        let strategy = STRATEGIES[strategy_idx];
        {
            let mut g = inner.lock().unwrap();
            if g.run_id != run_id {
                break;
            }
            g.status.state = "connecting".into();
            g.status.attempt += 1;
            g.status.stage = format!("申请临时入口（{}；本轮最多等待 20 秒）", strategy.label);
            g.status.next_retry_at = None;
            g.status.error = None;
            g.url = None;
        }
        on_url(None);

        let mut cmd = Command::new(&exe_path);
        wuming_sandbox::hide_console_window(&mut cmd)
            .args([
                "tunnel",
                "--config",
                &config_file.to_string_lossy(),
                "--no-autoupdate",
                "--url",
                &format!("http://127.0.0.1:{port}"),
                "--protocol",
                strategy.protocol,
                "--edge-ip-version",
                strategy.ip,
                "--loglevel",
                "info",
                "--grace-period",
                "1s",
                "--metrics",
                "127.0.0.1:0",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(_) => {
                if is_current(&inner) {
                    let mut g = inner.lock().unwrap();
                    if g.run_id == run_id {
                        g.status.state = "error".into();
                        g.status.error = Some("无法启动 cloudflared，请检查程序路径和执行权限".into());
                        g.status.stage = "启动失败，请修正 cloudflared 后手动重新开启".into();
                        g.status.next_retry_at = None;
                        g.url = None;
                    }
                }
                break;
            }
        };

        let (line_tx, mut line_rx) = mpsc::unbounded_channel::<String>();
        let mut stdout_task = child.stdout.take().map(|stdout| {
            let tx = line_tx.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })
        });
        let mut stderr_task = child.stderr.take().map(|stderr| {
            let tx = line_tx.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })
        });
        drop(line_tx);

        let mut candidate: Option<String> = None;
        let mut registered = false;
        let mut ready = false;
        let mut permanent_failure = false;
        let mut terminating = false;
        let mut edge_failures: u32 = 0;
        let mut last_edge_failure_at: Option<Instant> = None;
        let mut edge_started_at: Option<Instant> = None;

        let timeout_sleep = tokio::time::sleep(Duration::from_secs(20));
        tokio::pin!(timeout_sleep);
        let mut timeout_fired = false;

        let process_line = |line: &str,
                                candidate: &mut Option<String>,
                                registered: &mut bool,
                                ready: &mut bool,
                                permanent_failure: &mut bool,
                                terminating: &mut bool,
                                edge_failures: &mut u32,
                                last_edge_failure_at: &mut Option<Instant>,
                                edge_started_at: &mut Option<Instant>,
                                consecutive_failures: &mut u32|
         -> bool {
            if *terminating {
                return false;
            }
            if candidate.is_none() {
                if let Some(url) = extract_trycloudflare_url(line) {
                    *candidate = Some(url);
                    if edge_started_at.is_none() {
                        *edge_started_at = Some(Instant::now());
                    }
                }
            }
            if line.contains("Registered tunnel connection") {
                *registered = true;
            }
            let mut should_kill = false;
            if !*ready {
                let mut g = inner.lock().unwrap();
                if g.run_id != run_id {
                    return false;
                }
                if candidate.is_some() {
                    g.status.stage = format!(
                        "已分配地址，等待边缘连接（{}；本轮最多等待 20 秒）",
                        strategy.label
                    );
                }
                match classify_tunnel_line(line, strategy.label) {
                    LineClass::PermanentFlagError(msg) => {
                        *permanent_failure = true;
                        g.status.error = Some(msg.into());
                        *terminating = true;
                        should_kill = true;
                    }
                    LineClass::Error(msg, is_transport) => {
                        g.status.error = Some(msg);
                        if !*registered && candidate.is_some() && is_transport {
                            let now = Instant::now();
                            let spaced = last_edge_failure_at
                                .map(|prev| now.duration_since(prev) >= Duration::from_secs(1))
                                .unwrap_or(true);
                            if spaced {
                                *edge_failures += 1;
                                *last_edge_failure_at = Some(now);
                                if *edge_failures >= 2
                                    && edge_started_at
                                        .map(|s| now.duration_since(s) >= Duration::from_secs(5))
                                        .unwrap_or(false)
                                {
                                    g.status.stage = format!(
                                        "边缘连接持续失败，准备切换策略（{}）",
                                        strategy.label
                                    );
                                    *terminating = true;
                                    should_kill = true;
                                }
                            }
                        }
                    }
                    LineClass::None => {}
                }
            }
            if should_kill {
                return true;
            }
            if let (Some(url), true) = (candidate.as_ref(), *registered) {
                if !*ready {
                    *ready = true;
                    *consecutive_failures = 0;
                    let mut g = inner.lock().unwrap();
                    if g.run_id == run_id {
                        g.url = Some(url.clone());
                        g.status.state = "ready".into();
                        g.status.stage = format!("隧道已连接（{}）", strategy.label);
                        g.status.error = None;
                    }
                    drop(g);
                    on_url(Some(url.clone()));
                }
            }
            false
        };

        let mut cancelled_run = false;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    cancelled_run = true;
                    let _ = child.kill().await;
                    break;
                }
                _ = &mut timeout_sleep, if !ready && !timeout_fired => {
                    timeout_fired = true;
                    if !ready && !terminating && is_current(&inner) {
                        let mut g = inner.lock().unwrap();
                        if g.run_id == run_id && g.status.state != "ready" {
                            if g.status.error.is_none() {
                                g.status.error = Some(if candidate.is_some() {
                                    format!(
                                        "边缘连接超时（{}）；请检查代理/TUN 路由，普通 HTTPS 可用不代表 7844 可用",
                                        strategy.label
                                    )
                                } else {
                                    "申请临时入口超时，请检查 api.trycloudflare.com 的 HTTPS 连接；切换隧道协议不能修复入口申请失败".into()
                                });
                            }
                            g.status.stage = format!("连接超时（{}）", strategy.label);
                        }
                        terminating = true;
                        let _ = child.start_kill();
                    }
                }
                maybe_line = line_rx.recv() => {
                    if let Some(line) = maybe_line {
                        if process_line(
                            &line,
                            &mut candidate,
                            &mut registered,
                            &mut ready,
                            &mut permanent_failure,
                            &mut terminating,
                            &mut edge_failures,
                            &mut last_edge_failure_at,
                            &mut edge_started_at,
                            &mut consecutive_failures,
                        ) {
                            let _ = child.start_kill();
                        }
                    } else {
                        // Both stdout and stderr closed; wait for process exit.
                        let _ = child.wait().await;
                        break;
                    }
                }
                _ = child.wait() => {
                    // Wait briefly for stdout/stderr readers to flush any final diagnostic lines.
                    let st_handle = stdout_task.take();
                    let se_handle = stderr_task.take();
                    let _ = tokio::time::timeout(Duration::from_millis(500), async {
                        if let Some(h) = st_handle {
                            let _ = h.await;
                        }
                        if let Some(h) = se_handle {
                            let _ = h.await;
                        }
                    })
                    .await;
                    while let Ok(line) = line_rx.try_recv() {
                        let _ = process_line(
                            &line,
                            &mut candidate,
                            &mut registered,
                            &mut ready,
                            &mut permanent_failure,
                            &mut terminating,
                            &mut edge_failures,
                            &mut last_edge_failure_at,
                            &mut edge_started_at,
                            &mut consecutive_failures,
                        );
                    }
                    break;
                }
            }
        }

        if cancelled_run || !is_current(&inner) {
            break;
        }

        on_url(None);
        let retry_delay_ms: Option<u64> = {
            let mut g = inner.lock().unwrap();
            if g.run_id != run_id {
                break;
            }
            g.url = None;
            g.status.state = "error".into();
            if g.status.error.is_none() {
                g.status.error = Some("隧道已断开，将有限次数重试；重建后地址可能变化".into());
            }
            if !permanent_failure && consecutive_failures < 3 {
                consecutive_failures += 1;
                if candidate.is_some() {
                    strategy_idx = (strategy_idx + 1) % STRATEGIES.len();
                }
                let delay_ms = 1000u64 * (1u64 << consecutive_failures);
                g.status.stage = if candidate.is_some() {
                    format!("等待重试，将尝试 {}", STRATEGIES[strategy_idx].label)
                } else {
                    "等待重试临时入口申请（尚未分配地址，不切换边缘协议）".into()
                };
                g.status.next_retry_at = Some(Utc::now().timestamp_millis() + delay_ms as i64);
                Some(delay_ms)
            } else {
                g.status.stage = if permanent_failure {
                    "启动失败，请修正 cloudflared 后手动重新开启".into()
                } else if candidate.is_some() {
                    "重试已用尽，请检查网络后手动重新开启（TCP/UDP 7844 至少一种需可用）".into()
                } else {
                    "临时入口申请重试已用尽，请检查 api.trycloudflare.com 的 HTTPS 连接后手动重新开启"
                        .into()
                };
                g.status.next_retry_at = None;
                None
            }
        };

        match retry_delay_ms {
            Some(delay) => {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                    _ = cancel.cancelled() => break,
                }
            }
            None => break,
        }
    }

    let _ = std::fs::remove_dir_all(&config_dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_trycloudflare_url_and_rejects_invalid_hosts() {
        assert_eq!(
            extract_trycloudflare_url("INF |  https://alpha-beta-123.trycloudflare.com  |"),
            Some("https://alpha-beta-123.trycloudflare.com".into())
        );
        assert_eq!(
            extract_trycloudflare_url("https://sub.nested.trycloudflare.com"),
            None
        );
        assert_eq!(
            extract_trycloudflare_url("https://evil.trycloudflare.com.attacker.com"),
            None
        );
    }

    #[test]
    fn validates_executable_name_and_path() {
        assert!(validate_cloudflared_executable("cloudflared.exe").is_err());
        assert!(validate_cloudflared_executable("C:\\Windows\\System32\\cmd.exe").is_err());
    }
}
