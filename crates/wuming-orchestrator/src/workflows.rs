use chrono::Utc;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wuming_ai::{AiError, ChatMessage, CompletionRequest, OfficialAuth};
use wuming_context::{
    build_compaction_llm_prompt, build_structured_fallback_summary, estimate_tokens,
    estimate_transcript_item_tokens, select_compaction_cut_point, sha256_hex,
};
use wuming_eval::{run_graders, AttestationSigner, EvaluationReport, GraderSpec};
use wuming_protocol::{
    estimate_usage_cost_usd, model_provider_label, ContextUsageState, GoalRecord, GoalStatus,
    ProviderKind, RunRecord, SessionEvent, SessionMemory, SignedAttestation, ThinkingLevel,
    TokenUsage, TranscriptRole, UsageRequestRecord,
};
use wuming_store::NewTranscriptItem;

use crate::{Orchestrator, OrchestratorError};

#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    pub memory: SessionMemory,
    pub first_kept_seq: i64,
    pub tokens_before: u64,
    pub estimated_tokens_after: u64,
    pub usage: Option<TokenUsage>,
}

impl Orchestrator {
    /// Synchronous fallback compaction (used by legacy sync callers/tests).
    /// Also establishes a real compaction boundary and updates session contextUsage.
    pub fn compact_session(
        &self,
        session_id: &str,
        trigger: &str,
    ) -> Result<SessionMemory, OrchestratorError> {
        let session = self.store.get_session(session_id)?;
        let items = self.store.list_transcript(session_id)?;
        let prev = self.store.get_session_compaction_state(session_id);
        let active: Vec<_> = match prev.first_kept_seq {
            Some(seq) => items.iter().filter(|i| i.seq >= seq).cloned().collect(),
            None => items.clone(),
        };
        let cut = select_compaction_cut_point(&active, 4_000, true).unwrap_or(active.len());
        let to_summarize = if cut > 0 {
            &active[..cut]
        } else {
            active.as_slice()
        };
        let kept = if cut <= active.len() {
            &active[cut..]
        } else {
            &[]
        };
        let first_seq = to_summarize.first().map(|i| i.seq).unwrap_or(0);
        let last_seq = to_summarize.last().map(|i| i.seq).unwrap_or(0);
        let next_first_kept = kept
            .first()
            .map(|i| i.seq)
            .unwrap_or_else(|| active.last().map(|i| i.seq + 1).unwrap_or(1));
        let summary = build_structured_fallback_summary(
            prev.summary.as_deref(),
            to_summarize,
            None,
            4_000,
        );
        let digest = sha256_hex(&format!("{first_seq}:{last_seq}:{summary}"));
        let mem = self.store.save_memory(
            session_id,
            trigger,
            &summary,
            &digest,
            session.revision,
            first_seq,
            last_seq,
        )?;
        self.store
            .set_session_compaction_state(session_id, Some(next_first_kept), Some(&summary))?;
        let kept_tokens: usize = kept.iter().map(estimate_transcript_item_tokens).sum();
        let est_after = (estimate_tokens(&summary) + kept_tokens + 600) as u64;
        if let Ok(model) = self
            .store
            .get_model(&session.model_profile_id)
            .or_else(|_| self.store.get_default_model())
        {
            let cu = ContextUsageState {
                model_provider: model_provider_label(&model),
                model_id: model.model_id.clone(),
                tokens: Some(est_after),
                basis: "compaction".into(),
                reported_tokens: None,
            };
            let _ = self.store.set_session_context_usage(session_id, Some(&cu));
        }
        Ok(mem)
    }

