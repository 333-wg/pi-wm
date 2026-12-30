//! Any-model planner provider adapter for Pi-Dive.
//!
//! Supports:
//! - Seamlessly using any model already saved in `wuming-store` (OpenAI-compatible, Anthropic, Official accounts, Demo)
//! - Freefall-style `vendor:model` specs: `openai:...`, `anthropic:...`, `gemini:...`, `openrouter:...`,
//!   `deepseek:...`, `ollama:...`, `lmstudio:...`, `vllm:...`, `openai-compatible:...`, and offline `fake:demo`
//! - Native Google Gemini `streamGenerateContent` (SSE) in addition to `wuming-ai`'s OpenAI/Anthropic engines
//! - Streaming chunks directly into `LineParser` so line 1 executes while line 2 is still being generated.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wuming_ai::{AiClient, ChatMessage, CompletionRequest, ImageAttachment, OfficialAuth, StreamDelta};
use wuming_protocol::{ModelProfile, ProviderKind, ThinkingLevel};

use crate::commands::CoordinateSpace;

#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub display_name: String,
    pub vendor: String,
    pub model_id: String,
    pub is_local: bool,
    pub is_demo: bool,
    pub coordinate_space: CoordinateSpace,
    pub profile: Option<ModelProfile>,
    pub api_key: Option<String>,
    pub official_auth: Option<OfficialAuth>,
    pub gemini_api_key: Option<String>,
}

impl ResolvedProvider {
    pub fn demo() -> Self {
        Self {
            display_name: "Demo (离线脚本演示，免密钥)".into(),
            vendor: "fake".into(),
            model_id: "demo".into(),
            is_local: true,
            is_demo: true,
            coordinate_space: CoordinateSpace::Pixels,
            profile: None,
            api_key: None,
            official_auth: None,
            gemini_api_key: None,
        }
    }

    pub fn from_wuming_profile(
        profile: ModelProfile,
        api_key: Option<String>,
        official_auth: Option<OfficialAuth>,
    ) -> Self {
        if profile.provider == ProviderKind::Demo {
            return Self::demo();
        }
        let base_low = profile.base_url.to_ascii_lowercase();
        let is_local = base_low.starts_with("http://127.0.0.1")
            || base_low.starts_with("http://localhost")
            || base_low.starts_with("http://[::1]");
        let vendor = if base_low.contains("openrouter.ai") {
            "openrouter"
        } else if base_low.contains("deepseek.com") {
            "deepseek"
        } else if base_low.contains("generativelanguage.googleapis.com") {
            "gemini"
        } else if profile.provider == ProviderKind::Anthropic {
            "anthropic"
        } else if is_local {
            "local"
        } else {
            "openai"
        };
        let coord = if profile.model_id.to_ascii_lowercase().contains("gemini") {
            CoordinateSpace::Norm1000
        } else {
            CoordinateSpace::Pixels
        };
        Self {
            display_name: format!("{} ({})", profile.name, profile.model_id),
            vendor: vendor.into(),
            model_id: profile.model_id.clone(),
            is_local,
            is_demo: false,
            coordinate_space: coord,
            profile: Some(profile),
            api_key,
            official_auth,
            gemini_api_key: None,
        }
    }

    /// Resolve a Freefall-style `vendor:model` specification using environment variables
    /// (plus an optional saved Google Gemini API key for `gemini:...`).
    pub fn from_spec(spec: &str) -> Result<Self, String> {
        Self::from_spec_with_gemini_key(spec, None)
    }

