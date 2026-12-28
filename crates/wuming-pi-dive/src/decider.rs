//! Fast typed decision engine (`Decider`): answers bounded questions quickly so
//! the large planner model focuses solely on planning.
//!
//! Supports:
//! - `predicate`: yes/no with confidence (e.g. "is this speech addressed to me?", "is the task done?", "is the plan stale?")
//! - `choice`: pick one of named options
//! - `score`: 0.0..=1.0 risk or confidence score
//!
//! Backends:
//! - `LocalDecider`: zero-latency offline heuristic (no network, no API key)
//! - `ModelDecider`: structured JSON calls against any configured fast LLM (OpenAI/Gemini/Anthropic/OpenRouter/Ollama)

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use wuming_ai::{AiClient, ChatMessage, CompletionRequest, ImageAttachment, OfficialAuth};
use wuming_protocol::{ModelProfile, ThinkingLevel};

use crate::commands::Command;
use crate::protocol::AxElement;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionKind {
    Predicate,
    Choice,
    Score,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionQuestion {
    pub name: String,
    pub kind: DecisionKind,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levels: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionAnswer {
    pub name: String,
    pub value: Value,
    pub confidence: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Fast local heuristic decider (works offline with zero API calls).
#[derive(Debug, Default, Clone)]
pub struct LocalDecider;

impl LocalDecider {
    /// Heuristic: determine whether partial/final spoken transcript is addressed to Pi-Dive
    /// and complete enough to begin executing.
    pub fn is_addressed_and_complete(&self, transcript: &str) -> (bool, f64) {
        let t = transcript.trim();
        if t.chars().count() < 2 {
            return (false, 0.1);
        }
        let low = t.to_ascii_lowercase();
        // Filler-only utterances are ignored
        if matches!(
            low.as_str(),
            "um" | "uh" | "hmm" | "hm" | "er" | "ah" | "okay" | "ok" | "嗯" | "呃" | "哦" | "好"
        ) {
            return (false, 0.2);
        }
        // Ends with incomplete conjunction -> wait for more speech
        if low.ends_with(" and")
            || low.ends_with(" then")
            || low.ends_with(" to")
            || low.ends_with(" the")
            || t.ends_with("然后")
            || t.ends_with("并且")
        {
            return (false, 0.4);
        }
        (true, 0.85)
    }

    /// Heuristic risk score for a command when no cloud decision model is configured.
    pub fn risk_score(&self, cmd: &Command, element: Option<&AxElement>) -> (f64, String) {
        if !cmd.is_mutating() {
            return (0.0, "non-mutating".into());
        }
        if let Some(el) = element {
            if el.is_password() {
                return (1.0, "password field".into());
            }
            let combined = format!(
                "{} {}",
                el.display_name().unwrap_or(""),
                el.dialog.as_deref().unwrap_or("")
            )
            .to_ascii_lowercase();
            for kw in [
                "delete", "remove", "send", "pay", "purchase", "buy", "submit", "confirm",
                "sign in", "login", "password", "删除", "发送", "支付", "付款", "提交", "登录",
            ] {
                if combined.contains(kw) {
                    return (0.9, format!("target matches risky keyword '{kw}'"));
                }
            }
        }
        if cmd.verb == "open" {
            let t = cmd.str_arg("target").unwrap_or("").to_ascii_lowercase();
            if t.starts_with("mailto:") {
                return (0.4, "opens mail draft".into());
            }
        }
        (0.15, "low heuristic risk".into())
    }

    pub fn answer_questions(&self, questions: &[DecisionQuestion]) -> Vec<DecisionAnswer> {
        questions
            .iter()
            .map(|q| match q.kind {
                DecisionKind::Predicate => DecisionAnswer {
                    name: q.name.clone(),
                    value: json!(false),
                    confidence: 0.5,
                    reason: Some("local heuristic fallback (no cloud decider configured)".into()),
                },
                DecisionKind::Choice => {
                    let first = q
                        .options
                        .as_ref()
                        .and_then(|o| o.first())
                        .cloned()
                        .unwrap_or_default();
                    DecisionAnswer {
                        name: q.name.clone(),
                        value: json!(first),
                        confidence: 0.5,
                        reason: Some("local heuristic fallback".into()),
                    }
                }
                DecisionKind::Score => DecisionAnswer {
                    name: q.name.clone(),
                    value: json!(0.5),
                    confidence: 0.5,
                    reason: Some("local heuristic fallback".into()),
                },
            })
            .collect()
    }
}

/// Model-backed fast structured decider (uses any fast model profile via `wuming-ai`).
pub struct ModelDecider<'a> {
    pub ai: &'a AiClient,
    pub model: ModelProfile,
    pub api_key: Option<String>,
    pub official_auth: Option<OfficialAuth>,
}

impl<'a> ModelDecider<'a> {
    /// Answer typed predicate/choice/score questions against the current screenshot in a single fast JSON turn.
    pub async fn decide(
        &self,
        questions: &[DecisionQuestion],
        frame_jpeg_b64: Option<&str>,
    ) -> Result<Vec<DecisionAnswer>, String> {
        if questions.is_empty() {
            return Ok(Vec::new());
        }
        let spec = serde_json::to_string_pretty(questions).unwrap_or_default();
        let prompt = format!(
            "Answer each question strictly as a JSON array of objects with fields: name, value, confidence (0..1), reason.\n\
             - For kind='predicate', value MUST be boolean (true/false).\n\
             - For kind='choice', value MUST be one of the provided options.\n\
             - For kind='score', value MUST be a number in 0..=1 (or 0..=levels if specified).\n\
             Return ONLY raw JSON array, no markdown fences.\n\nQuestions:\n{spec}"
        );

        let msg = if let Some(b64) = frame_jpeg_b64 {
            ChatMessage::UserWithImages {
                content: prompt,
                images: vec![ImageAttachment::with_caption_and_detail(
                    "image/jpeg",
                    b64,
                    "Current screen:",
                    "high",
                )],
            }
        } else {
            ChatMessage::User { content: prompt }
        };

        let mut fast_model = self.model.clone();
        fast_model.max_output_tokens = fast_model.max_output_tokens.min(512).max(128);
        let req = CompletionRequest {
            model: fast_model,
            api_key: self.api_key.clone(),
            official_auth: self.official_auth.clone(),
            system_prompt: "You are a fast, precise screen state and safety classifier. Respond with strict JSON only.".into(),
            messages: vec![msg],
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            temperature: Some(0.0),
            session_id: None,
        };

        let cancel = tokio_util::sync::CancellationToken::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let resp = self
            .ai
            .complete_stream(&req, tx, cancel)
            .await
            .map_err(|e| format!("decider error: {e}"))?;

        let raw = resp.text.trim();
        let cleaned = raw
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim();
        serde_json::from_str::<Vec<DecisionAnswer>>(cleaned)
            .map_err(|e| format!("decider invalid JSON: {e} (raw={cleaned})"))
    }

    /// Ask whether a task step is complete based on the latest screenshot.
    pub async fn check_step_done(
        &self,
        task: &str,
        summary: &str,
        frame_jpeg_b64: &str,
    ) -> (bool, f64, String) {
        let q = vec![DecisionQuestion {
            name: "step_done".into(),
            kind: DecisionKind::Predicate,
            instructions: format!(
                "Has the user's goal been completed on screen? Goal: {task}. Claimed summary: {summary}"
            ),
            options: None,
            levels: None,
        }];
        match self.decide(&q, Some(frame_jpeg_b64)).await {
            Ok(mut ans) => {
                if let Some(a) = ans.pop() {
                    let done = a.value.as_bool().unwrap_or(false);
                    return (done, a.confidence, a.reason.unwrap_or_default());
                }
                (false, 0.0, "empty decider response".into())
            }
            Err(e) => (false, 0.0, e),
        }
    }
}
