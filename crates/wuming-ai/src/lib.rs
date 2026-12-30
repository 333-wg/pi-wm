mod anthropic;
mod demo;
pub mod media;
pub mod official;
mod openai;
mod openai_responses;

pub use official::OfficialAuth;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wuming_protocol::{
    CacheUsageEvidence, ModelProfile, ProviderKind, ThinkingLevel, TokenUsage, ToolCallSpec,
};

pub(crate) fn clamp_prompt_cache_key(session_id: &str) -> String {
    session_id.chars().take(64).collect()
}

/// Prompt cache retention preference resolved from environment variables.
/// - `Short` (default): 5-minute ephemeral cache / standard prompt_cache_key.
/// - `Long`: 1h Anthropic ephemeral TTL / 24h OpenAI prompt_cache_retention when supported.
/// - `None`: disable explicit cache markers and session cache keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheRetention {
    None,
    Short,
    Long,
}

pub fn resolve_cache_retention_from_env() -> CacheRetention {
    for key in [
        "WUMING_CACHE_RETENTION",
        "WUMING_PI_CACHE_RETENTION",
        "PI_CACHE_RETENTION",
    ] {
        if let Ok(raw) = std::env::var(key) {
            match raw.trim().to_ascii_lowercase().as_str() {
                "none" | "off" | "0" | "false" => return CacheRetention::None,
                "long" | "1h" | "24h" => return CacheRetention::Long,
                "short" | "5m" => return CacheRetention::Short,
                _ => {}
            }
        }
    }
    CacheRetention::Short
}

/// Normalize JSON Schema `required` field arrays recursively without reordering literal arrays
/// (`enum`, `const`, `default`, `examples`, tuples). Object keys are already deterministically
/// ordered by `serde_json::Map` (`BTreeMap`).
pub fn canonicalize_tool_schema(value: &Value) -> Value {
    canonicalize_schema_node(value, SchemaPos::Schema)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SchemaPos {
    Schema,
    Map,
    Data,
}

fn canonicalize_schema_node(value: &Value, pos: SchemaPos) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|child| canonicalize_schema_node(child, pos))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if pos == SchemaPos::Schema && k == "required" {
                    if let Some(arr) = v.as_array() {
                        if arr.iter().all(|x| x.is_string()) {
                            let mut reqs: Vec<String> = arr
                                .iter()
                                .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                                .collect();
                            reqs.sort();
                            reqs.dedup();
                            out.insert(
                                k.clone(),
                                Value::Array(reqs.into_iter().map(Value::String).collect()),
                            );
                            continue;
                        }
                    }
                }
                let next_pos = match pos {
                    SchemaPos::Map => SchemaPos::Schema,
                    SchemaPos::Schema
                        if matches!(
                            k.as_str(),
                            "properties"
                                | "patternProperties"
                                | "$defs"
                                | "definitions"
                                | "dependentSchemas"
                                | "dependencies"
                        ) =>
                    {
                        SchemaPos::Map
                    }
                    SchemaPos::Schema
                        if matches!(
                            k.as_str(),
                            "items"
                                | "prefixItems"
                                | "additionalItems"
                                | "contains"
                                | "unevaluatedItems"
                                | "additionalProperties"
                                | "unevaluatedProperties"
                                | "propertyNames"
                                | "allOf"
                                | "anyOf"
                                | "oneOf"
                                | "not"
                                | "if"
                                | "then"
                                | "else"
                                | "contentSchema"
                        ) =>
                    {
                        SchemaPos::Schema
                    }
                    _ => SchemaPos::Data,
                };
                out.insert(k.clone(), canonicalize_schema_node(v, next_pos));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Sort tool definitions by name and canonicalize each schema so the serialized `tools` prefix
