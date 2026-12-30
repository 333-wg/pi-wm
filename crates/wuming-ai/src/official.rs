use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{Local, Utc};
use rand::RngCore;
use reqwest::{redirect::Policy as RedirectPolicy, Client};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;
use wuming_protocol::{
    make_official_model_profile_id, ModelProfile, OfficialCredential, ProviderKind,
    OFFICIAL_PROVIDER_CHATGPT, OFFICIAL_PROVIDER_CLAUDE, OFFICIAL_PROVIDER_DEEPSEEK,
    OFFICIAL_PROVIDER_GROK,
};

pub const DEEPSEEK_PLATFORM_ORIGIN: &str = "https://platform.deepseek.com";
pub const DEEPSEEK_INFERENCE_ORIGIN: &str = "https://api.deepseek.com";
pub const DEEPSEEK_AUTH_HEADER: &str = "x-dsh-auth-token";
pub const DEEPSEEK_NO_EXPIRY_MS: i64 = 9_007_199_254_740_991;

const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const CLAUDE_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLAUDE_CALLBACK_PORT: u16 = 53692;
const CLAUDE_REDIRECT_URI: &str = "http://localhost:53692/callback";
const CLAUDE_SCOPES: &str =
    "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";

const CHATGPT_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CHATGPT_AUTH_BASE: &str = "https://auth.openai.com";
const CHATGPT_CALLBACK_PORT: u16 = 1455;
const CHATGPT_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const CHATGPT_SCOPE: &str = "openid profile email offline_access";
const CHATGPT_JWT_CLAIM_PATH: &str = "https://api.openai.com/auth";
const CHATGPT_DEVICE_VERIFICATION_URI: &str = "https://auth.openai.com/codex/device";
const CHATGPT_DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";

const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const XAI_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const XAI_DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";
const XAI_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";

#[derive(Debug, Clone)]
pub enum OfficialAuth {
    AnthropicOAuth {
        access_token: String,
    },
    DeepSeekAccount {
        token: String,
    },
    OpenAiCodex {
        access_token: String,
        account_id: String,
    },
    XaiOAuth {
        access_token: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct OfficialModelSpec {
    pub provider: &'static str,
    pub id: &'static str,
    pub name: &'static str,
    pub provider_kind: ProviderKind,
    pub base_url: &'static str,
    pub reasoning: bool,
    pub thinking_levels: &'static [&'static str],
    pub input: &'static [&'static str],
    pub context_window: u32,
    pub max_output_tokens: u32,
    pub adaptive_thinking: bool,
    pub supports_temperature: bool,
}

#[derive(Debug, Clone)]
pub enum AuthNotifyEvent {
    AuthUrl {
        url: String,
        manual_code: bool,
    },
    DeviceCode {
        verification_uri: String,
        user_code: String,
    },
}

pub fn official_provider_display_name(provider: &str) -> &'static str {
    match provider {
        OFFICIAL_PROVIDER_CLAUDE => "Claude",
        OFFICIAL_PROVIDER_CHATGPT => "ChatGPT",
        OFFICIAL_PROVIDER_GROK => "Grok",
        OFFICIAL_PROVIDER_DEEPSEEK => "DeepSeek",
        _ => "Official",
    }
}

pub fn allowed_authorize_hosts(provider: &str) -> &'static [&'static str] {
    match provider {
        OFFICIAL_PROVIDER_CLAUDE => &["claude.ai", "claude.com", "platform.claude.com"],
        OFFICIAL_PROVIDER_CHATGPT => &["auth.openai.com"],
        OFFICIAL_PROVIDER_GROK => &["auth.x.ai", "accounts.x.ai", "grok.com", "x.ai"],
        OFFICIAL_PROVIDER_DEEPSEEK => &["platform.deepseek.com"],
        _ => &[],
    }
}

pub fn validate_authorize_url(provider: &str, raw: &str) -> Result<String, String> {
    let parsed = Url::parse(raw).map_err(|_| "Unexpected authorization URL".to_string())?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Unexpected authorization host".into());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "Unexpected authorization host".to_string())?;
    if !allowed_authorize_hosts(provider).contains(&host) {
        return Err("Unexpected authorization host".into());
    }
    Ok(parsed.to_string())
}

