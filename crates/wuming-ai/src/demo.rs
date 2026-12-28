use chrono::Utc;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wuming_protocol::{CacheUsageEvidence, TokenUsage, ToolCallSpec};

use crate::{AiError, ChatMessage, CompletionRequest, CompletionResponse, DeltaSink, StreamDelta};

fn build_demo_payload(req: &CompletionRequest) -> Value {
    let mut messages = Vec::new();
    if !req.system_prompt.trim().is_empty() {
        messages.push(json!({ "role": "system", "content": req.system_prompt }));
    }
    for msg in &req.messages {
        match msg {
            ChatMessage::User { content } | ChatMessage::UserWithImages { content, .. } => {
                messages.push(json!({ "role": "user", "content": content }));
            }
            ChatMessage::Assistant { content, .. } => {
                messages.push(json!({ "role": "assistant", "content": content }));
            }
            ChatMessage::ToolResult { content, .. } => {
                messages.push(json!({ "role": "tool", "content": content }));
            }
        }
    }
    json!({
        "model": req.model.model_id,
        "messages": messages,
        "tools": req.tools.iter().map(|t| json!({ "name": t.name, "description": t.description })).collect::<Vec<_>>(),
    })
}

fn demo_usage(req: &CompletionRequest, output_tokens: u64) -> TokenUsage {
    let sys_tokens = (req.system_prompt.len() as u64 / 3).max(60);
    let msg_tokens: u64 = req
        .messages
        .iter()
        .map(|m| match m {
            ChatMessage::User { content } | ChatMessage::UserWithImages { content, .. } => {
                (content.len() as u64 / 3).max(12)
            }
            ChatMessage::Assistant { content, .. } => (content.len() as u64 / 3).max(12),
            ChatMessage::ToolResult { content, .. } => (content.len() as u64 / 3).max(16),
        })
        .sum();
    if req.messages.len() <= 1 {
        TokenUsage {
            input_tokens: msg_tokens,
            output_tokens,
            cache_read_tokens: 0,
            cache_write_tokens: sys_tokens,
        }
    } else {
        let cached = sys_tokens + (msg_tokens * 3) / 4;
        let fresh = msg_tokens.saturating_sub((msg_tokens * 3) / 4).max(12);
        TokenUsage {
            input_tokens: fresh,
            output_tokens,
            cache_read_tokens: cached,
            cache_write_tokens: 0,
        }
    }
}

pub async fn complete_stream(
    req: &CompletionRequest,
    delta_tx: &DeltaSink<'_>,
    cancel: CancellationToken,
) -> Result<CompletionResponse, AiError> {
    if cancel.is_cancelled() {
        return Err(AiError::Cancelled);
    }

    let now_ms = Utc::now().timestamp_millis();
    let payload = build_demo_payload(req);
    let evidence = CacheUsageEvidence::reported(true, true);

    // If the last message is already a tool result, summarize what we observed.
    if let Some(ChatMessage::ToolResult {
        tool_name,
        content,
        is_error,
        ..
    }) = req.messages.last()
    {
        let status_note = if *is_error { "执行报错" } else { "执行成功" };
        let preview: String = content.chars().take(600).collect();
        let reply = format!(
            "【免密钥演示模式】我刚刚调用了本地工具 `{tool_name}`（{status_note}），拿到的结果摘要如下：\n\n```\n{preview}\n```\n\n提示：当前使用的是内置演示模型；请点击界面左下角「设置 → 模型」添加你自己的大模型（支持 DeepSeek、OpenAI、Claude 等）即可开启完整能力。"
        );
        let _ = delta_tx.send(StreamDelta::Text(reply.clone()));
        return Ok(CompletionResponse {
            text: reply,
            reasoning: None,
            reasoning_signature: None,
            tool_calls: vec![],
            usage: demo_usage(req, 95),
            finish_reason: "stop".into(),
            cache_usage_evidence: evidence,
            serialized_payload: Some(payload),
            first_content_at: Some(now_ms),
        });
    }

    let last_user = req
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            ChatMessage::User { content } | ChatMessage::UserWithImages { content, .. } => {
                Some(content.as_str())
            }
            _ => None,
        })
        .unwrap_or("");

    let lower = last_user.to_ascii_lowercase();
    if !req.tools.is_empty()
        && (lower.contains("文件")
            || lower.contains("目录")
            || lower.contains("list")
            || lower.contains("查看")
            || lower.contains("项目"))
    {
        let thought = "先列出当前工作区目录结构，确认项目文件情况。";
        let _ = delta_tx.send(StreamDelta::Reasoning(thought.into()));
        return Ok(CompletionResponse {
            text: String::new(),
            reasoning: Some(thought.into()),
            reasoning_signature: None,
            tool_calls: vec![ToolCallSpec {
                id: format!("demo_call_{}", Uuid::new_v4().simple()),
                name: "list_files".into(),
                arguments: json!({ "path": ".", "max_depth": 2 }),
            }],
            usage: demo_usage(req, 40),
            finish_reason: "tool_calls".into(),
            cache_usage_evidence: evidence,
            serialized_payload: Some(payload),
            first_content_at: Some(now_ms),
        });
    }

    let reply = format!(
        "【免密钥演示模式已就绪】已收到你的消息：「{last_user}」。\n你可以先试试对我说「查看项目文件」体验工具调用；如需开启完整 AI 能力，请点击界面左下角「设置 → 模型」配置你的大模型 API Key。"
    );
    let _ = delta_tx.send(StreamDelta::Text(reply.clone()));

    Ok(CompletionResponse {
        text: reply,
        reasoning: None,
        reasoning_signature: None,
        tool_calls: vec![],
        usage: demo_usage(req, 70),
        finish_reason: "stop".into(),
        cache_usage_evidence: evidence,
        serialized_payload: Some(payload),
        first_content_at: Some(now_ms),
    })
}
