use chrono::Utc;
use futures::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wuming_protocol::{CacheUsageEvidence, TokenUsage, ToolCallSpec};

use crate::official::OfficialAuth;
use crate::{
    clamp_prompt_cache_key, resolve_cache_retention_from_env, AiError, CacheRetention, ChatMessage,
    CompletionRequest, CompletionResponse, DeltaSink, EndpointFieldCache, SseLineBuffer,
    StreamDelta,
};

const RESPONSES_REASONING_SIG_PREFIX: &str = "wuming-responses-reasoning:v1:";

#[derive(Default)]
struct PartialFnCall {
    call_id: String,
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
    let is_codex = matches!(req.official_auth, Some(OfficialAuth::OpenAiCodex { .. }));
    let is_xai_oauth = matches!(req.official_auth, Some(OfficialAuth::XaiOAuth { .. }));

    let endpoint = if is_codex {
        let base = req.model.base_url.trim_end_matches('/');
        let resolved = if base.ends_with("/codex/responses") {
            base.to_string()
        } else if base.ends_with("/codex") {
            format!("{base}/responses")
        } else {
            format!("{base}/codex/responses")
        };
        let parsed = url::Url::parse(&resolved)
            .map_err(|_| AiError::InvalidResponse("Invalid ChatGPT Codex endpoint".into()))?;
        if parsed.scheme() != "https"
            || parsed.host_str() != Some("chatgpt.com")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(AiError::InvalidResponse(
                "ChatGPT OAuth token cannot be sent to custom endpoints".into(),
            ));
        }
        resolved
    } else if is_xai_oauth {
        let resolved = format!("{}/responses", req.model.base_url.trim_end_matches('/'));
        let parsed = url::Url::parse(&resolved)
            .map_err(|_| AiError::InvalidResponse("Invalid xAI endpoint".into()))?;
        if parsed.scheme() != "https"
            || parsed.host_str() != Some("api.x.ai")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(AiError::InvalidResponse(
                "xAI OAuth token cannot be sent to custom endpoints".into(),
            ));
        }
        resolved
    } else {
        let api_key = req
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if api_key.is_none() && !crate::is_loopback_base_url(&req.model.base_url) {
            return Err(AiError::MissingApiKey(req.model.name.clone()));
        }
        format!("{}/responses", req.model.base_url.trim_end_matches('/'))
    };

    let sanitized_messages = crate::sanitize_chat_messages(&req.messages);
    let mut input_items = Vec::new();
    for msg in &sanitized_messages {
        match msg {
            ChatMessage::User { content } => {
                input_items.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": content }],
                }));
            }
            ChatMessage::UserWithImages { content, images } => {
                let mut parts = Vec::new();
                if !content.is_empty() {
                    parts.push(json!({ "type": "input_text", "text": content }));
                }
                for img in images {
                    if let Some(cap) = img.caption.as_deref().filter(|s| !s.trim().is_empty()) {
                        parts.push(json!({ "type": "input_text", "text": cap }));
                    }
                    let mut img_obj = serde_json::Map::new();
                    img_obj.insert("type".into(), json!("input_image"));
                    img_obj.insert(
                        "image_url".into(),
                        json!(format!("data:{};base64,{}", img.mime_type, img.base64_data)),
                    );
                    if let Some(det) = img.detail.as_deref().filter(|s| !s.trim().is_empty()) {
                        img_obj.insert("detail".into(), json!(det));
                    }
                    parts.push(Value::Object(img_obj));
                }
                input_items.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": parts,
                }));
            }
            ChatMessage::Assistant {
                content,
                reasoning_signature,
                tool_calls,
                ..
            } => {
                if let Some(sig) = reasoning_signature
                    .as_deref()
                    .and_then(|s| s.strip_prefix(RESPONSES_REASONING_SIG_PREFIX))
                {
                    if let Ok(items) = serde_json::from_str::<Vec<Value>>(sig) {
                        for item in items {
                            if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                                input_items.push(item);
                            }
                        }
                    }
                }
                if !content.is_empty() {
                    input_items.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": content }],
                    }));
                }
                for tc in tool_calls {
                    input_items.push(json!({
                        "type": "function_call",
                        "call_id": tc.id,
                        "name": tc.name,
                        "arguments": serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".into()),
                    }));
                }
            }
            ChatMessage::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                input_items.push(json!({
                    "type": "function_call_output",
                    "call_id": tool_call_id,
                    "output": content,
                }));
            }
        }
    }

    let mut body = if is_codex {
        let instructions = if req.system_prompt.trim().is_empty() {
            "You are a helpful assistant."
        } else {
            req.system_prompt.as_str()
        };
        json!({
            "model": req.model.model_id,
            "store": false,
            "stream": true,
            "instructions": instructions,
            "input": input_items,
            "text": { "verbosity": "medium" },
            "include": ["reasoning.encrypted_content"],
            "tool_choice": "auto",
            "parallel_tool_calls": true,
        })
    } else {
        let mut b = json!({
            "model": req.model.model_id,
            "input": input_items,
            "max_output_tokens": req.model.max_output_tokens,
            "stream": true,
        });
        if !req.system_prompt.trim().is_empty() {
            b["instructions"] = json!(req.system_prompt);
        }
        b
    };
    if !is_codex {
        if let Some(temp) = req.temperature {
            if !field_cache.is_rejected(&req.model, "temperature") {
                body["temperature"] = json!(temp);
            }
        }
    }
    let retention = resolve_cache_retention_from_env();
    let base_lower = req.model.base_url.to_ascii_lowercase();
    let is_xai_endpoint = is_xai_oauth || base_lower.contains("api.x.ai");
    let is_openrouter = base_lower.contains("openrouter.ai");
    let is_openai_official = base_lower.contains("api.openai.com");
    if req.thinking_level != wuming_protocol::ThinkingLevel::Off
        && !field_cache.is_rejected(&req.model, "reasoning")
    {
        if is_codex {
            body["reasoning"] = json!({
                "effort": req.thinking_level.as_str(),
                "summary": "auto"
            });
        } else {
            body["reasoning"] = json!({ "effort": req.thinking_level.as_str() });
            if is_xai_endpoint || is_openai_official {
                body["include"] = json!(["reasoning.encrypted_content"]);
            }
        }
    }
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
        if !is_xai_endpoint && !field_cache.is_rejected(&req.model, "prompt_cache_key") {
            body["prompt_cache_key"] = json!(sid);
        }
    }
    if retention == CacheRetention::Long
        && !is_xai_endpoint
        && !is_codex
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
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }

    let build_req = |payload: &Value| {
        let mut builder = http
            .post(&endpoint)
            .header("content-type", "application/json");
        match &req.official_auth {
            Some(OfficialAuth::OpenAiCodex {
                access_token,
                account_id,
            }) => {
                builder = builder
                    .bearer_auth(access_token)
                    .header("chatgpt-account-id", account_id.as_str())
                    .header("originator", "pi")
                    .header("OpenAI-Beta", "responses=experimental")
                    .header("accept", "text/event-stream");
            }
            Some(OfficialAuth::XaiOAuth { access_token }) => {
                builder = builder.bearer_auth(access_token);
            }
            _ => {
                if let Some(key) = req
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    builder = builder.bearer_auth(key);
                }
            }
        }
        // Session affinity headers improve prompt-cache sticky routing across replicas.
        if let Some(ref conv) = clamped_session_id {
            if is_xai_endpoint {
                builder = builder.header("x-grok-conv-id", conv.as_str());
            } else if is_openrouter {
                builder = builder.header("x-session-id", conv.as_str());
            } else if is_codex || is_openai_official {
                builder = builder
                    .header("session_id", conv.as_str())
                    .header("x-client-request-id", conv.as_str());
            }
        }
        builder.json(payload)
    };

    let mut response = tokio::select! {
        _ = cancel.cancelled() => return Err(AiError::Cancelled),
        res = build_req(&body).send() => res?,
    };

    let mut pending_rejects: Vec<&'static str> = Vec::new();
    for _ in 0..3 {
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
            if (lower_err.contains("prompt_cache_retention") || lower_err.contains("24h"))
                && obj.remove("prompt_cache_retention").is_some()
            {
                pending_rejects.push("prompt_cache_retention");
                stripped_any = true;
            }
            if lower_err.contains("prompt_cache_key") && obj.remove("prompt_cache_key").is_some() {
                pending_rejects.push("prompt_cache_key");
                stripped_any = true;
            }
            if lower_err.contains("reasoning") && obj.remove("reasoning").is_some() {
                pending_rejects.push("reasoning");
                stripped_any = true;
            }
            if lower_err.contains("temperature") && obj.remove("temperature").is_some() {
                pending_rejects.push("temperature");
                stripped_any = true;
            }
            if !stripped_any
                && (lower_err.contains("unknown")
                    || lower_err.contains("unrecognized")
                    || lower_err.contains("unsupported")
                    || lower_err.contains("extra"))
            {
                if obj.remove("prompt_cache_retention").is_some() {
                    pending_rejects.push("prompt_cache_retention");
                    stripped_any = true;
                } else if obj.remove("prompt_cache_key").is_some() {
                    pending_rejects.push("prompt_cache_key");
                    stripped_any = true;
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
        return parse_non_stream_responses(&json_body, delta_tx, body);
    }

    let mut stream = response.bytes_stream();
    let mut line_buf = SseLineBuffer::new();
    let mut full_text = String::new();
    let mut full_reasoning = String::new();
    let mut encrypted_reasoning_items: Vec<Value> = Vec::new();
    let mut fn_calls: HashMap<String, PartialFnCall> = HashMap::new();
    let mut fn_order: Vec<String> = Vec::new();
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

            let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "response.output_text.delta" => {
                    if let Some(d) = val.get("delta").and_then(Value::as_str) {
                        if !d.is_empty() {
                            if first_content_at.is_none() {
                                first_content_at = Some(Utc::now().timestamp_millis());
                            }
                            full_text.push_str(d);
                            let _ = delta_tx.send(StreamDelta::Text(d.to_string()));
                        }
                    }
                }
                "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                    if let Some(d) = val.get("delta").and_then(Value::as_str) {
                        if !d.is_empty() {
                            if first_content_at.is_none() {
                                first_content_at = Some(Utc::now().timestamp_millis());
                            }
                            full_reasoning.push_str(d);
                            let _ = delta_tx.send(StreamDelta::Reasoning(d.to_string()));
                        }
                    }
                }
                "response.output_item.added" => {
                    if let Some(item) = val.get("item") {
                        if item.get("type").and_then(Value::as_str) == Some("function_call") {
                            if first_content_at.is_none() {
                                first_content_at = Some(Utc::now().timestamp_millis());
                            }
                            let item_id = item
                                .get("id")
                                .and_then(Value::as_str)
                                .or_else(|| item.get("call_id").and_then(Value::as_str))
                                .unwrap_or("")
                                .to_string();
                            let call_id = item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or(&item_id)
                                .to_string();
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let args = item
                                .get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if !item_id.is_empty() {
                                if !fn_calls.contains_key(&item_id) {
                                    fn_order.push(item_id.clone());
                                }
                                fn_calls.insert(
                                    item_id,
                                    PartialFnCall {
                                        call_id,
                                        name,
                                        arguments_raw: args,
                                    },
                                );
                            }
                        }
                    }
                }
                "response.function_call_arguments.delta" => {
                    let item_id = val.get("item_id").and_then(Value::as_str).unwrap_or("");
                    if let Some(d) = val.get("delta").and_then(Value::as_str) {
                        if let Some(entry) = fn_calls.get_mut(item_id) {
                            entry.arguments_raw.push_str(d);
                        }
                    }
                }
                "response.output_item.done" => {
                    if let Some(item) = val.get("item") {
                        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                        if item_type == "reasoning"
                            && item
                                .get("encrypted_content")
                                .and_then(Value::as_str)
                                .map(|s| !s.is_empty())
                                .unwrap_or(false)
                        {
                            encrypted_reasoning_items.push(item.clone());
                        } else if item_type == "function_call" {
                            let item_id = item
                                .get("id")
                                .and_then(Value::as_str)
                                .or_else(|| item.get("call_id").and_then(Value::as_str))
                                .unwrap_or("")
                                .to_string();
                            if !item_id.is_empty() {
                                let entry = fn_calls.entry(item_id.clone()).or_insert_with(|| {
                                    fn_order.push(item_id.clone());
                                    PartialFnCall::default()
                                });
                                if let Some(cid) = item.get("call_id").and_then(Value::as_str) {
                                    if !cid.is_empty() {
                                        entry.call_id = cid.to_string();
                                    }
                                }
                                if let Some(n) = item.get("name").and_then(Value::as_str) {
                                    if !n.is_empty() {
                                        entry.name = n.to_string();
                                    }
                                }
                                if let Some(a) = item.get("arguments").and_then(Value::as_str) {
                                    if !a.is_empty() {
                                        entry.arguments_raw = a.to_string();
                                    }
                                }
                            }
                        }
                    }
                }
                "response.completed" | "response.done" | "response.incomplete" => {
                    if let Some(r) = val.get("response") {
                        if let Some(u) = r.get("usage").filter(|v| v.is_object() && has_responses_usage_metrics(v)) {
                            extract_responses_usage(u, &mut usage, &mut cache_evidence);
                        }
                        if let Some(st) = r.get("status").and_then(Value::as_str) {
                            finish_reason = st.to_string();
                        }
                    }
                }
                "response.failed" => {
                    let code = val
                        .pointer("/response/error/code")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let msg = val
                        .pointer("/response/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Responses request failed");
                    let full = if code.is_empty() {
                        msg.to_string()
                    } else {
                        format!("[{code}] {msg}")
                    };
                    return Err(AiError::ProviderStatus {
                        status: 400,
                        body: full,
                    });
                }
                "error" => {
                    let code = val
                        .pointer("/error/code")
                        .or_else(|| val.get("code"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let msg = val
                        .pointer("/error/message")
                        .or_else(|| val.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("Responses stream error");
                    let full = if code.is_empty() {
                        msg.to_string()
                    } else {
                        format!("[{code}] {msg}")
                    };
                    return Err(AiError::ProviderStatus {
                        status: 400,
                        body: full,
                    });
                }
                _ => {}
            }
        }
        if eof {
            break;
        }
    }

    let tool_calls: Vec<ToolCallSpec> = fn_order
        .into_iter()
        .filter_map(|id| fn_calls.remove(&id))
        .filter(|c| !c.name.is_empty())
        .map(|c| {
            let call_id = if c.call_id.is_empty() {
                format!("call_{}", Uuid::new_v4().simple())
            } else {
                c.call_id
            };
            let arguments = if c.arguments_raw.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&c.arguments_raw).unwrap_or_else(|_| json!({}))
            };
            ToolCallSpec {
                id: call_id,
                name: c.name,
                arguments,
            }
        })
        .collect();

    let reasoning_signature = if encrypted_reasoning_items.is_empty() {
        None
    } else {
        serde_json::to_string(&encrypted_reasoning_items)
            .ok()
            .map(|s| format!("{RESPONSES_REASONING_SIG_PREFIX}{s}"))
    };

    Ok(CompletionResponse {
        text: full_text,
        reasoning: if full_reasoning.is_empty() {
            None
        } else {
            Some(full_reasoning)
        },
        reasoning_signature,
        tool_calls,
        usage,
        finish_reason,
        cache_usage_evidence: cache_evidence,
        serialized_payload: Some(body),
        first_content_at,
    })
}