pub fn official_models_for(provider: &str) -> Vec<OfficialModelSpec> {
    match provider {
        OFFICIAL_PROVIDER_CLAUDE => vec![
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CLAUDE,
                id: "claude-sonnet-4-6",
                name: "Claude Sonnet 4.6",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                adaptive_thinking: true,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CLAUDE,
                id: "claude-opus-4-6",
                name: "Claude Opus 4.6",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                adaptive_thinking: true,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CLAUDE,
                id: "claude-opus-4-7",
                name: "Claude Opus 4.7",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                adaptive_thinking: true,
                supports_temperature: false,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CLAUDE,
                id: "claude-opus-4-8",
                name: "Claude Opus 4.8",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                adaptive_thinking: true,
                supports_temperature: false,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CLAUDE,
                id: "claude-sonnet-5",
                name: "Claude Sonnet 5",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                adaptive_thinking: true,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CLAUDE,
                id: "claude-opus-5",
                name: "Claude Opus 5",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                adaptive_thinking: true,
                supports_temperature: false,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CLAUDE,
                id: "claude-sonnet-4-5",
                name: "Claude Sonnet 4.5 (latest)",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 1_000_000,
                max_output_tokens: 64_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CLAUDE,
                id: "claude-opus-4-5",
                name: "Claude Opus 4.5 (latest)",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 200_000,
                max_output_tokens: 64_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CLAUDE,
                id: "claude-haiku-4-5",
                name: "Claude Haiku 4.5 (latest)",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 200_000,
                max_output_tokens: 64_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
        ],
        OFFICIAL_PROVIDER_CHATGPT => vec![
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CHATGPT,
                id: "gpt-5.4",
                name: "GPT-5.4",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://chatgpt.com/backend-api",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 272_000,
                max_output_tokens: 128_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CHATGPT,
                id: "gpt-5.4-mini",
                name: "GPT-5.4 mini",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://chatgpt.com/backend-api",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 272_000,
                max_output_tokens: 128_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CHATGPT,
                id: "gpt-5.3-codex-spark",
                name: "GPT-5.3 Codex Spark",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://chatgpt.com/backend-api",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text"],
                context_window: 128_000,
                max_output_tokens: 128_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CHATGPT,
                id: "gpt-5.5",
                name: "GPT-5.5",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://chatgpt.com/backend-api",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 272_000,
                max_output_tokens: 128_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CHATGPT,
                id: "gpt-5.6-luna",
                name: "GPT-5.6 Luna",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://chatgpt.com/backend-api",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 272_000,
                max_output_tokens: 128_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CHATGPT,
                id: "gpt-5.6-sol",
                name: "GPT-5.6 Sol",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://chatgpt.com/backend-api",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 272_000,
                max_output_tokens: 128_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_CHATGPT,
                id: "gpt-5.6-terra",
                name: "GPT-5.6 Terra",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://chatgpt.com/backend-api",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 272_000,
                max_output_tokens: 128_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
        ],
        OFFICIAL_PROVIDER_GROK => vec![
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_GROK,
                id: "grok-4.6",
                name: "Grok 4.6",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://api.x.ai/v1",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 500_000,
                max_output_tokens: 500_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_GROK,
                id: "grok-4.5",
                name: "Grok 4.5",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://api.x.ai/v1",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 500_000,
                max_output_tokens: 500_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_GROK,
                id: "grok-4.3",
                name: "Grok 4.3",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://api.x.ai/v1",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 1_000_000,
                max_output_tokens: 30_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_GROK,
                id: "grok-build-0.1",
                name: "Grok Build 0.1",
                provider_kind: ProviderKind::OpenAiResponses,
                base_url: "https://api.x.ai/v1",
                reasoning: true,
                thinking_levels: &["off", "low", "medium", "high"],
                input: &["text", "image"],
                context_window: 256_000,
                max_output_tokens: 256_000,
                adaptive_thinking: false,
                supports_temperature: true,
            },
        ],
        OFFICIAL_PROVIDER_DEEPSEEK => vec![
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_DEEPSEEK,
                id: "deepseek-flash",
                name: "DeepSeek-V4.1-Flash",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.deepseek.com/anthropic",
                reasoning: true,
                thinking_levels: &["off", "low", "high"],
                input: &["text"],
                context_window: 1_000_000,
                max_output_tokens: 32_768,
                adaptive_thinking: true,
                supports_temperature: true,
            },
            OfficialModelSpec {
                provider: OFFICIAL_PROVIDER_DEEPSEEK,
                id: "deepseek-v4-pro",
                name: "DeepSeek-V4-Pro",
                provider_kind: ProviderKind::Anthropic,
                base_url: "https://api.deepseek.com/anthropic",
                reasoning: true,
                thinking_levels: &["off", "low", "high"],
                input: &["text"],
                context_window: 1_000_000,
                max_output_tokens: 32_768,
                adaptive_thinking: true,
                supports_temperature: true,
            },
        ],
        _ => vec![],
    }
}

pub fn find_official_model(provider: &str, model_id: &str) -> Option<OfficialModelSpec> {
    official_models_for(provider)
        .into_iter()
        .find(|m| m.id == model_id)
}

pub fn official_model_to_profile(spec: &OfficialModelSpec) -> ModelProfile {
    let now = Utc::now();
    ModelProfile {
        id: make_official_model_profile_id(spec.provider, spec.id),
        name: format!(
            "{} ({})",
            spec.name,
            official_provider_display_name(spec.provider)
        ),
        provider: spec.provider_kind,
        base_url: spec.base_url.to_string(),
        model_id: spec.id.to_string(),
        context_window: spec.context_window,
        max_output_tokens: spec.max_output_tokens,
        has_api_key: true,
        is_default: false,
        created_at: now,
        updated_at: now,
    }
}

pub fn official_model_to_metadata(spec: &OfficialModelSpec) -> Value {
    let provider_name = official_provider_display_name(spec.provider);
    json!({
        "model": { "provider": spec.provider, "id": spec.id },
        "name": format!("{} ({})", spec.name, provider_name),
        "reasoning": spec.reasoning,
        "thinkingLevels": spec.thinking_levels,
        "input": spec.input,
        "contextWindow": spec.context_window,
        "maxOutputTokens": spec.max_output_tokens,
        "authenticated": true,
        "serviceName": format!("{} 官方账号", provider_name)
    })
}

pub fn is_claude_adaptive_model(model_id: &str) -> bool {
    matches!(
        model_id,
        "claude-sonnet-4-6"
            | "claude-opus-4-6"
            | "claude-opus-4-7"
            | "claude-opus-4-8"
            | "claude-sonnet-5"
            | "claude-opus-5"
            | "claude-fable-5"
    )
}

pub fn claude_model_supports_temperature(model_id: &str) -> bool {
    !matches!(
        model_id,
        "claude-opus-4-7" | "claude-opus-4-8" | "claude-opus-5"
    )
}

pub fn build_no_redirect_client() -> Client {
    Client::builder()
        .redirect(RedirectPolicy::none())
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("failed to build auth reqwest client")
}