/// stays byte-identical across turns and restarts.
pub fn stabilize_tool_definitions(tools: Vec<AiToolDefinition>) -> Vec<AiToolDefinition> {
    let mut seen = HashSet::with_capacity(tools.len());
    let mut out: Vec<AiToolDefinition> = tools
        .into_iter()
        .filter(|t| seen.insert(t.name.clone()))
        .map(|mut t| {
            t.parameters = canonicalize_tool_schema(&t.parameters);
            t
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub(crate) fn is_loopback_base_url(base_url: &str) -> bool {
    let lower = base_url.trim().to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("http://[::1]")
        || lower.starts_with("http://0.0.0.0")
}

pub fn format_reqwest_error(err: &reqwest::Error) -> String {
    use std::error::Error as StdError;
    let base = err.without_url_summary();
    let mut causes: Vec<String> = Vec::new();
    let mut cur = err.source();
    while let Some(src) = cur {
        let msg = src.to_string();
        let trimmed = msg.trim();
        if !trimmed.is_empty() && trimmed != base && !causes.iter().any(|c| c == trimmed) {
            causes.push(trimmed.to_string());
        }
        cur = src.source();
        if causes.len() >= 3 {
            break;
        }
    }
    if causes.is_empty() {
        base
    } else {
        format!("{base} ({})", causes.join(": "))
    }
}

trait ReqwestSummaryExt {
    fn without_url_summary(&self) -> String;
}

impl ReqwestSummaryExt for reqwest::Error {
    fn without_url_summary(&self) -> String {
        let raw = self.to_string();
        if let Some(idx) = raw.find(" for url (") {
            raw[..idx].to_string()
        } else {
            raw
        }
    }
}

#[derive(Debug, Error)]
pub enum AiError {
    #[error("模型 '{0}' 尚未保存 API Key，请在「设置 -> 自定义模型」中删除旧条目并重新填入 API Key 后获取添加")]
    MissingApiKey(String),
    #[error("http error: {}", format_reqwest_error(.0))]
    Http(#[from] reqwest::Error),
    #[error("provider returned status {status}: {body}")]
    ProviderStatus { status: u16, body: String },
    #[error("invalid provider response: {0}")]
    InvalidResponse(String),
    #[error("request cancelled")]
    Cancelled,
}

impl AiError {
    /// Returns true when the failure came from network/stream transport instability rather than
    /// invalid credentials, URL, or protocol settings.
    pub fn is_transient_transport_error(&self) -> bool {
        match self {
            AiError::Http(e) => {
                e.is_timeout() || e.is_connect() || e.is_request() || e.is_body() || e.is_decode()
            }
            AiError::InvalidResponse(msg) => is_retryable_invalid_response(msg),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone)]
pub struct ImageAttachment {
    pub mime_type: String,
    pub base64_data: String,
    /// Optional caption injected immediately before this image so vision models can distinguish
    /// multiple images (e.g. red-ring click crop, zoomed inspect crop, earlier screen, full screen).
    pub caption: Option<String>,
    /// Optional vision detail hint (e.g. "high" / "original" / "low").
    pub detail: Option<String>,
}

impl ImageAttachment {
    pub fn new(mime_type: impl Into<String>, base64_data: impl Into<String>) -> Self {
        Self {
            mime_type: mime_type.into(),
            base64_data: base64_data.into(),
            caption: None,
            detail: None,
        }
    }

    pub fn with_caption_and_detail(
        mime_type: impl Into<String>,
        base64_data: impl Into<String>,
        caption: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            mime_type: mime_type.into(),
            base64_data: base64_data.into(),
            caption: Some(caption.into()),
            detail: Some(detail.into()),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ChatMessage {
    User {
        content: String,
    },
    UserWithImages {
        content: String,
        images: Vec<ImageAttachment>,
    },
    Assistant {
        content: String,
        reasoning: Option<String>,
        reasoning_signature: Option<String>,
        tool_calls: Vec<ToolCallSpec>,
    },
    ToolResult {
        tool_call_id: String,
        tool_name: String,
        content: String,
        is_error: bool,
    },
}

/// Enforce strict tool_call <-> tool_result pairing and ordering across a chat history
/// so every provider (OpenAI Chat Completions, OpenAI Responses, Codex, Anthropic) receives
/// a structurally valid sequence even if a prior turn crashed, hit max rounds, or was cancelled.
///
/// Valid histories are returned unchanged so prompt-cache prefixes remain intact.
pub fn sanitize_chat_messages(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    let mut pending_calls: Vec<(String, String)> = Vec::new();
    let mut pending_ids: HashSet<String> = HashSet::new();
    let mut seen_results: HashSet<String> = HashSet::new();

    let flush_pending = |out: &mut Vec<ChatMessage>,
                         pending_calls: &mut Vec<(String, String)>,
                         pending_ids: &mut HashSet<String>,
                         seen_results: &mut HashSet<String>| {
        for (id, name) in pending_calls.drain(..) {
            if !seen_results.contains(&id) {
                out.push(ChatMessage::ToolResult {
                    tool_call_id: id,
                    tool_name: name,
                    content: "(tool execution interrupted)".to_string(),
                    is_error: true,
                });
            }
        }
        pending_ids.clear();
        seen_results.clear();
    };

    for msg in messages {
        match msg {
            ChatMessage::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
            } => {
                let tid = tool_call_id.trim();
                if !tid.is_empty()
                    && pending_ids.contains(tid)
                    && seen_results.insert(tid.to_string())
                {
                    out.push(ChatMessage::ToolResult {
                        tool_call_id: tid.to_string(),
                        tool_name: tool_name.clone(),
                        content: content.clone(),
                        is_error: *is_error,
                    });
                } else if (tid.starts_with("subagent:") || tid.starts_with("team-launch:"))
                    && !content.trim().is_empty()
                {
                    flush_pending(
                        &mut out,
                        &mut pending_calls,
                        &mut pending_ids,
                        &mut seen_results,
                    );
                    out.push(ChatMessage::User {
                        content: content.clone(),
                    });
                }
            }
            ChatMessage::Assistant {
                content,
                reasoning,
                reasoning_signature,
                tool_calls,
            } => {
                flush_pending(
                    &mut out,
                    &mut pending_calls,
                    &mut pending_ids,
                    &mut seen_results,
                );
                let mut dedup_calls = Vec::with_capacity(tool_calls.len());
                let mut call_ids_seen = HashSet::with_capacity(tool_calls.len());
                for tc in tool_calls {
                    let tid = tc.id.trim();
                    if tid.is_empty() || !call_ids_seen.insert(tid.to_string()) {
                        continue;
                    }
                    let mut clean_tc = tc.clone();
                    clean_tc.id = tid.to_string();
                    pending_calls.push((clean_tc.id.clone(), clean_tc.name.clone()));
                    pending_ids.insert(clean_tc.id.clone());
                    dedup_calls.push(clean_tc);
                }
                if content.is_empty()
                    && reasoning.as_deref().map(str::is_empty).unwrap_or(true)
                    && dedup_calls.is_empty()
                {
                    continue;
                }
                out.push(ChatMessage::Assistant {
                    content: content.clone(),
                    reasoning: reasoning.clone(),
                    reasoning_signature: reasoning_signature.clone(),
                    tool_calls: dedup_calls,
                });
            }
            ChatMessage::User { .. } | ChatMessage::UserWithImages { .. } => {
                flush_pending(
                    &mut out,
                    &mut pending_calls,
                    &mut pending_ids,
                    &mut seen_results,
                );
                out.push(msg.clone());
            }
        }
    }

    flush_pending(
        &mut out,
        &mut pending_calls,
        &mut pending_ids,
        &mut seen_results,
    );
    out
}

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub model: ModelProfile,
    pub api_key: Option<String>,
    pub official_auth: Option<OfficialAuth>,
    pub system_prompt: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<AiToolDefinition>,
    pub thinking_level: ThinkingLevel,
    pub temperature: Option<f32>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum StreamDelta {
    Text(String),
    Reasoning(String),
    Retrying {
        attempt: usize,
        next_attempt: usize,
        max_attempts: usize,
        delay_ms: u64,
        failure_kind: String,
        error: String,
    },
}

#[derive(Debug, Clone)]
pub struct CompletionResponse {
    pub text: String,
    pub reasoning: Option<String>,
    pub reasoning_signature: Option<String>,
    pub tool_calls: Vec<ToolCallSpec>,
    pub usage: TokenUsage,
    pub finish_reason: String,
    pub cache_usage_evidence: CacheUsageEvidence,
    pub serialized_payload: Option<Value>,
    pub first_content_at: Option<i64>,
}

#[derive(Clone, Default)]
pub(crate) struct EndpointFieldCache {
    rejected: Arc<Mutex<HashMap<String, HashSet<&'static str>>>>,
}

impl EndpointFieldCache {
    fn key(model: &ModelProfile) -> String {
        format!(
            "{}::{}",
            model.base_url.trim().trim_end_matches('/').to_ascii_lowercase(),
            model.model_id.trim()
        )
    }

    pub fn is_rejected(&self, model: &ModelProfile, field: &str) -> bool {
        let k = Self::key(model);
        self.rejected
            .lock()
            .ok()
            .and_then(|map| map.get(&k).map(|set| set.contains(field)))
            .unwrap_or(false)
    }

    pub fn mark_rejected(&self, model: &ModelProfile, field: &'static str) {
        let k = Self::key(model);
        if let Ok(mut map) = self.rejected.lock() {
            map.entry(k).or_default().insert(field);
        }
    }
}

/// Wraps an unbounded stream-delta sender and records whether any chunk has been emitted,
/// preventing transient retries from duplicating already-streamed partial text.
pub(crate) struct DeltaSink<'a> {
    tx: &'a mpsc::UnboundedSender<StreamDelta>,
    emitted: AtomicBool,
}

impl<'a> DeltaSink<'a> {
    pub fn new(tx: &'a mpsc::UnboundedSender<StreamDelta>) -> Self {
        Self {
            tx,
            emitted: AtomicBool::new(false),
        }
    }

    pub fn send(&self, delta: StreamDelta) -> Result<(), mpsc::error::SendError<StreamDelta>> {
        self.emitted.store(true, Ordering::Relaxed);
        self.tx.send(delta)
    }

    pub fn has_emitted(&self) -> bool {
        self.emitted.load(Ordering::Relaxed)
    }
}

/// Buffers raw HTTP stream bytes and yields complete lines split on `b'\n'`.
/// Because `0x0A` never appears inside multi-byte UTF-8 sequences, splitting on raw bytes
/// guarantees Chinese and other multi-byte characters are never corrupted across TCP chunks.
pub(crate) struct SseLineBuffer {
    bytes: Vec<u8>,
}

impl SseLineBuffer {
    pub fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    pub fn push_and_drain(&mut self, chunk: &[u8]) -> Vec<String> {
        self.bytes.extend_from_slice(chunk);
        let mut lines = Vec::new();
        let mut start = 0usize;
        while let Some(rel) = self.bytes[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel;
            let mut line_slice = &self.bytes[start..end];
            if line_slice.ends_with(b"\r") {
                line_slice = &line_slice[..line_slice.len() - 1];
            }
            lines.push(String::from_utf8_lossy(line_slice).into_owned());
            start = end + 1;
        }
        if start > 0 {
            self.bytes.drain(..start);
        }
        lines
    }

    pub fn flush_remaining(&mut self) -> Option<String> {
        if self.bytes.is_empty() {
            return None;
        }
        let mut line_slice = self.bytes.as_slice();
        if line_slice.ends_with(b"\r") {
            line_slice = &line_slice[..line_slice.len() - 1];
        }
        let s = String::from_utf8_lossy(line_slice).into_owned();
        self.bytes.clear();
        Some(s)
    }
}

#[derive(Clone)]
pub struct AiClient {
    http: Client,
    http_no_redirect: Client,
    field_cache: EndpointFieldCache,
}

impl Default for AiClient {
    fn default() -> Self {
        Self::new()
    }
}

impl AiClient {
    pub fn new() -> Self {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(180))
            .pool_idle_timeout(Duration::from_secs(45))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .expect("failed to build reqwest client");
        let http_no_redirect = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(180))
            .pool_idle_timeout(Duration::from_secs(45))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .expect("failed to build no-redirect reqwest client");
        Self {
            http,
            http_no_redirect,
            field_cache: EndpointFieldCache::default(),
        }
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    /// Ping a configured model profile with a minimal request to verify credentials and latency.
    pub async fn test_connection(
        &self,
        model: &ModelProfile,
        api_key: Option<String>,
    ) -> Result<(u128, String), AiError> {
        let started = std::time::Instant::now();
        let mut ping_model = model.clone();
        ping_model.max_output_tokens = ping_model.max_output_tokens.min(64).max(16);
        let req = CompletionRequest {
            model: ping_model,
            api_key,
            official_auth: None,
            system_prompt: "Reply briefly with OK.".into(),
            messages: vec![ChatMessage::User {
                content: "Ping: reply OK".into(),
            }],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            temperature: Some(0.0),
            session_id: None,
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        let resp = self
            .complete_stream(&req, tx, CancellationToken::new())
            .await?;
        let latency_ms = started.elapsed().as_millis();
        let preview: String = resp.text.trim().chars().take(120).collect();
        Ok((latency_ms, preview))
    }

    pub async fn complete_stream(
        &self,
        req: &CompletionRequest,
        delta_tx: mpsc::UnboundedSender<StreamDelta>,
        cancel: CancellationToken,
    ) -> Result<CompletionResponse, AiError> {
        const MAX_ATTEMPTS: usize = 3;
        let mut last_err = None;

        for attempt in 0..MAX_ATTEMPTS {
            if cancel.is_cancelled() {
                return Err(AiError::Cancelled);
            }
            let client = if req.official_auth.is_some() {
                &self.http_no_redirect
            } else {
                &self.http
            };
            let sink = DeltaSink::new(&delta_tx);
            let result = match req.model.provider {
                ProviderKind::OpenAiCompatible => {
                    openai::complete_stream(
                        client,
                        req,
                        &sink,
                        cancel.clone(),
                        &self.field_cache,
                    )
                    .await
                }
                ProviderKind::OpenAiResponses => {
                    openai_responses::complete_stream(
                        client,
                        req,
                        &sink,
                        cancel.clone(),
                        &self.field_cache,
                    )
                    .await
                }
                ProviderKind::Anthropic => {
                    anthropic::complete_stream(
                        client,
                        req,
                        &sink,
                        cancel.clone(),
                        &self.field_cache,
                    )
                    .await
                }
                ProviderKind::Demo => demo::complete_stream(req, &sink, cancel.clone()).await,
            };

            match result {
                Ok(resp) => return Ok(resp),
                Err(err) if is_retryable(&err) && attempt + 1 < MAX_ATTEMPTS => {
                    let backoff_ms = 600u64 * (1u64 << attempt);
                    let err_msg = err.to_string();
                    let failure_kind = retry_failure_kind(&err).to_string();
                    let had_emitted = sink.has_emitted();
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts = MAX_ATTEMPTS,
                        backoff_ms,
                        had_emitted,
                        error = %err_msg,
                        "transient provider/stream error, retrying"
                    );
                    let _ = delta_tx.send(StreamDelta::Retrying {
                        attempt: attempt + 1,
                        next_attempt: attempt + 2,
                        max_attempts: MAX_ATTEMPTS,
                        delay_ms: backoff_ms,
                        failure_kind,
                        error: err_msg,
                    });
                    last_err = Some(err);
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(AiError::Cancelled),
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    }
                }
                Err(err) => return Err(err),
            }
        }

        Err(last_err.unwrap_or_else(|| AiError::InvalidResponse("exhausted retries".into())))
    }
}

pub(crate) enum ResponsePayload {
    Json(Value),
    Sse(SseChunkStream),
}

pub(crate) enum SseChunkStream {
    Buffered(Option<Vec<u8>>),
    Live(std::pin::Pin<Box<dyn futures::Stream<Item = Result<Vec<u8>, reqwest::Error>> + Send>>),
}

impl SseChunkStream {
    pub async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, reqwest::Error>> {
        match self {
            Self::Buffered(slot) => slot.take().map(Ok),
            Self::Live(stream) => {
                use futures::StreamExt;
                stream.next().await
            }
        }
    }
}

pub(crate) async fn classify_success_response(
    response: reqwest::Response,
) -> Result<ResponsePayload, AiError> {
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if content_type.contains("application/json") && !content_type.contains("text/event-stream") {
        let raw_bytes = response.bytes().await?;
        if raw_bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Err(AiError::InvalidResponse(
                "provider returned empty response body".into(),
            ));
        }
        match serde_json::from_slice::<Value>(&raw_bytes) {
            Ok(json_body) => return Ok(ResponsePayload::Json(json_body)),
            Err(json_err) => {
                if looks_like_sse_payload(&raw_bytes) {
                    return Ok(ResponsePayload::Sse(SseChunkStream::Buffered(Some(
                        raw_bytes.to_vec(),
                    ))));
                }
                let snippet = preview_body_snippet(&raw_bytes, 200);
                return Err(AiError::InvalidResponse(format!(
                    "failed to parse JSON response ({json_err}): {snippet}"
                )));
            }
        }
    }

    use futures::StreamExt;
    let stream = response
        .bytes_stream()
        .map(|item| item.map(|bytes| bytes.to_vec()));
    Ok(ResponsePayload::Sse(SseChunkStream::Live(Box::pin(stream))))
}

pub(crate) fn preview_body_snippet(bytes: &[u8], max_chars: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = compact.chars().take(max_chars).collect();
    if compact.chars().count() > max_chars {
        out.push('…');
    }
    out
}

pub(crate) fn looks_like_sse_payload(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    text.lines().any(|line| {
        let t = line.trim_start();
        t.starts_with("data:") || t.starts_with("event:")
    })
}

fn is_retryable_invalid_response(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("empty response body")
        || lower.contains("unexpected eof")
        || lower.contains("incomplete")
        || lower.contains("stream truncated")
}

fn retry_failure_kind(err: &AiError) -> &'static str {
    match err {
        AiError::Http(e) if e.is_timeout() => "timeout",
        AiError::Http(_) => "network",
        AiError::ProviderStatus { status: 429, .. } => "rate_limit",
        AiError::ProviderStatus { status: 408 | 524, .. } => "timeout",
        AiError::ProviderStatus { .. } => "server",
        AiError::InvalidResponse(_) => "network",
        _ => "unknown",
    }
}

fn is_retryable(err: &AiError) -> bool {
    match err {
        AiError::Http(e) => {
            e.is_timeout() || e.is_connect() || e.is_request() || e.is_body() || e.is_decode()
        }
        AiError::ProviderStatus { status, .. } => {
            matches!(*status, 408 | 429 | 500 | 502 | 503 | 504 | 520 | 522 | 524 | 529)
        }
        AiError::InvalidResponse(msg) => is_retryable_invalid_response(msg),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_line_buffer_preserves_multibyte_chinese_across_byte_splits() {
        let payload = "data: {\"delta\":\"你好，世界！测试中文流式输出🚀\"}\r\ndata: [DONE]";
        let bytes = payload.as_bytes();
        // Feed 1 byte at a time so EVERY multi-byte UTF-8 sequence is split across chunks.
        let mut buf = SseLineBuffer::new();
        let mut lines = Vec::new();
        for b in bytes {
            lines.extend(buf.push_and_drain(&[*b]));
        }
        if let Some(tail) = buf.flush_remaining() {
            lines.push(tail);
        }
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "data: {\"delta\":\"你好，世界！测试中文流式输出🚀\"}");
        assert!(!lines[0].contains('\u{FFFD}'));
        assert_eq!(lines[1], "data: [DONE]");
    }

    #[test]
    fn stabilize_tool_definitions_sorts_tools_and_required_without_reordering_enums() {
        let tools = vec![
            AiToolDefinition {
                name: "zeta".into(),
                description: "z".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "enum": ["z", "a", "m"] },
                        "required": { "type": "array", "default": ["b", "a"] }
                    },
                    "required": ["zeta_field", "alpha_field"]
                }),
            },
            AiToolDefinition {
                name: "alpha".into(),
                description: "a".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "required": ["y", "x"]
                }),
            },
        ];
        let stable = stabilize_tool_definitions(tools);
        assert_eq!(stable[0].name, "alpha");
        assert_eq!(stable[1].name, "zeta");
        assert_eq!(stable[0].parameters["required"], serde_json::json!(["x", "y"]));
        assert_eq!(
            stable[1].parameters["required"],
            serde_json::json!(["alpha_field", "zeta_field"])
        );
        // Enum and literal default arrays must preserve original order
        assert_eq!(
            stable[1].parameters["properties"]["mode"]["enum"],
            serde_json::json!(["z", "a", "m"])
        );
        assert_eq!(
            stable[1].parameters["properties"]["required"]["default"],
            serde_json::json!(["b", "a"])
        );
    }

    #[test]
    fn transient_provider_statuses_including_anthropic_overloaded_529_are_retryable() {
        for status in [408, 429, 500, 502, 503, 504, 520, 522, 524, 529] {
            let err = AiError::ProviderStatus {
                status,
                body: "temporary".into(),
            };
            assert!(is_retryable(&err), "status {status} should be retryable");
        }
        for status in [400, 401, 403, 404, 413, 422] {
            let err = AiError::ProviderStatus {
                status,
                body: "client error".into(),
            };
            assert!(!is_retryable(&err), "status {status} should not be retryable");
        }
    }

    #[test]
    fn sanitize_chat_messages_preserves_subagent_report_after_answered_tool_calls() {
        let msgs = vec![
            ChatMessage::User {
                content: "主任务".into(),
            },
            ChatMessage::Assistant {
                content: String::new(),
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![ToolCallSpec {
                    id: "call_read_1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "a.txt"}),
                }],
            },
            ChatMessage::ToolResult {
                tool_call_id: "call_read_1".into(),
                tool_name: "read_file".into(),
                content: "file content".into(),
                is_error: false,
            },
            ChatMessage::ToolResult {
                tool_call_id: "subagent:report:ses_child:1".into(),
                tool_name: "subagent_report".into(),
                content: "[后台子助手完成] 排查完成".into(),
                is_error: false,
            },
        ];
        let sanitized = sanitize_chat_messages(&msgs);
        assert_eq!(sanitized.len(), 4);
        assert!(matches!(
            &sanitized[3],
            ChatMessage::User { content } if content.contains("排查完成")
        ));
    }
}
