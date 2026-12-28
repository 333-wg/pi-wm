use chrono::Utc;
use futures::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wuming_protocol::{CacheUsageEvidence, TokenUsage, ToolCallSpec};

use crate::{
    clamp_prompt_cache_key, resolve_cache_retention_from_env, AiError, CacheRetention, ChatMessage,
    CompletionRequest, CompletionResponse, DeltaSink, EndpointFieldCache, SseLineBuffer,
    StreamDelta,
};

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments_raw: String,
}

pub async fn complete_stream(
    http: &Client,
    req: &CompletionRequest,
    delta_tx: &DeltaSink<'_>,
    cancel: CancellationToken,
    field_cache: &EndpointFieldCache,
) -> Result<CompletionResponse, AiError> {
    let api_key = req
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if api_key.is_none() && !crate::is_loopback_base_url(&req.model.base_url) {
        return Err(AiError::MissingApiKey(req.model.name.clone()));
    }

    let endpoint = format!(
        "{}/chat/completions",
        req.model.base_url.trim_end_matches('/')
    );

    let mut messages = Vec::new();
    if !req.system_prompt.trim().is_empty() {
        messages.push(json!({
            "role": "system",
            "content": req.system_prompt,
        }));
    }

    let base_lower = req.model.base_url.to_ascii_lowercase();
    let model_lower = req.model.model_id.to_ascii_lowercase();
    let leaf_lower = model_lower.rsplit('/').next().unwrap_or(&model_lower);
    let is_zhipu_glm = base_lower.contains("bigmodel.cn")
        || base_lower.contains("z.ai")
        || leaf_lower.starts_with("glm-4.5")
        || leaf_lower.starts_with("glm-4.6")
        || leaf_lower.starts_with("glm-4.7")
        || leaf_lower.starts_with("glm-5");

    let sanitized_messages = crate::sanitize_chat_messages(&req.messages);
    // Zhipu GLM with `clear_thinking: false` requires preserving historical `reasoning_content`
    // across turns to keep its KV-cache prefix intact. For DeepSeek and other reasoning models
    // that discard prior-turn reasoning server-side, only replay inside the active tool loop.
    let preserve_cross_turn_reasoning =
        is_zhipu_glm && !field_cache.is_rejected(&req.model, "clear_thinking");
    let last_user_idx = sanitized_messages
        .iter()
        .rposition(|m| matches!(m, ChatMessage::User { .. } | ChatMessage::UserWithImages { .. }));

    for (msg_idx, msg) in sanitized_messages.iter().enumerate() {
        match msg {
            ChatMessage::User { content } => {
                messages.push(json!({
                    "role": "user",
                    "content": content,
                }));
            }
            ChatMessage::UserWithImages { content, images } => {
                let mut parts = Vec::new();
                if !content.is_empty() {
                    parts.push(json!({ "type": "text", "text": content }));
                }
                for img in images {
                    if let Some(cap) = img.caption.as_deref().filter(|s| !s.trim().is_empty()) {
                        parts.push(json!({ "type": "text", "text": cap }));
                    }
                    let mut url_obj = serde_json::Map::new();
                    url_obj.insert(
                        "url".into(),
                        json!(format!("data:{};base64,{}", img.mime_type, img.base64_data)),
                    );
                    if let Some(det) = img.detail.as_deref().filter(|s| !s.trim().is_empty()) {
                        url_obj.insert("detail".into(), json!(det));
                    }
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": Value::Object(url_obj),
                    }));
                }
                messages.push(json!({
                    "role": "user",
                    "content": parts,
                }));
            }
            ChatMessage::Assistant {
                content,
                reasoning,
                tool_calls,
                ..
            } => {
                let mut obj = serde_json::Map::new();
                obj.insert("role".into(), json!("assistant"));
                if !content.is_empty() || tool_calls.is_empty() {
                    obj.insert("content".into(), json!(content));
                } else {
                    obj.insert("content".into(), Value::Null);
                }
                let in_active_turn =
                    preserve_cross_turn_reasoning || last_user_idx.map(|u| msg_idx > u).unwrap_or(true);
                if in_active_turn {
                    if let Some(rc) = reasoning.as_deref().filter(|s| !s.is_empty()) {
                        if !field_cache.is_rejected(&req.model, "reasoning_content") {
                            obj.insert("reasoning_content".into(), json!(rc));
                        }
                    }
                }
                if !tool_calls.is_empty() {
                    let mapped: Vec<Value> = tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".into()),
                                }
                            })
                        })
                        .collect();
                    obj.insert("tool_calls".into(), Value::Array(mapped));
                }
                messages.push(Value::Object(obj));
            }
            ChatMessage::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": content,
                }));
            }
        }
    }

    let use_max_completion_tokens = field_cache.is_rejected(&req.model, "max_tokens")
        || (base_lower.contains("api.openai.com")
            && (leaf_lower.starts_with("o1")
                || leaf_lower.starts_with("o3")
                || leaf_lower.starts_with("o4")
                || leaf_lower.starts_with("gpt-5")));

    let mut body = json!({
        "model": req.model.model_id,
        "messages": messages,
        "stream": true,
    });
    if use_max_completion_tokens {
        body["max_completion_tokens"] = json!(req.model.max_output_tokens);
    } else {
        body["max_tokens"] = json!(req.model.max_output_tokens);
    }
    if !field_cache.is_rejected(&req.model, "stream_options") {
        body["stream_options"] = json!({ "include_usage": true });
    }

    if let Some(temp) = req.temperature {
        if !field_cache.is_rejected(&req.model, "temperature") {
            body["temperature"] = json!(temp);
        }
    }
    apply_openai_compat_thinking(&mut body, req, field_cache);
    let retention = resolve_cache_retention_from_env();
    let is_openrouter = base_lower.contains("openrouter.ai");
    let is_dashscope = base_lower.contains("dashscope") || base_lower.contains("maas.aliyuncs.com");
    let is_openai_official = base_lower.contains("api.openai.com");
    let is_xai = base_lower.contains("api.x.ai");
    let skip_prompt_cache_key_host = base_lower.contains("deepseek.com")
        || base_lower.contains("dashscope")
        || base_lower.contains("aliyuncs.com")
        || base_lower.contains("bigmodel.cn")
        || base_lower.contains("z.ai")
        || base_lower.contains("volces.com")
        || base_lower.contains("bytepluses.com")
        || base_lower.contains("moonshot.")
        || base_lower.contains("minimax")
        || is_xai;
    let clamped_session_id = if retention != CacheRetention::None {
        req.session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(clamp_prompt_cache_key)
    } else {
        None
    };
    if let Some(ref sid) = clamped_session_id {
        if !skip_prompt_cache_key_host
            && !field_cache.is_rejected(&req.model, "prompt_cache_key")
        {
            body["prompt_cache_key"] = json!(sid);
        }
    }
    if retention == CacheRetention::Long
        && !skip_prompt_cache_key_host
        && !is_openrouter
        && !field_cache.is_rejected(&req.model, "prompt_cache_retention")
    {
        body["prompt_cache_retention"] = json!("24h");
    }

    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }

    // Explicit ephemeral `cache_control` breakpoints for endpoints that support Anthropic-style
    // prompt caching over OpenAI Chat Completions:
    // - OpenRouter proxying Claude (tools + system + 2 rolling message breakpoints, optional 1h TTL)
    // - OpenRouter proxying Gemini / Qwen (system + 2 rolling message breakpoints)
    // - Alibaba Cloud DashScope Qwen (system + 2 rolling message breakpoints)
    let is_openrouter_claude =
        is_openrouter && (model_lower.contains("claude") || model_lower.starts_with("anthropic/"));
    let is_openrouter_explicit_other = is_openrouter
        && (model_lower.contains("gemini")
            || model_lower.starts_with("google/")
            || model_lower.contains("qwen"));
    let is_dashscope_qwen = is_dashscope && (leaf_lower.starts_with("qwen") || leaf_lower.starts_with("qwq"));
    if retention != CacheRetention::None
        && (is_openrouter_claude || is_openrouter_explicit_other || is_dashscope_qwen)
        && !field_cache.is_rejected(&req.model, "cache_control")
    {
        let use_ttl = is_openrouter_claude
            && retention == CacheRetention::Long
            && !field_cache.is_rejected(&req.model, "cache_control_ttl");
        let marker = if use_ttl {
            json!({ "type": "ephemeral", "ttl": "1h" })
        } else {
            json!({ "type": "ephemeral" })
        };
        apply_openai_explicit_cache_control(&mut body, &marker, is_openrouter_claude);
    }

    let build_req = |payload: &Value| {
        let mut builder = http
            .post(&endpoint)
            .header("content-type", "application/json")
            .json(payload);
        if let Some(key) = api_key {
            builder = builder.bearer_auth(key);
        }
        if let Some(ref sid) = clamped_session_id {
            if is_openrouter {
                builder = builder.header("x-session-id", sid.as_str());
            } else if is_openai_official {
                builder = builder
                    .header("session_id", sid.as_str())
                    .header("x-client-request-id", sid.as_str());
            } else if is_xai {
                builder = builder.header("x-grok-conv-id", sid.as_str());
            }
        }
        builder
    };

    let mut response = tokio::select! {
        _ = cancel.cancelled() => return Err(AiError::Cancelled),
        res = build_req(&body).send() => res?,
    };

    // Some third-party OpenAI-compatible gateways & domestic providers reject optional fields like
    // `prompt_cache_retention`, `prompt_cache_key`, `cache_control`, `clear_thinking`,
    // `reasoning_effort`, `enable_thinking`, `thinking`, `temperature`, `reasoning_content`,
    // or `stream_options` with HTTP 400/422.
    // IMPORTANT: only commit field rejections to `field_cache` AFTER a fallback retry actually
    // succeeds (2xx), so transient/unrelated 400 errors NEVER permanently disable prompt caching.
    let mut pending_rejects: Vec<&'static str> = Vec::new();
    for _ in 0..4 {
        if !matches!(response.status().as_u16(), 400 | 422) {
            break;
        }
        let first_status = response.status().as_u16();
        let err_body = response.text().await.unwrap_or_default();
        if wuming_protocol::is_context_overflow_message(&err_body) {
            return Err(AiError::ProviderStatus {
                status: first_status,
                body: err_body,
            });
        }
        let lower_err = err_body.to_ascii_lowercase();

        let mut stripped_any = false;
        if let Some(obj) = body.as_object_mut() {
            if lower_err.contains("max_completion_tokens") {
                if let Some(mt) = obj.remove("max_tokens") {
                    obj.insert("max_completion_tokens".into(), mt);
                    pending_rejects.push("max_tokens");
                    stripped_any = true;
                }
            }
            if (lower_err.contains("prompt_cache_retention") || lower_err.contains("24h"))
                && obj.remove("prompt_cache_retention").is_some()
            {
                pending_rejects.push("prompt_cache_retention");
                stripped_any = true;
            }
            if (lower_err.contains("ttl") || lower_err.contains("1h") || lower_err.contains("cache_control"))
                && strip_openai_cache_control_ttl(obj)
            {
                pending_rejects.push("cache_control_ttl");
                stripped_any = true;
            } else if lower_err.contains("cache_control") && strip_openai_cache_control(obj) {
                pending_rejects.push("cache_control");
                stripped_any = true;
            }
            if lower_err.contains("prompt_cache_key") && obj.remove("prompt_cache_key").is_some() {
                pending_rejects.push("prompt_cache_key");
                stripped_any = true;
            }
            if lower_err.contains("clear_thinking") {
                if let Some(t) = obj.get_mut("thinking").and_then(Value::as_object_mut) {
                    if t.remove("clear_thinking").is_some() {
                        pending_rejects.push("clear_thinking");
                        stripped_any = true;
                    }
                }
            }
            if lower_err.contains("enable_thinking") && obj.remove("enable_thinking").is_some() {
                pending_rejects.push("enable_thinking");
                stripped_any = true;
            }
            if lower_err.contains("thinking")
                && !lower_err.contains("enable_thinking")
                && !lower_err.contains("clear_thinking")
                && obj.remove("thinking").is_some()
            {
                pending_rejects.push("thinking");
                stripped_any = true;
            }
            if (lower_err.contains("reasoning_effort") || lower_err.contains("reasoning"))
                && obj.remove("reasoning_effort").is_some()
            {
                pending_rejects.push("reasoning_effort");
                stripped_any = true;
            }
            if lower_err.contains("temperature") && obj.remove("temperature").is_some() {
                pending_rejects.push("temperature");
                stripped_any = true;
            }
            if lower_err.contains("reasoning_content") && strip_reasoning_content(obj) {
                pending_rejects.push("reasoning_content");
                stripped_any = true;
            }
            if (lower_err.contains("stream_options") || lower_err.contains("include_usage"))
                && obj.remove("stream_options").is_some()
            {
                pending_rejects.push("stream_options");
                stripped_any = true;
            }
            if !stripped_any {
                // Generic 400/422: peel least-essential extensions first (retention/ttl/clear_thinking),
                // then optional thinking/cache hints, and ONLY commit to `field_cache` if retry succeeds.
                if obj.remove("prompt_cache_retention").is_some() {
                    pending_rejects.push("prompt_cache_retention");
                    stripped_any = true;
                } else if strip_openai_cache_control_ttl(obj) {
                    pending_rejects.push("cache_control_ttl");
                    stripped_any = true;
                } else {
                    let removed_cache_key = obj.remove("prompt_cache_key").is_some();
                    let removed_cache_ctrl = strip_openai_cache_control(obj);
                    let removed_reasoning = obj.remove("reasoning_effort").is_some();
                    let removed_thinking = obj.remove("thinking").is_some();
                    let removed_enable_thinking = obj.remove("enable_thinking").is_some();
                    let removed_rc = strip_reasoning_content(obj);
                    if removed_cache_key {
                        pending_rejects.push("prompt_cache_key");
                    }
                    if removed_cache_ctrl {
                        pending_rejects.push("cache_control");
                    }
                    if removed_reasoning {
                        pending_rejects.push("reasoning_effort");
                    }
                    if removed_thinking {
                        pending_rejects.push("thinking");
                    }
                    if removed_enable_thinking {
                        pending_rejects.push("enable_thinking");
                    }
                    if removed_rc {
                        pending_rejects.push("reasoning_content");
                    }
                    if removed_cache_key
                        || removed_cache_ctrl
                        || removed_reasoning
                        || removed_thinking
                        || removed_enable_thinking
                        || removed_rc
                    {
                        stripped_any = true;
                    } else if obj.remove("stream_options").is_some() {
                        pending_rejects.push("stream_options");
                        stripped_any = true;
                    }
                }
            }
        }
        if !stripped_any {
            return Err(AiError::ProviderStatus {
                status: first_status,
                body: err_body,
            });
        }
        response = tokio::select! {
            _ = cancel.cancelled() => return Err(AiError::Cancelled),
            res = build_req(&body).send() => res?,
        };
    }

    if response.status().is_success() {
        for field in pending_rejects {
            field_cache.mark_rejected(&req.model, field);
        }
    }

    let status = response.status();
    if !status.is_success() {
        let err_body = response.text().await.unwrap_or_default();
        return Err(AiError::ProviderStatus {
            status: status.as_u16(),
            body: err_body,
        });
    }

    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if content_type.contains("application/json") && !content_type.contains("text/event-stream") {
        let json_body: Value = response.json().await?;
        return parse_non_stream_json(&json_body, delta_tx, body);
    }

    let mut stream = response.bytes_stream();
    let mut line_buf = SseLineBuffer::new();
    let mut full_text = String::new();
    let mut full_reasoning = String::new();
    let mut partial_tools: BTreeMap<usize, PartialToolCall> = BTreeMap::new();
    let mut usage = TokenUsage::default();
    let mut cache_evidence = CacheUsageEvidence::unavailable();
    let mut first_content_at: Option<i64> = None;
    let mut finish_reason = String::from("stop");

    loop {
        let next_chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(AiError::Cancelled),
            item = stream.next() => item,
        };
        let (lines, eof) = match next_chunk {
            Some(chunk_res) => (line_buf.push_and_drain(&chunk_res?), false),
            None => (line_buf.flush_remaining().into_iter().collect(), true),
        };

        for line in lines {

            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(data) else {
                continue;
            };

            if let Some(err_val) = val.get("error").filter(|v| !v.is_null()) {
                let code = err_val
                    .get("code")
                    .or_else(|| err_val.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let msg = err_val
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| err_val.as_str())
                    .unwrap_or(data);
                let body = if code.is_empty() {
                    msg.to_string()
                } else {
                    format!("[{code}] {msg}")
                };
                return Err(AiError::ProviderStatus { status: 400, body });
            }

            if let Some(u) = val
                .get("usage")
                .or_else(|| val.pointer("/choices/0/usage"))
                .filter(|v| v.is_object() && has_openai_usage_metrics(v))
            {
                extract_openai_usage(u, &mut usage, &mut cache_evidence);
            }

            if let Some(choice) = val
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
            {
                if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                    if !reason.is_empty() {
                        finish_reason = reason.to_string();
                    }
                }
                if let Some(delta) = choice.get("delta") {
                    if let Some(rc) = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(Value::as_str)
                    {
                        if !rc.is_empty() {
                            if first_content_at.is_none() {
                                first_content_at = Some(Utc::now().timestamp_millis());
                            }
                            full_reasoning.push_str(rc);
                            let _ = delta_tx.send(StreamDelta::Reasoning(rc.to_string()));
                        }
                    }
                    if let Some(text) = delta.get("content").and_then(Value::as_str) {
                        if !text.is_empty() {
                            if first_content_at.is_none() {
                                first_content_at = Some(Utc::now().timestamp_millis());
                            }
                            full_text.push_str(text);
                            let _ = delta_tx.send(StreamDelta::Text(text.to_string()));
                        }
                    }
                    if let Some(tc_list) = delta.get("tool_calls").and_then(Value::as_array) {
                        if !tc_list.is_empty() && first_content_at.is_none() {
                            first_content_at = Some(Utc::now().timestamp_millis());
                        }
                        for tc in tc_list {
                            let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                            let entry = partial_tools.entry(idx).or_default();
                            if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                if !id.is_empty() {
                                    entry.id = id.to_string();
                                }
                            }
                            if let Some(func) = tc.get("function") {
                                if let Some(name) = func.get("name").and_then(Value::as_str) {
                                    entry.name.push_str(name);
                                }
                                if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                                    entry.arguments_raw.push_str(args);
                                }
                            }
                        }
                    }
                }
            }
        }
        if eof {
            break;
        }
    }

    let tool_calls = finalize_tool_calls(partial_tools);
    Ok(CompletionResponse {
        text: full_text,
        reasoning: if full_reasoning.is_empty() {
            None
        } else {
            Some(full_reasoning)
        },
        reasoning_signature: None,
        tool_calls,
        usage,
        finish_reason,
        cache_usage_evidence: cache_evidence,
        serialized_payload: Some(body),
        first_content_at,
    })
}