fn parse_non_stream_responses(
    val: &Value,
    delta_tx: &DeltaSink<'_>,
    serialized_payload: Value,
) -> Result<CompletionResponse, AiError> {
    let mut usage = TokenUsage::default();
    let mut cache_evidence = CacheUsageEvidence::unavailable();
    if let Some(u) = val.get("usage").filter(|v| v.is_object() && has_responses_usage_metrics(v)) {
        extract_responses_usage(u, &mut usage, &mut cache_evidence);
    }

    let mut text = String::new();
    let mut tool_calls = Vec::new();
    if let Some(out_arr) = val.get("output").and_then(Value::as_array) {
        for item in out_arr {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "message" => {
                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                        for p in parts {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                text.push_str(t);
                            }
                        }
                    }
                }
                "function_call" => {
                    let id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple()));
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let raw = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}");
                    let arguments = serde_json::from_str(raw).unwrap_or_else(|_| json!({}));
                    if !name.is_empty() {
                        tool_calls.push(ToolCallSpec {
                            id,
                            name,
                            arguments,
                        });
                    }
                }
                _ => {}
            }
        }
    }
    if text.is_empty() {
        if let Some(t) = val.get("output_text").and_then(Value::as_str) {
            text.push_str(t);
        }
    }
    if !text.is_empty() {
        let _ = delta_tx.send(StreamDelta::Text(text.clone()));
    }

    Ok(CompletionResponse {
        text,
        reasoning: None,
        reasoning_signature: None,
        tool_calls,
        usage,
        finish_reason: val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed")
            .to_string(),
        cache_usage_evidence: cache_evidence,
        serialized_payload: Some(serialized_payload),
        first_content_at: Some(Utc::now().timestamp_millis()),
    })
}