fn generate_random_base64url(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn generate_random_hex(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn extract_chatgpt_account_id(access_token: &str) -> Result<String, String> {
    let parts: Vec<&str> = access_token.split('.').collect();
    if parts.len() != 3 {
        return Err("Failed to extract accountId from token".into());
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(parts[1])
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(parts[1]))
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(parts[1]))
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(parts[1]))
        .map_err(|_| "Failed to decode JWT payload".to_string())?;
    let payload: Value =
        serde_json::from_slice(&decoded).map_err(|_| "Invalid JWT payload JSON".to_string())?;
    let account_id = payload
        .get(CHATGPT_JWT_CLAIM_PATH)
        .and_then(|v| v.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "No account ID in token".to_string())?;
    Ok(account_id.to_string())
}

pub fn parse_manual_callback_input(input: &str) -> (Option<String>, Option<String>) {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    if let Ok(url) = Url::parse(trimmed) {
        let mut code = None;
        let mut state = None;
        for (k, v) in url.query_pairs() {
            if k == "code" && code.is_none() {
                code = Some(v.into_owned());
            } else if k == "state" && state.is_none() {
                state = Some(v.into_owned());
            }
        }
        return (code, state);
    }
    if let Some((c, s)) = trimmed.split_once('#') {
        return (Some(c.to_string()), Some(s.to_string()));
    }
    (Some(trimmed.to_string()), None)
}