fn parse_non_stream_json(
    val: &Value,
    delta_tx: &DeltaSink<'_>,
    serialized_payload: Value,
) -> Result<CompletionResponse, AiError> {
    if let Some(err_val) = val.get("error").filter(|v| !v.is_null()) {
        let code = err_val
            .get("code")
            .or_else(|| err_val.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let msg = err_val
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err_val.as_str())
            .unwrap_or("Provider error response");
        let body = if code.is_empty() {
            msg.to_string()
        } else {
            format!("[{code}] {msg}")
        };
        return Err(AiError::ProviderStatus { status: 400, body });
    }
    let mut usage = TokenUsage::default();
    let mut cache_evidence = CacheUsageEvidence::unavailable();
    if let Some(u) = val
        .get("usage")
        .or_else(|| val.pointer("/choices/0/usage"))
        .filter(|v| v.is_object() && has_openai_usage_metrics(v))
    {
        extract_openai_usage(u, &mut usage, &mut cache_evidence);
    }

    let choice = val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .ok_or_else(|| AiError::InvalidResponse("missing choices in response".into()))?;

    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("stop")
        .to_string();
    let msg = choice
        .get("message")
        .ok_or_else(|| AiError::InvalidResponse("missing message in choice".into()))?;

    let reasoning = msg
        .get("reasoning_content")
        .or_else(|| msg.get("reasoning"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    if let Some(ref r) = reasoning {
        let _ = delta_tx.send(StreamDelta::Reasoning(r.clone()));
    }

    let text = msg
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !text.is_empty() {
        let _ = delta_tx.send(StreamDelta::Text(text.clone()));
    }

    let mut tool_calls = Vec::new();
    if let Some(list) = msg.get("tool_calls").and_then(Value::as_array) {
        for tc in list {
            let id = tc
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple()));
            let name = tc
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let raw_args = tc
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let arguments = serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
            if !name.is_empty() {
                tool_calls.push(ToolCallSpec {
                    id,
                    name,
                    arguments,
                });
            }
        }
    }

    Ok(CompletionResponse {
        text,
        reasoning,
        reasoning_signature: None,
        tool_calls,
        usage,
        finish_reason,
        cache_usage_evidence: cache_evidence,
        serialized_payload: Some(serialized_payload),
        first_content_at: Some(Utc::now().timestamp_millis()),
    })
}