    /// Full async compaction: acquires the session lock, runs LLM summarization (with structured
    /// fallback), records compaction usage & boundary, updates contextUsage, and emits live events.
    pub async fn compact_session_async(
        &self,
        session_id: &str,
        trigger: &str,
        instructions: Option<&str>,
    ) -> Result<CompactionOutcome, OrchestratorError> {
        let session_lock = {
            let mut locks = self.session_locks.lock().unwrap();
            locks
                .entry(session_id.to_string())
                .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = session_lock.lock().await;
        self.compact_session_inner(session_id, trigger, instructions, None, None)
            .await
    }

    /// Internal compaction runner (caller already holds `session_lock`).
    pub(crate) async fn compact_session_inner(
        &self,
        session_id: &str,
        trigger: &str,
        instructions: Option<&str>,
        run_id: Option<&str>,
        cancel: Option<CancellationToken>,
    ) -> Result<CompactionOutcome, OrchestratorError> {
        let cancel_tok = cancel.unwrap_or_default();
        let session = self.store.get_session(session_id)?;
        if session.archived {
            return Err(OrchestratorError::SessionArchived);
        }

        let _ = self.event_tx.send(SessionEvent::CompactionProgress {
            session_id: session.id.clone(),
            status: "running".into(),
        });

        let result = self
            .execute_compaction_body(&session, trigger, instructions, run_id, &cancel_tok)
            .await;

        match &result {
            Ok(_) => {
                let _ = self.event_tx.send(SessionEvent::CompactionProgress {
                    session_id: session.id.clone(),
                    status: "complete".into(),
                });
            }
            Err(OrchestratorError::Ai(AiError::Cancelled)) => {
                let _ = self.event_tx.send(SessionEvent::CompactionProgress {
                    session_id: session.id.clone(),
                    status: "cancelled".into(),
                });
            }
            Err(_) => {
                let _ = self.event_tx.send(SessionEvent::CompactionProgress {
                    session_id: session.id.clone(),
                    status: "failed".into(),
                });
            }
        }
        result
    }

    async fn execute_compaction_body(
        &self,
        session: &wuming_protocol::SessionRecord,
        trigger: &str,
        instructions: Option<&str>,
        run_id: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<CompactionOutcome, OrchestratorError> {
        let (model, api_key, official_auth) = self
            .resolve_session_execution_model(session)
            .await?;
        let provider_label = model_provider_label(&model);
        let all_items = self.store.list_transcript(&session.id)?;
        let prev = self.store.get_session_compaction_state(&session.id);

        let active_items: Vec<_> = match prev.first_kept_seq {
            Some(seq) => all_items.iter().filter(|i| i.seq >= seq).cloned().collect(),
            None => all_items.clone(),
        };

        if active_items.is_empty() && prev.summary.is_none() {
            return Err(OrchestratorError::Store(
                wuming_store::StoreError::InvalidState("当前会话还没有可压缩的对话记录".into()),
            ));
        }

        let prev_summary_tokens = prev
            .summary
            .as_deref()
            .map(estimate_tokens)
            .unwrap_or(0);
        let active_tokens: usize = active_items
            .iter()
            .map(estimate_transcript_item_tokens)
            .sum();
        let tokens_before = (prev_summary_tokens + active_tokens) as u64;

        // Calculate retention budget for recent messages.
        let ctx_win = model.context_window as usize;
        let mut keep_recent_tokens = match trigger {
            "overflow" => (ctx_win / 8).clamp(800, 8_000),
            "manual" => (ctx_win / 5).clamp(1_500, 12_000),
            _ => (ctx_win / 4).clamp(2_000, 20_000),
        };

        // If the trailing messages are a tool-result batch from an in-progress round, keep the
        // entire trailing assistant+tool batch intact so no orphan tool_result occurs.
        if active_items
            .last()
            .map(|i| i.role == TranscriptRole::Tool)
            .unwrap_or(false)
        {
            let mut batch_tokens = 0usize;
            for item in active_items.iter().rev() {
                batch_tokens += estimate_transcript_item_tokens(item);
                if item.role == TranscriptRole::Assistant {
                    break;
                }
            }
            if trigger != "overflow" {
                keep_recent_tokens = keep_recent_tokens.max(batch_tokens + 1);
            }
        }

        let force = trigger == "manual" || trigger == "overflow";
        let cut = select_compaction_cut_point(&active_items, keep_recent_tokens, force).or_else(
            || {
                if trigger == "threshold" {
                    // If fixed overhead or provider-reported tokens triggered compaction while
                    // active text alone was smaller than `keep_recent_tokens`, progressively
                    // step down retention so we actually free context instead of no-oping.
                    select_compaction_cut_point(
                        &active_items,
                        (keep_recent_tokens / 2).max(512),
                        false,
                    )
                    .or_else(|| select_compaction_cut_point(&active_items, 512, false))
                    .or_else(|| select_compaction_cut_point(&active_items, 512, true))
                } else if !active_items.is_empty() && force {
                    Some(active_items.len())
                } else {
                    None
                }
            },
        );

        let cut_idx = match cut {
            Some(c) if c > 0 => c,
            _ => {
                // Nothing can be cut (e.g. a single active item). Avoid saving redundant memory
                // rows on repeated threshold checks.
                if trigger == "threshold" {
                    if let Ok(existing) = self.store.list_memories(&session.id, false) {
                        if let Some(latest) = existing.into_iter().next() {
                            return Ok(CompactionOutcome {
                                memory: latest,
                                first_kept_seq: prev
                                    .first_kept_seq
                                    .unwrap_or_else(|| active_items.first().map(|i| i.seq).unwrap_or(0)),
                                tokens_before,
                                estimated_tokens_after: tokens_before,
                                usage: None,
                            });
                        }
                    }
                }
                let fallback_summary = prev.summary.clone().unwrap_or_else(|| {
                    build_structured_fallback_summary(None, &active_items, instructions, 4_000)
                });
                let first_seq = active_items.first().map(|i| i.seq).unwrap_or(0);
                let last_seq = active_items.last().map(|i| i.seq).unwrap_or(0);
                let digest = sha256_hex(&format!("{first_seq}:{last_seq}:{fallback_summary}"));
                let mem = self.store.save_memory(
                    &session.id,
                    trigger,
                    &fallback_summary,
                    &digest,
                    session.revision,
                    first_seq,
                    last_seq,
                )?;
                return Ok(CompactionOutcome {
                    memory: mem,
                    first_kept_seq: prev.first_kept_seq.unwrap_or(first_seq),
                    tokens_before,
                    estimated_tokens_after: tokens_before,
                    usage: None,
                });
            }
        };

        let to_summarize = &active_items[..cut_idx];
        let kept = &active_items[cut_idx..];
        let first_seq = to_summarize.first().map(|i| i.seq).unwrap_or(0);
        let last_seq = to_summarize.last().map(|i| i.seq).unwrap_or(0);
        let next_first_kept_seq = kept
            .first()
            .map(|i| i.seq)
            .unwrap_or_else(|| active_items.last().map(|i| i.seq + 1).unwrap_or(1));

        let mut compaction_usage: Option<TokenUsage> = None;
        let summary = if model.provider != ProviderKind::Demo {
            let compact_max_out = model.max_output_tokens.clamp(512, 2_048) as usize;

            // Phase 1 (Cache-Sharing / Prefix-Reuse Compaction):
            // For threshold and manual compactions that still fit safely inside the context window,
            // reuse the exact same system_prompt, stabilized tools, active message history,
            // thinking_level, and session_id so the compaction request itself hits 90%+ of the
            // warm prompt cache instead of re-prefilling the entire conversation at full cost.
            let mut prefix_reuse_summary: Option<String> = None;
            if trigger != "overflow" {
                if let Ok(workspace) = self.store.get_workspace(&session.workspace_id) {
                    let ws_path = Path::new(&workspace.root_path);
                    let discovered_skills = self.skills.discover(Some(ws_path));
                    let team_ctx = self.get_team_member_for_session(&session.id);
                    let bundle = self.build_session_prompt_bundle(
                        session,
                        &workspace,
                        &model,
                        &discovered_skills,
                        team_ctx.as_ref(),
                    );
                    let fixed_overhead = estimate_tokens(&bundle.system_prompt)
                        + estimate_tokens(&serde_json::to_string(&bundle.tools).unwrap_or_default());
                    let total_prefix_est = fixed_overhead + prev_summary_tokens + active_tokens + 2_048;
                    if total_prefix_est < (ctx_win.saturating_mul(95) / 100) {
                        // Hydrate any historical user images so the prefix matches normal turns byte-for-byte.
                        let mut img_cache: std::collections::HashMap<String, Vec<wuming_ai::ImageAttachment>> =
                            std::collections::HashMap::new();
                        for item in &active_items {
                            if item.role == TranscriptRole::User {
                                if let Some(ref raw_ids) = item.artifact_id {
                                    let mut imgs = Vec::new();
                                    for aid in raw_ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                                        if let Ok(meta) = self.store.get_artifact_meta(aid) {
                                            if meta.mime_type.starts_with("image/")
                                                && meta.size_bytes <= 20 * 1024 * 1024
                                            {
                                                if let Ok((_, bytes)) = self.store.read_artifact(aid) {
                                                    use base64::Engine as _;
                                                    imgs.push(wuming_ai::ImageAttachment::new(
                                                        meta.mime_type,
                                                        base64::engine::general_purpose::STANDARD.encode(&bytes),
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                    if !imgs.is_empty() {
                                        img_cache.insert(item.id.clone(), imgs);
                                    }
                                }
                            }
                        }
                        let mut reuse_messages = crate::build_active_messages(
                            &all_items,
                            &prev,
                            if img_cache.is_empty() { None } else { Some(&img_cache) },
                        );
                        let extra_instr = instructions
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| format!("\n用户特别指定的保留要求：{s}"))
                            .unwrap_or_default();
                        reuse_messages.push(ChatMessage::User {
                            content: format!(
                                "[系统上下文压缩指令 — 请勿调用任何工具，直接输出纯文本摘要]\n\
                                 请将以上较早阶段对话（消息 #{first_seq} 至 #{last_seq}，包含先前已有摘要）压缩为一份结构清晰、信息高密度的中文续作摘要（控制在 1500 字以内），保留所有关键文件路径、函数/配置名、已确认结论、报错原因与未完成事项，不要编造信息，不要调用工具。{extra_instr}\n\n\
                                 请按以下 5 节输出：\n\
                                 1. 当前目标与核心背景\n\
                                 2. 关键约束与用户偏好\n\
                                 3. 已完成工作与关键结论\n\
                                 4. 涉及的文件、命令与技术细节\n\
                                 5. 未完成事项与下一步计划"
                            ),
                        });
                        let mut reuse_req = CompletionRequest {
                            model: model.clone(),
                            api_key: api_key.clone(),
                            official_auth: official_auth.clone(),
                            system_prompt: bundle.system_prompt,
                            messages: reuse_messages,
                            tools: bundle.tools,
                            thinking_level: session.thinking_level,
                            temperature: None,
                            session_id: Some(session.id.clone()),
                        };
                        let started_at = Utc::now().timestamp_millis();
                        let (tx, _rx) = mpsc::unbounded_channel();
                        let mut reuse_res = self
                            .ai
                            .complete_stream(&reuse_req, tx.clone(), cancel.clone())
                            .await;
                        if let Err(AiError::ProviderStatus { status: 401, .. }) = &reuse_res {
                            if let Some((official_provider, _)) =
                                wuming_protocol::parse_official_model_profile_id(&model.id)
                            {
                                let prev_access = match &official_auth {
                                    Some(OfficialAuth::AnthropicOAuth { access_token })
                                    | Some(OfficialAuth::OpenAiCodex { access_token, .. })
                                    | Some(OfficialAuth::XaiOAuth { access_token }) => access_token.as_str(),
                                    Some(OfficialAuth::DeepSeekAccount { token }) => token.as_str(),
                                    None => "",
                                };
                                if let Ok(Some(fresh)) = self
                                    .official
                                    .force_refresh_auth(official_provider, prev_access)
                                    .await
                                {
                                    reuse_req.official_auth = Some(fresh);
                                    reuse_res = self
                                        .ai
                                        .complete_stream(&reuse_req, tx, cancel.clone())
                                        .await;
                                }
                            }
                        }
                        match reuse_res {
                            Ok(resp) => {
                                let finished_at = Utc::now().timestamp_millis();
                                if resp.usage.total_tokens() > 0 {
                                    let cmp_cost = estimate_usage_cost_usd(&model.model_id, &resp.usage);
                                    let _ = self.store.add_session_usage_with_cost(
                                        &session.id,
                                        &resp.usage,
                                        cmp_cost,
                                    );
                                    let req_rec = UsageRequestRecord {
                                        request_id: format!("req_cmp_{}", Uuid::new_v4().simple()),
                                        session_id: session.id.clone(),
                                        run_id: run_id.map(ToOwned::to_owned),
                                        model_provider: provider_label.clone(),
                                        model_id: model.model_id.clone(),
                                        usage: resp.usage.clone(),
                                        started_at: Some(started_at),
                                        finished_at: Some(finished_at),
                                        first_content_at: resp.first_content_at,
                                        cache_diagnostic: None,
                                        cache_usage_evidence: Some(resp.cache_usage_evidence.clone()),
                                        purpose: "compaction".into(),
                                        data_source: "provider".into(),
                                        status: "complete".into(),
                                        created_at: Utc::now(),
                                    };
                                    let _ = self.store.save_usage_request(&req_rec);
                                    compaction_usage = Some(resp.usage);
                                }
                                let trimmed = resp.text.trim();
                                if !trimmed.is_empty() && resp.tool_calls.is_empty() {
                                    prefix_reuse_summary = Some(trimmed.chars().take(12_000).collect());
                                }
                            }
                            Err(AiError::Cancelled) => {
                                return Err(OrchestratorError::Ai(AiError::Cancelled));
                            }
                            Err(err) => {
                                tracing::warn!(
                                    session_id = %session.id,
                                    error = %err,
                                    "prefix-reuse compaction failed; falling back to standalone compaction"
                                );
                            }
                        }
                    }
                }
            }

            if let Some(reused) = prefix_reuse_summary {
                reused
            } else {
                // Phase 2 Fallback (Standalone Compaction): used for overflow recovery or if
                // prefix-reuse compaction could not produce a clean summary.
                let prev_summary_chars = prev
                    .summary
                    .as_deref()
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
                // Budget conservatively for CJK (~1 token/char) so the compaction call itself
                // never overflows 32K/64K context windows.
                let safe_input_chars = ctx_win
                    .saturating_sub(compact_max_out + prev_summary_chars + 2_000)
                    .saturating_mul(55)
                    / 100;
                let max_input_chars = safe_input_chars.clamp(4_000, 80_000);
                let prompt_text = build_compaction_llm_prompt(
                    prev.summary.as_deref(),
                    to_summarize,
                    instructions,
                    max_input_chars,
                );
                let mut compact_model = model.clone();
                compact_model.max_output_tokens = compact_max_out as u32;

                let mut compact_req = CompletionRequest {
                    model: compact_model,
                    api_key: api_key.clone(),
                    official_auth: official_auth.clone(),
                    system_prompt: "你是对话上下文压缩专家。请忠实、精炼地总结早期对话，保留所有关键事实、代码路径、决策与未完成任务，不要编造信息。".into(),
                    messages: vec![ChatMessage::User {
                        content: prompt_text,
                    }],
                    tools: vec![],
                    thinking_level: ThinkingLevel::Off,
                    temperature: Some(0.2),
                    session_id: None,
                };

                let started_at = Utc::now().timestamp_millis();
                let (tx, _rx) = mpsc::unbounded_channel();
                let mut llm_res = self
                    .ai
                    .complete_stream(&compact_req, tx.clone(), cancel.clone())
                    .await;
                if let Err(AiError::ProviderStatus { status: 401, .. }) = &llm_res {
                    if let Some((official_provider, _)) =
                        wuming_protocol::parse_official_model_profile_id(&model.id)
                    {
                        let prev_access = match &official_auth {
                            Some(OfficialAuth::AnthropicOAuth { access_token })
                            | Some(OfficialAuth::OpenAiCodex { access_token, .. })
                            | Some(OfficialAuth::XaiOAuth { access_token }) => access_token.as_str(),
                            Some(OfficialAuth::DeepSeekAccount { token }) => token.as_str(),
                            None => "",
                        };
                        if let Ok(Some(fresh)) = self
                            .official
                            .force_refresh_auth(official_provider, prev_access)
                            .await
                        {
                            compact_req.official_auth = Some(fresh);
                            llm_res = self
                                .ai
                                .complete_stream(&compact_req, tx, cancel.clone())
                                .await;
                        }
                    }
                }

                match llm_res {
                    Ok(resp) => {
                        let finished_at = Utc::now().timestamp_millis();
                        if resp.usage.total_tokens() > 0 {
                            let cmp_cost = estimate_usage_cost_usd(&model.model_id, &resp.usage);
                            let _ = self.store.add_session_usage_with_cost(
                                &session.id,
                                &resp.usage,
                                cmp_cost,
                            );
                            let req_rec = UsageRequestRecord {
                                request_id: format!("req_cmp_{}", Uuid::new_v4().simple()),
                                session_id: session.id.clone(),
                                run_id: run_id.map(ToOwned::to_owned),
                                model_provider: provider_label.clone(),
                                model_id: model.model_id.clone(),
                                usage: resp.usage.clone(),
                                started_at: Some(started_at),
                                finished_at: Some(finished_at),
                                first_content_at: resp.first_content_at,
                                cache_diagnostic: None,
                                cache_usage_evidence: Some(resp.cache_usage_evidence.clone()),
                                purpose: "compaction".into(),
                                data_source: "provider".into(),
                                status: "complete".into(),
                                created_at: Utc::now(),
                            };
                            let _ = self.store.save_usage_request(&req_rec);
                            compaction_usage = Some(resp.usage);
                        }
                        let trimmed = resp.text.trim();
                        if trimmed.is_empty() {
                            build_structured_fallback_summary(
                                prev.summary.as_deref(),
                                to_summarize,
                                instructions,
                                4_000,
                            )
                        } else {
                            trimmed.chars().take(12_000).collect()
                        }
                    }
                    Err(AiError::Cancelled) => return Err(OrchestratorError::Ai(AiError::Cancelled)),
                    Err(err) => {
                        tracing::warn!(
                            session_id = %session.id,
                            error = %err,
                            "LLM compaction summary failed, falling back to structured summary"
                        );
                        build_structured_fallback_summary(
                            prev.summary.as_deref(),
                            to_summarize,
                            instructions,
                            4_000,
                        )
                    }
                }
            }
        } else {
            build_structured_fallback_summary(
                prev.summary.as_deref(),
                to_summarize,
                instructions,
                4_000,
            )
        };

        let digest = sha256_hex(&format!("{first_seq}:{last_seq}:{summary}"));
        let mem = self.store.save_memory(
            &session.id,
            trigger,
            &summary,
            &digest,
            session.revision,
            first_seq,
            last_seq,
        )?;
        self.store.set_session_compaction_state(
            &session.id,
            Some(next_first_kept_seq),
            Some(&summary),
        )?;

        let kept_tokens: usize = kept.iter().map(estimate_transcript_item_tokens).sum();
        let estimated_tokens_after = (estimate_tokens(&summary) + kept_tokens + 600) as u64;
        let ctx_usage = ContextUsageState {
            model_provider: provider_label,
            model_id: model.model_id.clone(),
            tokens: Some(estimated_tokens_after),
            basis: "compaction".into(),
            reported_tokens: None,
        };
        let rev = self
            .store
            .set_session_context_usage(&session.id, Some(&ctx_usage))?;

        if let Some(rid) = run_id {
            let _ = self.store.append_trajectory_event(
                rid,
                "compaction.completed",
                json!({
                    "memoryId": mem.id,
                    "trigger": trigger,
                    "firstKeptSeq": next_first_kept_seq,
                    "tokensBefore": tokens_before,
                    "estimatedTokensAfter": estimated_tokens_after
                }),
            );
        }

        let _ = self.event_tx.send(SessionEvent::ContextUpdated {
            session_id: session.id.clone(),
            revision: rev,
            context_usage: ctx_usage,
        });

        Ok(CompactionOutcome {
            memory: mem,
            first_kept_seq: next_first_kept_seq,
            tokens_before,
            estimated_tokens_after,
            usage: compaction_usage,
        })
    }

    /// Spawn a depth-bounded child session (max depth 3), run it, and publish its result to parent.
    pub fn spawn_subagent<'a>(
        &'a self,
        parent_session_id: &'a str,
        name: &'a str,
        task: &'a str,
        budget_usd: Option<f64>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(String, RunRecord, String), OrchestratorError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let child = self
                .store
                .create_child_session(parent_session_id, name, budget_usd)?;
            let run = self.run_turn(&child.id, task).await?;
            let child_items = self.store.list_transcript(&child.id)?;
            let summary = child_items
                .iter()
                .rev()
                .find(|i| i.role == TranscriptRole::Assistant && !i.content.trim().is_empty())
                .map(|i| i.content.clone())
                .unwrap_or_else(|| format!("子助手完成（状态: {}）", run.status.as_str()));

            // Publish idempotent summary back to parent transcript
            let _ = self.store.append_transcript_item(NewTranscriptItem {
                session_id: parent_session_id.to_string(),
                run_id: None,
                role: TranscriptRole::Tool,
                content: format!("[子助手 {} ({}) 结果]\n{}", name, child.id, summary),
                prompt_context: None,
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![],
                tool_call_id: Some(format!("subagent:{}", child.id)),
                tool_name: Some("subagent".into()),
                is_error: run.status != wuming_protocol::RunStatus::Completed,
                artifact_id: None,
            });
            let _ = self.store.add_session_usage(parent_session_id, &run.usage);
            Ok((child.id, run, summary))
        })
    }

    /// Descendant-first cascade cancellation.
    pub fn cancel_session_cascade(&self, session_id: &str) -> usize {
        let mut count = 0usize;
        if let Ok(children) = self.store.list_child_sessions(session_id) {
            for child in children {
                count += self.cancel_session_cascade(&child.id);
            }
        }
        if self.cancel_session_run(session_id) {
            count += 1;
        }
        count
    }

    /// Execute a durable Goal (supports optional multi-step DAG plan and independent reviewer rounds).
    pub async fn run_goal(&self, goal_id: &str) -> Result<GoalRecord, OrchestratorError> {
        let goal = self.store.get_goal(goal_id)?;
        self.store
            .update_goal(goal_id, GoalStatus::Running, 1, None, None)?;

        // If goal has a multi-step DAG plan, run steps respecting dependencies
        if !goal.plan_steps.is_empty() {
            let mut completed: HashSet<String> = HashSet::new();
            let mut results: HashMap<String, String> = HashMap::new();
            let total = goal.plan_steps.len();

            while completed.len() < total {
                let ready: Vec<_> = goal
                    .plan_steps
                    .iter()
                    .filter(|s| !completed.contains(&s.id))
                    .filter(|s| s.depends_on.iter().all(|d| completed.contains(d)))
                    .cloned()
                    .collect();
                if ready.is_empty() {
                    return Ok(self.store.update_goal(
                        goal_id,
                        GoalStatus::Failed,
                        1,
                        None,
                        Some("计划步骤依赖无法满足，已中止"),
                    )?);
                }

                for step in ready {
                    if let Ok(cur) = self.store.get_goal(goal_id) {
                        if matches!(cur.status, GoalStatus::Paused | GoalStatus::Cancelled) {
                            return Ok(cur);
                        }
                    }
                    let dep_ctx = step
                        .depends_on
                        .iter()
                        .filter_map(|d| results.get(d).map(|r| format!("- {d}: {r}")))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let prompt = if dep_ctx.is_empty() {
                        format!("执行目标步骤 [{}]：{}\n\n{}", step.id, step.title, step.objective)
                    } else {
                        format!(
                            "执行目标步骤 [{}]：{}\n\n{}\n\n前置步骤结果：\n{}",
                            step.id, step.title, step.objective, dep_ctx
                        )
                    };
                    let (child_id, run, summary) = self
                        .spawn_subagent(&goal.session_id, &step.title, &prompt, None)
                        .await?;
                    let _ = self.store.update_goal(
                        goal_id,
                        GoalStatus::Running,
                        1,
                        Some(&child_id),
                        None,
                    );
                    if run.status != wuming_protocol::RunStatus::Completed {
                        return Ok(self.store.update_goal(
                            goal_id,
                            GoalStatus::Failed,
                            1,
                            Some(&child_id),
                            Some(&format!("步骤 {} 失败: {}", step.id, summary)),
                        )?);
                    }
                    completed.insert(step.id.clone());
                    results.insert(step.id.clone(), summary);
                }
            }

            let combined = goal
                .plan_steps
                .iter()
                .map(|s| {
                    format!(
                        "### {} ({})\n{}",
                        s.title,
                        s.id,
                        results.get(&s.id).cloned().unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            return Ok(self.store.update_goal(
                goal_id,
                GoalStatus::Passed,
                1,
                None,
                Some(&combined),
            )?);
        }

        // Single-goal execution with optional independent reviewer rounds
        let mut feedback: Option<String> = None;
        let max_rounds = goal.max_rounds.clamp(1, 5);
        for round in 1..=max_rounds {
            if let Ok(cur) = self.store.get_goal(goal_id) {
                if matches!(cur.status, GoalStatus::Paused | GoalStatus::Cancelled) {
                    return Ok(cur);
                }
            }
            let worker_prompt = match &feedback {
                Some(fb) => format!(
                    "目标：{}\n要求：{}\n\n上一轮审查反馈（请逐项修复）：\n{}",
                    goal.title, goal.objective, fb
                ),
                None => format!("目标：{}\n要求：{}", goal.title, goal.objective),
            };
            let (worker_sid, worker_run, worker_summary) = self
                .spawn_subagent(
                    &goal.session_id,
                    &format!("{} - 执行第{}轮", goal.title, round),
                    &worker_prompt,
                    None,
                )
                .await?;
            self.store.update_goal(
                goal_id,
                GoalStatus::Running,
                round,
                Some(&worker_sid),
                Some(&worker_summary),
            )?;

            if worker_run.status != wuming_protocol::RunStatus::Completed {
                return Ok(self.store.update_goal(
                    goal_id,
                    GoalStatus::Failed,
                    round,
                    Some(&worker_sid),
                    Some(&worker_summary),
                )?);
            }

            if goal.success_criteria.is_empty() {
                return Ok(self.store.update_goal(
                    goal_id,
                    GoalStatus::Passed,
                    round,
                    Some(&worker_sid),
                    Some(&worker_summary),
                )?);
            }

            // Independent Reviewer child session
            let criteria_list = goal
                .success_criteria
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{}. {}", i + 1, c))
                .collect::<Vec<_>>()
                .join("\n");
            let review_prompt = format!(
                "你是独立验收审查员。请基于工作区实际状态审查以下执行结果是否全部满足验收标准。\n\
                 目标：{}\n验收标准：\n{}\n\n执行者报告：\n{}\n\n\
                 请严格在回复第一行输出 PASS 或 FAIL，并在后续给出简明依据。",
                goal.title, criteria_list, worker_summary
            );
            let (_, _, review_summary) = self
                .spawn_subagent(
                    &goal.session_id,
                    &format!("{} - 审查第{}轮", goal.title, round),
                    &review_prompt,
                    None,
                )
                .await?;

            let upper = review_summary.trim().to_ascii_uppercase();
            let passed = upper.starts_with("PASS")
                || (!upper.starts_with("FAIL") && review_summary.contains("演示模式"));
            if passed {
                return Ok(self.store.update_goal(
                    goal_id,
                    GoalStatus::Passed,
                    round,
                    Some(&worker_sid),
                    Some(&format!("{worker_summary}\n\n[审查通过]\n{review_summary}")),
                )?);
            }
            feedback = Some(review_summary);
        }

        Ok(self.store.update_goal(
            goal_id,
            GoalStatus::Failed,
            max_rounds,
            None,
            feedback.as_deref(),
        )?)
    }

    /// Execute an Agent Team task via its assigned member session and broadcast the result.
    pub async fn run_team_task(
        &self,
        team_id: &str,
        task_id: &str,
    ) -> Result<String, OrchestratorError> {
        let tasks = self.store.list_team_tasks(team_id)?;
        let task = tasks
            .iter()
            .find(|t| t.id == task_id)
            .ok_or_else(|| wuming_store::StoreError::NotFound(format!("team task {task_id}")))?
            .clone();

        for dep in &task.depends_on {
            let dep_done = tasks
                .iter()
                .find(|t| &t.id == dep)
                .map(|t| t.status == "completed")
                .unwrap_or(false);
            if !dep_done {
                return Err(wuming_store::StoreError::InvalidState(format!(
                    "dependency task '{dep}' is not yet completed"
                ))
                .into());
            }
        }

        let members = self.store.list_team_members(team_id)?;
        let member = match &task.assignee_member_id {
            Some(mid) => members.into_iter().find(|m| &m.id == mid),
            None => members.into_iter().next(),
        }
        .ok_or_else(|| wuming_store::StoreError::NotFound("team member".into()))?;

        self.store.update_team_task(&task.id, "running", None)?;
        let prompt = format!(
            "你是团队成员 {}（角色：{}）。请完成分配给你的任务：\n标题：{}\n详情：{}",
            member.name, member.role, task.title, task.description
        );
        let run = self.run_turn(&member.session_id, &prompt).await?;
        let transcript = self.store.list_transcript(&member.session_id)?;
        let summary = transcript
            .iter()
            .rev()
            .find(|i| i.role == TranscriptRole::Assistant && !i.content.trim().is_empty())
            .map(|i| i.content.clone())
            .unwrap_or_else(|| format!("任务结束（状态: {}）", run.status.as_str()));

        let status = if run.status == wuming_protocol::RunStatus::Completed {
            "completed"
        } else {
            "failed"
        };
        self.store
            .update_team_task(&task.id, status, Some(&summary))?;
        self.store.post_team_message(
            team_id,
            &member.name,
            None,
            &format!("[任务 {} -> {}] {}", task.title, status, summary),
        )?;
        Ok(summary)
    }

    /// Execute a single automation run immediately and persist its history in `automation_runs`.
    pub async fn run_automation_now(
        &self,
        automation_id: &str,
        trigger_kind: &str,
    ) -> Result<wuming_protocol::AutomationRunRecord, OrchestratorError> {
        let auto = self.store.get_automation(automation_id)?;
        let run_rec = self.store.record_automation_run(
            &auto.id,
            &auto.session_id,
            trigger_kind,
            "running",
            None,
            None,
            0,
            0,
        )?;
        let prompt = format!("[定时任务: {}]\n{}", auto.name, auto.objective);
        match self.run_turn(&auto.session_id, &prompt).await {
            Ok(turn_run) => {
                let transcript = self.store.list_transcript(&auto.session_id).unwrap_or_default();
                let summary = transcript
                    .iter()
                    .rev()
                    .find(|i| i.role == TranscriptRole::Assistant && !i.content.trim().is_empty())
                    .map(|i| i.content.clone());
                let st = if turn_run.status == wuming_protocol::RunStatus::Completed {
                    "completed"
                } else {
                    "failed"
                };
                let _ = self.store.finish_automation_run(
                    &run_rec.id,
                    st,
                    summary.as_deref(),
                    turn_run.error_message.as_deref(),
                    turn_run.usage.input_tokens,
                    turn_run.usage.output_tokens,
                );
                let mut updated = run_rec;
                updated.status = st.into();
                updated.summary = summary;
                updated.error_message = turn_run.error_message;
                updated.input_tokens = turn_run.usage.input_tokens;
                updated.output_tokens = turn_run.usage.output_tokens;
                updated.finished_at = Some(Utc::now());
                Ok(updated)
            }
            Err(err) => {
                let err_s = err.to_string();
                let _ = self.store.finish_automation_run(
                    &run_rec.id,
                    "failed",
                    None,
                    Some(&err_s),
                    0,
                    0,
                );
                Err(err)
            }
        }
    }

    /// Poll and dispatch due scheduled automations in the background.
    pub fn spawn_automation_poller(
        &self,
        poll_interval: Duration,
        shutdown: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let orch = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(poll_interval) => {
                        if let Ok(due_list) = orch.store.claim_due_automations(Utc::now()) {
                            for auto in due_list {
                                let runner = orch.clone();
                                let aid = auto.id.clone();
                                tokio::spawn(async move {
                                    let _ = runner.run_automation_now(&aid, "scheduled").await;
                                });
                            }
                        }
                    }
                }
            }
        })
    }

    /// Evaluate a terminal run and optionally produce an Ed25519 signed attestation.
    pub fn evaluate_run(
        &self,
        session_id: &str,
        run_id: &str,
        graders: &[GraderSpec],
    ) -> Result<(EvaluationReport, SignedAttestation), OrchestratorError> {
        let runs = self.store.list_runs(session_id, 100)?;
        let run = runs
            .into_iter()
            .find(|r| r.id == run_id)
            .ok_or_else(|| wuming_store::StoreError::NotFound(format!("run {run_id}")))?;
        let events = self.store.list_trajectory_events(run_id)?;
        let store_ref = &self.store;
        let report = run_graders(run_id, &events, run.status, graders, |art_id| {
            store_ref
                .read_artifact(art_id)
                .ok()
                .map(|(meta, bytes)| (meta.sha256, bytes))
        })
        .map_err(|e| wuming_store::StoreError::InvalidState(e.to_string()))?;

        let signer = AttestationSigner::load_or_create(self.store.data_dir())
            .map_err(|e| wuming_store::StoreError::InvalidState(e.to_string()))?;
        let attestation = signer.sign(&report);
        Ok((report, attestation))
    }
}