fn oauth_html_page(title: &str, message: &str, ok: bool) -> String {
    let color = if ok { "#2f6f4f" } else { "#b42318" };
    format!(
        r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><title>{title}</title>
<style>body{{font-family:"Segoe UI","PingFang SC",sans-serif;background:#f7f8f6;color:#202522;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0}}.card{{background:#fff;border:1px solid #e2e6e3;border-radius:14px;padding:28px 32px;max-width:460px;box-shadow:0 8px 24px rgba(0,0,0,.06)}}h1{{margin:0 0 10px;font-size:18px;color:{color}}}p{{margin:0;font-size:14px;line-height:1.6;color:#4a554f}}</style>
</head><body><div class="card"><h1>{title}</h1><p>{message}</p></div></body></html>"#
    )
}

// ============================================================================
// DeepSeek Platform Account Direct Login (DSH Protocol)
// ============================================================================

fn deepseek_identity_headers() -> [(&'static str, String); 5] {
    let client_platform = if cfg!(windows) {
        "desktop-win"
    } else if cfg!(target_os = "macos") {
        "desktop-mac"
    } else {
        "web"
    };
    let tz_offset_secs = Local::now().offset().local_minus_utc();
    [
        ("x-client-bundle-id", String::new()),
        ("x-client-platform", client_platform.to_string()),
        ("x-client-version", "0.2.1-alpha.2".to_string()),
        ("x-client-locale", "zh_CN".to_string()),
        ("x-client-timezone-offset", tz_offset_secs.to_string()),
    ]
}

fn validate_deepseek_browser_url(
    raw: &str,
    expected_origin: &str,
    expected_path: &str,
) -> Result<String, String> {
    if raw.is_empty() || raw.len() > 8000 {
        return Err("Invalid DeepSeek authorization URL".into());
    }
    let parsed = Url::parse(raw).map_err(|_| "Invalid DeepSeek authorization URL".to_string())?;
    let expected =
        Url::parse(expected_origin).map_err(|_| "Invalid DeepSeek platform origin".to_string())?;
    if parsed.origin() != expected.origin()
        || parsed.path() != expected_path
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err("Unexpected DeepSeek authorization URL".into());
    }
    Ok(parsed.to_string())
}

async fn deepseek_platform_post(
    http: &Client,
    platform_origin: &str,
    path: &str,
    body: &Value,
    token: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let url = format!("{}{}", platform_origin.trim_end_matches('/'), path);
    let mut req = http
        .post(&url)
        .header("content-type", "application/json")
        .timeout(Duration::from_secs(30));
    for (k, v) in deepseek_identity_headers() {
        req = req.header(k, v);
    }
    if let Some(tok) = token {
        req = req.header(DEEPSEEK_AUTH_HEADER, tok);
    }
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err("DeepSeek authorization cancelled".into()),
        r = req.json(body).send() => r.map_err(|_| "DeepSeek account request failed; check your connection or sign in again.".to_string())?,
    };
    if !resp.status().is_success() {
        return Err("DeepSeek account request failed; check your connection or sign in again.".into());
    }
    let bytes = tokio::select! {
        _ = cancel.cancelled() => return Err("DeepSeek authorization cancelled".into()),
        b = resp.bytes() => b.map_err(|_| "DeepSeek account request failed; check your connection or sign in again.".to_string())?,
    };
    if bytes.len() > 65_536 {
        return Err("DeepSeek account response too large".into());
    }
    let parsed: Value = serde_json::from_slice(&bytes)
        .map_err(|_| "DeepSeek account request failed; check your connection or sign in again.".to_string())?;
    let code = parsed.get("code").and_then(Value::as_i64);
    let data = parsed.get("data").and_then(Value::as_object);
    let biz_code = data.and_then(|d| d.get("biz_code")).and_then(Value::as_i64);
    if code != Some(0) || biz_code != Some(0) {
        return Err("DeepSeek account request failed; check your connection or sign in again.".into());
    }
    Ok(data
        .and_then(|d| d.get("biz_data"))
        .cloned()
        .unwrap_or(Value::Null))
}

#[derive(Clone)]
struct DeepSeekCallbackState {
    expected_host: String,
    expected_state: String,
    ready: Arc<std::sync::atomic::AtomicBool>,
    sender: Arc<Mutex<Option<oneshot::Sender<String>>>>,
}

async fn deepseek_callback_handler(
    State(st): State<DeepSeekCallbackState>,
    headers: HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> impl IntoResponse {
    let base_headers = [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
    ];
    let host_ok = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(|h| h == st.expected_host)
        .unwrap_or(false);
    if !host_ok {
        return (StatusCode::BAD_REQUEST, base_headers, "Invalid authorization callback.");
    }
    let query_str = raw_query.unwrap_or_default();
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query_str.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let states: Vec<&str> = pairs
        .iter()
        .filter(|(k, _)| k == "state")
        .map(|(_, v)| v.as_str())
        .collect();
    let codes: Vec<&str> = pairs
        .iter()
        .filter(|(k, _)| k == "code")
        .map(|(_, v)| v.as_str())
        .collect();
    if states.len() != 1
        || codes.len() != 1
        || codes[0].is_empty()
        || codes[0].len() > 8000
        || !constant_time_eq(states[0].as_bytes(), st.expected_state.as_bytes())
    {
        return (StatusCode::BAD_REQUEST, base_headers, "Invalid authorization callback.");
    }
    if !st.ready.load(std::sync::atomic::Ordering::SeqCst) {
        return (StatusCode::GONE, base_headers, "Authorization no longer available.");
    }
    let tx = st.sender.lock().unwrap().take();
    let Some(tx) = tx else {
        return (StatusCode::GONE, base_headers, "Authorization no longer available.");
    };
    let _ = tx.send(codes[0].to_string());
    (
        StatusCode::OK,
        base_headers,
        "已收到授权回调，请返回 Pi-Wm 查看登录结果。 / Return to Pi-Wm to check sign-in status.",
    )
}

pub async fn login_deepseek<F>(
    cancel: CancellationToken,
    notify: F,
) -> Result<OfficialCredential, String>
where
    F: Fn(AuthNotifyEvent) + Send + Sync + 'static,
{
    login_deepseek_with_origin(DEEPSEEK_PLATFORM_ORIGIN, cancel, notify).await
}

pub async fn login_deepseek_with_origin<F>(
    platform_origin: &str,
    cancel: CancellationToken,
    notify: F,
) -> Result<OfficialCredential, String>
where
    F: Fn(AuthNotifyEvent) + Send + Sync + 'static,
{
    let http = build_no_redirect_client();
    let verifier = generate_random_base64url(32);
    let state = generate_random_base64url(32);
    let challenge = pkce_challenge(&verifier);
    let started = Instant::now();

    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .map_err(|_| "Unable to open local callback port".to_string())?;
    let local_addr = listener
        .local_addr()
        .map_err(|_| "Unable to determine callback address".to_string())?;
    let expected_host = format!("127.0.0.1:{}", local_addr.port());
    let redirect_uri = format!("http://{expected_host}/oauth/callback");

    let (code_tx, code_rx) = oneshot::channel::<String>();
    let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cb_state = DeepSeekCallbackState {
        expected_host,
        expected_state: state.clone(),
        ready: ready.clone(),
        sender: Arc::new(Mutex::new(Some(code_tx))),
    };
    let app = Router::new()
        .route("/oauth/callback", get(deepseek_callback_handler))
        .with_state(cb_state);

    let server_shutdown = CancellationToken::new();
    let server_shutdown_child = server_shutdown.clone();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                server_shutdown_child.cancelled().await;
            })
            .await;
    });

    let mut authorize_id: Option<String> = None;
    let mut completed = false;

    let result = async {
        let init = deepseek_platform_post(
            &http,
            platform_origin,
            "/auth-api/v0/dsh/auth_init",
            &json!({
                "code_challenge": challenge,
                "code_challenge_method": "S256",
                "state": state,
                "redirect_uri": redirect_uri,
                "locale": "zh_CN",
                "login_source": "web"
            }),
            None,
            &cancel,
        )
        .await?;

        let auth_id = init
            .get("authorize_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 8000)
            .ok_or_else(|| "DeepSeek account request failed; check your connection or sign in again.".to_string())?
            .to_string();
        authorize_id = Some(auth_id);

        let raw_auth_url = init
            .get("authorize_url")
            .and_then(Value::as_str)
            .ok_or_else(|| "DeepSeek account request failed; check your connection or sign in again.".to_string())?;
        let authorize_url =
            validate_deepseek_browser_url(raw_auth_url, platform_origin, "/dsh/authorize")?;

        let expires_in = init
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or_else(|| "DeepSeek account request failed; check your connection or sign in again.".to_string())?;

        let remaining_cap_ms = 600_000u64.saturating_sub(started.elapsed().as_millis() as u64);
        let timeout_ms = ((expires_in * 1000.0) as u64).min(remaining_cap_ms).max(1);

        ready.store(true, std::sync::atomic::Ordering::SeqCst);
        notify(AuthNotifyEvent::AuthUrl {
            url: authorize_url,
            manual_code: false,
        });

        let received_code = tokio::select! {
            _ = cancel.cancelled() => return Err("DeepSeek authorization cancelled".into()),
            _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
                return Err("Authorization timed out. Please sign in again.".into());
            }
            res = code_rx => res.map_err(|_| "DeepSeek authorization interrupted".to_string())?,
        };

        let os_str = std::env::consts::OS;
        let arch_str = std::env::consts::ARCH;
        let exchanged = deepseek_platform_post(
            &http,
            platform_origin,
            "/auth-api/v0/dsh/auth_exchange",
            &json!({
                "code": received_code,
                "code_verifier": verifier,
                "redirect_uri": redirect_uri,
                "device_id": Uuid::new_v4().to_string(),
                "device_model": format!("{os_str}-{arch_str}"),
                "os_version": os_str
            }),
            None,
            &cancel,
        )
        .await?;

        let token = exchanged
            .get("token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 8000 && s.bytes().all(|b| (0x21..=0x7e).contains(&b)))
            .ok_or_else(|| "DeepSeek account request failed; check your connection or sign in again.".to_string())?
            .to_string();
        let authorized_url = exchanged
            .get("authorized_url")
            .and_then(Value::as_str)
            .ok_or_else(|| "DeepSeek account request failed; check your connection or sign in again.".to_string())?;
        validate_deepseek_browser_url(authorized_url, platform_origin, "/dsh/authorized")?;

        completed = true;
        Ok(OfficialCredential {
            access: token,
            refresh: "not-applicable".to_string(),
            expires_at: DEEPSEEK_NO_EXPIRY_MS,
            account_id: None,
        })
    }
    .await;

    server_shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;

    if !completed {
        if let Some(auth_id) = authorize_id {
            let cancel_token = CancellationToken::new();
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                deepseek_platform_post(
                    &http,
                    platform_origin,
                    "/auth-api/v0/dsh/auth_cancel",
                    &json!({
                        "authorize_id": auth_id,
                        "code_verifier": verifier
                    }),
                    None,
                    &cancel_token,
                ),
            )
            .await;
        }
    }

    result
}

