use chrono::Utc;
use futures::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wuming_protocol::{CacheUsageEvidence, TokenUsage, ToolCallSpec};

use crate::official::{
    claude_model_supports_temperature, is_claude_adaptive_model, DEEPSEEK_AUTH_HEADER,
    DEEPSEEK_INFERENCE_ORIGIN, OfficialAuth,
};
use crate::{
    clamp_prompt_cache_key, resolve_cache_retention_from_env, AiError, CacheRetention, ChatMessage,
    CompletionRequest, CompletionResponse, DeltaSink, EndpointFieldCache, SseLineBuffer,
    StreamDelta,
};

const CLAUDE_CODE_VERSION: &str = "2.1.75";
const CLAUDE_CODE_TOOLS: &[&str] = &[
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "KillShell",
    "NotebookEdit",
    "Skill",
    "Task",
    "TaskOutput",
    "TodoWrite",
    "WebFetch",
    "WebSearch",
];

fn to_claude_code_tool_name(name: &str) -> String {
    for &canonical in CLAUDE_CODE_TOOLS {
        if canonical.eq_ignore_ascii_case(name) {
            return canonical.to_string();
        }
    }
    name.to_string()
}

fn from_claude_code_tool_name(name: &str, tools: &[crate::AiToolDefinition]) -> String {
    if let Some(found) = tools.iter().find(|t| t.name.eq_ignore_ascii_case(name)) {
        return found.name.clone();
    }
    name.to_string()
}

const THINKING_BLOCKS_SIG_PREFIX: &str = "wuming-thinking-blocks:v1:";
const RESPONSES_REASONING_SIG_PREFIX: &str = "wuming-responses-reasoning:v1:";

#[derive(Default)]
struct PartialBlock {
    kind: String,
    id: String,
    name: String,
    input_json: String,
    thinking: String,
    signature: String,
    redacted_data: String,
}