fn apply_openai_compat_thinking(
    body: &mut Value,
    req: &CompletionRequest,
    field_cache: &EndpointFieldCache,
) {
    let enabled = req.thinking_level != wuming_protocol::ThinkingLevel::Off;
    let base = req.model.base_url.to_ascii_lowercase();
    let model_id = req.model.model_id.to_ascii_lowercase();
    let leaf = model_id.rsplit('/').next().unwrap_or(&model_id);

    // Qwen / Alibaba DashScope uses top-level `enable_thinking: bool`.
    let is_qwen = base.contains("dashscope")
        || base.contains("maas.aliyuncs.com")
        || leaf.starts_with("qwen3")
        || leaf.starts_with("qwq");
    if is_qwen {
        if enabled {
            if !field_cache.is_rejected(&req.model, "enable_thinking") {
                body["enable_thinking"] = json!(true);
            }
        } else if leaf.starts_with("qwen3") && !field_cache.is_rejected(&req.model, "enable_thinking") {
            body["enable_thinking"] = json!(false);
        }
        return;
    }

    // Zhipu GLM uses `thinking: { type: "enabled", clear_thinking: false }` to preserve
    // multi-turn KV-cache prefix hits; Volcengine Doubao Ark uses `thinking: { type }`.
    let is_zhipu = base.contains("bigmodel.cn")
        || base.contains("z.ai")
        || leaf.starts_with("glm-4.5")
        || leaf.starts_with("glm-4.6")
        || leaf.starts_with("glm-4.7")
        || leaf.starts_with("glm-5");
    if is_zhipu {
        if !field_cache.is_rejected(&req.model, "thinking") {
            if enabled && !field_cache.is_rejected(&req.model, "clear_thinking") {
                body["thinking"] = json!({ "type": "enabled", "clear_thinking": false });
            } else {
                body["thinking"] = json!({ "type": if enabled { "enabled" } else { "disabled" } });
            }
        }
        return;
    }

    let is_doubao = base.contains("volces.com")
        || base.contains("bytepluses.com")
        || leaf.starts_with("doubao-seed");
    if is_doubao {
        if !field_cache.is_rejected(&req.model, "thinking") {
            body["thinking"] = json!({ "type": if enabled { "enabled" } else { "disabled" } });
        }
        return;
    }

    // Kimi / Moonshot: K2.5/K2.6 uses `thinking: { type }` and requires default temperature when thinking.
    let is_kimi = base.contains("moonshot.") || leaf.starts_with("kimi-k2");
    if is_kimi {
        if enabled {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("temperature");
            }
        }
        if leaf.contains("k2.5") || leaf.contains("k2.6") {
            if !field_cache.is_rejected(&req.model, "thinking") {
                body["thinking"] = json!({ "type": if enabled { "enabled" } else { "disabled" } });
            }
            return;
        }
        if leaf.contains("thinking") {
            // Always-on thinking models don't take reasoning_effort.
            return;
        }
    }

    // DeepSeek: reasoner/r1 always think; V3.2/chat/V4 accept `thinking: { type }`.
    let is_deepseek = base.contains("deepseek.com") || leaf.starts_with("deepseek");
    if is_deepseek {
        if leaf.contains("reasoner") || leaf.contains("-r1") {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("temperature");
            }
            return;
        }
        if enabled {
            if !field_cache.is_rejected(&req.model, "thinking") {
                body["thinking"] = json!({ "type": "enabled" });
            }
            if (leaf.contains("v4") || leaf.contains("flash"))
                && !field_cache.is_rejected(&req.model, "reasoning_effort")
            {
                body["reasoning_effort"] = json!(req.thinking_level.as_str());
            }
        }
        return;
    }

    // Standard OpenAI-compatible / xAI Grok / Gemini OpenAI-compat / multi-model relays.
    if enabled && !field_cache.is_rejected(&req.model, "reasoning_effort") {
        body["reasoning_effort"] = json!(req.thinking_level.as_str());
    }
}