pub async fn revoke_deepseek(token: &str) {
    revoke_deepseek_with_origin(DEEPSEEK_PLATFORM_ORIGIN, token).await;
}

pub async fn revoke_deepseek_with_origin(platform_origin: &str, token: &str) {
    let http = build_no_redirect_client();
    let cancel = CancellationToken::new();
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        deepseek_platform_post(
            &http,
            platform_origin,
            "/auth-api/v0/users/logout",
            &json!({}),
            Some(token),
            &cancel,
        ),
    )
    .await;
}

// ============================================================================
// Anthropic Claude Pro/Max OAuth
// ============================================================================

#[derive(Clone)]
struct OAuthCallbackState {
    expected_state: String,
    success_msg: &'static str,
    sender: Arc<Mutex<Option<oneshot::Sender<(String, String)>>>>,
}

async fn generic_oauth_callback(
    State(st): State<OAuthCallbackState>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if let Some(err) = params.get("error") {
        let html = oauth_html_page(
            "授权未完成",
            &format!("服务商返回错误：{err}，请返回 Pi-Wm 重试。"),
            false,
        );
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            html,
        );
    }
    let Some(code) = params.get("code").filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            oauth_html_page("参数缺失", "缺少授权码（code），请返回 Pi-Wm 重试。", false),
        );
    };
    let Some(state) = params.get("state").filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            oauth_html_page("参数缺失", "缺少状态参数（state），请返回 Pi-Wm 重试。", false),
        );
    };
    if !constant_time_eq(state.as_bytes(), st.expected_state.as_bytes()) {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            oauth_html_page("校验失败", "状态校验不匹配，请重新发起登录。", false),
        );
    }
    if let Some(tx) = st.sender.lock().unwrap().take() {
        let _ = tx.send((code.clone(), state.clone()));
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        oauth_html_page("授权成功", st.success_msg, true),
    )
}

pub async fn login_claude<F>(
    cancel: CancellationToken,
    mut manual_rx: oneshot::Receiver<String>,
    notify: F,
) -> Result<OfficialCredential, String>
where
    F: Fn(AuthNotifyEvent) + Send + Sync + 'static,
{
    let verifier = generate_random_base64url(32);
    let challenge = pkce_challenge(&verifier);
    let expected_state = verifier.clone();

    let (cb_tx, mut cb_rx) = oneshot::channel::<(String, String)>();
    let server_shutdown = CancellationToken::new();
    let server_task = if let Ok(listener) =
        TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], CLAUDE_CALLBACK_PORT))).await
    {
        let cb_state = OAuthCallbackState {
            expected_state: expected_state.clone(),
            success_msg: "Anthropic 授权已完成，可以关闭此窗口并返回 Pi-Wm。",
            sender: Arc::new(Mutex::new(Some(cb_tx))),
        };
        let app = Router::new()
            .route("/callback", get(generic_oauth_callback))
            .with_state(cb_state);
        let sd = server_shutdown.clone();
        Some(tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    sd.cancelled().await;
                })
                .await;
        }))
    } else {
        tracing::warn!(port = CLAUDE_CALLBACK_PORT, "Claude OAuth callback port busy; falling back to manual callback");
        None
    };

    let mut auth_url = Url::parse(CLAUDE_AUTHORIZE_URL).unwrap();
    auth_url
        .query_pairs_mut()
        .append_pair("code", "true")
        .append_pair("client_id", CLAUDE_CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", CLAUDE_REDIRECT_URI)
        .append_pair("scope", CLAUDE_SCOPES)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &expected_state);
    let validated = validate_authorize_url(OFFICIAL_PROVIDER_CLAUDE, auth_url.as_str())?;

    notify(AuthNotifyEvent::AuthUrl {
        url: validated,
        manual_code: true,
    });

    let code_and_state = tokio::select! {
        _ = cancel.cancelled() => Err("Authorization cancelled".to_string()),
        res = &mut cb_rx => res.map_err(|_| "Callback channel closed".to_string()),
        res = &mut manual_rx => {
            match res {
                Ok(raw) => {
                    let (code_opt, state_opt) = parse_manual_callback_input(&raw);
                    if let Some(ref st) = state_opt {
                        if !constant_time_eq(st.as_bytes(), expected_state.as_bytes()) {
                            Err("Authorization callback state does not match".to_string())
                        } else if let Some(code) = code_opt {
                            Ok((code, st.clone()))
                        } else {
                            Err("Missing authorization code".to_string())
                        }
                    } else if let Some(code) = code_opt {
                        Ok((code, expected_state.clone()))
                    } else {
                        Err("Missing authorization code".to_string())
                    }
                }
                Err(_) => Err("Authorization cancelled".to_string()),
            }
        }
    };

    server_shutdown.cancel();
    if let Some(t) = server_task {
        let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
    }

    let (code, state) = code_and_state?;
    let http = build_no_redirect_client();
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err("Authorization cancelled".into()),
        r = http
            .post(CLAUDE_TOKEN_URL)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .json(&json!({
                "grant_type": "authorization_code",
                "client_id": CLAUDE_CLIENT_ID,
                "code": code,
                "state": state,
                "redirect_uri": CLAUDE_REDIRECT_URI,
                "code_verifier": verifier
            }))
            .send() => r.map_err(|e| format!("Claude token exchange failed: {e}"))?,
    };
    if !resp.status().is_success() {
        return Err(format!("Claude token exchange failed (HTTP {})", resp.status().as_u16()));
    }
    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid Claude token response: {e}"))?;
    let access = data
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Claude response missing access_token".to_string())?
        .to_string();
    let refresh = data
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Claude response missing refresh_token".to_string())?
        .to_string();
    let expires_in = data
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let expires_at = Utc::now().timestamp_millis() + expires_in * 1000 - 5 * 60 * 1000;
    Ok(OfficialCredential {
        access,
        refresh,
        expires_at,
        account_id: None,
    })
}

