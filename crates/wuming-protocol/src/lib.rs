use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxPolicy {
    ReadOnly,
    WorkspaceWrite,
    Unrestricted,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self::WorkspaceWrite
    }
}

impl SandboxPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::WorkspaceWrite => "workspace_write",
            Self::Unrestricted => "unrestricted",
        }
    }

    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "read_only" | "read-only" | "readonly" => Some(Self::ReadOnly),
            "workspace_write" | "workspace-write" | "workspace" => Some(Self::WorkspaceWrite),
            "unrestricted" | "full" => Some(Self::Unrestricted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    Always,
    OnRisk,
    OnFailure,
    Never,
}

impl Default for ApprovalPolicy {
    fn default() -> Self {
        Self::OnRisk
    }
}

impl ApprovalPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::OnRisk => "on_risk",
            Self::OnFailure => "on_failure",
            Self::Never => "never",
        }
    }

    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "always" => Some(Self::Always),
            "on_risk" | "on-risk" | "risk" => Some(Self::OnRisk),
            "on_failure" | "on-failure" => Some(Self::OnFailure),
            "never" | "auto" => Some(Self::Never),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}

impl Default for ThinkingLevel {
    fn default() -> Self {
        Self::Off
    }
}

impl ThinkingLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "minimal" | "min" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" | "med" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "x_high" | "extra_high" => Some(Self::XHigh),
            "max" | "maximum" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenAiCompatible,
    OpenAiResponses,
    Anthropic,
    Demo,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai_compatible",
            Self::OpenAiResponses => "openai_responses",
            Self::Anthropic => "anthropic",
            Self::Demo => "demo",
        }
    }

    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "openai" | "openai_compatible" | "openai-compatible" | "openai-completions" => {
                Some(Self::OpenAiCompatible)
            }
            "openai_responses" | "openai-responses" | "responses" => Some(Self::OpenAiResponses),
            "anthropic" | "anthropic-messages" | "claude" => Some(Self::Anthropic),
            "demo" | "mock" => Some(Self::Demo),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomModelServiceRecord {
    pub provider: String,
    pub base_url: String,
    pub api: String,
    pub has_api_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub const OFFICIAL_PROVIDER_CLAUDE: &str = "official-claude";
pub const OFFICIAL_PROVIDER_CHATGPT: &str = "official-chatgpt";
pub const OFFICIAL_PROVIDER_GROK: &str = "official-grok";
pub const OFFICIAL_PROVIDER_DEEPSEEK: &str = "official-deepseek";

pub const OFFICIAL_PROVIDERS: [&str; 4] = [
    OFFICIAL_PROVIDER_CLAUDE,
    OFFICIAL_PROVIDER_CHATGPT,
    OFFICIAL_PROVIDER_GROK,
    OFFICIAL_PROVIDER_DEEPSEEK,
];

pub fn is_official_provider(provider: &str) -> bool {
    OFFICIAL_PROVIDERS.contains(&provider)
}

pub fn make_official_model_profile_id(provider: &str, model_id: &str) -> String {
    format!("official:{provider}:{model_id}")
}

pub fn parse_official_model_profile_id(profile_id: &str) -> Option<(&str, &str)> {
    let rest = profile_id.strip_prefix("official:")?;
    let (provider, model_id) = rest.split_once(':')?;
    if !is_official_provider(provider) || model_id.is_empty() {
        return None;
    }
    Some((provider, model_id))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OfficialCredential {
    pub access: String,
    pub refresh: String,
    /// Epoch milliseconds (UTC). For DeepSeek (no expiry), uses 9007199254740991.
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaModelRecord {
    pub id: String,
    pub kind: String,
    pub provider: String,
    pub base_url: String,
    pub model_id: String,
    pub models: Vec<String>,
    pub protocol: Option<String>,
    pub reference_format: Option<String>,
    pub has_api_key: bool,
    pub is_default: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvaluationDatasetRecord {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    pub graders: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRunRecord {
    pub id: String,
    pub automation_id: String,
    pub session_id: String,
    pub trigger_kind: String,
    pub status: String,
    pub summary: Option<String>,
    pub error_message: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub scheduled_for: DateTime<Utc>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryAttachmentRecord {
    pub id: String,
    pub workspace_id: String,
    pub path: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedFollowUpRecord {
    pub id: String,
    pub session_id: String,
    pub mode: String,
    pub content: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

// ---- Core Workspace / Model / Session ----

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecord {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProfile {
    pub id: String,
    pub name: String,
    pub provider: ProviderKind,
    pub base_url: String,
    pub model_id: String,
    pub context_window: u32,
    pub max_output_tokens: u32,
    pub has_api_key: bool,
    pub is_default: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Canonical provider label used across wire snapshots, usage requests, and context stats.
pub fn model_provider_label(m: &ModelProfile) -> String {
    if let Some((provider, _)) = parse_official_model_profile_id(&m.id) {
        provider.to_string()
    } else if m.provider == ProviderKind::Demo {
        "demo".into()
    } else if let Some((prefix, _)) = m.name.split_once('/') {
        prefix.to_string()
    } else {
        m.name.clone()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub model_profile_id: String,
    pub sandbox_policy: SandboxPolicy,
    pub approval_policy: ApprovalPolicy,
    #[serde(default)]
    pub thinking_level: ThinkingLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_tool_call_id: Option<String>,
    #[serde(default)]
    pub depth: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_usd: Option<f64>,
    #[serde(default)]
    pub spent_usd: f64,
    pub revision: i64,
    pub archived: bool,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    #[serde(default)]
    pub total_cache_read_tokens: u64,
    #[serde(default)]
    pub total_cache_write_tokens: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallSpec {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptItem {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub seq: i64,
    pub role: TranscriptRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Interrupted
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

impl TokenUsage {
    pub fn add_assign(&mut self, other: &TokenUsage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
    }

    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_write_tokens
    }

    pub fn total_input_tokens(&self) -> u64 {
        self.input_tokens + self.cache_read_tokens + self.cache_write_tokens
    }
}

/// Detect whether an error message or provider response body indicates the prompt exceeded the
/// model's context window (covers OpenAI, Responses/Codex, Anthropic, xAI, Gemini, DeepSeek,
/// Qwen, GLM, Kimi, Doubao, vLLM, and common third-party relays in English and Chinese).
pub fn is_context_overflow_message(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let compact_ws: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    const EN_KEYWORDS: &[&str] = &[
        "context_length_exceeded",
        "context_length",
        "maximum context length",
        "context window",
        "context_window",
        "prompt is too long",
        "prompt_too_long",
        "input is too long",
        "input too long",
        "too many tokens",
        "exceeds the maximum",
        "exceeds maximum",
        "exceeded the maximum",
        "exceeds the context",
        "exceeds model context",
        "token limit",
        "tokens limit",
        "maximum number of tokens",
        "reduce the length of the messages",
        "request too large",
        "request_too_large",
        "payload too large",
        "input token count",
        "too long for model",
        "range of input length",
    ];
    if EN_KEYWORDS.iter().any(|kw| compact_ws.contains(kw)) {
        return true;
    }
    const ZH_KEYWORDS: &[&str] = &[
        "超出最大上下文",
        "超过最大上下文",
        "超出上下文",
        "超过上下文",
        "超出最大长度",
        "超过最大长度",
        "超出最大token",
        "超过最大token",
        "令牌数超限",
        "token数超限",
        "输入过长",
        "内容过长",
        "上下文长度超限",
    ];
    let no_space: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
    ZH_KEYWORDS.iter().any(|kw| no_space.contains(kw))
}

/// Estimate request or session USD cost from normalized token usage and model ID.
/// Returns `0.0` for demo or unrecognized local models.
/// Prices are USD per 1M tokens: `(input, output, cache_read, cache_write)`.
pub fn estimate_usage_cost_usd(model_id: &str, usage: &TokenUsage) -> f64 {
    if usage.total_tokens() == 0 {
        return 0.0;
    }
    let id = model_id.trim().to_ascii_lowercase();
    let leaf = id.rsplit('/').next().unwrap_or(&id);
    if leaf.is_empty() || leaf == "demo" || leaf.contains("demo") {
        return 0.0;
    }

    let rates: Option<(f64, f64, f64, f64)> = if leaf.contains("claude") {
        if leaf.contains("opus-4-5")
            || leaf.contains("opus-4.5")
            || leaf.contains("opus-4-6")
            || leaf.contains("opus-4.6")
            || leaf.contains("opus-4-7")
            || leaf.contains("opus-4.7")
            || leaf.contains("opus-4-8")
            || leaf.contains("opus-4.8")
            || leaf.contains("opus-5")
            || leaf.contains("fable-5")
        {
            Some((5.0, 25.0, 0.5, 6.25))
        } else if leaf.contains("opus") {
            Some((15.0, 75.0, 1.5, 18.75))
        } else if leaf.contains("haiku-4-5") || leaf.contains("haiku-4.5") {
            Some((1.0, 5.0, 0.1, 1.25))
        } else if leaf.contains("haiku") {
            Some((0.8, 4.0, 0.08, 1.0))
        } else {
            // Sonnet 4 / 4.5 / 4.6 / 5
            Some((3.0, 15.0, 0.3, 3.75))
        }
    } else if leaf.starts_with("gpt-5") || leaf.contains("codex") {
        if leaf.contains("nano") {
            Some((0.05, 0.4, 0.005, 0.05))
        } else if leaf.contains("mini") || leaf.contains("spark") {
            Some((0.4, 1.6, 0.04, 0.4))
        } else {
            Some((2.5, 15.0, 0.25, 2.5))
        }
    } else if leaf.starts_with("gpt-4.1") {
        if leaf.contains("nano") {
            Some((0.1, 0.4, 0.025, 0.1))
        } else if leaf.contains("mini") {
            Some((0.4, 1.6, 0.1, 0.4))
        } else {
            Some((2.0, 8.0, 0.5, 2.0))
        }
    } else if leaf.starts_with("gpt-4o") {
        if leaf.contains("mini") {
            Some((0.15, 0.6, 0.075, 0.15))
        } else {
            Some((2.5, 10.0, 1.25, 2.5))
        }
    } else if leaf.starts_with("gpt-4") {
        Some((10.0, 30.0, 5.0, 10.0))
    } else if leaf.starts_with("gpt-3.5") {
        Some((0.5, 1.5, 0.25, 0.5))
    } else if leaf.starts_with("o3-mini") || leaf.starts_with("o4-mini") || leaf.starts_with("o1-mini")
    {
        Some((1.1, 4.4, 0.275, 1.1))
    } else if leaf == "o3" || leaf.starts_with("o3-") || leaf == "o1" || leaf.starts_with("o1-") {
        Some((10.0, 40.0, 2.5, 10.0))
    } else if leaf.contains("deepseek") {
        if leaf.contains("flash") {
            Some((0.14, 0.28, 0.014, 0.14))
        } else if leaf.contains("reasoner") || leaf.contains("-r1") {
            Some((0.55, 2.19, 0.14, 0.55))
        } else {
            Some((0.27, 1.1, 0.07, 0.27))
        }
    } else if leaf.contains("grok") {
        if leaf.contains("mini") || leaf.contains("fast") || leaf.contains("build") {
            Some((0.3, 0.5, 0.075, 0.3))
        } else if leaf.contains("grok-2") {
            Some((2.0, 10.0, 0.5, 2.0))
        } else {
            Some((3.0, 15.0, 0.75, 3.0))
        }
    } else if leaf.contains("gemini") {
        if leaf.contains("flash") {
            Some((0.15, 0.6, 0.0375, 0.15))
        } else {
            Some((1.25, 10.0, 0.3125, 1.25))
        }
    } else if leaf.contains("qwen") || leaf.contains("qwq") {
        if leaf.contains("turbo") || leaf.contains("flash") {
            Some((0.05, 0.2, 0.01, 0.05))
        } else if leaf.contains("max") {
            Some((1.6, 6.4, 0.32, 1.6))
        } else {
            Some((0.4, 1.2, 0.08, 0.4))
        }
    } else if leaf.contains("glm") {
        if leaf.contains("flash") || leaf.contains("air") {
            Some((0.07, 0.2, 0.014, 0.07))
        } else {
            Some((0.7, 2.2, 0.14, 0.7))
        }
    } else if leaf.contains("kimi") || leaf.contains("moonshot") {
        Some((0.6, 2.5, 0.15, 0.6))
    } else if leaf.contains("doubao") {
        Some((0.3, 0.9, 0.06, 0.3))
    } else if leaf.contains("minimax") {
        Some((0.4, 1.6, 0.08, 0.4))
    } else {
        None
    };

    let Some((in_rate, out_rate, cr_rate, cw_rate)) = rates else {
        return 0.0;
    };
    let cost = (usage.input_tokens as f64 * in_rate
        + usage.output_tokens as f64 * out_rate
        + usage.cache_read_tokens as f64 * cr_rate
        + usage.cache_write_tokens as f64 * cw_rate)
        / 1_000_000.0;
    // Keep micro-dollar precision without floating-point noise
    (cost * 1_000_000.0).round() / 1_000_000.0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheUsageEvidence {
    /// "provider_response" | "unavailable"
    pub source: String,
    /// "reported" | "unknown"
    pub read: String,
    /// "reported" | "unknown"
    pub write: String,
}

impl Default for CacheUsageEvidence {
    fn default() -> Self {
        Self::unavailable()
    }
}

impl CacheUsageEvidence {
    pub fn unavailable() -> Self {
        Self {
            source: "unavailable".into(),
            read: "unknown".into(),
            write: "unknown".into(),
        }
    }

    pub fn reported(read_reported: bool, write_reported: bool) -> Self {
        Self {
            source: "provider_response".into(),
            read: if read_reported { "reported" } else { "unknown" }.into(),
            write: if write_reported { "reported" } else { "unknown" }.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCacheDiagnostic {
    pub basis: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_input_tokens: Option<u64>,
    pub change: String,
    pub system_digest: String,
    pub tools_digest: String,
    pub history_digest: String,
    pub parameters_digest: String,
    pub message_count: usize,
    pub shared_prefix_messages: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_message_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageState {
    pub model_provider: String,
    pub model_id: String,
    pub tokens: Option<u64>,
    /// "request" | "estimate" | "compaction" | "unknown"
    pub basis: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_tokens: Option<u64>,
}

impl ContextUsageState {
    pub fn to_wire(&self) -> Value {
        let mut obj = serde_json::json!({
            "model": { "provider": self.model_provider, "id": self.model_id },
            "tokens": self.tokens,
            "basis": self.basis,
        });
        if let Some(reported) = self.reported_tokens {
            obj["reportedTokens"] = serde_json::json!(reported);
        }
        obj
    }
}

/// Keep provider accounting intact while detecting grossly inconsistent text-context reports.
pub fn request_context_usage(
    model_provider: &str,
    model_id: &str,
    usage: &TokenUsage,
    diagnostic: Option<&PromptCacheDiagnostic>,
) -> ContextUsageState {
    let reported_input = usage.total_input_tokens();
    let reported_tokens = reported_input + usage.output_tokens;
    if let Some(estimate) = diagnostic.and_then(|d| d.estimated_input_tokens) {
        let threshold = estimate
            .saturating_mul(4)
            .max(estimate.saturating_add(32_768));
        if reported_input > threshold {
            return ContextUsageState {
                model_provider: model_provider.to_string(),
                model_id: model_id.to_string(),
                tokens: Some(estimate + usage.output_tokens),
                basis: "estimate".into(),
                reported_tokens: Some(reported_tokens),
            };
        }
    }
    ContextUsageState {
        model_provider: model_provider.to_string(),
        model_id: model_id.to_string(),
        tokens: if reported_tokens > 0 {
            Some(reported_tokens)
        } else {
            None
        },
        basis: if reported_tokens > 0 {
            "request".into()
        } else {
            "unknown".into()
        },
        reported_tokens: None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRequestRecord {
    pub request_id: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub model_provider: String,
    pub model_id: String,
    pub usage: TokenUsage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_content_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_diagnostic: Option<PromptCacheDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_usage_evidence: Option<CacheUsageEvidence>,
    /// "inference" | "compaction"
    pub purpose: String,
    /// "provider" | "demo"
    pub data_source: String,
    /// "complete" | "error" | "aborted"
    pub status: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_kept_seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub id: String,
    pub session_id: String,
    pub status: RunStatus,
    pub attempts: u32,
    pub usage: TokenUsage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Denied,
    Expired,
    Cancelled,
}

impl ApprovalStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub id: String,
    pub session_id: String,
    pub run_id: String,
    pub tool_name: String,
    pub summary: String,
    pub arguments: Value,
    pub status: ApprovalStatus,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactMetadata {
    pub id: String,
    pub workspace_id: String,
    pub filename: String,
    pub mime_type: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub created_at: DateTime<Utc>,
}

// ---- Files, Git, Terminal ----

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileTreeEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitFileChange {
    pub path: String,
    pub index_status: String,
    pub worktree_status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStatusSummary {
    pub is_repo: bool,
    pub branch: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub changes: Vec<GitFileChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSessionInfo {
    pub id: String,
    pub workspace_id: String,
    pub shell: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub alive: bool,
    pub created_at: DateTime<Utc>,
}

// ---- Context, Memory & Skills / MCP ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLifecycle {
    Active,
    Retained,
    Superseded,
    Forgotten,
}

impl MemoryLifecycle {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Retained => "retained",
            Self::Superseded => "superseded",
            Self::Forgotten => "forgotten",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "retained" => Self::Retained,
            "superseded" => Self::Superseded,
            "forgotten" => Self::Forgotten,
            _ => Self::Active,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMemory {
    pub id: String,
    pub session_id: String,
    pub trigger: String,
    pub summary: Option<String>,
    pub digest: String,
    pub source_revision: i64,
    pub first_seq: i64,
    pub last_seq: i64,
    pub lifecycle: MemoryLifecycle,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMemoryRecord {
    pub id: String,
    pub scope: String,
    pub workspace_id: Option<String>,
    pub category: String,
    pub title: String,
    pub content: String,
    pub enabled: bool,
    pub source: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserAutonomySettings {
    #[serde(default = "default_true")]
    pub allow_agent_write_rules: bool,
    #[serde(default = "default_true")]
    pub allow_agent_write_skills: bool,
    #[serde(default)]
    pub require_approval_for_changes: bool,
}

impl Default for UserAutonomySettings {
    fn default() -> Self {
        Self {
            allow_agent_write_rules: true,
            allow_agent_write_skills: true,
            require_approval_for_changes: false,
        }
    }
}

fn default_skill_source() -> String {
    "user".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub scope: String,
    #[serde(default = "default_skill_source")]
    pub source: String,
    pub path: String,
    pub enabled: bool,
    pub truncated: bool,
    #[serde(default = "default_true")]
    pub allow_implicit_invocation: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerSummary {
    pub id: String,
    pub scope: String,
    pub transport: String,
    pub config_digest: String,
    pub trusted: bool,
    pub enabled: bool,
    pub discovery_status: String,
    pub tool_count: usize,
}

// ---- Subagents, Agent Teams, Goals, Automations ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Pending,
    Running,
    Paused,
    Passed,
    Failed,
    Cancelled,
}

impl GoalStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "paused" => Self::Paused,
            "passed" => Self::Passed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalPlanStep {
    pub id: String,
    pub title: String,
    pub objective: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub success_criteria: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalRecord {
    pub id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub title: String,
    pub objective: String,
    pub success_criteria: Vec<String>,
    pub max_rounds: u32,
    pub current_round: u32,
    pub status: GoalStatus,
    pub plan_steps: Vec<GoalPlanStep>,
    pub result_summary: Option<String>,
    pub worker_session_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRecord {
    pub id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub name: String,
    pub objective: String,
    pub interval_minutes: Option<u32>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub paused: bool,
    pub run_count: u32,
    pub last_run_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamMemberTemplate {
    pub id: String,
    pub name: String,
    pub role: String,
    pub system_prompt: String,
    pub model_profile_id: Option<String>,
    pub sandbox_policy: SandboxPolicy,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTeamRecord {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    pub goal: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTeamMember {
    pub id: String,
    pub team_id: String,
    pub name: String,
    pub role: String,
    pub session_id: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTeamTask {
    pub id: String,
    pub team_id: String,
    pub title: String,
    pub description: String,
    pub assignee_member_id: Option<String>,
    pub depends_on: Vec<String>,
    pub status: String,
    pub result_summary: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTeamMessage {
    pub id: String,
    pub team_id: String,
    pub from_member: String,
    pub to_member: Option<String>,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

// ---- Persistent Agent Teams (Full Parity Wire Schema) ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRef {
    pub provider: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AgentTemplateTools {
    All,
    None,
    Custom { names: Vec<String> },
}

impl Default for AgentTemplateTools {
    fn default() -> Self {
        Self::All
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTemplate {
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    #[serde(default)]
    pub tools: AgentTemplateTools,
    pub color: String,
    /// "builtin" | "user" | "project"
    pub scope: String,
    pub revision: u64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamModelPolicy {
    /// "shared" | "manual"
    pub mode: String,
    pub awaiting_configuration: bool,
    pub version: u64,
    pub source_model: ModelRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentTeamTask {
    pub id: String,
    pub title: String,
    pub description: String,
    /// "pending" | "in_progress" | "completed" | "failed" | "cancelled"
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub write_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentTeamMemberActivity {
    /// "tool" | "thinking" | "responding" | "approval" | "retrying" | "compacting"
    pub kind: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentTeamApproval {
    pub id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub tool_call_id: String,
    pub risk: String,
    pub summary: String,
    pub capabilities: Vec<Value>,
    pub status: String,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentTeamMember {
    pub id: String,
    pub name: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<AgentTemplate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<String>,
    pub lead: bool,
    pub activated: bool,
    /// "idle" | "working" | "awaiting_approval" | "awaiting_model" | "error" | "stopped"
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub cost_usd: f64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<PersistentTeamMemberActivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_approvals: Option<Vec<PersistentTeamApproval>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentTeamMessage {
    pub id: String,
    pub from: String,
    pub to: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<Vec<Value>>,
    pub created_at: i64,
    /// "message" | "assignment" | "result" | "system"
    pub kind: String,
    /// "pending" | "delivered" | "cancelled"
    pub delivery: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamStartupState {
    pub reminders: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentAgentTeam {
    pub id: String,
    /// Lead member's execution session ID
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_id: Option<String>,
    pub name: String,
    pub objective: String,
    pub revision: u64,
    /// "running" | "paused" | "awaiting_review" | "completed" | "stopped"
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub members: Vec<PersistentTeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_requested_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_feedback: Option<String>,
    pub tasks: Vec<PersistentTeamTask>,
    pub messages: Vec<PersistentTeamMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_policy: Option<TeamModelPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<TeamStartupState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentTeamSummary {
    pub id: String,
    pub session_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<String>,
    pub name: String,
    pub status: String,
    pub created_at: i64,
    pub archived: bool,
}

// ---- Trajectories, Evaluation & Attestation ----

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrajectoryEvent {
    pub id: String,
    pub run_id: String,
    pub seq: i64,
    pub kind: String,
    pub summary: Value,
    pub prev_digest: String,
    pub event_digest: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuralScore {
    pub version: String,
    pub chain_valid: bool,
    pub terminal_ok: bool,
    pub score: f64,
    pub semantic_correctness: String,
    pub event_count: usize,
    pub head_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedAttestation {
    pub key_id: String,
    pub public_key_hex: String,
    pub run_id: String,
    pub trajectory_head: String,
    pub evaluation_digest: String,
    pub issued_at: DateTime<Utc>,
    pub signature_hex: String,
}

// ---- Phone Access ----

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneDeviceRecord {
    pub id: String,
    pub name: String,
    pub full_chat_enabled: bool,
    pub paired_at: DateTime<Utc>,
    pub revoked: bool,
}

// ---- Runtime Environment & Wire Events ----

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionEnvironment {
    pub placement: String,
    pub process_mode: String,
    pub terminal_mode: String,
    pub platform: String,
    pub shell: String,
    pub engine: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    RunStarted {
        session_id: String,
        run_id: String,
    },
    TextDelta {
        session_id: String,
        run_id: String,
        delta: String,
    },
    ReasoningDelta {
        session_id: String,
        run_id: String,
        delta: String,
    },
    Retrying {
        session_id: String,
        run_id: String,
        attempt: usize,
        next_attempt: usize,
        max_attempts: usize,
        delay_ms: u64,
        failure_kind: String,
        error: String,
    },
    ToolCallStarted {
        session_id: String,
        run_id: String,
        tool_call_id: String,
        tool_name: String,
        arguments: Value,
    },
    ToolCallFinished {
        session_id: String,
        run_id: String,
        tool_call_id: String,
        tool_name: String,
        preview: String,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        artifact_id: Option<String>,
    },
    ApprovalRequested {
        approval: ApprovalRequest,
    },
    ApprovalResolved {
        approval_id: String,
        session_id: String,
        status: ApprovalStatus,
    },
    UsageUpdated {
        session_id: String,
        run_id: String,
        usage: TokenUsage,
    },
    CompactionProgress {
        session_id: String,
        /// "running" | "complete" | "failed" | "cancelled"
        status: String,
    },
    ContextUpdated {
        session_id: String,
        revision: i64,
        context_usage: ContextUsageState,
    },
    RequestUsageRecorded {
        session_id: String,
        revision: i64,
        request: UsageRequestRecord,
    },
    RunFinished {
        session_id: String,
        run_id: String,
        status: RunStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
    },
    SessionTitleUpdated {
        session_id: String,
        title: String,
    },
    WaitingForSubagents {
        session_id: String,
        run_id: String,
        active_count: usize,
        subagents: Vec<WaitingSubagentSummary>,
    },
    SubagentStatusChanged {
        parent_session_id: String,
        child_session_id: String,
        name: String,
        /// "queued" | "running" | "awaiting_approval" | "completed" | "failed" | "cancelled"
        status: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WaitingSubagentSummary {
    pub id: String,
    pub name: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello {
        protocol_version: u32,
        #[serde(default)]
        client_name: String,
    },
    SubscribeSession {
        session_id: String,
    },
    SendTurn {
        request_id: String,
        session_id: String,
        prompt: String,
    },
    CancelRun {
        request_id: String,
        session_id: String,
    },
    ResolveApproval {
        request_id: String,
        approval_id: String,
        approved: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Hello {
        protocol_version: u32,
        execution_environment: ExecutionEnvironment,
    },
    Ack {
        request_id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Event {
        event: SessionEvent,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_parsing_and_serialization() {
        assert_eq!(
            SandboxPolicy::parse("workspace-write"),
            Some(SandboxPolicy::WorkspaceWrite)
        );
        assert_eq!(
            ApprovalPolicy::parse("on-failure"),
            Some(ApprovalPolicy::OnFailure)
        );
        assert_eq!(ThinkingLevel::parse("high"), Some(ThinkingLevel::High));
        assert_eq!(
            ProviderKind::parse("openai-compatible"),
            Some(ProviderKind::OpenAiCompatible)
        );
        let msg = ServerMessage::Ack {
            request_id: "req-1".into(),
            ok: true,
            data: None,
            error: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: ServerMessage = serde_json::from_str(&json).unwrap();
        match decoded {
            ServerMessage::Ack { request_id, ok, .. } => {
                assert_eq!(request_id, "req-1");
                assert!(ok);
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn context_overflow_detection_and_cost_estimation_cover_major_models() {
        assert!(is_context_overflow_message("Error: context_length_exceeded"));
        assert!(is_context_overflow_message("prompt is too long: 210000 > 200000"));
        assert!(is_context_overflow_message("输入过长，超出最大上下文限制"));
        assert!(is_context_overflow_message("Range of input length should be [1, 131072]"));
        assert!(!is_context_overflow_message("Invalid API key provided"));
        assert!(!is_context_overflow_message("Unsupported parameter: max_tokens"));

        let usage = TokenUsage {
            input_tokens: 100_000,
            output_tokens: 10_000,
            cache_read_tokens: 500_000,
            cache_write_tokens: 50_000,
        };
        let claude_cost = estimate_usage_cost_usd("claude-sonnet-4-6", &usage);
        assert!(claude_cost > 0.7 && claude_cost < 0.9, "unexpected claude cost: {claude_cost}");
        let gpt_cost = estimate_usage_cost_usd("gpt-5.4", &usage);
        assert!(gpt_cost > 0.5 && gpt_cost < 0.7, "unexpected gpt cost: {gpt_cost}");
        let ds_cost = estimate_usage_cost_usd("deepseek-chat", &usage);
        assert!(ds_cost > 0.05 && ds_cost < 0.15, "unexpected deepseek cost: {ds_cost}");
        assert_eq!(estimate_usage_cost_usd("demo", &usage), 0.0);
    }
}