pub async fn complete_stream(
    http: &Client,
    req: &CompletionRequest,
    delta_tx: &DeltaSink<'_>,
    cancel: CancellationToken,
    field_cache: &EndpointFieldCache,
) -> Result<CompletionResponse, AiError> {
    let is_claude_oauth = matches!(req.official_auth, Some(OfficialAuth::AnthropicOAuth { .. }));
    let is_deepseek_account =
        matches!(req.official_auth, Some(OfficialAuth::DeepSeekAccount { .. }));

    let base = req.model.base_url.trim_end_matches('/');
    let endpoint = if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    };

    if is_deepseek_account {
        let parsed = url::Url::parse(&endpoint)
            .map_err(|_| AiError::InvalidResponse("Invalid DeepSeek endpoint".into()))?;
        let expected = url::Url::parse(DEEPSEEK_INFERENCE_ORIGIN).unwrap();
        if parsed.origin() != expected.origin()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.path() != "/anthropic/v1/messages"
        {
            return Err(AiError::InvalidResponse(
                "DeepSeek account token cannot be sent to custom endpoints".into(),
            ));
        }
    } else if is_claude_oauth {
        let parsed = url::Url::parse(&endpoint)
            .map_err(|_| AiError::InvalidResponse("Invalid Anthropic endpoint".into()))?;
        if parsed.scheme() != "https"
            || parsed.host_str() != Some("api.anthropic.com")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(AiError::InvalidResponse(
                "Claude OAuth token cannot be sent to custom endpoints".into(),
            ));
        }
    }

    let mut messages =
        build_anthropic_messages(&req.messages, is_claude_oauth, is_deepseek_account);

    let is_official_anthropic_host = url::Url::parse(&endpoint)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case("api.anthropic.com")))
        .unwrap_or(false);

    let retention = resolve_cache_retention_from_env();
    let use_cache_control = retention != CacheRetention::None
        && !is_deepseek_account
        && !field_cache.is_rejected(&req.model, "cache_control");
    let use_long_ttl = use_cache_control
        && retention == CacheRetention::Long
        && !field_cache.is_rejected(&req.model, "cache_control_ttl");
    let cache_control = if use_long_ttl {
        json!({ "type": "ephemeral", "ttl": "1h" })
    } else {
        json!({ "type": "ephemeral" })
    };

    // Reserve breakpoints within Anthropic's 4-breakpoint cap:
    //   1 for tools (last tool), 1 for system (last block), and up to 2 rolling breakpoints
    //   in messages (penultimate user message + last user message).
    // Two rolling message breakpoints prevent cache misses when a multi-tool round appends
    // more than Anthropic's 20-block lookback window.
    if use_cache_control {
        let has_tools = !req.tools.is_empty();
        let has_system = is_claude_oauth || !req.system_prompt.trim().is_empty();
        let reserved = usize::from(has_tools) + usize::from(has_system);
        let message_bp_budget = 4usize.saturating_sub(reserved).min(2);
        apply_anthropic_message_cache_breakpoints(&mut messages, &cache_control, message_bp_budget);
    }

    let mut body = json!({
        "model": req.model.model_id,
        "max_tokens": req.model.max_output_tokens,
        "messages": messages,
        "stream": true,
    });
    if is_claude_oauth {
        let mut sys_blocks = Vec::new();
        if req.system_prompt.trim().is_empty() {
            let mut blk = json!({
                "type": "text",
                "text": "You are Claude Code, Anthropic's official CLI for Claude."
            });
            if use_cache_control {
                blk["cache_control"] = cache_control.clone();
            }
            sys_blocks.push(blk);
        } else {
            sys_blocks.push(json!({
                "type": "text",
                "text": "You are Claude Code, Anthropic's official CLI for Claude."
            }));
            let mut blk = json!({
                "type": "text",
                "text": req.system_prompt
            });
            if use_cache_control {
                blk["cache_control"] = cache_control.clone();
            }
            sys_blocks.push(blk);
        }
        body["system"] = Value::Array(sys_blocks);
    } else if !req.system_prompt.trim().is_empty() {
        if use_cache_control {
            body["system"] = json!([{
                "type": "text",
                "text": req.system_prompt,
                "cache_control": cache_control
            }]);
        } else {
            body["system"] = json!(req.system_prompt);
        }
    }

    let thinking_enabled = req.thinking_level != wuming_protocol::ThinkingLevel::Off;
    if let Some(temp) = req.temperature {
        let allow_temp =
            !thinking_enabled && claude_model_supports_temperature(&req.model.model_id);
        if allow_temp {
            body["temperature"] = json!(temp);
        }
    }

    if is_deepseek_account {
        if thinking_enabled {
            body["thinking"] = json!({ "type": "enabled" });
            let effort = match req.thinking_level {
                wuming_protocol::ThinkingLevel::Minimal | wuming_protocol::ThinkingLevel::Low => {
                    "low"
                }
                _ => "high",
            };
            body["output_config"] = json!({ "effort": effort });
        } else {
            body["thinking"] = json!({ "type": "disabled" });
        }
    } else if thinking_enabled {
        let use_adaptive = is_claude_adaptive_model(&req.model.model_id)
            && !field_cache.is_rejected(&req.model, "adaptive_thinking");
        if use_adaptive {
            body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
            body["output_config"] = json!({ "effort": req.thinking_level.as_str() });
        } else {
            let requested_budget: u32 = match req.thinking_level {
                wuming_protocol::ThinkingLevel::Off => 0,
                wuming_protocol::ThinkingLevel::Minimal => 1024,
                wuming_protocol::ThinkingLevel::Low => 2048,
                wuming_protocol::ThinkingLevel::Medium => 4096,
                wuming_protocol::ThinkingLevel::High => 10240,
                wuming_protocol::ThinkingLevel::XHigh => 16384,
                wuming_protocol::ThinkingLevel::Max => 32768,
            };
            // Anthropic requires max_tokens > budget_tokens whenever thinking is enabled.
            let max_out = req.model.max_output_tokens.max(requested_budget + 1024);
            body["max_tokens"] = json!(max_out);
            body["thinking"] = json!({ "type": "enabled", "budget_tokens": requested_budget });
        }
    }

    if !req.tools.is_empty() {
        let tool_len = req.tools.len();
        let tools: Vec<Value> = req
            .tools
            .iter()
            .enumerate()
            .map(|(idx, t)| {
                let wire_name = if is_claude_oauth {
                    to_claude_code_tool_name(&t.name)
                } else {
                    t.name.clone()
                };
                let mut tool_obj = json!({
                    "name": wire_name,
                    "description": t.description,
                    "input_schema": t.parameters,
                });
                if use_cache_control && idx + 1 == tool_len {
                    tool_obj["cache_control"] = cache_control.clone();
                }
                tool_obj
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }

    let session_affinity = if retention != CacheRetention::None && !is_deepseek_account {
        req.session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(clamp_prompt_cache_key)
    } else {
        None
    };

    let send_anthropic = |payload: &Value, use_bearer_relay: bool| -> Result<reqwest::RequestBuilder, AiError> {
        let mut builder = http
            .post(&endpoint)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json");
        if let Some(ref sid) = session_affinity {
            builder = builder.header("x-session-affinity", sid.as_str());
        }

        match &req.official_auth {
            Some(OfficialAuth::DeepSeekAccount { token }) => {
                builder = builder.header(DEEPSEEK_AUTH_HEADER, token.as_str());
            }
            Some(OfficialAuth::AnthropicOAuth { access_token }) => {
                let mut betas = vec![
                    "claude-code-20250219",
                    "oauth-2025-04-20",
                    "fine-grained-tool-streaming-2025-05-14",
                ];
                if !is_claude_adaptive_model(&req.model.model_id) {
                    betas.push("interleaved-thinking-2025-05-14");
                }
                builder = builder
                    .bearer_auth(access_token)
                    .header("accept", "application/json")
                    .header("anthropic-dangerous-direct-browser-access", "true")
                    .header("anthropic-beta", betas.join(","))
                    .header("user-agent", format!("claude-cli/{CLAUDE_CODE_VERSION}"))
                    .header("x-app", "cli");
            }
            _ => {
                let api_key = req
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match api_key {
                    Some(key) => {
                        if use_bearer_relay {
                            builder = builder.bearer_auth(key);
                        } else {
                            builder = builder.header("x-api-key", key);
                        }
                    }
                    None if crate::is_loopback_base_url(&req.model.base_url) => {}
                    None => return Err(AiError::MissingApiKey(req.model.name.clone())),
                }
            }
        }
        Ok(builder.json(payload))
    };

    let mut use_bearer_relay = !is_official_anthropic_host
        && !is_claude_oauth
        && !is_deepseek_account
        && field_cache.is_rejected(&req.model, "anthropic_x_api_key");

    let builder = send_anthropic(&body, use_bearer_relay)?;
    let mut response = tokio::select! {
        _ = cancel.cancelled() => return Err(AiError::Cancelled),
        res = builder.send() => res.map_err(|e| {
            if is_deepseek_account {
                AiError::InvalidResponse("DeepSeek account request failed; check your connection or sign in again.".into())
            } else {
                AiError::Http(e)
            }
        })?,
    };

    // Many third-party Claude relays expect `Authorization: Bearer` instead of `x-api-key`.
    if response.status().as_u16() == 401
        && !is_official_anthropic_host
        && !is_claude_oauth
        && !is_deepseek_account
        && !use_bearer_relay
    {
        use_bearer_relay = true;
        field_cache.mark_rejected(&req.model, "anthropic_x_api_key");
        let retry_builder = send_anthropic(&body, true)?;
        response = tokio::select! {
            _ = cancel.cancelled() => return Err(AiError::Cancelled),
            res = retry_builder.send() => res?,
        };
    }

    // Some third-party Anthropic-compatible gateways reject cache_control ttl, cache_control,
    // adaptive thinking, or temperature with 400/422.
    // IMPORTANT: only persist field rejections in `field_cache` AFTER a fallback retry actually
    // succeeds (2xx), so unrelated 400 errors never permanently disable prompt caching.
    if !is_claude_oauth && !is_deepseek_account {
        let mut pending_rejects: Vec<&'static str> = Vec::new();
        for _ in 0..3 {
            if !matches!(response.status().as_u16(), 400 | 422) {
                break;
            }
            let first_status = response.status().as_u16();
            let err_body = response.text().await.unwrap_or_default();
            // Never strip prompt caching or thinking fields when the 400 is actually a context overflow.
            if wuming_protocol::is_context_overflow_message(&err_body) {
                return Err(AiError::ProviderStatus {
                    status: first_status,
                    body: err_body,
                });
            }
            let lower_err = err_body.to_ascii_lowercase();
            let mut adjusted = false;
            if lower_err.contains("temperature")
                && body
                    .as_object_mut()
                    .and_then(|o| o.remove("temperature"))
                    .is_some()
            {
                adjusted = true;
            }
            // Prefer degrading `ttl: "1h"` -> standard 5m ephemeral cache before stripping cache_control entirely.
            if (lower_err.contains("ttl")
                || lower_err.contains("1h")
                || lower_err.contains("cache_control"))
                && strip_cache_control_ttl(&mut body)
            {
                pending_rejects.push("cache_control_ttl");
                adjusted = true;
            } else if use_cache_control && is_anthropic_cache_control_error(&lower_err) {
                strip_cache_control(&mut body);
                pending_rejects.push("cache_control");
                adjusted = true;
            }
            if (lower_err.contains("adaptive") || lower_err.contains("output_config"))
                && body
                    .pointer("/thinking/type")
                    .and_then(Value::as_str)
                    == Some("adaptive")
            {
                pending_rejects.push("adaptive_thinking");
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("output_config");
                    let budget = match req.thinking_level {
                        wuming_protocol::ThinkingLevel::Minimal => 1024,
                        wuming_protocol::ThinkingLevel::Low => 2048,
                        wuming_protocol::ThinkingLevel::Medium => 4096,
                        wuming_protocol::ThinkingLevel::High => 10240,
                        wuming_protocol::ThinkingLevel::XHigh => 16384,
                        wuming_protocol::ThinkingLevel::Max => 32768,
                        wuming_protocol::ThinkingLevel::Off => 0,
                    };
                    if budget > 0 {
                        obj.insert(
                            "max_tokens".into(),
                            json!(req.model.max_output_tokens.max(budget + 1024)),
                        );
                        obj.insert(
                            "thinking".into(),
                            json!({ "type": "enabled", "budget_tokens": budget }),
                        );
                    } else {
                        obj.remove("thinking");
                    }
                }
                adjusted = true;
            }
            if adjusted {
                let retry_builder = send_anthropic(&body, use_bearer_relay)?;
                response = tokio::select! {
                    _ = cancel.cancelled() => return Err(AiError::Cancelled),
                    res = retry_builder.send() => res?,
                };
            } else {
                return Err(AiError::ProviderStatus {
                    status: first_status,
                    body: err_body,
                });
            }
        }
        if response.status().is_success() {
            for field in pending_rejects {
                field_cache.mark_rejected(&req.model, field);
            }
        }
    }

    // DeepSeek account retry if legacy unsigned thinking blocks in older history trigger HTTP 400.
    if is_deepseek_account && response.status().as_u16() == 400 {
        let err_body = response.text().await.unwrap_or_default();
        let lower = err_body.to_ascii_lowercase();
        let stripped = if lower.contains("signature") || lower.contains("thinking") {
            strip_unsigned_thinking_blocks(&mut body)
        } else {
            false
        };
        if stripped {
            let retry_builder = send_anthropic(&body, false)?;
            response = tokio::select! {
                _ = cancel.cancelled() => return Err(AiError::Cancelled),
                res = retry_builder.send() => res.map_err(|_| {
                    AiError::InvalidResponse("DeepSeek account request failed; check your connection or sign in again.".into())
                })?,
            };
        } else {
            let token = match &req.official_auth {
                Some(OfficialAuth::DeepSeekAccount { token }) => token.as_str(),
                _ => "",
            };
            return Err(AiError::ProviderStatus {
                status: 400,
                body: format_deepseek_error(400, &err_body, token),
            });
        }
    }

    let status = response.status();
    if !status.is_success() {
        let code = status.as_u16();
        let err_body = response.text().await.unwrap_or_default();
        if is_deepseek_account {
            let token = match &req.official_auth {
                Some(OfficialAuth::DeepSeekAccount { token }) => token.as_str(),
                _ => "",
            };
            return Err(AiError::ProviderStatus {
                status: code,
                body: format_deepseek_error(code, &err_body, token),
            });
        }
        return Err(AiError::ProviderStatus {
            status: code,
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
        return parse_non_stream_anthropic(&json_body, req, is_claude_oauth, delta_tx, body);
    }

    let mut stream = response.bytes_stream();
    let mut line_buf = SseLineBuffer::new();
    let mut full_text = String::new();
    let mut blocks: BTreeMap<usize, PartialBlock> = BTreeMap::new();
    let mut usage = TokenUsage::default();
    let mut cache_evidence = CacheUsageEvidence::unavailable();
    let mut first_content_at: Option<i64> = None;
    let mut finish_reason = String::from("end_turn");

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
            if data.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(data) else {
                continue;
            };

            let event_type = val.get("type").and_then(Value::as_str).unwrap_or("");
            match event_type {
                "message_start" => {
                    if let Some(u) = val.pointer("/message/usage") {
                        apply_anthropic_usage(u, false, &mut usage, &mut cache_evidence);
                    }
                }
                "content_block_start" => {
                    let idx = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if let Some(cb) = val.get("content_block") {
                        let kind = cb.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                        let id = cb.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                        let name = cb.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                        let mut initial_thinking = String::new();
                        let mut initial_sig = String::new();
                        let mut redacted_data = String::new();
                        if kind == "thinking" {
                            if let Some(t) = cb.get("thinking").and_then(Value::as_str) {
                                if !t.is_empty() {
                                    if first_content_at.is_none() {
                                        first_content_at = Some(Utc::now().timestamp_millis());
                                    }
                                    initial_thinking.push_str(t);
                                    let _ = delta_tx.send(StreamDelta::Reasoning(t.to_string()));
                                }
                            }
                            if let Some(sig) = cb.get("signature").and_then(Value::as_str) {
                                if !sig.is_empty() {
                                    initial_sig.push_str(sig);
                                }
                            }
                        } else if kind == "redacted_thinking" {
                            if let Some(d) = cb.get("data").and_then(Value::as_str) {
                                redacted_data.push_str(d);
                            }
                        }
                        if kind == "tool_use" && first_content_at.is_none() {
                            first_content_at = Some(Utc::now().timestamp_millis());
                        }
                        blocks.insert(
                            idx,
                            PartialBlock {
                                kind,
                                id,
                                name,
                                input_json: String::new(),
                                thinking: initial_thinking,
                                signature: initial_sig,
                                redacted_data,
                            },
                        );
                    }
                }
                "content_block_delta" => {
                    let idx = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if let Some(delta) = val.get("delta") {
                        let d_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                        match d_type {
                            "text_delta" => {
                                if let Some(t) = delta.get("text").and_then(Value::as_str) {
                                    if !t.is_empty() && first_content_at.is_none() {
                                        first_content_at = Some(Utc::now().timestamp_millis());
                                    }
                                    full_text.push_str(t);
                                    let _ = delta_tx.send(StreamDelta::Text(t.to_string()));
                                }
                            }
                            "thinking_delta" => {
                                if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                                    if !t.is_empty() && first_content_at.is_none() {
                                        first_content_at = Some(Utc::now().timestamp_millis());
                                    }
                                    if let Some(b) = blocks.get_mut(&idx) {
                                        b.thinking.push_str(t);
                                    }
                                    let _ = delta_tx.send(StreamDelta::Reasoning(t.to_string()));
                                }
                            }
                            "signature_delta" => {
                                if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                                    if let Some(b) = blocks.get_mut(&idx) {
                                        b.signature.push_str(sig);
                                    }
                                }
                            }
                            "input_json_delta" => {
                                if let Some(part) = delta.get("partial_json").and_then(Value::as_str)
                                {
                                    if let Some(b) = blocks.get_mut(&idx) {
                                        b.input_json.push_str(part);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "message_delta" => {
                    if let Some(reason) = val.pointer("/delta/stop_reason").and_then(Value::as_str)
                    {
                        finish_reason = reason.to_string();
                    }
                    if let Some(u) = val.get("usage") {
                        apply_anthropic_usage(u, true, &mut usage, &mut cache_evidence);
                    }
                }
                "error" => {
                    let err_type = val
                        .pointer("/error/type")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let msg = val
                        .pointer("/error/message")
                        .or_else(|| val.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or(data);
                    let status = match err_type {
                        "overloaded_error" => 529,
                        "rate_limit_error" => 429,
                        "authentication_error" => 401,
                        "permission_error" => 403,
                        "request_too_large" => 413,
                        "api_error" => 500,
                        _ => 400,
                    };
                    return Err(AiError::ProviderStatus {
                        status,
                        body: if err_type.is_empty() {
                            msg.to_string()
                        } else {
                            format!("[{err_type}] {msg}")
                        },
                    });
                }
                _ => {}
            }
        }
        if eof {
            break;
        }
    }

    let (reasoning, reasoning_signature) = finalize_anthropic_thinking_blocks(&blocks);
    let tool_calls = blocks
        .into_values()
        .filter(|b| b.kind == "tool_use" && !b.name.is_empty())
        .map(|b| {
            let id = if b.id.is_empty() {
                format!("toolu_{}", Uuid::new_v4().simple())
            } else {
                b.id
            };
            let arguments = if b.input_json.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&b.input_json).unwrap_or_else(|_| json!({}))
            };
            let restored_name = if is_claude_oauth {
                from_claude_code_tool_name(&b.name, &req.tools)
            } else {
                b.name
            };
            ToolCallSpec {
                id,
                name: restored_name,
                arguments,
            }
        })
        .collect();

    Ok(CompletionResponse {
        text: full_text,
        reasoning,
        reasoning_signature,
        tool_calls,
        usage,
        finish_reason,
        cache_usage_evidence: cache_evidence,
        serialized_payload: Some(body),
        first_content_at,
    })
}

fn finalize_anthropic_thinking_blocks(
    blocks: &BTreeMap<usize, PartialBlock>,
) -> (Option<String>, Option<String>) {
    let mut visible_parts: Vec<&str> = Vec::new();
    let mut structured: Vec<Value> = Vec::new();
    let mut single_sig: Option<String> = None;
    let mut has_redacted = false;

    for b in blocks.values() {
        if b.kind == "thinking" {
            if !b.thinking.is_empty() {
                visible_parts.push(b.thinking.as_str());
            }
            if !b.thinking.is_empty() || !b.signature.is_empty() {
                single_sig = if !b.signature.is_empty() {
                    Some(b.signature.clone())
                } else {
                    None
                };
                structured.push(json!({
                    "type": "thinking",
                    "thinking": b.thinking,
                    "signature": b.signature,
                }));
            }
        } else if b.kind == "redacted_thinking" && !b.redacted_data.is_empty() {
            has_redacted = true;
            structured.push(json!({
                "type": "redacted_thinking",
                "data": b.redacted_data,
            }));
        }
    }

    let reasoning = if visible_parts.is_empty() {
        None
    } else {
        Some(visible_parts.join("\n\n"))
    };
    let signature = if structured.len() > 1 || has_redacted {
        serde_json::to_string(&structured)
            .ok()
            .map(|s| format!("{THINKING_BLOCKS_SIG_PREFIX}{s}"))
    } else {
        single_sig
    };
    (reasoning, signature)
}

fn parse_non_stream_anthropic(
    val: &Value,
    req: &CompletionRequest,
    is_claude_oauth: bool,
    delta_tx: &DeltaSink<'_>,
    serialized_payload: Value,
) -> Result<CompletionResponse, AiError> {
    if val.get("type").and_then(Value::as_str) == Some("error") || val.get("error").is_some() {
        let err_type = val
            .pointer("/error/type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let msg = val
            .pointer("/error/message")
            .or_else(|| val.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Anthropic error response");
        return Err(AiError::ProviderStatus {
            status: 400,
            body: if err_type.is_empty() {
                msg.to_string()
            } else {
                format!("[{err_type}] {msg}")
            },
        });
    }

    let mut usage = TokenUsage::default();
    let mut cache_evidence = CacheUsageEvidence::unavailable();
    if let Some(u) = val.get("usage") {
        apply_anthropic_usage(u, false, &mut usage, &mut cache_evidence);
    }

    let mut full_text = String::new();
    let mut blocks: BTreeMap<usize, PartialBlock> = BTreeMap::new();
    if let Some(content) = val.get("content").and_then(Value::as_array) {
        for (idx, item) in content.iter().enumerate() {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "text" => {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        if !t.is_empty() {
                            full_text.push_str(t);
                            let _ = delta_tx.send(StreamDelta::Text(t.to_string()));
                        }
                    }
                }
                "thinking" => {
                    let t = item.get("thinking").and_then(Value::as_str).unwrap_or("");
                    let sig = item.get("signature").and_then(Value::as_str).unwrap_or("");
                    if !t.is_empty() {
                        let _ = delta_tx.send(StreamDelta::Reasoning(t.to_string()));
                    }
                    blocks.insert(
                        idx,
                        PartialBlock {
                            kind: "thinking".into(),
                            thinking: t.to_string(),
                            signature: sig.to_string(),
                            ..Default::default()
                        },
                    );
                }
                "redacted_thinking" => {
                    if let Some(d) = item.get("data").and_then(Value::as_str) {
                        blocks.insert(
                            idx,
                            PartialBlock {
                                kind: "redacted_thinking".into(),
                                redacted_data: d.to_string(),
                                ..Default::default()
                            },
                        );
                    }
                }
                "tool_use" => {
                    let id = item.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let input_json = item
                        .get("input")
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "{}".into());
                    blocks.insert(
                        idx,
                        PartialBlock {
                            kind: "tool_use".into(),
                            id,
                            name,
                            input_json,
                            ..Default::default()
                        },
                    );
                }
                _ => {}
            }
        }
    }

    let (reasoning, reasoning_signature) = finalize_anthropic_thinking_blocks(&blocks);
    let tool_calls = blocks
        .into_values()
        .filter(|b| b.kind == "tool_use" && !b.name.is_empty())
        .map(|b| {
            let id = if b.id.is_empty() {
                format!("toolu_{}", Uuid::new_v4().simple())
            } else {
                b.id
            };
            let arguments = serde_json::from_str(&b.input_json).unwrap_or_else(|_| json!({}));
            let restored_name = if is_claude_oauth {
                from_claude_code_tool_name(&b.name, &req.tools)
            } else {
                b.name
            };
            ToolCallSpec {
                id,
                name: restored_name,
                arguments,
            }
        })
        .collect();

    Ok(CompletionResponse {
        text: full_text,
        reasoning,
        reasoning_signature,
        tool_calls,
        usage,
        finish_reason: val
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string(),
        cache_usage_evidence: cache_evidence,
        serialized_payload: Some(serialized_payload),
        first_content_at: Some(Utc::now().timestamp_millis()),
    })
}

fn apply_anthropic_usage(
    u: &Value,
    incremental: bool,
    usage: &mut TokenUsage,
    evidence: &mut CacheUsageEvidence,
) {
    // Guard against third-party Anthropic-compatible gateways that emit 0 placeholders in
    // `message_delta`, which would otherwise wipe out real counts reported in `message_start`.
    if let Some(v) = u.get("input_tokens").and_then(Value::as_u64) {
        if !incremental || v > 0 || usage.input_tokens == 0 {
            usage.input_tokens = v;
        }
    }
    if let Some(v) = u.get("output_tokens").and_then(Value::as_u64) {
        if !incremental || v > 0 || usage.output_tokens == 0 {
            usage.output_tokens = v;
        }
    }
    let read_opt = u.get("cache_read_input_tokens").and_then(Value::as_u64);
    let write_opt = u.get("cache_creation_input_tokens").and_then(Value::as_u64);
    if let Some(v) = read_opt {
        if !incremental || v > 0 || usage.cache_read_tokens == 0 {
            usage.cache_read_tokens = v;
        }
    }
    if let Some(v) = write_opt {
        if !incremental || v > 0 || usage.cache_write_tokens == 0 {
            usage.cache_write_tokens = v;
        }
    }
    evidence.source = "provider_response".into();
    if read_opt.is_some() {
        evidence.read = "reported".into();
    } else if !incremental && evidence.read != "reported" {
        evidence.read = "unknown".into();
    }
    if write_opt.is_some() {
        evidence.write = "reported".into();
    } else if !incremental && evidence.write != "reported" {
        evidence.write = "unknown".into();
    }
}

/// Place up to `max_breakpoints` rolling `cache_control` markers on Anthropic `user` messages:
/// always on the final user message, plus on the penultimate user message when `max_breakpoints >= 2`
/// so multi-tool rounds never fall past Anthropic's 20-block lookback window.
fn apply_anthropic_message_cache_breakpoints(
    messages: &mut [Value],
    cache_control: &Value,
    max_breakpoints: usize,
) {
    if max_breakpoints == 0 || messages.is_empty() {
        return;
    }
    let mut placed = 0usize;
    for msg in messages.iter_mut().rev() {
        if placed >= max_breakpoints {
            break;
        }
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(content_arr) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for block in content_arr.iter_mut().rev() {
                if let Some(obj) = block.as_object_mut() {
                    let btype = obj.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(btype, "text" | "image" | "tool_result") {
                        obj.insert("cache_control".into(), cache_control.clone());
                        placed += 1;
                        break;
                    }
                }
            }
        }
    }
}

/// Only treat a 400/422 error as a `cache_control` rejection when it actually references cache
/// fields or a strict string-only `system` schema — never transient errors like "system overloaded".
fn is_anthropic_cache_control_error(lower_err: &str) -> bool {
    if lower_err.contains("cache_control")
        || lower_err.contains("ephemeral")
        || lower_err.contains("prompt_caching")
        || lower_err.contains("cache breakpoint")
    {
        return true;
    }
    lower_err.contains("system")
        && (lower_err.contains("must be a string")
            || lower_err.contains("expected string")
            || lower_err.contains("should be a string")
            || lower_err.contains("not an array")
            || lower_err.contains("invalid_type"))
}

fn strip_cache_control_ttl(body: &mut Value) -> bool {
    let mut removed = false;
    let mut strip_in_block = |val: &mut Value| {
        if let Some(cc) = val.get_mut("cache_control").and_then(Value::as_object_mut) {
            if cc.remove("ttl").is_some() {
                removed = true;
            }
        }
    };
    if let Some(sys_arr) = body.get_mut("system").and_then(Value::as_array_mut) {
        for blk in sys_arr {
            strip_in_block(blk);
        }
    }
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for t in tools {
            strip_in_block(t);
        }
    }
    if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs {
            if let Some(blocks) = m.get_mut("content").and_then(Value::as_array_mut) {
                for b in blocks {
                    strip_in_block(b);
                }
            }
        }
    }
    removed
}