pub async fn refresh_claude(refresh_token: &str) -> Result<OfficialCredential, String> {
    let http = build_no_redirect_client();
    let resp = http
        .post(CLAUDE_TOKEN_URL)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .json(&json!({
            "grant_type": "refresh_token",
            "client_id": CLAUDE_CLIENT_ID,
            "refresh_token": refresh_token
        }))
        .send()
        .await
        .map_err(|e| format!("Claude token refresh failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Claude token refresh failed (HTTP {})", resp.status().as_u16()));
    }
    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid Claude refresh response: {e}"))?;
    let access = data
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Claude refresh missing access_token".to_string())?
        .to_string();
    let refresh = data
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(refresh_token)
        .to_string();
    let expires_in = data
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let expires_at = Utc::now().timestamp_millis() + expires_in * 1000 - 5 * 60 * 1000;
    Ok(OfficialCredential {
        access,
        refresh,
        expires_at,
        account_id: None,
    })
}

// ============================================================================
// OpenAI ChatGPT / Codex OAuth (Browser PKCE + Device Code)
// ============================================================================

async fn exchange_chatgpt_token(
    http: &Client,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    cancel: &CancellationToken,
) -> Result<OfficialCredential, String> {
    let token_url = format!("{CHATGPT_AUTH_BASE}/oauth/token");
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", CHATGPT_CLIENT_ID),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", redirect_uri),
    ];
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err("Authorization cancelled".into()),
        r = http.post(&token_url).form(&form).send() => r.map_err(|e| format!("ChatGPT token exchange failed: {e}"))?,
    };
    if !resp.status().is_success() {
        return Err(format!("ChatGPT token exchange failed (HTTP {})", resp.status().as_u16()));
    }
    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid ChatGPT token JSON: {e}"))?;
    chatgpt_cred_from_token_json(&data)
}

fn chatgpt_cred_from_token_json(data: &Value) -> Result<OfficialCredential, String> {
    let access = data
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ChatGPT response missing access_token".to_string())?
        .to_string();
    let refresh = data
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ChatGPT response missing refresh_token".to_string())?
        .to_string();
    let expires_in = data
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let account_id = extract_chatgpt_account_id(&access)?;
    let expires_at = Utc::now().timestamp_millis() + expires_in * 1000 - 5 * 60 * 1000;
    Ok(OfficialCredential {
        access,
        refresh,
        expires_at,
        account_id: Some(account_id),
    })
}

pub async fn login_chatgpt_browser<F>(
    cancel: CancellationToken,
    mut manual_rx: oneshot::Receiver<String>,
    notify: F,
) -> Result<OfficialCredential, String>
where
    F: Fn(AuthNotifyEvent) + Send + Sync + 'static,
{
    let verifier = generate_random_base64url(32);
    let challenge = pkce_challenge(&verifier);
    let state = generate_random_hex(16);

    let (cb_tx, mut cb_rx) = oneshot::channel::<(String, String)>();
    let server_shutdown = CancellationToken::new();
    let server_task = if let Ok(listener) =
        TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], CHATGPT_CALLBACK_PORT))).await
    {
        let cb_state = OAuthCallbackState {
            expected_state: state.clone(),
            success_msg: "OpenAI 授权已完成，可以关闭此窗口并返回 Pi-Wm。",
            sender: Arc::new(Mutex::new(Some(cb_tx))),
        };
        let app = Router::new()
            .route("/auth/callback", get(generic_oauth_callback))
            .with_state(cb_state);
        let sd = server_shutdown.clone();
        Some(tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    sd.cancelled().await;
                })
                .await;
        }))
    } else {
        tracing::warn!(port = CHATGPT_CALLBACK_PORT, "ChatGPT OAuth callback port busy; falling back to manual callback");
        None
    };

    let mut auth_url = Url::parse(&format!("{CHATGPT_AUTH_BASE}/oauth/authorize")).unwrap();
    auth_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CHATGPT_CLIENT_ID)
        .append_pair("redirect_uri", CHATGPT_REDIRECT_URI)
        .append_pair("scope", CHATGPT_SCOPE)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", "pi");
    let validated = validate_authorize_url(OFFICIAL_PROVIDER_CHATGPT, auth_url.as_str())?;

    notify(AuthNotifyEvent::AuthUrl {
        url: validated,
        manual_code: true,
    });

    let code = tokio::select! {
        _ = cancel.cancelled() => Err("Authorization cancelled".to_string()),
        res = &mut cb_rx => res.map(|(c, _)| c).map_err(|_| "Callback channel closed".to_string()),
        res = &mut manual_rx => {
            match res {
                Ok(raw) => {
                    let (code_opt, state_opt) = parse_manual_callback_input(&raw);
                    if let Some(ref st) = state_opt {
                        if !constant_time_eq(st.as_bytes(), state.as_bytes()) {
                            Err("Authorization callback state does not match".to_string())
                        } else {
                            code_opt.ok_or_else(|| "Missing authorization code".to_string())
                        }
                    } else {
                        code_opt.ok_or_else(|| "Missing authorization code".to_string())
                    }
                }
                Err(_) => Err("Authorization cancelled".to_string()),
            }
        }
    };

    server_shutdown.cancel();
    if let Some(t) = server_task {
        let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
    }

    let code = code?;
    let http = build_no_redirect_client();
    exchange_chatgpt_token(&http, &code, &verifier, CHATGPT_REDIRECT_URI, &cancel).await
}