fn extract_responses_cache_read(u: &Value) -> Option<u64> {
    u.pointer("/input_tokens_details/cached_tokens")
        .or_else(|| u.pointer("/prompt_tokens_details/cached_tokens"))
        .or_else(|| u.get("cache_read_input_tokens"))
        .and_then(Value::as_u64)
}

fn extract_responses_cache_write(u: &Value) -> Option<u64> {
    u.pointer("/input_tokens_details/cache_write_tokens")
        .or_else(|| u.pointer("/input_tokens_details/cache_creation_tokens"))
        .or_else(|| u.pointer("/prompt_tokens_details/cache_write_tokens"))
        .or_else(|| u.get("cache_creation_input_tokens"))
        .and_then(Value::as_u64)
}

fn has_responses_usage_metrics(u: &Value) -> bool {
    u.get("input_tokens").and_then(Value::as_u64).is_some()
        || u.get("output_tokens").and_then(Value::as_u64).is_some()
        || u.get("total_tokens").and_then(Value::as_u64).is_some()
        || extract_responses_cache_read(u).is_some()
        || extract_responses_cache_write(u).is_some()
}

fn extract_responses_usage(u: &Value, usage: &mut TokenUsage, evidence: &mut CacheUsageEvidence) {
    let input_tokens = u.get("input_tokens").and_then(Value::as_u64);
    if let Some(v) = u.get("output_tokens").and_then(Value::as_u64) {
        usage.output_tokens = v;
    }
    let cache_read_opt = extract_responses_cache_read(u);
    let cache_write_opt = extract_responses_cache_write(u);
    let cache_read = cache_read_opt.unwrap_or(0);
    let cache_write = cache_write_opt.unwrap_or(0);
    if let Some(inp) = input_tokens {
        usage.input_tokens = inp.saturating_sub(cache_read.saturating_add(cache_write));
        usage.cache_read_tokens = cache_read;
        usage.cache_write_tokens = cache_write;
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
