use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::SandboxError;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSnapshot {
    pub url: String,
    pub title: String,
    pub text_preview: String,
    pub screenshot_png: Option<Vec<u8>>,
}

pub fn find_local_chromium() -> Option<PathBuf> {
    let candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ]
    } else {
        &["/usr/bin/google-chrome", "/usr/bin/chromium", "/usr/bin/chromium-browser"]
    };

    for path in candidates {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// Pure-Rust headless browser inspection over Chrome DevTools Protocol (zero Node/Playwright).
pub async fn inspect_page_cdp(
    target_url: &str,
    capture_screenshot: bool,
) -> Result<BrowserSnapshot, SandboxError> {
    // Allow public URLs or explicit loopback previews only
    let parsed = url::Url::parse(target_url.trim())
        .map_err(|e| SandboxError::InvalidArgs(format!("invalid browser URL: {e}")))?;
    let host = parsed.host_str().unwrap_or("");
    let is_loopback = matches!(host, "localhost" | "127.0.0.1" | "::1");
    if !is_loopback {
        crate::web::validate_public_url(target_url).await?;
    }

    let browser_exe = find_local_chromium().ok_or_else(|| {
        SandboxError::InvalidArgs(
            "no local Chrome or Edge browser binary found for CDP verification".into(),
        )
    })?;

    let port = pick_free_port()?;
    let user_data = tempfile::tempdir()?;
    let mut browser_cmd = Command::new(&browser_exe);
    crate::hide_console_window(&mut browser_cmd)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            &format!("--remote-debugging-port={port}"),
            &format!("--user-data-dir={}", user_data.path().display()),
            "about:blank",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child: Child = browser_cmd.spawn()?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| SandboxError::InvalidArgs(e.to_string()))?;

    let mut ws_url = None;
    for _ in 0..25 {
        if let Ok(resp) = client
            .get(format!("http://127.0.0.1:{port}/json/list"))
            .send()
            .await
        {
            if let Ok(list) = resp.json::<Value>().await {
                if let Some(u) = list
                    .as_array()
                    .and_then(|a| a.iter().find(|t| t["type"] == "page"))
                    .and_then(|t| t["webSocketDebuggerUrl"].as_str())
                {
                    ws_url = Some(u.to_string());
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let Some(ws_url) = ws_url else {
        let _ = child.kill().await;
        return Err(SandboxError::Timeout(5));
    };

    let result = run_cdp_session(&ws_url, target_url, capture_screenshot).await;
    let _ = child.kill().await;
    result
}

async fn run_cdp_session(
    ws_url: &str,
    target_url: &str,
    capture_screenshot: bool,
) -> Result<BrowserSnapshot, SandboxError> {
    let (mut ws, _) = connect_async(ws_url)
        .await
        .map_err(|e| SandboxError::InvalidArgs(format!("CDP WebSocket connect failed: {e}")))?;

    cdp_call(&mut ws, 1, "Page.enable", json!({})).await?;
    cdp_call(&mut ws, 2, "Page.navigate", json!({ "url": target_url })).await?;
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let eval_res = cdp_call(
        &mut ws,
        3,
        "Runtime.evaluate",
        json!({
            "expression": "JSON.stringify({ url: location.href, title: document.title, text: (document.body ? document.body.innerText : '').slice(0, 8000) })",
            "returnByValue": true
        }),
    )
    .await?;

    let raw_json = eval_res
        .pointer("/result/value")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    let info: Value = serde_json::from_str(raw_json).unwrap_or_else(|_| json!({}));

    let screenshot_png = if capture_screenshot {
        let shot = cdp_call(
            &mut ws,
            4,
            "Page.captureScreenshot",
            json!({ "format": "png" }),
        )
        .await?;
        shot.get("data")
            .and_then(Value::as_str)
            .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
    } else {
        None
    };

    Ok(BrowserSnapshot {
        url: info["url"].as_str().unwrap_or(target_url).to_string(),
        title: info["title"].as_str().unwrap_or("").to_string(),
        text_preview: info["text"].as_str().unwrap_or("").to_string(),
        screenshot_png,
    })
}

async fn cdp_call<S>(
    ws: &mut S,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, SandboxError>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error>
        + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let payload = json!({ "id": id, "method": method, "params": params }).to_string();
    ws.send(Message::Text(payload.into()))
        .await
        .map_err(|e| SandboxError::InvalidArgs(format!("CDP send failed: {e}")))?;

    let fut = async {
        while let Some(msg) = ws.next().await {
            let msg = msg.map_err(|e| SandboxError::InvalidArgs(format!("CDP recv failed: {e}")))?;
            if let Message::Text(txt) = msg {
                if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                    if val.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(err) = val.get("error") {
                            return Err(SandboxError::InvalidArgs(format!("CDP error: {err}")));
                        }
                        return Ok(val.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
            }
        }
        Err(SandboxError::InvalidArgs("CDP stream closed".into()))
    };

    tokio::time::timeout(Duration::from_secs(15), fut)
        .await
        .map_err(|_| SandboxError::Timeout(15))?
}

fn pick_free_port() -> Result<u16, SandboxError> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}