pub async fn login_chatgpt_device_code<F>(
    cancel: CancellationToken,
    notify: F,
) -> Result<OfficialCredential, String>
where
    F: Fn(AuthNotifyEvent) + Send + Sync + 'static,
{
    let http = build_no_redirect_client();
    let usercode_url = format!("{CHATGPT_AUTH_BASE}/api/accounts/deviceauth/usercode");
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err("Authorization cancelled".into()),
        r = http
            .post(&usercode_url)
            .header("content-type", "application/json")
            .json(&json!({ "client_id": CHATGPT_CLIENT_ID }))
            .send() => r.map_err(|e| format!("ChatGPT device code init failed: {e}"))?,
    };
    if !resp.status().is_success() {
        return Err(format!("ChatGPT device code failed (HTTP {})", resp.status().as_u16()));
    }
    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid ChatGPT device code JSON: {e}"))?;
    let device_auth_id = data
        .get("device_auth_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing device_auth_id".to_string())?
        .to_string();
    let user_code = data
        .get("user_code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing user_code".to_string())?
        .to_string();
    let interval_secs = data
        .get("interval")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
        .unwrap_or(5);

    let validated =
        validate_authorize_url(OFFICIAL_PROVIDER_CHATGPT, CHATGPT_DEVICE_VERIFICATION_URI)?;
    notify(AuthNotifyEvent::DeviceCode {
        verification_uri: validated,
        user_code: user_code.clone(),
    });

    let deadline = Instant::now() + Duration::from_secs(15 * 60);
    let mut interval = Duration::from_secs(interval_secs.max(1));
    let device_token_url = format!("{CHATGPT_AUTH_BASE}/api/accounts/deviceauth/token");

    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err("Authorization cancelled".into());
        }
        let poll_resp = tokio::select! {
            _ = cancel.cancelled() => return Err("Authorization cancelled".into()),
            r = http
                .post(&device_token_url)
                .header("content-type", "application/json")
                .json(&json!({
                    "device_auth_id": device_auth_id,
                    "user_code": user_code
                }))
                .send() => r.map_err(|e| format!("ChatGPT device poll failed: {e}"))?,
        };
        let status = poll_resp.status();
        if status.is_success() {
            let body: Value = poll_resp
                .json()
                .await
                .map_err(|e| format!("Invalid ChatGPT device token JSON: {e}"))?;
            let auth_code = body
                .get("authorization_code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Missing authorization_code".to_string())?;
            let code_verifier = body
                .get("code_verifier")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Missing code_verifier".to_string())?;
            return exchange_chatgpt_token(
                &http,
                auth_code,
                code_verifier,
                CHATGPT_DEVICE_REDIRECT_URI,
                &cancel,
            )
            .await;
        }
        if status.as_u16() == 403 || status.as_u16() == 404 {
            // pending
        } else {
            let text = poll_resp.text().await.unwrap_or_default();
            let err_code = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v.pointer("/error/code")
                        .or_else(|| v.get("error"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                });
            match err_code.as_deref() {
                Some("deviceauth_authorization_pending") => {}
                Some("slow_down") => {
                    interval += Duration::from_secs(5);
                }
                _ => {
                    return Err(format!("ChatGPT device auth failed (HTTP {})", status.as_u16()));
                }
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err("Authorization cancelled".into()),
            _ = tokio::time::sleep(interval) => {}
        }
    }
    Err("Authorization timed out. Please sign in again.".into())
}

pub async fn refresh_chatgpt(refresh_token: &str) -> Result<OfficialCredential, String> {
    let http = build_no_redirect_client();
    let token_url = format!("{CHATGPT_AUTH_BASE}/oauth/token");
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", CHATGPT_CLIENT_ID),
    ];
    let resp = http
        .post(&token_url)
        .form(&form)
        .send()
        .await
        .map_err(|e| format!("ChatGPT token refresh failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("ChatGPT token refresh failed (HTTP {})", resp.status().as_u16()));
    }
    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid ChatGPT refresh JSON: {e}"))?;
    chatgpt_cred_from_token_json(&data)
}

// ============================================================================
// xAI Grok Device Code OAuth
// ============================================================================