    pub fn from_spec_with_gemini_key(
        spec: &str,
        saved_gemini_key: Option<String>,
    ) -> Result<Self, String> {
        let trimmed = spec.trim();
        if trimmed.eq_ignore_ascii_case("demo")
            || trimmed.eq_ignore_ascii_case("fake:demo")
            || trimmed.eq_ignore_ascii_case("fake:fixture")
        {
            return Ok(Self::demo());
        }
        let Some((vendor_raw, model_raw)) = trimmed.split_once(':') else {
            return Err(format!(
                "invalid provider spec '{spec}', expected vendor:model (e.g. gemini:auto, openai:gpt-4o, ollama:qwen2.5vl, fake:demo)"
            ));
        };
        let vendor = vendor_raw.trim().to_ascii_lowercase();
        let model_id = model_raw.trim().to_string();
        if model_id.is_empty() {
            return Err(format!("missing model id in '{spec}'"));
        }

        match vendor.as_str() {
            "gemini" | "gemini-computer-use" => {
                let key = saved_gemini_key
                    .filter(|k| !k.trim().is_empty())
                    .or_else(|| std::env::var("GEMINI_API_KEY").ok())
                    .or_else(|| std::env::var("GOOGLE_API_KEY").ok());
                let display_name = if model_id.eq_ignore_ascii_case("auto") {
                    "Google Gemini 视觉大脑 (自动优选 Flash / Pro)".into()
                } else {
                    format!("Google Gemini ({model_id})")
                };
                Ok(Self {
                    display_name,
                    vendor: "gemini".into(),
                    model_id,
                    is_local: false,
                    is_demo: false,
                    coordinate_space: CoordinateSpace::Norm1000,
                    profile: None,
                    api_key: None,
                    official_auth: None,
                    gemini_api_key: key,
                })
            }
            "openai" => Ok(Self::make_http_profile(
                "OpenAI",
                "openai",
                ProviderKind::OpenAiCompatible,
                std::env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".into()),
                model_id,
                std::env::var("OPENAI_API_KEY").ok(),
                false,
                CoordinateSpace::Pixels,
            )),
            "anthropic" => Ok(Self::make_http_profile(
                "Anthropic",
                "anthropic",
                ProviderKind::Anthropic,
                std::env::var("ANTHROPIC_BASE_URL").unwrap_or_else(|_| "https://api.anthropic.com".into()),
                model_id,
                std::env::var("ANTHROPIC_API_KEY").ok(),
                false,
                CoordinateSpace::Pixels,
            )),
            "openrouter" => {
                let coord = if model_id.to_ascii_lowercase().contains("gemini") {
                    CoordinateSpace::Norm1000
                } else {
                    CoordinateSpace::Pixels
                };
                Ok(Self::make_http_profile(
                    "OpenRouter",
                    "openrouter",
                    ProviderKind::OpenAiCompatible,
                    "https://openrouter.ai/api/v1".into(),
                    model_id,
                    std::env::var("OPENROUTER_API_KEY").ok(),
                    false,
                    coord,
                ))
            }
            "deepseek" => Ok(Self::make_http_profile(
                "DeepSeek",
                "deepseek",
                ProviderKind::OpenAiCompatible,
                std::env::var("DEEPSEEK_BASE_URL").unwrap_or_else(|_| "https://api.deepseek.com/v1".into()),
                model_id,
                std::env::var("DEEPSEEK_API_KEY").ok(),
                false,
                CoordinateSpace::Pixels,
            )),
            "ollama" => Ok(Self::make_http_profile(
                "Ollama (Local)",
                "ollama",
                ProviderKind::OpenAiCompatible,
                std::env::var("OLLAMA_BASE_URL").unwrap_or_else(|_| "http://127.0.0.1:11434/v1".into()),
                model_id,
                std::env::var("OLLAMA_API_KEY").ok(),
                true,
                CoordinateSpace::Pixels,
            )),
            "lmstudio" => Ok(Self::make_http_profile(
                "LM Studio (Local)",
                "lmstudio",
                ProviderKind::OpenAiCompatible,
                std::env::var("LMSTUDIO_BASE_URL").unwrap_or_else(|_| "http://127.0.0.1:1234/v1".into()),
                model_id,
                std::env::var("LMSTUDIO_API_KEY").ok(),
                true,
                CoordinateSpace::Pixels,
            )),
            "vllm" | "openai-compatible" => {
                let base = std::env::var("OPENAI_COMPATIBLE_BASE_URL")
                    .or_else(|_| std::env::var("VLLM_BASE_URL"))
                    .unwrap_or_else(|_| "http://127.0.0.1:8000/v1".into());
                let is_local = base.starts_with("http://127.0.0.1") || base.starts_with("http://localhost");
                Ok(Self::make_http_profile(
                    "OpenAI Compatible",
                    &vendor,
                    ProviderKind::OpenAiCompatible,
                    base,
                    model_id,
                    std::env::var("OPENAI_COMPATIBLE_API_KEY").ok(),
                    is_local,
                    CoordinateSpace::Pixels,
                ))
            }
            other => Err(format!("unsupported pi-dive provider vendor '{other}'")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_http_profile(
        label: &str,
        vendor: &str,
        kind: ProviderKind,
        base_url: String,
        model_id: String,
        api_key: Option<String>,
        is_local: bool,
        coord: CoordinateSpace,
    ) -> Self {
        let now = chrono::Utc::now();
        let profile = ModelProfile {
            id: format!("pi-dive-{vendor}-{model_id}"),
            name: format!("{label} {model_id}"),
            provider: kind,
            base_url,
            model_id: model_id.clone(),
            context_window: 128_000,
            max_output_tokens: 2_048,
            is_default: false,
            has_api_key: api_key.is_some(),
            created_at: now,
            updated_at: now,
        };
        Self {
            display_name: format!("{label} ({model_id})"),
            vendor: vendor.into(),
            model_id,
            is_local,
            is_demo: false,
            coordinate_space: coord,
            profile: Some(profile),
            api_key,
            official_auth: None,
            gemini_api_key: None,
        }
    }

    /// Plain-language data-egress disclosure label for UI & consent tracking.
    pub fn disclosure_recipient(&self) -> String {
        if self.is_demo {
            "本地演示模式（无数据离开本机）".into()
        } else if self.is_local {
            format!("本机模型 {}（无数据离开本机）", self.display_name)
        } else {
            self.display_name.clone()
        }
    }
}

/// True when a provider error explicitly indicates that the model endpoint rejects image inputs.
/// Transient network / 5xx / 429 errors must NEVER silently strip screenshots and blind the planner!
fn is_image_unsupported_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    (low.contains("image") || low.contains("vision") || low.contains("multimodal"))
        && (low.contains("not support")
            || low.contains("unsupported")
            || low.contains("cannot process")
            || low.contains("invalid_content_type")
            || low.contains("unknown variant `image_url`")
            || low.contains("does not accept image")
            || low.contains("text only")
            || low.contains("text-only"))
}

fn is_transient_retryable_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("429")
        || low.contains("502")
        || low.contains("503")
        || low.contains("504")
        || low.contains("timeout")
        || low.contains("timed out")
        || low.contains("connection reset")
        || low.contains("broken pipe")
        || low.contains("temporarily unavailable")
}

/// Keep full images only on the most recent `keep_image_turns` user messages so multi-turn
/// visual tasks preserve before/after visual continuity without blowing up context/tokens.
pub fn compact_conversation_images(messages: &[ChatMessage], keep_image_turns: usize) -> Vec<ChatMessage> {
    let image_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| matches!(m, ChatMessage::UserWithImages { .. }).then_some(i))
        .collect();
    let keep_from = image_indices
        .len()
        .saturating_sub(keep_image_turns.max(1));
    let keep_set: std::collections::HashSet<usize> = image_indices[keep_from..].iter().copied().collect();