fn finalize_tool_calls(partial: BTreeMap<usize, PartialToolCall>) -> Vec<ToolCallSpec> {
    partial
        .into_values()
        .filter(|p| !p.name.is_empty())
        .map(|p| {
            let id = if p.id.is_empty() {
                format!("call_{}", Uuid::new_v4().simple())
            } else {
                p.id
            };
            let arguments = if p.arguments_raw.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&p.arguments_raw).unwrap_or_else(|_| json!({}))
            };
            ToolCallSpec {
                id,
                name: p.name,
                arguments,
            }
        })
        .collect()
}

fn extract_openai_cache_read(u: &Value) -> Option<u64> {
    u.pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| u.pointer("/input_tokens_details/cached_tokens"))
        .or_else(|| u.pointer("/prompt_tokens_details/cache_read_tokens"))
        .or_else(|| u.get("prompt_cache_hit_tokens"))
        .or_else(|| u.get("cache_read_input_tokens"))
        .or_else(|| u.get("cached_tokens"))
        .or_else(|| u.get("num_cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| {
            // DeepSeek / compatible gateways that emit `prompt_cache_miss_tokens` when hit == 0.
            u.get("prompt_cache_miss_tokens")
                .and_then(Value::as_u64)
                .map(|_| 0)
        })
}

