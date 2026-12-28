use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use thiserror::Error;
use wuming_protocol::{
    MemoryLifecycle, PromptCacheDiagnostic, SessionMemory, TranscriptItem, TranscriptRole,
};

pub const ALLOWED_WORKSPACE_CONTEXT_FILES: &[&str] = &[
    "AGENTS.md",
    ".wuming/context.md",
    "README.md",
];
pub const MAX_CONTEXT_FILE_BYTES: usize = 64 * 1024;
pub const MAX_RETAINED_MEMORIES: usize = 20;

#[derive(Debug, Error)]
pub enum ContextError {
    #[error("required context fragment '{0}' exceeds available token budget")]
    RequiredBudgetExceeded(String),
    #[error("workspace policy file escape rejected: {0}")]
    PathEscape(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheScope {
    Stable,
    Session,
    Turn,
}

impl CacheScope {
    pub fn render_order(self) -> u8 {
        match self {
            CacheScope::Stable => 0,
            CacheScope::Session => 1,
            CacheScope::Turn => 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextFragmentInput {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub body: String,
    pub required: bool,
    pub priority: u32,
    pub cache_scope: CacheScope,
    pub allow_truncate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextFragmentSummary {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub content_hash: String,
    pub rendered_tokens: usize,
    pub cache_scope: CacheScope,
    pub truncated: bool,
    pub omitted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextPlan {
    pub plan_digest: String,
    pub cache_prefix_digest: String,
    pub available_budget_tokens: usize,
    pub used_tokens: usize,
    pub selected_count: usize,
    pub omitted_count: usize,
    pub fragments: Vec<ContextFragmentSummary>,
    #[serde(skip_serializing)]
    pub assembled_prompt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookPoint {
    BeforeExecute,
    AfterExecute,
    OnError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookMode {
    Enforce,
    Observe,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookAuditEntry {
    pub hook_id: String,
    pub point: HookPoint,
    pub mode: HookMode,
    pub outcome: String,
    pub duration_ms: u64,
    pub timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityPlan {
    pub digest: String,
    pub tool_names: Vec<String>,
    pub skill_ids: Vec<String>,
    pub mcp_server_ids: Vec<String>,
    pub hook_ids: Vec<String>,
}

pub fn build_capability_plan(
    mut tool_names: Vec<String>,
    mut skill_ids: Vec<String>,
    mut mcp_server_ids: Vec<String>,
    mut hook_ids: Vec<String>,
    policy_context: &str,
) -> CapabilityPlan {
    tool_names.sort();
    tool_names.dedup();
    skill_ids.sort();
    skill_ids.dedup();
    mcp_server_ids.sort();
    mcp_server_ids.dedup();
    hook_ids.sort();
    hook_ids.dedup();

    let canonical = serde_json::json!({
        "tools": tool_names,
        "skills": skill_ids,
        "mcp": mcp_server_ids,
        "hooks": hook_ids,
        "policy": policy_context,
    });
    let digest = sha256_hex(&canonical.to_string());
    CapabilityPlan {
        digest,
        tool_names,
        skill_ids,
        mcp_server_ids,
        hook_ids,
    }
}

/// CJK-aware lightweight token estimator (~1 token/char for CJK/non-ASCII, ~4 chars/token for ASCII).
/// Uses conservative CJK weighting so Chinese prompts do not underestimate context usage.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_chars = 0usize;
    let mut non_ascii_chars = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    let ascii_toks = (ascii_chars + 3) / 4;
    let cjk_toks = non_ascii_chars;
    (ascii_toks + cjk_toks).max(1)
}

pub fn load_workspace_context_fragments(
    workspace_root: &Path,
) -> Result<Vec<ContextFragmentInput>, ContextError> {
    let canonical_root = dunce::canonicalize(workspace_root)?;
    let mut out = Vec::new();
    for (idx, rel) in ALLOWED_WORKSPACE_CONTEXT_FILES.iter().enumerate() {
        let candidate = canonical_root.join(rel);
        if !candidate.exists() {
            continue;
        }
        let canonical = dunce::canonicalize(&candidate)?;
        if !canonical.starts_with(&canonical_root) {
            return Err(ContextError::PathEscape(rel.to_string()));
        }
        let bytes = fs::read(&canonical)?;
        let truncated_at_load = bytes.len() > MAX_CONTEXT_FILE_BYTES;
        let bounded = if truncated_at_load {
            &bytes[..MAX_CONTEXT_FILE_BYTES]
        } else {
            &bytes[..]
        };
        let mut body = String::from_utf8_lossy(bounded).to_string();
        if body.trim().is_empty() {
            continue;
        }
        if truncated_at_load {
            body.push_str(
                "\n\n[注：该工作区文档超过 64 KiB 上限，仅自动加载前段；如需后段再按行号读取]",
            );
        }
        out.push(ContextFragmentInput {
            id: format!("ws_doc_{idx}"),
            kind: "workspace_doc".into(),
            source: (*rel).into(),
            body,
            required: false,
            priority: 60u32.saturating_sub(idx as u32 * 10),
            cache_scope: CacheScope::Session,
            allow_truncate: true,
        });
    }
    Ok(out)
}

pub fn assemble_context(
    mut inputs: Vec<ContextFragmentInput>,
    available_budget_tokens: usize,
) -> Result<ContextPlan, ContextError> {
    // 1. Selection order: required first, then higher priority, then more stable scope, then id.
    inputs.sort_by(|a, b| {
        b.required
            .cmp(&a.required)
            .then_with(|| b.priority.cmp(&a.priority))
            .then_with(|| a.cache_scope.render_order().cmp(&b.cache_scope.render_order()))
            .then_with(|| a.id.cmp(&b.id))
    });

    struct SelectedSection {
        cache_scope: CacheScope,
        required: bool,
        priority: u32,
        id: String,
        rendered: String,
    }

    let mut used = 0usize;
    let mut selected_count = 0usize;
    let mut omitted_count = 0usize;
    let mut summaries = Vec::with_capacity(inputs.len());
    let mut selected_sections: Vec<SelectedSection> = Vec::with_capacity(inputs.len());
    let mut stable_hasher = Sha256::new();
    let mut plan_hasher = Sha256::new();

    for frag in inputs {
        let content_hash = sha256_hex(&frag.body);
        let full_tokens = estimate_tokens(&frag.body);
        let remaining = available_budget_tokens.saturating_sub(used);

        if full_tokens <= remaining {
            used += full_tokens;
            selected_count += 1;
            if frag.cache_scope == CacheScope::Stable {
                stable_hasher.update(content_hash.as_bytes());
            }
            plan_hasher.update(format!("{}:{}:full;", frag.id, content_hash).as_bytes());
            let header = if frag.kind == "workspace_doc" {
                format!("[Context: {} (已自动加载，无需重复读取)]", frag.source)
            } else {
                format!("[Context: {}]", frag.source)
            };
            selected_sections.push(SelectedSection {
                cache_scope: frag.cache_scope,
                required: frag.required,
                priority: frag.priority,
                id: frag.id.clone(),
                rendered: format!("{header}\n{}", frag.body),
            });
            summaries.push(ContextFragmentSummary {
                id: frag.id,
                kind: frag.kind,
                source: frag.source,
                content_hash,
                rendered_tokens: full_tokens,
                cache_scope: frag.cache_scope,
                truncated: false,
                omitted: false,
            });
        } else if frag.allow_truncate && remaining >= 64 {
            let approx_chars = remaining * 2;
            let truncated_body: String = frag.body.chars().take(approx_chars).collect();
            let rendered_tokens = estimate_tokens(&truncated_body);
            used += rendered_tokens;
            selected_count += 1;
            let trunc_hash = sha256_hex(&truncated_body);
            if frag.cache_scope == CacheScope::Stable {
                stable_hasher.update(trunc_hash.as_bytes());
            }
            plan_hasher.update(format!("{}:{}:trunc;", frag.id, trunc_hash).as_bytes());
            selected_sections.push(SelectedSection {
                cache_scope: frag.cache_scope,
                required: frag.required,
                priority: frag.priority,
                id: frag.id.clone(),
                rendered: format!("[Context: {} (truncated)]\n{}...", frag.source, truncated_body),
            });
            summaries.push(ContextFragmentSummary {
                id: frag.id,
                kind: frag.kind,
                source: frag.source,
                content_hash: trunc_hash,
                rendered_tokens,
                cache_scope: frag.cache_scope,
                truncated: true,
                omitted: false,
            });
        } else if frag.required {
            return Err(ContextError::RequiredBudgetExceeded(frag.id));
        } else {
            omitted_count += 1;
            plan_hasher.update(format!("{}:omitted;", frag.id).as_bytes());
            summaries.push(ContextFragmentSummary {
                id: frag.id,
                kind: frag.kind,
                source: frag.source,
                content_hash,
                rendered_tokens: 0,
                cache_scope: frag.cache_scope,
                truncated: false,
                omitted: true,
            });
        }
    }

    // 2. Render order: strictly Stable -> Session -> Turn so volatile fragments never precede
    //    static instructions and invalidate the entire reusable prompt-cache prefix.
    selected_sections.sort_by(|a, b| {
        a.cache_scope
            .render_order()
            .cmp(&b.cache_scope.render_order())
            .then_with(|| b.required.cmp(&a.required))
            .then_with(|| b.priority.cmp(&a.priority))
            .then_with(|| a.id.cmp(&b.id))
    });
    let assembled_sections: Vec<String> = selected_sections.into_iter().map(|s| s.rendered).collect();

    Ok(ContextPlan {
        plan_digest: hex::encode(plan_hasher.finalize()),
        cache_prefix_digest: hex::encode(stable_hasher.finalize()),
        available_budget_tokens,
        used_tokens: used,
        selected_count,
        omitted_count,
        fragments: summaries,
        assembled_prompt: assembled_sections.join("\n\n---\n\n"),
    })
}

pub fn build_compaction_summary(items: &[TranscriptItem], max_chars: usize) -> (String, String, i64, i64) {
    let first_seq = items.first().map(|i| i.seq).unwrap_or(0);
    let last_seq = items.last().map(|i| i.seq).unwrap_or(0);
    let summary = build_structured_fallback_summary(None, items, None, max_chars);
    let digest = sha256_hex(&format!("{first_seq}:{last_seq}:{summary}"));
    (summary, digest, first_seq, last_seq)
}

/// Estimate tokens for a full transcript item including content, reasoning, tool calls, and
/// attached user images so multi-turn multimodal histories trigger compaction accurately.
pub fn estimate_transcript_item_tokens(item: &TranscriptItem) -> usize {
    let mut total = estimate_tokens(&item.content);
    if let Some(ref ctx) = item.prompt_context {
        total += estimate_tokens(ctx);
    }
    if let Some(ref r) = item.reasoning {
        total += estimate_tokens(r);
    }
    if !item.tool_calls.is_empty() {
        let tc_json = serde_json::to_string(&item.tool_calls).unwrap_or_default();
        total += estimate_tokens(&tc_json);
    }
    if item.role == TranscriptRole::User {
        if let Some(ref raw_ids) = item.artifact_id {
            let img_count = raw_ids
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .count();
            total += img_count * 1_024;
        }
    }
    total.max(4)
}

/// Check whether cutting right before `idx` (so `items[..idx]` is summarized and `items[idx..]` is kept)
/// leaves a valid provider message sequence with no orphaned tool_result blocks.
fn is_legal_cut_boundary(items: &[TranscriptItem], idx: usize) -> bool {
    if idx == 0 || idx > items.len() {
        return false;
    }
    if idx == items.len() {
        return true;
    }
    // Never start the kept tail with a Tool result (its Assistant tool_use would be dropped).
    if items[idx].role == TranscriptRole::Tool {
        return false;
    }
    // Never split right after an Assistant message that still has pending tool results immediately following.
    if items[idx - 1].role == TranscriptRole::Assistant && !items[idx - 1].tool_calls.is_empty() {
        if items[idx].role == TranscriptRole::Tool {
            return false;
        }
    }
    true
}

/// Select the split index `cut` such that `items[..cut]` is summarized and `items[cut..]` is kept verbatim.
/// Guarantees no tool_call / tool_result pair is split across the boundary.
pub fn select_compaction_cut_point(
    items: &[TranscriptItem],
    keep_recent_tokens: usize,
    force_manual: bool,
) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    // Walk backward from the end to find where `keep_recent_tokens` is reached.
    let mut kept_tokens = 0usize;
    let mut target_idx: Option<usize> = None;
    for i in (0..items.len()).rev() {
        kept_tokens += estimate_transcript_item_tokens(&items[i]);
        if kept_tokens >= keep_recent_tokens {
            target_idx = Some(i);
            break;
        }
    }

    if let Some(start) = target_idx {
        // Prefer cutting at or before `start` on a User boundary so recent turn stays coherent,
        // or move forward if `start` landed inside a tool result batch.
        for candidate in (1..=start).rev() {
            if items[candidate].role == TranscriptRole::User && is_legal_cut_boundary(items, candidate) {
                return Some(candidate);
            }
        }
        for candidate in (1..=start).rev() {
            if is_legal_cut_boundary(items, candidate) {
                return Some(candidate);
            }
        }
        for candidate in (start + 1)..items.len() {
            if is_legal_cut_boundary(items, candidate) {
                return Some(candidate);
            }
        }
    }

    if force_manual {
        // For manual compaction on shorter conversations, keep the latest user turn if there
        // is earlier history before it; otherwise summarize the full existing transcript.
        if let Some(last_user) = items.iter().rposition(|i| i.role == TranscriptRole::User) {
            if last_user > 0 && is_legal_cut_boundary(items, last_user) {
                return Some(last_user);
            }
        }
        if items.len() >= 2 {
            return Some(items.len());
        }
    }

    None
}

/// Build the LLM summarization prompt for compacting older conversation turns into a dense handoff.
pub fn build_compaction_llm_prompt(
    previous_summary: Option<&str>,
    items_to_summarize: &[TranscriptItem],
    instructions: Option<&str>,
    max_input_chars: usize,
) -> String {
    let mut sections = Vec::new();
    sections.push(
        "请将以下较早的对话历史压缩为一份结构清晰、信息高密度的中文续作摘要，便于后续对话无缝衔接（请保留关键文件路径、函数/配置名、已确认结论、报错原因与未完成事项，去掉冗余过程与重复输出）。"
            .to_string(),
    );
    if let Some(extra) = instructions.map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(format!("用户特别指定的保留要求：{extra}"));
    }
    if let Some(prev) = previous_summary.map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(format!("【此前已有压缩摘要（请整合更新，不要丢失重要信息）】\n{prev}"));
    }

    let mut transcript_buf = String::new();
    let per_item_budget = (max_input_chars / items_to_summarize.len().max(1)).clamp(400, 4_000);
    for item in items_to_summarize {
        let role_label = match item.role {
            TranscriptRole::User => "用户",
            TranscriptRole::Assistant => "助手",
            TranscriptRole::Tool => item.tool_name.as_deref().unwrap_or("工具"),
            TranscriptRole::System => "系统",
        };
        let mut entry = format!("[#{} {}]\n", item.seq, role_label);
        if !item.tool_calls.is_empty() {
            let names: Vec<String> = item
                .tool_calls
                .iter()
                .map(|tc| format!("{}({})", tc.name, truncate_middle(&tc.arguments.to_string(), 160)))
                .collect();
            entry.push_str(&format!("调用工具：{}\n", names.join(", ")));
        }
        if !item.content.trim().is_empty() {
            entry.push_str(&truncate_middle(item.content.trim(), per_item_budget));
            entry.push('\n');
        }
        if transcript_buf.chars().count() + entry.chars().count() > max_input_chars {
            transcript_buf.push_str("\n...（部分较早中间内容已截断）...\n");
            break;
        }
        transcript_buf.push_str(&entry);
        transcript_buf.push('\n');
    }

    sections.push(format!("【待压缩的对话片段】\n{transcript_buf}"));
    sections.push(
        "请按以下结构输出摘要（尽量精炼，总计控制在 1500 字以内）：\n\
         1. 当前目标与核心背景\n\
         2. 关键约束与用户偏好\n\
         3. 已完成工作与关键结论\n\
         4. 涉及的文件、命令与技术细节\n\
         5. 未完成事项与下一步计划"
            .to_string(),
    );
    sections.join("\n\n")
}

/// Deterministic structured fallback summary when LLM summarization is unavailable (e.g., demo mode or offline).
pub fn build_structured_fallback_summary(
    previous_summary: Option<&str>,
    items: &[TranscriptItem],
    instructions: Option<&str>,
    max_chars: usize,
) -> String {
    let first_seq = items.first().map(|i| i.seq).unwrap_or(0);
    let last_seq = items.last().map(|i| i.seq).unwrap_or(0);
    let mut lines = Vec::new();
    lines.push(format!(
        "会话历史压缩摘要（覆盖消息 #{} 至 #{}，生成时间 {}）：",
        first_seq,
        last_seq,
        Utc::now().format("%Y-%m-%d %H:%M UTC")
    ));
    if let Some(extra) = instructions.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("保留重点：{extra}"));
    }
    if let Some(prev) = previous_summary.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("先前摘要：{}", truncate_middle(prev, 800)));
    }
    for item in items {
        let role_label = match item.role {
            TranscriptRole::User => "用户",
            TranscriptRole::Assistant => "助手",
            TranscriptRole::Tool => item.tool_name.as_deref().unwrap_or("工具"),
            TranscriptRole::System => "系统",
        };
        let cleaned = item
            .content
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(3)
            .collect::<Vec<_>>()
            .join(" / ");
        let excerpt = truncate_middle(&cleaned, 220);
        if !excerpt.is_empty() {
            lines.push(format!("- [#{} {}] {}", item.seq, role_label, excerpt));
        } else if !item.tool_calls.is_empty() {
            let names: Vec<&str> = item.tool_calls.iter().map(|t| t.name.as_str()).collect();
            lines.push(format!("- [#{} {}] 调用工具: {}", item.seq, role_label, names.join(", ")));
        }
    }
    lines.join("\n").chars().take(max_chars.max(256)).collect()
}

fn truncate_middle(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars || max_chars < 16 {
        return text.chars().take(max_chars).collect();
    }
    let head_len = (max_chars * 2) / 3;
    let tail_len = max_chars.saturating_sub(head_len + 5);
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text
        .chars()
        .skip(count.saturating_sub(tail_len))
        .collect();
    format!("{head} ... {tail}")
}

pub use wuming_protocol::is_context_overflow_message;

/// Detect provider HTTP errors indicating the prompt exceeded the model's context length.
pub fn is_context_overflow_error(status: u16, body: &str) -> bool {
    if !matches!(status, 0 | 400 | 413 | 422) {
        return false;
    }
    wuming_protocol::is_context_overflow_message(body)
}

// ---- Prompt Cache Prefix Diagnostics (1:1 parity with Pi-Wm PromptCacheObserver) ----

#[derive(Debug, Clone)]
struct CacheObservation {
    model: String,
    system: String,
    tools: String,
    parameters: String,
    messages: Vec<String>,
    at_ms: i64,
}

#[derive(Debug, Default, Clone)]
pub struct PromptCacheObserver {
    previous: Option<CacheObservation>,
    current: Option<PromptCacheDiagnostic>,
}

impl PromptCacheObserver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_request(&mut self) {
        self.current = None;
    }

    pub fn diagnostic(&self) -> Option<PromptCacheDiagnostic> {
        self.current.clone()
    }

    pub fn observe(
        &mut self,
        payload: &Value,
        api: &str,
        provider: &str,
        model_id: &str,
        base_url: &str,
        now_ms: i64,
    ) -> Option<PromptCacheDiagnostic> {
        let body = payload.as_object()?;
        if !matches!(
            api,
            "openai-completions"
                | "openai-responses"
                | "openai-codex-responses"
                | "anthropic-messages"
        ) {
            return None;
        }
        let responses = api.ends_with("responses");
        let source = if responses {
            body.get("input")?.as_array()?
        } else {
            body.get("messages")?.as_array()?
        };

        let is_system_msg = |v: &Value| {
            matches!(
                v.get("role").and_then(Value::as_str),
                Some("system") | Some("developer")
            )
        };

        let message_digests: Vec<String> = source
            .iter()
            .filter(|entry| !is_system_msg(entry))
            .map(strip_message_cache_marker)
            .map(|v| prefixed_json_digest(&v))
            .collect();

        let system_msgs: Vec<Value> = source
            .iter()
            .filter(|entry| is_system_msg(entry))
            .map(strip_message_cache_marker)
            .collect();

        let system_val = body.get("system").map(strip_blocks_cache_marker);
        let instructions_val = body.get("instructions").cloned();
        let tools_val = body.get("tools").map(strip_blocks_cache_marker);

        let mut params = serde_json::Map::new();
        for (k, v) in body {
            if !matches!(
                k.as_str(),
                "tools" | "system" | "instructions" | "messages" | "input" | "stream"
            ) {
                params.insert(k.clone(), v.clone());
            }
        }

        let input_text = serde_json::json!({
            "system": body.get("system"),
            "instructions": body.get("instructions"),
            "tools": body.get("tools"),
            "messages": source,
        })
        .to_string();
        let has_media = [
            "\"type\":\"image",
            "\"type\":\"image_url",
            "\"type\":\"input_image",
            "\"type\":\"input_audio",
            "\"type\":\"audio",
            "\"type\":\"file",
            "\"type\":\"input_file",
            "\"type\":\"document",
            "\"type\":\"video",
        ]
        .iter()
        .any(|pat| input_text.contains(pat));

        let non_ascii = input_text.chars().filter(|c| !c.is_ascii()).count() as u64;
        let total_chars = input_text.chars().count() as u64;
        let ascii_chars = total_chars.saturating_sub(non_ascii);
        let estimated_input_tokens = if has_media {
            None
        } else {
            Some((ascii_chars + 2) / 3 + non_ascii)
        };

        let current = CacheObservation {
            model: prefixed_json_digest(&serde_json::json!([api, provider, model_id, base_url])),
            system: prefixed_json_digest(&serde_json::json!([
                system_val,
                instructions_val,
                system_msgs
            ])),
            tools: prefixed_json_digest(&tools_val.unwrap_or(Value::Null)),
            parameters: prefixed_json_digest(&Value::Object(params)),
            messages: message_digests,
            at_ms: now_ms,
        };

        let (change, shared, prev_count, interval_ms) = match &self.previous {
            None => ("first_observation", 0usize, None, None),
            Some(prev) => {
                let mut shared = 0usize;
                let min_len = current.messages.len().min(prev.messages.len());
                while shared < min_len && current.messages[shared] == prev.messages[shared] {
                    shared += 1;
                }
                let change = if current.model != prev.model {
                    "model_changed"
                } else if current.tools != prev.tools {
                    "tools_changed"
                } else if current.system != prev.system {
                    "system_changed"
                } else if current.parameters != prev.parameters {
                    "parameters_changed"
                } else if shared < prev.messages.len() {
                    "history_changed"
                } else if current.messages.len() > prev.messages.len() {
                    "append_only"
                } else {
                    "unchanged"
                };
                (
                    change,
                    shared,
                    Some(prev.messages.len()),
                    Some((now_ms - prev.at_ms).max(0) as u64),
                )
            }
        };

        let history_digest = prefixed_json_digest(&serde_json::json!(current.messages));
        let diag = PromptCacheDiagnostic {
            basis: "provider_payload".into(),
            estimated_input_tokens,
            change: change.into(),
            system_digest: current.system.clone(),
            tools_digest: current.tools.clone(),
            history_digest,
            parameters_digest: current.parameters.clone(),
            message_count: current.messages.len(),
            shared_prefix_messages: shared,
            previous_message_count: prev_count,
            interval_ms,
        };
        self.previous = Some(current);
        self.current = Some(diag.clone());
        Some(diag)
    }
}

fn prefixed_json_digest(val: &Value) -> String {
    format!("sha256:{}", sha256_hex(&val.to_string()))
}

fn strip_cache_marker(val: &Value) -> Value {
    match val.as_object() {
        Some(obj) => {
            let mut next = serde_json::Map::new();
            for (k, v) in obj {
                if k != "cache_control" {
                    next.insert(k.clone(), v.clone());
                }
            }
            Value::Object(next)
        }
        None => val.clone(),
    }
}

fn strip_blocks_cache_marker(val: &Value) -> Value {
    match val.as_array() {
        Some(arr) => Value::Array(arr.iter().map(strip_cache_marker).collect()),
        None => val.clone(),
    }
}

fn strip_message_cache_marker(val: &Value) -> Value {
    let Some(obj) = val.as_object() else {
        return val.clone();
    };
    if let Some(content) = obj.get("content").and_then(Value::as_array) {
        let stripped: Vec<Value> = content.iter().map(strip_cache_marker).collect();
        let mut next = obj.clone();
        // OpenAI-compat explicit caching wraps plain string `content` into a single-element
        // `[{ "type": "text", "text": "...", "cache_control": ... }]` block while a rolling
        // breakpoint rests on it, and leaves older messages as plain strings. Normalize single
        // pure-text blocks back to a string so breakpoint movement is not misclassified as
        // `history_changed`.
        if stripped.len() == 1 {
            if let Some(blk) = stripped[0].as_object() {
                if blk.len() == 2
                    && blk.get("type").and_then(Value::as_str) == Some("text")
                    && blk.get("text").and_then(Value::as_str).is_some()
                {
                    next.insert("content".into(), blk["text"].clone());
                    return Value::Object(next);
                }
            }
        }
        next.insert("content".into(), Value::Array(stripped));
        Value::Object(next)
    } else {
        val.clone()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySearchMatch {
    pub memory: SessionMemory,
    pub score: u32,
    pub matched_terms: Vec<String>,
}

/// Chinese + English lexical search over active/retained session memories.
pub fn search_memories(
    memories: &[SessionMemory],
    query: &str,
    limit: usize,
) -> Vec<MemorySearchMatch> {
    let terms = extract_search_terms(query);
    if terms.is_empty() {
        return vec![];
    }

    let mut matches = Vec::new();
    for mem in memories {
        if matches!(
            mem.lifecycle,
            MemoryLifecycle::Superseded | MemoryLifecycle::Forgotten
        ) {
            continue;
        }
        let Some(ref body) = mem.summary else {
            continue;
        };
        let lower = body.to_lowercase();
        let mut matched = Vec::new();
        let mut score = 0u32;
        for term in &terms {
            if lower.contains(term) {
                matched.push(term.clone());
                score += if term.chars().count() >= 2 { 3 } else { 1 };
            }
        }
        if score > 0 {
            if mem.lifecycle == MemoryLifecycle::Retained {
                score += 2;
            }
            matches.push(MemorySearchMatch {
                memory: mem.clone(),
                score,
                matched_terms: matched,
            });
        }
    }

    matches.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.memory.source_revision.cmp(&a.memory.source_revision))
            .then_with(|| a.memory.id.cmp(&b.memory.id))
    });
    matches.truncate(limit.clamp(1, 10));
    matches
}

fn extract_search_terms(query: &str) -> Vec<String> {
    let mut terms = HashSet::new();
    let mut ascii_buf = String::new();
    let mut cjk_chars = Vec::new();

    for ch in query.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            ascii_buf.push(ch.to_ascii_lowercase());
            flush_cjk(&mut cjk_chars, &mut terms);
        } else if is_cjk(ch) {
            if ascii_buf.len() >= 2 {
                terms.insert(ascii_buf.clone());
            }
            ascii_buf.clear();
            cjk_chars.push(ch);
        } else {
            if ascii_buf.len() >= 2 {
                terms.insert(ascii_buf.clone());
            }
            ascii_buf.clear();
            flush_cjk(&mut cjk_chars, &mut terms);
        }
    }
    if ascii_buf.len() >= 2 {
        terms.insert(ascii_buf);
    }
    flush_cjk(&mut cjk_chars, &mut terms);

    let mut list: Vec<String> = terms.into_iter().collect();
    list.sort();
    list
}