    messages
        .iter()
        .enumerate()
        .map(|(i, m)| match m {
            ChatMessage::UserWithImages { content, images } if !keep_set.contains(&i) => {
                let n = images.len();
                ChatMessage::User {
                    content: format!("{content}\n[earlier {n} screenshot(s) omitted to save context]"),
                }
            }
            other => other.clone(),
        })
        .collect()
}

/// Batch-pruning image compactor designed for high prompt-cache hit rates.
/// Unlike a rolling window that mutates message #0 on EVERY single turn (busting the KV cache
/// every turn), this keeps up to `max_image_turns` intact and only prunes in fixed `step`-turn
/// epochs so consecutive turns inside each epoch share a byte-identical prefix.
pub fn compact_conversation_images_batched(
    messages: &[ChatMessage],
    max_image_turns: usize,
    step: usize,
) -> Vec<ChatMessage> {
    let image_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| matches!(m, ChatMessage::UserWithImages { .. }).then_some(i))
        .collect();
    let max_keep = max_image_turns.max(1);
    if image_indices.len() <= max_keep {
        return messages.to_vec();
    }
    let epoch = step.max(1);
    let excess = image_indices.len().saturating_sub(max_keep);
    // Advance the prune cutoff in discrete `epoch` increments so the prefix remains unchanged
    // across `epoch` consecutive turns instead of shifting every turn.
    let prune_turns = ((excess + epoch - 1) / epoch) * epoch;
    let prune_turns = prune_turns.min(image_indices.len().saturating_sub(1));
    let prune_set: std::collections::HashSet<usize> =
        image_indices[..prune_turns].iter().copied().collect();

    messages
        .iter()
        .enumerate()
        .map(|(i, m)| match m {
            ChatMessage::UserWithImages { content, images } if prune_set.contains(&i) => {
                let n = images.len();
                ChatMessage::User {
                    content: format!("{content}\n[earlier {n} screenshot(s) omitted to save context]"),
                }
            }
            other => other.clone(),
        })
        .collect()
}