pub async fn login_grok<F>(
    cancel: CancellationToken,
    notify: F,
) -> Result<OfficialCredential, String>
where
    F: Fn(AuthNotifyEvent) + Send + Sync + 'static,
{
    let http = build_no_redirect_client();
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err("Authorization cancelled".into()),
        r = http
            .post(XAI_DEVICE_CODE_URL)
            .header("accept", "application/json")
            .form(&[
                ("client_id", XAI_CLIENT_ID),
                ("scope", XAI_SCOPE),
                ("referrer", "pi"),
            ])
            .send() => r.map_err(|e| format!("xAI device authorization failed: {e}"))?,
    };
    if !resp.status().is_success() {
        return Err(format!("xAI device authorization failed (HTTP {})", resp.status().as_u16()));
    }
    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid xAI device code JSON: {e}"))?;
    let device_code = data
        .get("device_code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing xAI device_code".to_string())?
        .to_string();
    let user_code = data
        .get("user_code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing xAI user_code".to_string())?
        .to_string();
    let raw_uri = data
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| data.get("verification_uri").and_then(Value::as_str))
        .ok_or_else(|| "Missing xAI verification_uri".to_string())?;
    let verification_uri = validate_authorize_url(OFFICIAL_PROVIDER_GROK, raw_uri)?;
    let expires_in = data
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)
        .unwrap_or(600);
    let interval_secs = data
        .get("interval")
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)
        .unwrap_or(5);

    notify(AuthNotifyEvent::DeviceCode {
        verification_uri,
        user_code,
    });

    let deadline = Instant::now() + Duration::from_secs(expires_in);
    let mut interval = Duration::from_secs(interval_secs.max(1));

    while Instant::now() < deadline {
        tokio::select! {
            _ = cancel.cancelled() => return Err("Authorization cancelled".into()),
            _ = tokio::time::sleep(interval) => {}
        }
        let poll_resp = tokio::select! {
            _ = cancel.cancelled() => return Err("Authorization cancelled".into()),
            r = http
                .post(XAI_TOKEN_URL)
                .header("accept", "application/json")
                .form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("client_id", XAI_CLIENT_ID),
                    ("device_code", device_code.as_str()),
                ])
                .send() => r.map_err(|e| format!("xAI token poll failed: {e}"))?,
        };
        let ok = poll_resp.status().is_success();
        let status_code = poll_resp.status().as_u16();
        let body: Value = poll_resp.json().await.unwrap_or_else(|_| json!({}));
        if ok {
            return grok_cred_from_token_json(&body, None);
        }
        match body.get("error").and_then(Value::as_str) {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                if let Some(next_i) = body.get("interval").and_then(Value::as_u64).filter(|v| *v > 0) {
                    interval = Duration::from_secs(next_i.max(1));
                } else {
                    interval += Duration::from_secs(5);
                }
            }
            Some("access_denied") | Some("authorization_denied") => {
                return Err("xAI device authorization was denied".into());
            }
            Some("expired_token") => {
                return Err("Authorization timed out. Please sign in again.".into());
            }
            _ => {
                return Err(format!("xAI OAuth token failed (HTTP {status_code})"));
            }
        }
    }

    Err("Authorization timed out. Please sign in again.".into())
}

fn grok_cred_from_token_json(
    body: &Value,
    previous_refresh: Option<&str>,
) -> Result<OfficialCredential, String> {
    let access = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "xAI response missing access_token".to_string())?
        .to_string();
    let refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| previous_refresh.map(ToOwned::to_owned))
        .ok_or_else(|| "xAI response missing refresh_token".to_string())?;
    let expires_in = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
        .unwrap_or(3600);
    let expires_at = Utc::now().timestamp_millis() + expires_in * 1000 - 5 * 60 * 1000;
    Ok(OfficialCredential {
        access,
        refresh,
        expires_at,
        account_id: None,
    })
}

pub async fn refresh_grok(refresh_token: &str) -> Result<OfficialCredential, String> {
    let http = build_no_redirect_client();
    let resp = http
        .post(XAI_TOKEN_URL)
        .header("accept", "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", XAI_CLIENT_ID),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .map_err(|e| format!("xAI token refresh failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("xAI token refresh failed (HTTP {})", resp.status().as_u16()));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid xAI refresh JSON: {e}"))?;
    grok_cred_from_token_json(&body, Some(refresh_token))
}

pub async fn refresh_official_credential(
    provider: &str,
    current: &OfficialCredential,
) -> Result<OfficialCredential, String> {
    match provider {
        OFFICIAL_PROVIDER_CLAUDE => refresh_claude(&current.refresh).await,
        OFFICIAL_PROVIDER_CHATGPT => refresh_chatgpt(&current.refresh).await,
        OFFICIAL_PROVIDER_GROK => refresh_grok(&current.refresh).await,
        OFFICIAL_PROVIDER_DEEPSEEK => {
            Err("DeepSeek 登录已失效，请退出后重新登录。".into())
        }
        _ => Err(format!("Unknown official provider: {provider}")),
    }
}

pub fn official_auth_from_credential(
    provider: &str,
    cred: &OfficialCredential,
) -> Result<OfficialAuth, String> {
    match provider {
        OFFICIAL_PROVIDER_CLAUDE => Ok(OfficialAuth::AnthropicOAuth {
            access_token: cred.access.clone(),
        }),
        OFFICIAL_PROVIDER_DEEPSEEK => Ok(OfficialAuth::DeepSeekAccount {
            token: cred.access.clone(),
        }),
        OFFICIAL_PROVIDER_CHATGPT => {
            let account_id = match cred.account_id.as_deref().filter(|s| !s.is_empty()) {
                Some(id) => id.to_string(),
                None => extract_chatgpt_account_id(&cred.access)?,
            };
            Ok(OfficialAuth::OpenAiCodex {
                access_token: cred.access.clone(),
                account_id,
            })
        }
        OFFICIAL_PROVIDER_GROK => Ok(OfficialAuth::XaiOAuth {
            access_token: cred.access.clone(),
        }),
        _ => Err(format!("Unknown official provider: {provider}")),
    }
}
