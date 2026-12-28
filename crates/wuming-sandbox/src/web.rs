use regex::Regex;
use reqwest::Client;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::net::lookup_host;
use url::Url;

use crate::SandboxError;

const MAX_WEB_BODY_BYTES: usize = 512 * 1024;
const MAX_REDIRECTS: usize = 5;

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => is_forbidden_v6(v6),
    }
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || (ip.octets()[0] == 100 && (ip.octets()[1] & 0b1100_0000) == 64) // CGNAT 100.64.0.0/10
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_v4(v4);
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || (ip.segments()[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
        || (ip.segments()[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
}

pub async fn validate_public_url(raw_url: &str) -> Result<Url, SandboxError> {
    let url = Url::parse(raw_url.trim())
        .map_err(|e| SandboxError::InvalidArgs(format!("invalid URL: {e}")))?;

    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(SandboxError::PolicyDenied(format!(
                "unsupported URL scheme: {other}"
            )))
        }
    }

    if let Some(port) = url.port() {
        if !matches!(port, 80 | 443) {
            return Err(SandboxError::PolicyDenied(format!(
                "non-standard port blocked by SSRF policy: {port}"
            )));
        }
    }

    let host = url
        .host_str()
        .ok_or_else(|| SandboxError::InvalidArgs("URL missing host".into()))?;
    let host_lower = host.to_ascii_lowercase();
    if host_lower == "localhost" || host_lower.ends_with(".local") || host_lower.ends_with(".internal")
    {
        return Err(SandboxError::PolicyDenied(format!(
            "private/local host blocked: {host}"
        )));
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err(SandboxError::PolicyDenied(format!(
                "private/loopback IP blocked: {ip}"
            )));
        }
        return Ok(url);
    }

    let port = url.port_or_known_default().unwrap_or(443);
    let addrs = lookup_host((host, port))
        .await
        .map_err(|e| SandboxError::InvalidArgs(format!("DNS lookup failed for {host}: {e}")))?;
    let mut resolved_any = false;
    for addr in addrs {
        resolved_any = true;
        if is_forbidden_ip(addr.ip()) {
            return Err(SandboxError::PolicyDenied(format!(
                "host '{host}' resolved to private/loopback IP {}",
                addr.ip()
            )));
        }
    }
    if !resolved_any {
        return Err(SandboxError::InvalidArgs(format!(
            "DNS returned no addresses for {host}"
        )));
    }

    Ok(url)
}

pub async fn safe_web_fetch(raw_url: &str) -> Result<String, SandboxError> {
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .user_agent("WumingRust/0.1 (+local-first-agent)")
        .build()
        .map_err(|e| SandboxError::InvalidArgs(format!("http client init failed: {e}")))?;

    let mut current_url = validate_public_url(raw_url).await?;

    for _ in 0..=MAX_REDIRECTS {
        let resp = client
            .get(current_url.clone())
            .send()
            .await
            .map_err(|e| SandboxError::InvalidArgs(format!("web_fetch failed: {e}")))?;

        let status = resp.status();
        if status.is_redirection() {
            if let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) {
                let next = current_url
                    .join(loc)
                    .map_err(|e| SandboxError::InvalidArgs(format!("bad redirect URL: {e}")))?;
                current_url = validate_public_url(next.as_str()).await?;
                continue;
            }
        }

        if !status.is_success() {
            return Err(SandboxError::InvalidArgs(format!(
                "HTTP status {} for {}",
                status.as_u16(),
                current_url
            )));
        }

        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("text/plain")
            .to_ascii_lowercase();

        let mut body_bytes = Vec::new();
        let mut resp = resp;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| SandboxError::InvalidArgs(format!("reading body failed: {e}")))?
        {
            let remaining = MAX_WEB_BODY_BYTES.saturating_sub(body_bytes.len());
            if remaining == 0 {
                break;
            }
            body_bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            if body_bytes.len() >= MAX_WEB_BODY_BYTES {
                break;
            }
        }
        let raw_text = String::from_utf8_lossy(&body_bytes);
        let text = if content_type.contains("html") {
            html_to_plain_text(&raw_text)
        } else {
            raw_text.to_string()
        };

        return Ok(format!("URL: {}\nContent-Type: {}\n\n{}", current_url, content_type, text));
    }

    Err(SandboxError::PolicyDenied("too many redirects".into()))
}

fn ddg_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?is)<a[^>]*class="[^"]*result__a[^"]*"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#)
            .unwrap()
    })
}

fn ddg_snippet_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?is)<a[^>]*class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</a>|<div[^>]*class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</div>"#)
            .unwrap()
    })
}