fn extract_openai_cache_write(u: &Value) -> Option<u64> {
    u.pointer("/prompt_tokens_details/cache_write_tokens")
        .or_else(|| u.pointer("/prompt_tokens_details/cache_creation_tokens"))
        .or_else(|| u.pointer("/prompt_tokens_details/cache_creation_input_tokens"))
        .or_else(|| u.pointer("/input_tokens_details/cache_write_tokens"))
        .or_else(|| u.pointer("/input_tokens_details/cache_creation_tokens"))
        .or_else(|| u.get("cache_creation_input_tokens"))
        .or_else(|| u.get("cache_write_tokens"))
        .and_then(Value::as_u64)
}

fn has_openai_usage_metrics(u: &Value) -> bool {
    u.get("prompt_tokens").and_then(Value::as_u64).is_some()
        || u.get("completion_tokens").and_then(Value::as_u64).is_some()
        || u.get("total_tokens").and_then(Value::as_u64).is_some()
        || u.get("input_tokens").and_then(Value::as_u64).is_some()
        || u.get("output_tokens").and_then(Value::as_u64).is_some()
        || extract_openai_cache_read(u).is_some()
        || extract_openai_cache_write(u).is_some()
}

fn extract_openai_usage(u: &Value, usage: &mut TokenUsage, evidence: &mut CacheUsageEvidence) {
    let prompt_tokens = u.get("prompt_tokens").and_then(Value::as_u64);
    let input_tokens_alt = u.get("input_tokens").and_then(Value::as_u64);
    if let Some(v) = u
        .get("completion_tokens")
        .or_else(|| u.get("output_tokens"))
        .and_then(Value::as_u64)
    {
        usage.output_tokens = v;
    }
    let cache_read_opt = extract_openai_cache_read(u);
    let cache_write_opt = extract_openai_cache_write(u);
    let cache_read = cache_read_opt.unwrap_or(0);
    let cache_write = cache_write_opt.unwrap_or(0);
    if let Some(pt) = prompt_tokens {
        // OpenAI / DeepSeek / Kimi / OpenRouter include cached tokens in prompt_tokens; subtract so
        // input_tokens + cache_read_tokens + cache_write_tokens equals total prompt tokens.
        // Guard against relays that report cache_write separately outside prompt_tokens.
        if cache_write > 0 && pt < cache_read.saturating_add(cache_write) {
            usage.input_tokens = pt.saturating_sub(cache_read);
        } else {
            usage.input_tokens = pt.saturating_sub(cache_read.saturating_add(cache_write));
        }
        usage.cache_read_tokens = cache_read;
        usage.cache_write_tokens = cache_write;
    } else if let Some(it) = input_tokens_alt {
        // Relays forwarding Responses usage include cached_tokens in input_tokens;
        // relays forwarding Anthropic usage report uncached input_tokens separately.
        if u.pointer("/input_tokens_details/cached_tokens").is_some() {
            usage.input_tokens = it.saturating_sub(cache_read.saturating_add(cache_write));
        } else {
            usage.input_tokens = it;
        }
        if let Some(v) = cache_read_opt {
            usage.cache_read_tokens = v;
        }
        if let Some(v) = cache_write_opt {
            usage.cache_write_tokens = v;
        }
    } else {
        if let Some(v) = cache_read_opt {
            usage.cache_read_tokens = v;
        }
        if let Some(v) = cache_write_opt {
            usage.cache_write_tokens = v;
        }
    }
    *evidence = CacheUsageEvidence::reported(cache_read_opt.is_some(), cache_write_opt.is_some());
}