fn strip_cache_control(body: &mut Value) {
    if let Some(sys_arr) = body.get("system").and_then(Value::as_array) {
        let joined: Vec<&str> = sys_arr
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect();
        body["system"] = json!(joined.join("\n\n"));
    }
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for t in tools {
            if let Some(obj) = t.as_object_mut() {
                obj.remove("cache_control");
            }
        }
    }
    if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs {
            if let Some(blocks) = m.get_mut("content").and_then(Value::as_array_mut) {
                for b in blocks {
                    if let Some(obj) = b.as_object_mut() {
                        obj.remove("cache_control");
                    }
                }
            }
        }
    }
}

fn normalize_tool_call_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() {
        format!("toolu_{}", Uuid::new_v4().simple())
    } else {
        cleaned
    }
}

fn push_or_merge_message(messages: &mut Vec<Value>, role: &str, mut blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut) {
                arr.append(&mut blocks);
                return;
            }
        }
    }
    messages.push(json!({
        "role": role,
        "content": blocks,
    }));
}

fn build_anthropic_messages(
    input: &[ChatMessage],
    is_claude_oauth: bool,
    is_deepseek_account: bool,
) -> Vec<Value> {
    let mut messages: Vec<Value> = Vec::new();
    for msg in input {
        match msg {
            ChatMessage::User { content } => {
                if !content.trim().is_empty() {
                    push_or_merge_message(
                        &mut messages,
                        "user",
                        vec![json!({ "type": "text", "text": content })],
                    );
                }
            }
            ChatMessage::UserWithImages { content, images } => {
                let mut blocks = Vec::new();
                if !content.trim().is_empty() {
                    blocks.push(json!({ "type": "text", "text": content }));
                }
                for img in images {
                    if let Some(cap) = img.caption.as_deref().filter(|s| !s.trim().is_empty()) {
                        blocks.push(json!({ "type": "text", "text": cap }));
                    }
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": img.mime_type,
                            "data": img.base64_data
                        }
                    }));
                }
                push_or_merge_message(&mut messages, "user", blocks);
            }
            ChatMessage::Assistant {
                content,
                reasoning,
                reasoning_signature,
                tool_calls,
            } => {
                let mut blocks = Vec::new();
                if let Some(sig_raw) = reasoning_signature
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    if let Some(json_str) = sig_raw.strip_prefix(THINKING_BLOCKS_SIG_PREFIX) {
                        if let Ok(arr) = serde_json::from_str::<Vec<Value>>(json_str) {
                            for blk in arr {
                                match blk.get("type").and_then(Value::as_str) {
                                    Some("thinking") => {
                                        let t = blk.get("thinking").and_then(Value::as_str).unwrap_or("");
                                        let s = blk.get("signature").and_then(Value::as_str).unwrap_or("");
                                        if !t.trim().is_empty() && !s.trim().is_empty() {
                                            blocks.push(json!({
                                                "type": "thinking",
                                                "thinking": t,
                                                "signature": s,
                                            }));
                                        } else if is_deepseek_account && !tool_calls.is_empty() && !t.trim().is_empty() {
                                            blocks.push(json!({
                                                "type": "thinking",
                                                "thinking": t,
                                            }));
                                        }
                                    }
                                    Some("redacted_thinking") => {
                                        if let Some(d) = blk.get("data").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                                            blocks.push(json!({
                                                "type": "redacted_thinking",
                                                "data": d,
                                            }));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    } else if !sig_raw.starts_with(RESPONSES_REASONING_SIG_PREFIX) {
                        if let Some(r) = reasoning.as_deref().filter(|s| !s.trim().is_empty()) {
                            blocks.push(json!({
                                "type": "thinking",
                                "thinking": r,
                                "signature": sig_raw,
                            }));
                        }
                    }
                } else if is_deepseek_account && !tool_calls.is_empty() {
                    if let Some(r) = reasoning.as_deref().filter(|s| !s.trim().is_empty()) {
                        blocks.push(json!({
                            "type": "thinking",
                            "thinking": r,
                        }));
                    }
                }
                if !content.trim().is_empty() {
                    blocks.push(json!({ "type": "text", "text": content }));
                }
                for tc in tool_calls {
                    let wire_name = if is_claude_oauth {
                        to_claude_code_tool_name(&tc.name)
                    } else {
                        tc.name.clone()
                    };
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": normalize_tool_call_id(&tc.id),
                        "name": wire_name,
                        "input": tc.arguments,
                    }));
                }
                push_or_merge_message(&mut messages, "assistant", blocks);
            }
            ChatMessage::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                let result_text = if content.is_empty() {
                    "(no output)"
                } else {
                    content.as_str()
                };
                push_or_merge_message(
                    &mut messages,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": normalize_tool_call_id(tool_call_id),
                        "content": result_text,
                        "is_error": is_error,
                    })],
                );
            }
        }
    }

    // Anthropic Messages requires conversations to start with a user message.
    while messages
        .first()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        != Some("user")
    {
        if messages.is_empty() {
            break;
        }
        messages.remove(0);
    }

    // Enforce strict tool_use <-> tool_result pairing and ordering across the history.
    let mut sanitized: Vec<Value> = Vec::with_capacity(messages.len());
    let mut idx = 0usize;
    while idx < messages.len() {
        let role = messages[idx]
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let blocks = messages[idx]
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        if role == "user" {
            let prev_tool_use_ids: Vec<String> = sanitized
                .last()
                .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
                .and_then(|m| m.get("content").and_then(Value::as_array))
                .map(|arr| {
                    arr.iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                        .filter_map(|b| b.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let valid_id_set: HashSet<&str> = prev_tool_use_ids.iter().map(String::as_str).collect();
            let mut seen_result_ids: HashSet<String> = HashSet::new();
            let mut tool_results: Vec<Value> = Vec::new();
            let mut other_blocks: Vec<Value> = Vec::new();

            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    let tid = b
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if valid_id_set.contains(tid.as_str()) && seen_result_ids.insert(tid) {
                        tool_results.push(b);
                    } else if let Some(txt) = b.get("content").and_then(Value::as_str) {
                        if !txt.trim().is_empty() {
                            other_blocks.push(json!({ "type": "text", "text": txt }));
                        }
                    }
                } else {
                    other_blocks.push(b);
                }
            }

            // Fill any missing tool_result for tool_use blocks in the preceding assistant turn.
            for expected_id in &prev_tool_use_ids {
                if !seen_result_ids.contains(expected_id) {
                    tool_results.push(json!({
                        "type": "tool_result",
                        "tool_use_id": expected_id,
                        "content": "(tool execution interrupted)",
                        "is_error": true,
                    }));
                }
            }

            tool_results.extend(other_blocks);
            if !tool_results.is_empty() {
                push_or_merge_message(&mut sanitized, "user", tool_results);
            }
        } else if role == "assistant" {
            let tool_use_ids: Vec<String> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                .filter_map(|b| b.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect();
            push_or_merge_message(&mut sanitized, "assistant", blocks);

            // If an assistant message has tool_use blocks and is NOT followed by a user message,
            // append synthetic tool_result blocks so the wire format remains valid.
            let next_is_user = messages
                .get(idx + 1)
                .and_then(|m| m.get("role"))
                .and_then(Value::as_str)
                == Some("user");
            if !tool_use_ids.is_empty() && !next_is_user {
                let synthetic: Vec<Value> = tool_use_ids
                    .into_iter()
                    .map(|tid| {
                        json!({
                            "type": "tool_result",
                            "tool_use_id": tid,
                            "content": "(tool execution interrupted)",
                            "is_error": true,
                        })
                    })
                    .collect();
                push_or_merge_message(&mut sanitized, "user", synthetic);
            }
        }
        idx += 1;
    }

    if sanitized.is_empty() {
        sanitized.push(json!({
            "role": "user",
            "content": [{ "type": "text", "text": " " }],
        }));
    }
    sanitized
}

fn strip_unsigned_thinking_blocks(body: &mut Value) -> bool {
    let mut removed = false;
    if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs {
            if let Some(blocks) = m.get_mut("content").and_then(Value::as_array_mut) {
                let before = blocks.len();
                blocks.retain(|b| {
                    if b.get("type").and_then(Value::as_str) == Some("thinking") {
                        let has_sig = b
                            .get("signature")
                            .and_then(Value::as_str)
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false);
                        has_sig
                    } else {
                        true
                    }
                });
                if blocks.len() != before {
                    removed = true;
                }
            }
        }
    }
    removed
}