fn flush_cjk(buf: &mut Vec<char>, terms: &mut HashSet<String>) {
    if buf.is_empty() {
        return;
    }
    if buf.len() == 1 {
        terms.insert(buf[0].to_string());
    } else {
        for win in buf.windows(2) {
            terms.insert(win.iter().collect());
        }
    }
    buf.clear();
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn context_assembly_and_chinese_memory_search() {
        let ws = tempdir().unwrap();
        fs::write(ws.path().join("AGENTS.md"), "Always run cargo test.").unwrap();
        let mut frags = vec![ContextFragmentInput {
            id: "base".into(),
            kind: "system".into(),
            source: "system".into(),
            body: "Base system prompt".into(),
            required: true,
            priority: 100,
            cache_scope: CacheScope::Stable,
            allow_truncate: false,
        }];
        frags.extend(load_workspace_context_fragments(ws.path()).unwrap());

        let plan = assemble_context(frags, 1000).unwrap();
        assert_eq!(plan.selected_count, 2);
        assert!(plan.assembled_prompt.contains("Always run cargo test."));
        assert!(plan
            .assembled_prompt
            .contains("[Context: AGENTS.md (已自动加载，无需重复读取)]"));
        assert!(!plan.cache_prefix_digest.is_empty());

        let memories = vec![
            SessionMemory {
                id: "m1".into(),
                session_id: "s1".into(),
                trigger: "manual".into(),
                summary: Some("修复了数据库锁超时和并发写入问题".into()),
                digest: "d1".into(),
                source_revision: 5,
                first_seq: 1,
                last_seq: 5,
                lifecycle: MemoryLifecycle::Retained,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
            SessionMemory {
                id: "m2".into(),
                session_id: "s1".into(),
                trigger: "auto".into(),
                summary: Some("已被遗忘的内容".into()),
                digest: "d2".into(),
                source_revision: 6,
                first_seq: 1,
                last_seq: 6,
                lifecycle: MemoryLifecycle::Forgotten,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        ];

        let hits = search_memories(&memories, "数据库并发", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].memory.id, "m1");
    }

    #[test]
    fn compaction_cut_point_never_orphans_tool_results() {
        let now = Utc::now();
        let make = |seq: i64, role: TranscriptRole, content: &str, has_tc: bool| TranscriptItem {
            id: format!("i{seq}"),
            session_id: "s1".into(),
            run_id: None,
            seq,
            role,
            content: content.into(),
            prompt_context: None,
            reasoning: None,
            reasoning_signature: None,
            tool_calls: if has_tc {
                vec![wuming_protocol::ToolCallSpec {
                    id: format!("tc_{seq}"),
                    name: "read_file".into(),
                    arguments: serde_json::json!({ "path": "a.rs" }),
                }]
            } else {
                vec![]
            },
            tool_call_id: if role == TranscriptRole::Tool {
                Some("tc_4".into())
            } else {
                None
            },
            tool_name: if role == TranscriptRole::Tool {
                Some("read_file".into())
            } else {
                None
            },
            is_error: false,
            artifact_id: None,
            created_at: now,
        };
        let big = "a".repeat(2000);
        let items = vec![
            make(1, TranscriptRole::User, &big, false),
            make(2, TranscriptRole::Assistant, &big, false),
            make(3, TranscriptRole::User, "run tool", false),
            make(4, TranscriptRole::Assistant, "calling", true),
            make(5, TranscriptRole::Tool, &big, false),
        ];
        // Even if keep_recent_tokens lands right inside item 5 (Tool), cut must NOT land on item 5
        let cut = select_compaction_cut_point(&items, 400, false).unwrap();
        assert_ne!(items[cut].role, TranscriptRole::Tool);
        assert!(cut <= 3);
    }

    #[test]
    fn prompt_cache_observer_classifies_prefix_transitions() {
        let mut obs = PromptCacheObserver::new();
        let p1 = serde_json::json!({
            "model": "claude-sonnet",
            "system": [{ "type": "text", "text": "sys", "cache_control": { "type": "ephemeral" } }],
            "tools": [{ "name": "read", "cache_control": { "type": "ephemeral" } }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "hello", "cache_control": { "type": "ephemeral" } }] }
            ]
        });
        let d1 = obs
            .observe(&p1, "anthropic-messages", "anthropic", "claude-sonnet", "https://api.anthropic.com", 1000)
            .unwrap();
        assert_eq!(d1.change, "first_observation");
        assert!(d1.estimated_input_tokens.is_some());

        // Turn 2 appends messages while moving cache_control marker -> must be append_only!
        let p2 = serde_json::json!({
            "model": "claude-sonnet",
            "system": [{ "type": "text", "text": "sys", "cache_control": { "type": "ephemeral" } }],
            "tools": [{ "name": "read", "cache_control": { "type": "ephemeral" } }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "hello" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "hi" }] },
                { "role": "user", "content": [{ "type": "text", "text": "next", "cache_control": { "type": "ephemeral" } }] }
            ]
        });
        let d2 = obs
            .observe(&p2, "anthropic-messages", "anthropic", "claude-sonnet", "https://api.anthropic.com", 2500)
            .unwrap();
        assert_eq!(d2.change, "append_only");
        assert_eq!(d2.shared_prefix_messages, 1);
        assert_eq!(d2.interval_ms, Some(1500));

        // Turn 3 mutates system prompt -> system_changed
        let p3 = serde_json::json!({
            "model": "claude-sonnet",
            "system": [{ "type": "text", "text": "sys changed" }],
            "tools": [{ "name": "read" }],
            "messages": p2["messages"]
        });
        let d3 = obs
            .observe(&p3, "anthropic-messages", "anthropic", "claude-sonnet", "https://api.anthropic.com", 3000)
            .unwrap();
        assert_eq!(d3.change, "system_changed");
    }

    #[test]
    fn assemble_context_renders_stable_before_higher_priority_session_fragments() {
        let frags = vec![
            ContextFragmentInput {
                id: "session_rules".into(),
                kind: "policy".into(),
                source: "user:USER_RULES.md".into(),
                body: "SESSION_RULE_BODY".into(),
                required: false,
                priority: 95,
                cache_scope: CacheScope::Session,
                allow_truncate: true,
            },
            ContextFragmentInput {
                id: "stable_skills".into(),
                kind: "skill".into(),
                source: "wuming:skill-catalog".into(),
                body: "STABLE_SKILLS_BODY".into(),
                required: false,
                priority: 80,
                cache_scope: CacheScope::Stable,
                allow_truncate: false,
            },
            ContextFragmentInput {
                id: "base_system".into(),
                kind: "system".into(),
                source: "system".into(),
                body: "BASE_SYSTEM_BODY".into(),
                required: true,
                priority: 100,
                cache_scope: CacheScope::Stable,
                allow_truncate: false,
            },
        ];
        let plan = assemble_context(frags, 1000).unwrap();
        let base_pos = plan.assembled_prompt.find("BASE_SYSTEM_BODY").unwrap();
        let skills_pos = plan.assembled_prompt.find("STABLE_SKILLS_BODY").unwrap();
        let rules_pos = plan.assembled_prompt.find("SESSION_RULE_BODY").unwrap();
        assert!(base_pos < skills_pos);
        assert!(skills_pos < rules_pos);
    }
}