fn strip_reasoning_content(obj: &mut serde_json::Map<String, Value>) -> bool {
    let mut removed = false;
    if let Some(msgs) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs {
            if let Some(mobj) = m.as_object_mut() {
                if mobj.remove("reasoning_content").is_some() {
                    removed = true;
                }
            }
        }
    }
    removed
}

fn add_cache_control_to_openai_msg(msg: &mut Value, marker: &Value) -> bool {
    let Some(obj) = msg.as_object_mut() else {
        return false;
    };
    match obj.get_mut("content") {
        Some(Value::String(s)) if !s.is_empty() => {
            let text = s.clone();
            obj.insert(
                "content".into(),
                json!([{ "type": "text", "text": text, "cache_control": marker }]),
            );
            true
        }
        Some(Value::Array(parts)) => {
            for part in parts.iter_mut().rev() {
                if let Some(pobj) = part.as_object_mut() {
                    if pobj.get("type").and_then(Value::as_str) == Some("text") {
                        pobj.insert("cache_control".into(), marker.clone());
                        return true;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

fn apply_openai_explicit_cache_control(body: &mut Value, marker: &Value, mark_last_tool: bool) {
    let mut used_breakpoints = 0usize;
    if mark_last_tool {
        if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
            if let Some(last) = tools.last_mut().and_then(Value::as_object_mut) {
                last.insert("cache_control".into(), marker.clone());
                used_breakpoints += 1;
            }
        }
    }
    if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
        if let Some(sys) = msgs.iter_mut().find(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("system") | Some("developer")
            )
        }) {
            if add_cache_control_to_openai_msg(sys, marker) {
                used_breakpoints += 1;
            }
        }
        // Place up to 2 rolling breakpoints across conversation history (latest message + an
        // earlier anchor message) within Anthropic's 4-breakpoint cap so multi-tool rounds
        // never fall outside the 20-block lookback window.
        let msg_budget = 4usize.saturating_sub(used_breakpoints).min(2);
        let mut placed = 0usize;
        for msg in msgs.iter_mut().rev() {
            if placed >= msg_budget {
                break;
            }
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if matches!(role, "user" | "tool" | "assistant")
                && add_cache_control_to_openai_msg(msg, marker)
            {
                placed += 1;
            }
        }
    }
}

fn strip_openai_cache_control_ttl(obj: &mut serde_json::Map<String, Value>) -> bool {
    let mut removed = false;
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for t in tools {
            if let Some(cc) = t.get_mut("cache_control").and_then(Value::as_object_mut) {
                if cc.remove("ttl").is_some() {
                    removed = true;
                }
            }
        }
    }
    if let Some(msgs) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs {
            if let Some(parts) = m.get_mut("content").and_then(Value::as_array_mut) {
                for p in parts {
                    if let Some(cc) = p.get_mut("cache_control").and_then(Value::as_object_mut) {
                        if cc.remove("ttl").is_some() {
                            removed = true;
                        }
                    }
                }
            }
        }
    }
    removed
}