fn format_deepseek_error(code: u16, raw_body: &str, token: &str) -> String {
    if code == 401 {
        return "DeepSeek 登录已失效，请退出后重新登录。".to_string();
    }
    if code == 402 {
        return "DeepSeek 开放平台账号余额不足，请前往开放平台充值后重试。".to_string();
    }
    if code == 429 {
        return "DeepSeek 请求过于频繁或触发限流，请稍后重试。".to_string();
    }
    let extracted = serde_json::from_str::<Value>(raw_body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("message"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| raw_body.trim().to_string());
    let mut safe = if !token.is_empty() {
        extracted.replace(token, "[REDACTED]")
    } else {
        extracted
    };
    if safe.to_ascii_lowercase().contains(DEEPSEEK_AUTH_HEADER) {
        safe = "upstream request rejected".to_string();
    }
    let truncated: String = safe.chars().take(300).collect();
    if truncated.is_empty() {
        format!("DeepSeek 请求失败（HTTP {code}），请稍后重试。")
    } else {
        format!("DeepSeek 请求失败（HTTP {code}）：{truncated}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_breakpoints_mark_last_two_user_messages_within_cap() {
        let mut msgs = vec![
            json!({ "role": "user", "content": [{ "type": "text", "text": "turn 1" }] }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "reply 1" }] }),
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "r1" }] }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "reply 2" }] }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "turn 3" }] }),
        ];
        let cc = json!({ "type": "ephemeral", "ttl": "1h" });
        apply_anthropic_message_cache_breakpoints(&mut msgs, &cc, 2);

        assert!(msgs[0]["content"][0].get("cache_control").is_none());
        assert_eq!(msgs[2]["content"][0]["cache_control"], cc);
        assert_eq!(msgs[4]["content"][0]["cache_control"], cc);
    }

    #[test]
    fn cache_control_error_classifier_ignores_transient_system_errors() {
        assert!(!is_anthropic_cache_control_error("internal system error, please retry"));
        assert!(!is_anthropic_cache_control_error("system overloaded"));
        assert!(is_anthropic_cache_control_error("extra inputs are not permitted: cache_control"));
        assert!(is_anthropic_cache_control_error("invalid_request_error: system must be a string"));
    }

    #[test]
    fn strip_cache_control_ttl_keeps_5m_ephemeral_marker() {
        let mut body = json!({
            "system": [{ "type": "text", "text": "sys", "cache_control": { "type": "ephemeral", "ttl": "1h" } }],
            "tools": [{ "name": "read", "cache_control": { "type": "ephemeral", "ttl": "1h" } }],
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "hi", "cache_control": { "type": "ephemeral", "ttl": "1h" } }] }]
        });
        assert!(strip_cache_control_ttl(&mut body));
        assert_eq!(body["system"][0]["cache_control"], json!({ "type": "ephemeral" }));
        assert_eq!(body["tools"][0]["cache_control"], json!({ "type": "ephemeral" }));
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], json!({ "type": "ephemeral" }));
        assert!(!strip_cache_control_ttl(&mut body));
    }
}