fn bing_item_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?is)<li[^>]*class="[^"]*b_algo[^"]*"[^>]*>.*?<h2[^>]*>\s*<a[^>]*href="(https?://[^"]+)"[^>]*>(.*?)</a>(.*?)</li>"#)
            .unwrap()
    })
}

async fn search_bing_fallback(client: &Client, encoded: &str, max_results: usize) -> Option<String> {
    let url = format!("https://cn.bing.com/search?q={encoded}");
    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let html = resp.text().await.ok()?;
    let mut results = Vec::new();
    for (idx, cap) in bing_item_re()
        .captures_iter(&html)
        .take(max_results.clamp(1, 15))
        .enumerate()
    {
        let href = decode_html_entities(&cap[1]);
        let title = html_to_plain_text(&cap[2]).trim().to_string();
        let snippet: String = html_to_plain_text(&cap[3])
            .trim()
            .chars()
            .take(220)
            .collect();
        if !title.is_empty() {
            results.push(format!("{}. {}\n   URL: {}\n   {}", idx + 1, title, href, snippet));
        }
    }
    if results.is_empty() {
        None
    } else {
        Some(results.join("\n\n"))
    }
}

pub async fn web_search(query: &str, max_results: usize) -> Result<String, SandboxError> {
    let encoded: String = url::form_urlencoded::byte_serialize(query.trim().as_bytes()).collect();
    let search_url = format!("https://html.duckduckgo.com/html/?q={encoded}");
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(10))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/126.0.0.0 Safari/537.36")
        .build()
        .map_err(|e| SandboxError::InvalidArgs(format!("http client init failed: {e}")))?;

    let ddg_html = match client.get(&search_url).send().await {
        Ok(resp) if resp.status().is_success() => resp.text().await.ok(),
        _ => None,
    };

    if let Some(html) = ddg_html {
        let snippets: Vec<String> = ddg_snippet_re()
            .captures_iter(&html)
            .map(|cap| {
                let raw = cap
                    .get(1)
                    .or_else(|| cap.get(2))
                    .map(|m| m.as_str())
                    .unwrap_or("");
                html_to_plain_text(raw).trim().to_string()
            })
            .collect();

        let mut results = Vec::new();
        for (idx, cap) in ddg_link_re()
            .captures_iter(&html)
            .take(max_results.clamp(1, 15))
            .enumerate()
        {
            let href = decode_html_entities(&cap[1]);
            let title = html_to_plain_text(&cap[2]).trim().to_string();
            let snippet = snippets.get(idx).cloned().unwrap_or_default();
            results.push(format!("{}. {}\n   URL: {}\n   {}", idx + 1, title, href, snippet));
        }
        if !results.is_empty() {
            return Ok(results.join("\n\n"));
        }
    }

    if let Some(bing_results) = search_bing_fallback(&client, &encoded, max_results).await {
        return Ok(bing_results);
    }

    Err(SandboxError::InvalidArgs(format!(
        "搜索 '{query}' 失败，请检查网络连接或代理设置"
    )))
}

pub fn html_to_plain_text(html: &str) -> String {
    static STRIP_SCRIPT: OnceLock<Regex> = OnceLock::new();
    static BLOCK_TAGS: OnceLock<Regex> = OnceLock::new();
    static ALL_TAGS: OnceLock<Regex> = OnceLock::new();
    static MULTI_SPACE: OnceLock<Regex> = OnceLock::new();
    static MULTI_NL: OnceLock<Regex> = OnceLock::new();

    let strip_script = STRIP_SCRIPT.get_or_init(|| {
        Regex::new(r"(?is)<(script|style|noscript|svg)[^>]*>.*?</(script|style|noscript|svg)>")
            .unwrap()
    });
    let block_tags = BLOCK_TAGS.get_or_init(|| {
        Regex::new(r"(?i)</?(p|div|br|li|tr|h[1-6]|section|article|header|footer|pre)[^>]*>")
            .unwrap()
    });
    let all_tags = ALL_TAGS.get_or_init(|| Regex::new(r"(?is)<[^>]+>").unwrap());
    let multi_space = MULTI_SPACE.get_or_init(|| Regex::new(r"[ \t]+").unwrap());
    let multi_nl = MULTI_NL.get_or_init(|| Regex::new(r"\n{3,}").unwrap());

    let s = strip_script.replace_all(html, " ");
    let s = block_tags.replace_all(&s, "\n");
    let s = all_tags.replace_all(&s, " ");
    let s = decode_html_entities(&s);
    let s = multi_space.replace_all(&s, " ");
    let lines: Vec<&str> = s.lines().map(str::trim).collect();
    multi_nl.replace_all(&lines.join("\n"), "\n\n").trim().to_string()
}

fn decode_html_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}