fn strip_openai_cache_control(obj: &mut serde_json::Map<String, Value>) -> bool {
    let mut removed = false;
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for t in tools {
            if let Some(tobj) = t.as_object_mut() {
                if tobj.remove("cache_control").is_some() {
                    removed = true;
                }
            }
        }
    }
    if let Some(msgs) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs {
            if let Some(parts) = m.get_mut("content").and_then(Value::as_array_mut) {
                for p in parts {
                    if let Some(pobj) = p.as_object_mut() {
                        if pobj.remove("cache_control").is_some() {
                            removed = true;
                        }
                    }
                }
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_explicit_cache_control_places_rolling_breakpoints_within_cap() {
        let mut body = json!({
            "tools": [
                { "type": "function", "function": { "name": "a" } },
                { "type": "function", "function": { "name": "b" } }
            ],
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "u1" },
                { "role": "assistant", "content": "a1" },
                { "role": "user", "content": "u2" }
            ]
        });
        let marker = json!({ "type": "ephemeral" });
        apply_openai_explicit_cache_control(&mut body, &marker, true);

        // 4 breakpoints total: last tool, system, assistant(penultimate), user(last)
        assert_eq!(body["tools"][1]["cache_control"], marker);
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], marker);
        assert!(body["messages"][1]["content"].is_string());
        assert_eq!(body["messages"][2]["content"][0]["cache_control"], marker);
        assert_eq!(body["messages"][3]["content"][0]["cache_control"], marker);
    }

    #[test]
    fn openai_explicit_cache_control_skips_tool_marker_for_dashscope() {
        let mut body = json!({
            "tools": [{ "type": "function", "function": { "name": "a" } }],
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "u1" },
                { "role": "assistant", "content": "a1" },
                { "role": "user", "content": "u2" }
            ]
        });
        let marker = json!({ "type": "ephemeral" });
        apply_openai_explicit_cache_control(&mut body, &marker, false);

        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], marker);
        assert_eq!(body["messages"][2]["content"][0]["cache_control"], marker);
        assert_eq!(body["messages"][3]["content"][0]["cache_control"], marker);
    }
}