/// Stream command lines from a multi-turn, multi-image conversation (`messages`),
/// forwarding text deltas on `chunk_tx` as they arrive.
#[allow(clippy::too_many_arguments)]
pub async fn stream_planner_conversation(
    ai: &AiClient,
    provider: &ResolvedProvider,
    system_prompt: &str,
    messages: &[ChatMessage],
    frame_width: u32,
    frame_height: u32,
    guide_mode: bool,
    think_hard: bool,
    session_id: Option<&str>,
    chunk_tx: mpsc::UnboundedSender<String>,
    cancel: CancellationToken,
) -> Result<String, String> {
    if provider.is_demo {
        let last_text = messages
            .iter()
            .rev()
            .find_map(|m| match m {
                ChatMessage::User { content } | ChatMessage::UserWithImages { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .unwrap_or("");
        return run_demo_script(last_text, frame_width, frame_height, guide_mode, chunk_tx).await;
    }

    let compacted = compact_conversation_images_batched(messages, 5, 3);

    if provider.vendor == "gemini" && provider.profile.is_none() {
        return stream_gemini_native_conversation(
            provider,
            system_prompt,
            &compacted,
            think_hard,
            chunk_tx,
            cancel,
        )
        .await;
    }

    let mut profile = provider
        .profile
        .clone()
        .ok_or_else(|| "no model profile available".to_string())?;
    profile.max_output_tokens = profile.max_output_tokens.max(1_536);

    let mut last_err = String::new();
    for attempt in 0..3u32 {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<StreamDelta>();
        let forward_tx = chunk_tx.clone();
        let forwarder = tokio::spawn(async move {
            let mut full = String::new();
            while let Some(delta) = delta_rx.recv().await {
                if let StreamDelta::Text(t) = delta {
                    full.push_str(&t);
                    let _ = forward_tx.send(t);
                }
            }
            full
        });

        let req = CompletionRequest {
            model: profile.clone(),
            api_key: provider.api_key.clone(),
            official_auth: provider.official_auth.clone(),
            system_prompt: system_prompt.to_string(),
            messages: compacted.clone(),
            tools: Vec::new(),
            thinking_level: if think_hard {
                ThinkingLevel::Low
            } else {
                ThinkingLevel::Off
            },
            temperature: Some(0.1),
            session_id: session_id.map(ToOwned::to_owned),
        };

        match ai.complete_stream(&req, delta_tx, cancel.clone()).await {
            Ok(resp) => {
                let streamed = forwarder.await.unwrap_or_default();
                if streamed.is_empty() && !resp.text.is_empty() {
                    let _ = chunk_tx.send(resp.text.clone());
                    return Ok(resp.text);
                }
                return Ok(streamed);
            }
            Err(err) => {
                let streamed_partial = forwarder.await.unwrap_or_default();
                let err_str = err.to_string();
                if cancel.is_cancelled() || err_str.to_ascii_lowercase().contains("cancel") {
                    return Err(format!("planner model error: {err_str}"));
                }
                last_err = err_str.clone();
                // Retry only when nothing was emitted yet and the error looks transient (429/5xx/network).
                if streamed_partial.is_empty() && attempt < 2 && is_transient_retryable_error(&err_str) {
                    let backoff_ms = 600u64 * (attempt as u64 + 1);
                    tokio::select! {
                        _ = cancel.cancelled() => return Err("cancelled".into()),
                        _ = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => continue,
                    }
                }
                // Only fall back to pure-text mode when the endpoint explicitly rejects image inputs.
                if streamed_partial.is_empty() && is_image_unsupported_error(&err_str) {
                    let text_only: Vec<ChatMessage> = compacted
                        .iter()
                        .map(|m| match m {
                            ChatMessage::UserWithImages { content, .. } => ChatMessage::User {
                                content: format!(
                                    "{content}\n\n[Note: screenshot omitted because this model endpoint rejected image input; use #N UI elements, open \"App\", or explain with say.]"
                                ),
                            },
                            other => other.clone(),
                        })
                        .collect();
                    let (fb_tx, mut fb_rx) = mpsc::unbounded_channel::<StreamDelta>();
                    let fb_chunk_tx = chunk_tx.clone();
                    let fb_forwarder = tokio::spawn(async move {
                        let mut full = String::new();
                        while let Some(delta) = fb_rx.recv().await {
                            if let StreamDelta::Text(t) = delta {
                                full.push_str(&t);
                                let _ = fb_chunk_tx.send(t);
                            }
                        }
                        full
                    });
                    let text_req = CompletionRequest {
                        model: profile,
                        api_key: provider.api_key.clone(),
                        official_auth: provider.official_auth.clone(),
                        system_prompt: system_prompt.to_string(),
                        messages: text_only,
                        tools: Vec::new(),
                        thinking_level: ThinkingLevel::Off,
                        temperature: Some(0.1),
                        session_id: session_id.map(ToOwned::to_owned),
                    };
                    if let Ok(resp) = ai.complete_stream(&text_req, fb_tx, cancel).await {
                        let streamed = fb_forwarder.await.unwrap_or_default();
                        if streamed.is_empty() && !resp.text.is_empty() {
                            let _ = chunk_tx.send(resp.text.clone());
                            return Ok(resp.text);
                        }
                        return Ok(streamed);
                    }
                }
                break;
            }
        }
    }

    Err(format!("planner model error: {last_err}"))
}

/// Stream command lines from the resolved planner model (single-turn compatibility wrapper).
pub async fn stream_planner_turn(
    ai: &AiClient,
    provider: &ResolvedProvider,
    system_prompt: &str,
    user_context: &str,
    frame_jpeg_b64: &str,
    frame_width: u32,
    frame_height: u32,
    guide_mode: bool,
    chunk_tx: mpsc::UnboundedSender<String>,
    cancel: CancellationToken,
) -> Result<String, String> {
    let msg = ChatMessage::UserWithImages {
        content: user_context.to_string(),
        images: vec![ImageAttachment::with_caption_and_detail(
            "image/jpeg",
            frame_jpeg_b64,
            format!("Current FULL SCREEN now ({frame_width}x{frame_height} pixels):"),
            "high",
        )],
    };
    stream_planner_conversation(
        ai,
        provider,
        system_prompt,
        &[msg],
        frame_width,
        frame_height,
        guide_mode,
        false,
        None,
        chunk_tx,
        cancel,
    )
    .await
}

async fn run_demo_script(
    user_context: &str,
    w: u32,
    h: u32,
    guide_mode: bool,
    chunk_tx: mpsc::UnboundedSender<String>,
) -> Result<String, String> {
    let cx = (w / 2).max(100);
    let cy = (h / 2).max(100);
    let lines = if guide_mode {
        format!(
            "answer \"Pi-Dive 离线演示（向导模式）：已识别当前画面 {w}x{h}，并在屏幕中央标出示意位置。配置任意大模型即可执行真实指导。\"\n\
             point {cx} {cy} \"演示目标位置\"\n\
             circle {cx} {cy} 48 color=orange\n\
             step 1 {cx} {cy} \"第一步示例\"\n\
             done \"离线演示向导完成\"\n"
        )
    } else if user_context.to_ascii_lowercase().contains("scroll") || user_context.contains("滚") {
        format!(
            "say \"Pi-Dive 离线演示：向下滚动页面\"\n\
             scroll {cx} {cy} 0 360\n\
             done \"演示滚动完成\"\n"
        )
    } else {
        format!(
            "say \"Pi-Dive 离线演示（免密钥）：计划点击屏幕中心 ({cx}, {cy})\"\n\
             box {} {} 120 44 \"示例目标\" color=orange\n\
             click {cx} {cy}\n\
             done \"离线演示规划完成（配置模型后可执行任意真实任务）\"\n",
            cx.saturating_sub(60),
            cy.saturating_sub(22)
        )
    };
    for line in lines.lines() {
        let _ = chunk_tx.send(format!("{line}\n"));
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    Ok(lines)
}

/// Native Google Gemini streaming API (`streamGenerateContent?alt=sse`) with multi-turn + multi-image support,
/// pooled HTTP/2 + automatic Windows system proxy, `x-goog-api-key` auth (supports `AQ.` & `AIza` keys),
/// Gemini 3.x `thinkingLevel: "MINIMAL"` fast mode (~0.94s!), AND automatic multi-model failover with 90s
/// cooldown so a 429/503/stalled model (e.g. `gemini-3.8-flash`) NEVER hangs a task!
async fn stream_gemini_native_conversation(
    provider: &ResolvedProvider,
    system_prompt: &str,
    messages: &[ChatMessage],
    think_hard: bool,
    chunk_tx: mpsc::UnboundedSender<String>,
    cancel: CancellationToken,
) -> Result<String, String> {
    let api_key = provider
        .gemini_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "缺少 Google Gemini API 密钥（请在「全双工实时语音」卡片填入免费密钥）".to_string())?;
    let http = crate::live::pooled_gemini_http_client()?;

    // Build ordered failover candidate list: even if the user pinned a model that is currently
    // returning 429/503/timeout (e.g. `gemini-3.8-flash`), fail over immediately to verified fast models!
    let discovered = crate::live::discover_gemini_vision_candidates(api_key, think_hard).await;
    let mut candidates: Vec<String> = Vec::new();
    if !provider.model_id.eq_ignore_ascii_case("auto") {
        let pinned = provider
            .model_id
            .strip_prefix("models/")
            .unwrap_or(&provider.model_id)
            .trim()
            .to_string();
        if !pinned.is_empty() {
            candidates.push(pinned);
        }
    }
    for m in discovered {
        if !candidates.iter().any(|c| c == &m) {
            candidates.push(m);
        }
    }

    let mut contents = Vec::new();
    for msg in messages {
        match msg {
            ChatMessage::User { content } => {
                contents.push(json!({
                    "role": "user",
                    "parts": [{ "text": content }]
                }));
            }
            ChatMessage::UserWithImages { content, images } => {
                let mut parts = Vec::new();
                if !content.is_empty() {
                    parts.push(json!({ "text": content }));
                }
                for img in images {
                    if let Some(cap) = img.caption.as_deref().filter(|s| !s.trim().is_empty()) {
                        parts.push(json!({ "text": cap }));
                    }
                    parts.push(json!({
                        "inlineData": {
                            "mimeType": img.mime_type,
                            "data": img.base64_data
                        }
                    }));
                }
                contents.push(json!({
                    "role": "user",
                    "parts": parts
                }));
            }
            ChatMessage::Assistant { content, .. } => {
                if !content.trim().is_empty() {
                    contents.push(json!({
                        "role": "model",
                        "parts": [{ "text": content }]
                    }));
                }
            }
            ChatMessage::ToolResult { content, .. } => {
                contents.push(json!({
                    "role": "user",
                    "parts": [{ "text": content }]
                }));
            }
        }
    }

    static NO_THINKING_CONFIG: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    static COOLDOWN_MODELS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    const COOLDOWN_TTL: Duration = Duration::from_secs(90);

    // Move recently 429/503/timed-out models to the back so we hit healthy 0.9s models on attempt #1!
    let mut ordered_candidates: Vec<String> = Vec::new();
    let mut cooled_candidates: Vec<String> = Vec::new();
    {
        let cd_map = COOLDOWN_MODELS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .ok();
        for c in candidates {
            let is_cool = cd_map
                .as_ref()
                .and_then(|m| m.get(&c))
                .is_some_and(|at| at.elapsed() < COOLDOWN_TTL);
            if is_cool {
                cooled_candidates.push(c);
            } else {
                ordered_candidates.push(c);
            }
        }
    }
    ordered_candidates.extend(cooled_candidates);

    let mark_cooldown = |model: &str| {
        if let Ok(mut map) = COOLDOWN_MODELS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
        {
            map.insert(model.to_string(), Instant::now());
        }
    };

    let first_resp_timeout = if think_hard {
        Duration::from_secs(14)
    } else {
        Duration::from_secs(8)
    };
    let mut last_err = String::new();

    for model_id in ordered_candidates.into_iter().take(4) {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model_id}:streamGenerateContent?alt=sse"
        );
        let model_low = model_id.to_ascii_lowercase();
        let skip_thinking_cfg = NO_THINKING_CONFIG
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .ok()
            .is_some_and(|set| set.contains(&model_id));
        let mut use_thinking_cfg =
            !skip_thinking_cfg && !model_low.contains("2.0-") && !model_low.contains("1.5-");

        for inner_try in 0..2u32 {
            if cancel.is_cancelled() {
                return Err("cancelled".into());
            }
            let mut gen_cfg = json!({
                "temperature": 0.1,
                "maxOutputTokens": if think_hard { 2048 } else { 1024 }
            });
            if use_thinking_cfg {
                if model_low.contains("gemini-3") || model_low.contains("gemini-4") {
                    // Gemini 3.x / 4.x uses `thinkingLevel: "MINIMAL"` (~0.94s on 3.1-flash-lite!)
                    // instead of Gemini 2.5's `thinkingBudget: 0` (which caused 10s timeouts!).
                    gen_cfg["thinkingConfig"] = json!({
                        "thinkingLevel": if think_hard { "LOW" } else { "MINIMAL" }
                    });
                } else if model_low.contains("2.5") {
                    gen_cfg["thinkingConfig"] = json!({
                        "thinkingBudget": if think_hard { 1024 } else { 0 }
                    });
                }
            }
            let body = json!({
                "systemInstruction": {
                    "parts": [{ "text": system_prompt }]
                },
                "contents": contents,
                "generationConfig": gen_cfg
            });

            let send_fut = http
                .post(&url)
                .header("x-goog-api-key", api_key)
                .json(&body)
                .send();
            let resp = match tokio::select! {
                _ = cancel.cancelled() => return Err("cancelled".into()),
                res = tokio::time::timeout(first_resp_timeout, send_fut) => res,
            } {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    last_err = format!("gemini ({model_id}) http error: {e}");
                    mark_cooldown(&model_id);
                    break;
                }
                Err(_) => {
                    last_err = format!(
                        "gemini ({model_id}) timed out after {}s (switching to faster model)",
                        first_resp_timeout.as_secs()
                    );
                    mark_cooldown(&model_id);
                    break;
                }
            };

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                let low_text = text.to_ascii_lowercase();
                if status.as_u16() == 400
                    && use_thinking_cfg
                    && inner_try == 0
                    && (low_text.contains("thinking")
                        || low_text.contains("budget")
                        || low_text.contains("level"))
                {
                    use_thinking_cfg = false;
                    if let Ok(mut set) = NO_THINKING_CONFIG
                        .get_or_init(|| Mutex::new(HashSet::new()))
                        .lock()
                    {
                        set.insert(model_id.clone());
                    }
                    continue;
                }
                last_err = format!("gemini ({model_id}) status {status}: {text}");
                if matches!(status.as_u16(), 404 | 429 | 500 | 502 | 503 | 504) {
                    mark_cooldown(&model_id);
                }
                break;
            }

            let mut stream = resp.bytes_stream();
            let mut buf = String::new();
            let mut full = String::new();
            let mut emitted_any = false;
            let mut stream_failed: Option<String> = None;

            loop {
                let next_timeout = if emitted_any {
                    Duration::from_secs(12)
                } else {
                    first_resp_timeout
                };
                tokio::select! {
                    _ = cancel.cancelled() => return Err("cancelled".into()),
                    next_res = tokio::time::timeout(next_timeout, stream.next()) => {
                        let Ok(next) = next_res else {
                            stream_failed = Some(format!("gemini ({model_id}) stream stalled"));
                            break;
                        };
                        let Some(item) = next else { break };
                        let bytes = match item {
                            Ok(b) => b,
                            Err(e) => {
                                stream_failed = Some(format!("gemini ({model_id}) stream error: {e}"));
                                break;
                            }
                        };
                        buf.push_str(&String::from_utf8_lossy(&bytes));
                        while let Some(nl) = buf.find('\n') {
                            let line = buf[..nl].trim().to_string();
                            buf.drain(..=nl);
                            if let Some(payload) = line.strip_prefix("data:") {
                                if let Ok(val) = serde_json::from_str::<Value>(payload.trim()) {
                                    if let Some(parts) = val
                                        .pointer("/candidates/0/content/parts")
                                        .and_then(Value::as_array)
                                    {
                                        for p in parts {
                                            if p.get("thought").and_then(Value::as_bool) == Some(true) {
                                                continue;
                                            }
                                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                                if !t.is_empty() {
                                                    emitted_any = true;
                                                }
                                                full.push_str(t);
                                                let _ = chunk_tx.send(t.to_string());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if let Some(err) = stream_failed {
                if emitted_any {
                    return Err(err);
                }
                last_err = err;
                mark_cooldown(&model_id);
                break;
            }
            if emitted_any || !full.trim().is_empty() {
                return Ok(full);
            }
            last_err = format!("gemini ({model_id}) returned empty output");
            mark_cooldown(&model_id);
            break;
        }
    }
    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_errors_never_trigger_blind_text_fallback() {
        assert!(is_transient_retryable_error("HTTP 503 Service Temporarily Unavailable"));
        assert!(is_transient_retryable_error("HTTP 429 rate limit exceeded"));
        assert!(is_transient_retryable_error("request timed out"));
        assert!(!is_image_unsupported_error("HTTP 503 Service Temporarily Unavailable"));
        assert!(!is_image_unsupported_error("HTTP 429 rate limit exceeded"));
        assert!(is_image_unsupported_error("model does not support image input"));
        assert!(is_image_unsupported_error("unknown variant `image_url`, expected `text`"));
    }

    #[test]
    fn compact_conversation_images_keeps_only_recent_turns_with_pixels() {
        let img = || ImageAttachment::new("image/jpeg", "AAAA");
        let msgs = vec![
            ChatMessage::UserWithImages { content: "turn 1".into(), images: vec![img()] },
            ChatMessage::Assistant { content: "click 10 20".into(), reasoning: None, reasoning_signature: None, tool_calls: vec![] },
            ChatMessage::UserWithImages { content: "turn 2".into(), images: vec![img(), img()] },
            ChatMessage::Assistant { content: "click 30 40".into(), reasoning: None, reasoning_signature: None, tool_calls: vec![] },
            ChatMessage::UserWithImages { content: "turn 3".into(), images: vec![img()] },
        ];
        let out = compact_conversation_images(&msgs, 2);
        assert!(matches!(&out[0], ChatMessage::User { content } if content.contains("omitted")));
        assert!(matches!(&out[2], ChatMessage::UserWithImages { images, .. } if images.len() == 2));
        assert!(matches!(&out[4], ChatMessage::UserWithImages { images, .. } if images.len() == 1));
    }

    #[test]
    fn compact_conversation_images_batched_preserves_prefix_across_epochs() {
        let img = || ImageAttachment::new("image/jpeg", "AAAA");
        let make_turns = |n: usize| -> Vec<ChatMessage> {
            let mut msgs = Vec::new();
            for i in 1..=n {
                msgs.push(ChatMessage::UserWithImages {
                    content: format!("turn {i}"),
                    images: vec![img()],
                });
                if i < n {
                    msgs.push(ChatMessage::Assistant {
                        content: format!("click {i} 10"),
                        reasoning: None,
                        reasoning_signature: None,
                        tool_calls: vec![],
                    });
                }
            }
            msgs
        };

        // Turns 1..=5: ZERO prefix mutation (all 5 image turns kept intact)
        let m5 = make_turns(5);
        let c5 = compact_conversation_images_batched(&m5, 5, 3);
        assert!(c5.iter().filter(|m| matches!(m, ChatMessage::UserWithImages { .. })).count() == 5);

        // Turns 6, 7, 8: all prune the exact same first 3 image turns -> identical prefix!
        let c6 = compact_conversation_images_batched(&make_turns(6), 5, 3);
        let c7 = compact_conversation_images_batched(&make_turns(7), 5, 3);
        let c8 = compact_conversation_images_batched(&make_turns(8), 5, 3);
        for (a, b) in c6.iter().zip(c7.iter()) {
            assert_eq!(format!("{a:?}"), format!("{b:?}"));
        }
        for (a, b) in c7.iter().zip(c8.iter()) {
            assert_eq!(format!("{a:?}"), format!("{b:?}"));
        }
        assert!(matches!(&c6[0], ChatMessage::User { content } if content.contains("omitted")));
        assert!(matches!(&c6[6], ChatMessage::UserWithImages { .. }));
    }

    #[tokio::test]
    #[ignore = "requires live Gemini API key in local voice-secrets.json"]
    async fn live_gemini_auto_and_38_failover_smoke() {
        use base64::Engine as _;
        let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap();
        let sec_path = std::path::PathBuf::from(home)
            .join(".wuming-rust")
            .join("pi-dive")
            .join("voice-secrets.json");
        let raw = std::fs::read_to_string(&sec_path).expect("voice-secrets.json");
        let val: Value = serde_json::from_str(&raw).unwrap();
        let key = val["liveApiKey"].as_str().unwrap().trim().to_string();

        // Build a synthetic 1088x680 screenshot with a red close X button in the top-right corner
        let mut rgb = image::RgbImage::from_pixel(1088, 680, image::Rgb([245, 245, 245]));
        for y in 8..38 {
            for x in 1020..1076 {
                rgb.put_pixel(x, y, image::Rgb([220, 30, 30]));
            }
        }
        let mut jpg = Vec::new();
        image::DynamicImage::ImageRgb8(rgb)
            .write_to(&mut std::io::Cursor::new(&mut jpg), image::ImageFormat::Jpeg)
            .unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpg);

        let sys = "Output ONLY one command line: `click X Y` on 0-1000 grid (0 0 top-left, 1000 1000 bottom-right).";
        let msgs = vec![ChatMessage::UserWithImages {
            content: "Close the window by clicking the red X button in the top-right corner.".into(),
            images: vec![ImageAttachment::with_caption_and_detail(
                "image/jpeg",
                b64,
                "Current screen (1088x680, 0-1000 grid):",
                "high",
            )],
        }];

        // 1. Test `gemini:gemini-3.8-flash` -> must NOT hang 75s, must fail over cleanly to working fast model!
        let p38 = ResolvedProvider::from_spec_with_gemini_key("gemini:gemini-3.8-flash", Some(key.clone())).unwrap();
        let (tx1, _rx1) = mpsc::unbounded_channel();
        let t0 = Instant::now();
        let res1 = stream_planner_conversation(
            &AiClient::new(),
            &p38,
            sys,
            &msgs,
            1088,
            680,
            false,
            false,
            None,
            tx1,
            CancellationToken::new(),
        )
        .await
        .expect("gemini-3.8-flash failover should succeed");
        let ms1 = t0.elapsed().as_millis();
        println!("FAILOVER_38 ms={ms1} out={}", res1.trim());
        assert!(res1.to_ascii_lowercase().contains("click"), "expected click command, got: {res1}");

        // 2. Test `gemini:auto` -> must hit fast verified model directly in ~1s!
        let pauto = ResolvedProvider::from_spec_with_gemini_key("gemini:auto", Some(key)).unwrap();
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let t1 = Instant::now();
        let res2 = stream_planner_conversation(
            &AiClient::new(),
            &pauto,
            sys,
            &msgs,
            1088,
            680,
            false,
            false,
            None,
            tx2,
            CancellationToken::new(),
        )
        .await
        .expect("gemini:auto should succeed");
        let ms2 = t1.elapsed().as_millis();
        println!("GEMINI_AUTO ms={ms2} out={}", res2.trim());
        assert!(res2.to_ascii_lowercase().contains("click"), "expected click command, got: {res2}");
        assert!(ms2 < 5000, "expected fast <5s response, got {ms2}ms");
    }
}
