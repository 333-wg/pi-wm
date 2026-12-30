pub mod official;
pub mod teams;
pub mod workflows;

pub use official::OfficialAccountManager;
pub use workflows::SubagentLaunchOptions;

use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine as _};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wuming_ai::{
    sanitize_chat_messages, stabilize_tool_definitions, AiClient, AiError, AiToolDefinition,
    ChatMessage, CompletionRequest, ImageAttachment, OfficialAuth, StreamDelta,
};
use wuming_context::{
    assemble_context, build_capability_plan, estimate_tokens, estimate_transcript_item_tokens,
    is_context_overflow_error, is_context_overflow_message, load_workspace_context_fragments,
    search_memories, sha256_hex, CacheScope, CapabilityPlan, ContextFragmentInput, ContextPlan,
    PromptCacheObserver,
};
use wuming_mcp::McpManager;
use wuming_protocol::{
    estimate_usage_cost_usd, model_provider_label, parse_official_model_profile_id,
    request_context_usage, ApprovalStatus, CompactionState, ExecutionEnvironment, MemoryLifecycle,
    ModelProfile, ProviderKind, RunRecord, RunStatus, SessionEvent, ThinkingLevel, TokenUsage,
    TranscriptItem, TranscriptRole, UsageRequestRecord,
};
use wuming_sandbox::{
    builtin_tool_definitions, check_sandbox_allowed, execute_tool, requires_approval,
    summarize_tool_call, terminal::TerminalManager, SandboxError, WorkspaceGuard,
};
use wuming_skills::{route_skills, skill_discovery_prompt, SkillManager};
use wuming_store::{
    extract_clean_prompt_excerpt, sanitize_ai_session_title, suggest_fallback_session_title,
    NewTranscriptItem, Store, StoreError,
};

const DEFAULT_MAX_TOOL_ROUNDS: usize = 200;
const HARD_MAX_TOOL_ROUNDS: usize = 1_000;
const MAX_OVERFLOW_RETRIES_PER_TURN: usize = 6;
const MAX_PAUSE_TURN_CONTINUATIONS: usize = 4;
const MAX_EMPTY_RETRIES_PER_TURN: usize = 3;
const STUCK_LOOP_NUDGE_THRESHOLD: usize = 4;
const STUCK_LOOP_STOP_THRESHOLD: usize = 6;

fn parse_max_tool_rounds_value(raw: &str) -> Option<usize> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    if matches!(trimmed.as_str(), "0" | "unlimited" | "none" | "off" | "inf") {
        return Some(HARD_MAX_TOOL_ROUNDS);
    }
    trimmed
        .parse::<usize>()
        .ok()
        .map(|n| n.clamp(1, HARD_MAX_TOOL_ROUNDS))
}

pub fn resolve_max_tool_rounds(override_limit: Option<usize>) -> usize {
    if let Some(n) = override_limit {
        return n.clamp(1, HARD_MAX_TOOL_ROUNDS);
    }
    if let Ok(raw) = std::env::var("WUMING_MAX_TOOL_ROUNDS") {
        if let Some(parsed) = parse_max_tool_rounds_value(&raw) {
            return parsed;
        }
    }
    DEFAULT_MAX_TOOL_ROUNDS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopVerdict {
    Continue,
    Nudge(usize),
    Break(usize),
}

#[derive(Default)]
struct ToolLoopDetector {
    last_round_fp: Option<String>,
    consecutive_identical_rounds: usize,
    last_error_call_fp: Option<String>,
    consecutive_identical_error_calls: usize,
}

impl ToolLoopDetector {
    fn observe(&mut self, outcomes: &[(String, Value, bool, String)]) -> LoopVerdict {
        if outcomes.is_empty() {
            self.reset();
            return LoopVerdict::Continue;
        }
        let mut call_sig = String::new();
        let mut outcome_sig = String::new();
        let mut all_errored = true;
        for (name, args, is_err, content) in outcomes {
            if !*is_err {
                all_errored = false;
            }
            call_sig.push_str(name);
            call_sig.push(':');
            call_sig.push_str(&serde_json::to_string(args).unwrap_or_default());
            call_sig.push('\n');

            outcome_sig.push_str(if *is_err { "E:" } else { "O:" });
            outcome_sig.push_str(&sha256_hex(content.trim()));
            outcome_sig.push('\n');
        }
        let call_fp = sha256_hex(&call_sig);
        let round_fp = sha256_hex(&format!("{call_fp}::{outcome_sig}"));

        if self.last_round_fp.as_deref() == Some(round_fp.as_str()) {
            self.consecutive_identical_rounds += 1;
        } else {
            self.last_round_fp = Some(round_fp);
            self.consecutive_identical_rounds = 1;
        }

        if all_errored {
            if self.last_error_call_fp.as_deref() == Some(call_fp.as_str()) {
                self.consecutive_identical_error_calls += 1;
            } else {
                self.last_error_call_fp = Some(call_fp);
                self.consecutive_identical_error_calls = 1;
            }
        } else {
            self.last_error_call_fp = None;
            self.consecutive_identical_error_calls = 0;
        }

        let streak = self
            .consecutive_identical_rounds
            .max(self.consecutive_identical_error_calls);
        if streak >= STUCK_LOOP_STOP_THRESHOLD {
            LoopVerdict::Break(streak)
        } else if streak >= STUCK_LOOP_NUDGE_THRESHOLD {
            LoopVerdict::Nudge(streak)
        } else {
            LoopVerdict::Continue
        }
    }

    fn reset(&mut self) {
        self.last_round_fp = None;
        self.consecutive_identical_rounds = 0;
        self.last_error_call_fp = None;
        self.consecutive_identical_error_calls = 0;
    }
}

#[derive(Debug, Clone, Copy)]
enum WrapupKind {
    MaxToolRounds {
        max_rounds: usize,
        skipped_tools: usize,
    },
    StuckToolLoop {
        repeat_count: usize,
    },
}

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateActivitySnapshot {
    pub busy: bool,
    pub terminals: usize,
    pub running: usize,
    pub queued: usize,
    pub goals: usize,
}

#[derive(Debug, Error)]
pub enum OrchestratorError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("sandbox error: {0}")]
    Sandbox(#[from] SandboxError),
    #[error("ai error: {0}")]
    Ai(#[from] AiError),
    #[error("session is archived and read-only")]
    SessionArchived,
    #[error("session cost budget exceeded")]
    BudgetExceeded,
    #[error("prompt cannot be empty")]
    EmptyPrompt,
}

static NEXT_CANCEL_TOKEN_ID: AtomicU64 = AtomicU64::new(1);

struct ActiveCancelGuard {
    cancels: Arc<Mutex<HashMap<String, (u64, CancellationToken)>>>,
    session_id: String,
    token_id: u64,
    released: bool,
}

impl ActiveCancelGuard {
    fn register(
        cancels: Arc<Mutex<HashMap<String, (u64, CancellationToken)>>>,
        session_id: String,
        token: CancellationToken,
    ) -> Self {
        let token_id = NEXT_CANCEL_TOKEN_ID.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = cancels.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(session_id.clone(), (token_id, token));
        }
        Self {
            cancels,
            session_id,
            token_id,
            released: false,
        }
    }

    fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut map = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(map.get(&self.session_id), Some((id, _)) if *id == self.token_id) {
            map.remove(&self.session_id);
        }
    }
}

impl Drop for ActiveCancelGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(Clone)]
pub struct Orchestrator {
    pub(crate) store: Store,
    ai: AiClient,
    official: OfficialAccountManager,
    terminals: TerminalManager,
    skills: SkillManager,
    mcp: McpManager,
    pi_dive: wuming_pi_dive::PiDiveRuntime,
    event_tx: broadcast::Sender<SessionEvent>,
    session_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    active_cancels: Arc<Mutex<HashMap<String, (u64, CancellationToken)>>>,
    pub(crate) bg_subagents: Arc<Mutex<HashMap<String, workflows::BgSubagentRuntimeEntry>>>,
    pending_approvals: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
    cache_observers: Arc<Mutex<HashMap<String, PromptCacheObserver>>>,
    max_tool_rounds_override: Option<usize>,
    pub(crate) team_runtime: teams::TeamRuntimeState,
}

impl Orchestrator {
    pub fn new(store: Store) -> Self {
        let (event_tx, _) = broadcast::channel(4096);
        let data_dir = store.data_dir().to_path_buf();
        let official = OfficialAccountManager::new(store.clone());
        let ai = AiClient::new();
        let pi_dive = wuming_pi_dive::PiDiveRuntime::new(&data_dir, ai.clone());
        let pi_dive_for_skills = pi_dive.clone();
        Self {
            store,
            ai,
            official,
            terminals: TerminalManager::new(),
            skills: SkillManager::new(&data_dir).with_managed_enabled(move |id| {
                if id == "pi-dive" {
                    Some(pi_dive_for_skills.is_enabled())
                } else {
                    None
                }
            }),
            mcp: McpManager::new(&data_dir),
            pi_dive,
            event_tx,
            session_locks: Arc::new(Mutex::new(HashMap::new())),
            active_cancels: Arc::new(Mutex::new(HashMap::new())),
            bg_subagents: Arc::new(Mutex::new(HashMap::new())),
            pending_approvals: Arc::new(Mutex::new(HashMap::new())),
            cache_observers: Arc::new(Mutex::new(HashMap::new())),
            max_tool_rounds_override: None,
            team_runtime: teams::TeamRuntimeState::default(),
        }
    }

    pub fn with_max_tool_rounds(mut self, max_rounds: usize) -> Self {
        self.max_tool_rounds_override = Some(max_rounds.clamp(1, HARD_MAX_TOOL_ROUNDS));
        self
    }

    pub fn max_tool_rounds(&self) -> usize {
        resolve_max_tool_rounds(self.max_tool_rounds_override)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn ai(&self) -> &AiClient {
        &self.ai
    }

    pub fn official(&self) -> &OfficialAccountManager {
        &self.official
    }

    pub async fn resolve_execution_model(
        &self,
        profile_id: &str,
    ) -> Result<(ModelProfile, Option<String>, Option<OfficialAuth>), OrchestratorError> {
        if let Some((provider, _)) = parse_official_model_profile_id(profile_id) {
            let model = self.official.resolve_profile_by_id(profile_id).ok_or_else(|| {
                StoreError::NotFound(format!("official model {profile_id}"))
            })?;
            let auth = self
                .official
                .resolve_auth(provider)
                .await
                .map_err(|msg| OrchestratorError::Ai(AiError::InvalidResponse(msg)))?;
            return Ok((model, None, Some(auth)));
        }
        match self.store.get_model(profile_id) {
            Ok(model) => {
                let api_key = self.store.get_model_api_key(&model.id)?;
                Ok((model, api_key, None))
            }
            Err(StoreError::NotFound(_)) => self.resolve_default_execution_model().await,
            Err(err) => Err(OrchestratorError::Store(err)),
        }
    }

    pub async fn resolve_default_execution_model(
        &self,
    ) -> Result<(ModelProfile, Option<String>, Option<OfficialAuth>), OrchestratorError> {
        let default_model = self.store.get_default_model()?;
        if default_model.provider == ProviderKind::Demo {
            if let Some(official_model) = self.official.first_logged_in_model_profile() {
                if let Some((provider, _)) = parse_official_model_profile_id(&official_model.id) {
                    if let Ok(auth) = self.official.resolve_auth(provider).await {
                        return Ok((official_model, None, Some(auth)));
                    }
                }
            }
        }
        let api_key = self.store.get_model_api_key(&default_model.id)?;
        Ok((default_model, api_key, None))
    }

    /// Resolve the execution model for a session, automatically falling back to the active
    /// default model (and persisting the rebind) when the session's bound model was deleted
    /// or its official account was logged out while another real model is available.
    pub async fn resolve_session_execution_model(
        &self,
        session: &wuming_protocol::SessionRecord,
    ) -> Result<(ModelProfile, Option<String>, Option<OfficialAuth>), OrchestratorError> {
        match self.resolve_execution_model(&session.model_profile_id).await {
            Ok(resolved) => {
                if resolved.0.id != session.model_profile_id {
                    tracing::warn!(
                        session_id = %session.id,
                        stale_model_profile_id = %session.model_profile_id,
                        fallback_model_id = %resolved.0.id,
                        "session model profile resolved via fallback; persisting rebind"
                    );
                    let _ = self
                        .store
                        .update_session_model_silent(&session.id, &resolved.0.id);
                }
                Ok(resolved)
            }
            Err(err) => {
                if let Some((provider, _)) = parse_official_model_profile_id(&session.model_profile_id) {
                    let missing_or_logged_out = matches!(
                        err,
                        OrchestratorError::Store(StoreError::NotFound(_))
                    ) || !self.official.is_provider_logged_in(provider);
                    if missing_or_logged_out {
                        if let Ok((fallback, api_key, official_auth)) =
                            self.resolve_default_execution_model().await
                        {
                            if fallback.provider != ProviderKind::Demo {
                                tracing::warn!(
                                    session_id = %session.id,
                                    stale_model_profile_id = %session.model_profile_id,
                                    fallback_model_id = %fallback.id,
                                    "official session model unavailable; auto-migrated to active default model"
                                );
                                let _ = self
                                    .store
                                    .update_session_model_silent(&session.id, &fallback.id);
                                return Ok((fallback, api_key, official_auth));
                            }
                        }
                    }
                    return Err(err);
                }

                if matches!(err, OrchestratorError::Store(StoreError::NotFound(_))) {
                    let (fallback, api_key, official_auth) =
                        self.resolve_default_execution_model().await?;
                    tracing::warn!(
                        session_id = %session.id,
                        stale_model_profile_id = %session.model_profile_id,
                        fallback_model_id = %fallback.id,
                        "deleted session model profile; auto-migrated to active default model"
                    );
                    let _ = self
                        .store
                        .update_session_model_silent(&session.id, &fallback.id);
                    return Ok((fallback, api_key, official_auth));
                }

                Err(err)
            }
        }
    }

    /// Persist a failed run and notify subscribers when a background turn fails before
    /// reaching the main execution loop, so errors are never silently dropped.
    pub fn record_pre_run_failure(&self, session_id: &str, message: &str) {
        let Ok(run) = self.store.create_run(session_id) else {
            return;
        };
        let _ = self.store.mark_run_running(&run.id);
        let _ = self.store.finish_run(
            &run.id,
            RunStatus::Failed,
            &TokenUsage::default(),
            Some(message),
        );
        let _ = self.store.append_trajectory_event(
            &run.id,
            "run.finished",
            json!({
                "status": RunStatus::Failed.as_str(),
                "error": message,
                "inputTokens": 0,
                "outputTokens": 0,
                "cacheReadTokens": 0,
                "cacheWriteTokens": 0
            }),
        );
        let _ = self.event_tx.send(SessionEvent::RunFinished {
            session_id: session_id.to_string(),
            run_id: run.id,
            status: RunStatus::Failed,
            error_message: Some(message.to_string()),
        });
    }

    /// Resolve the active execution model for Pi-Dive:
    /// honors `pi_dive.settings().model_profile_id` (including Official Direct-Login models like
    /// `official:claude:...`, `official:chatgpt:...`, `official:grok:...`, `official:deepseek:...`),
    /// falling back to the default execution model if unset.
    pub async fn resolve_pi_dive_model(
        &self,
    ) -> Result<(ModelProfile, Option<String>, Option<OfficialAuth>), OrchestratorError> {
        if let Some(ref pid) = self.pi_dive.settings().model_profile_id {
            if !pid.trim().is_empty() {
                if let Ok(resolved) = self.resolve_execution_model(pid).await {
                    return Ok(resolved);
                }
            }
        }
        self.resolve_default_execution_model().await
    }

    pub fn terminals(&self) -> &TerminalManager {
        &self.terminals
    }

    pub fn skills(&self) -> &SkillManager {
        &self.skills
    }

    pub fn mcp(&self) -> &McpManager {
        &self.mcp
    }

    pub fn pi_dive(&self) -> &wuming_pi_dive::PiDiveRuntime {
        &self.pi_dive
    }

    pub async fn test_model_connection(&self, id_or_name: &str) -> Result<(u128, String), OrchestratorError> {
        let model = self.store.get_model(id_or_name)?;
        let api_key = self.store.get_model_api_key(&model.id)?;
        let res = self.ai.test_connection(&model, api_key).await?;
        Ok(res)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.event_tx.subscribe()
    }

    pub fn emit_event(&self, event: SessionEvent) {
        let _ = self.event_tx.send(event);
    }

    /// Gracefully stop running turns, terminate all child PTY terminals, halt Pi-Dive,
    /// and flush the SQLite WAL file before process exit.
    pub fn shutdown(&self) {
        {
            let bg = self.bg_subagents.lock().unwrap_or_else(|e| e.into_inner());
            for entry in bg.values() {
                entry.cancel.cancel();
            }
        }
        {
            let cancels = self.active_cancels.lock().unwrap_or_else(|e| e.into_inner());
            for (_, token) in cancels.values() {
                token.cancel();
            }
        }
        self.terminals.close_all();
        let _ = self.pi_dive.stop_all("程序退出");
        self.store.checkpoint_wal();
    }

    pub fn execution_environment(&self) -> ExecutionEnvironment {
        ExecutionEnvironment {
            placement: "local_device".into(),
            process_mode: "host_guarded".into(),
            terminal_mode: if cfg!(windows) {
                "conpty".into()
            } else {
                "pty".into()
            },
            platform: std::env::consts::OS.into(),
            shell: if cfg!(windows) {
                "powershell.exe".into()
            } else if cfg!(target_os = "macos") {
                "/bin/zsh".into()
            } else {
                "sh".into()
            },
            engine: format!("wuming-rust/{}", env!("CARGO_PKG_VERSION")),
        }
    }

    pub fn is_session_active(&self, session_id: &str) -> bool {
        self.active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(session_id)
    }

    pub fn bg_subagent_status(&self, session_id: &str) -> Option<&'static str> {
        self.bg_subagents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|e| e.status.as_str())
    }

    pub fn cancel_bg_subagent(&self, session_id: &str) -> bool {
        let map = self.bg_subagents.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(session_id) {
            entry.cancel.cancel();
            true
        } else {
            false
        }
    }

    /// Snapshot live activity across all sessions and workspaces so desktop auto-update
    /// refuses to close and install while tasks, queued items, goals, or terminals are active.
    pub fn update_activity_snapshot(&self) -> UpdateActivitySnapshot {
        let terminals = self
            .terminals
            .list(None)
            .into_iter()
            .filter(|t| t.alive)
            .count();
        let running = self
            .active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let queued = self.store.count_queued_followups().unwrap_or(0);
        let goals = self
            .store
            .list_goals(None)
            .map(|list| {
                list.into_iter()
                    .filter(|g| g.status == wuming_protocol::GoalStatus::Running)
                    .count()
            })
            .unwrap_or(0);
        let busy = terminals > 0 || running > 0 || queued > 0 || goals > 0;
        UpdateActivitySnapshot {
            busy,
            terminals,
            running,
            queued,
            goals,
        }
    }

    pub fn cancel_session_run(&self, session_id: &str) -> bool {
        let map = self.active_cancels.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, token)) = map.get(session_id) {
            token.cancel();
            true
        } else {
            false
        }
    }

    pub fn list_background_tasks(&self, session_id: &str) -> Vec<Value> {
        let mut tasks = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        {
            let bg = self.bg_subagents.lock().unwrap_or_else(|e| e.into_inner());
            for entry in bg.values() {
                if entry.parent_session_id == session_id {
                    seen.insert(entry.child_session_id.clone());
                    tasks.push(json!({
                        "id": entry.child_session_id,
                        "kind": "subagent",
                        "label": entry.name,
                        "status": entry.status.as_str(),
                        "startedAt": entry.started_at
                    }));
                }
            }
        }
        let active = self.active_cancels.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(children) = self.store.list_child_sessions(session_id) {
            for c in children {
                if !seen.contains(&c.id) && active.contains_key(&c.id) {
                    tasks.push(json!({
                        "id": c.id,
                        "kind": "subagent",
                        "label": c.title,
                        "status": "running",
                        "startedAt": c.created_at.timestamp_millis()
                    }));
                }
            }
        }
        if let Ok(s) = self.store.get_session(session_id) {
            if let Ok(goals) = self.store.list_goals(Some(&s.workspace_id)) {
                for g in goals {
                    if g.session_id == session_id && g.status == wuming_protocol::GoalStatus::Running {
                        tasks.push(json!({
                            "id": g.id,
                            "kind": "goal",
                            "label": g.title,
                            "status": "running",
                            "startedAt": g.updated_at.timestamp_millis()
                        }));
                    }
                }
            }
        }
        tasks
    }

    pub fn cancel_background_task(&self, session_id: &str, task_id: &str) {
        if self.cancel_session_cascade(task_id) > 0 {
            return;
        }
        if let Ok(g) = self.store.get_goal(task_id) {
            if g.session_id == session_id {
                if let Some(ref wsid) = g.worker_session_id {
                    let _ = self.cancel_session_cascade(wsid);
                }
                let _ = self.store.update_goal(
                    task_id,
                    wuming_protocol::GoalStatus::Cancelled,
                    g.current_round,
                    g.worker_session_id.as_deref(),
                    Some("已手动取消"),
                );
            }
        }
    }

    pub fn resolve_approval(&self, approval_id: &str, approved: bool) -> Result<(), StoreError> {
        let waiter = {
            let mut map = self.pending_approvals.lock().unwrap();
            map.remove(approval_id)
        };
        if let Some(tx) = waiter {
            let _ = tx.send(approved);
            Ok(())
        } else {
            let status = if approved {
                ApprovalStatus::Approved
            } else {
                ApprovalStatus::Denied
            };
            let updated = self.store.resolve_approval(approval_id, status)?;
            let _ = self.event_tx.send(SessionEvent::ApprovalResolved {
                approval_id: updated.id,
                session_id: updated.session_id,
                status: updated.status,
            });
            Ok(())
        }
    }

    pub async fn run_turn(
        &self,
        session_id: &str,
        prompt: &str,
    ) -> Result<RunRecord, OrchestratorError> {
        self.run_turn_with_options(session_id, prompt, &[], &[]).await
    }

    pub async fn run_turn_with_options(
        &self,
        session_id: &str,
        prompt: &str,
        image_artifact_ids: &[String],
        extra_skill_ids: &[String],
    ) -> Result<RunRecord, OrchestratorError> {
        let trimmed = prompt.trim();
        if trimmed.is_empty() && image_artifact_ids.is_empty() {
            return Err(OrchestratorError::EmptyPrompt);
        }

        let session_lock = {
            let mut locks = self.session_locks.lock().unwrap();
            locks
                .entry(session_id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = session_lock.lock().await;

        let session = self.store.get_session(session_id)?;
        if session.archived {
            return Err(OrchestratorError::SessionArchived);
        }
        if let Some(budget) = session.budget_usd {
            if session.spent_usd >= budget {
                return Err(OrchestratorError::BudgetExceeded);
            }
        }
        let workspace = self.store.get_workspace(&session.workspace_id)?;
        let ws_path = Path::new(&workspace.root_path);

        // Stage 1 automatic session title (instant, deterministic, 0ms latency):
        // Immediately replace default placeholder titles ("新对话"/"新会话") using the first
        // user prompt or attachment metadata before waiting for any LLM response.
        let team_ctx = self.get_team_member_for_session(&session.id);
        let mut stage1_attachment_names = Vec::new();
        for aid in image_artifact_ids {
            if let Ok(meta) = self.store.get_artifact_meta(aid) {
                stage1_attachment_names.push(meta.filename);
            }
        }
        let stage1_title: Option<String> = if session.parent_session_id.is_none()
            && team_ctx.is_none()
        {
            suggest_fallback_session_title(prompt, &stage1_attachment_names, image_artifact_ids.len())
                .and_then(|suggested| {
                    self.store
                        .apply_auto_session_title(&session.id, &suggested, "fallback", None, false)
                        .ok()
                        .flatten()
                        .map(|updated| {
                            let _ = self.event_tx.send(SessionEvent::SessionTitleUpdated {
                                session_id: session.id.clone(),
                                title: updated.title.clone(),
                            });
                            updated.title
                        })
                })
        } else {
            None
        };

        // Explicit `/team <goal>` or composer-selected `team` skill in an ordinary chat session
        // is a deterministic host launch (never routed through the chat LLM).
        if team_ctx.is_none() && teams::is_explicit_team_launch(prompt, extra_skill_ids) {
            return self
                .execute_deterministic_team_launch(&session.id, ws_path, prompt, image_artifact_ids)
                .await;
        }

        let cancel = CancellationToken::new();
        let mut cancel_guard = ActiveCancelGuard::register(
            self.active_cancels.clone(),
            session.id.clone(),
            cancel.clone(),
        );

        let (model, api_key, mut official_auth) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OrchestratorError::Ai(AiError::Cancelled)),
            res = self.resolve_session_execution_model(&session) => res?,
        };
        let ws_guard = WorkspaceGuard::new(&workspace.root_path, session.sandbox_policy)?;

        // Load any attached image artifacts as base64 multimodal blocks (check metadata size first to avoid OOM)
        let mut attached_images = Vec::new();
        for aid in image_artifact_ids {
            if let Ok(meta) = self.store.get_artifact_meta(aid) {
                if meta.mime_type.starts_with("image/") && meta.size_bytes <= 20 * 1024 * 1024 {
                    if let Ok((_, bytes)) = self.store.read_artifact(aid) {
                        attached_images.push(ImageAttachment::new(
                            meta.mime_type,
                            BASE64_STD.encode(&bytes),
                        ));
                    }
                }
            }
        }

        let run = self.store.create_run(&session.id)?;
        self.store.mark_run_running(&run.id)?;
        let _ = self.store.append_trajectory_event(
            &run.id,
            "run.started",
            json!({ "model": model.model_id, "sandbox": session.sandbox_policy.as_str() }),
        );

        let discovered_skills = self.skills.discover(Some(ws_path));
        let recommended_skill_ids: Vec<String> = if extra_skill_ids.is_empty() {
            route_skills(trimmed, &discovered_skills, 3, 2)
                .into_iter()
                .map(|r| r.skill.id)
                .collect()
        } else {
            vec![]
        };

        // Assemble stable system prompt, stabilized tools, and volatile reference snapshot
        // (README.md, user long-term memories, live team board state) BEFORE persisting the
        // user turn so volatile references are delivered as deduplicated tail snapshots instead
        // of mutating the system prompt and busting prompt caches.
        let bundle = self.build_session_prompt_bundle(
            &session,
            &workspace,
            &model,
            &discovered_skills,
            team_ctx.as_ref(),
        );
        let prior_transcript = self.store.list_transcript(&session.id)?;
        let prior_compaction = self.store.get_session_compaction_state(&session.id);
        let prior_active = active_transcript_slice(&prior_transcript, &prior_compaction);

        // Build per-turn hidden `prompt_context` on the user transcript item so the prompt prefix
        // stays byte-identical across tool rounds AND across subsequent turns.
        let mut turn_skill_notes = Vec::new();
        if let Some(ref_delta) =
            pending_reference_snapshot(bundle.reference_snapshot.as_deref(), prior_active)
        {
            turn_skill_notes.push(ref_delta);
        }
        for skill_id in extra_skill_ids {
            if let Ok(loaded) = self.skills.load_skill(Some(ws_path), skill_id, false) {
                turn_skill_notes.push(format!("## 技能：{}\n{}", loaded.summary.name, loaded.body));
            }
        }
        if !recommended_skill_ids.is_empty() {
            turn_skill_notes.push(format!(
                "[候选技能提示：{}（如确认适用，可先调用 skill_load 加载指南）]",
                recommended_skill_ids.join(", ")
            ));
        }
        let turn_skill_suffix = if turn_skill_notes.is_empty() {
            None
        } else {
            Some(turn_skill_notes.join("\n\n"))
        };

        let user_text = trimmed.to_string();
        let stored_artifact_ids = if image_artifact_ids.is_empty() {
            None
        } else {
            Some(image_artifact_ids.join(","))
        };
        let current_user_item = self.store.append_transcript_item(NewTranscriptItem {
            session_id: session.id.clone(),
            run_id: Some(run.id.clone()),
            role: TranscriptRole::User,
            content: user_text,
            prompt_context: turn_skill_suffix,
            reasoning: None,
            reasoning_signature: None,
            tool_calls: vec![],
            tool_call_id: None,
            tool_name: None,
            is_error: false,
            artifact_id: stored_artifact_ids,
        })?;
        let current_user_item_id = current_user_item.id.clone();
        let mut turn_image_cache: HashMap<String, Vec<ImageAttachment>> = HashMap::new();
        if !attached_images.is_empty() {
            turn_image_cache.insert(current_user_item_id.clone(), attached_images);
        }

        let _ = self.event_tx.send(SessionEvent::RunStarted {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
        });

        let tools = bundle.tools;
        if let Some(ref plan) = bundle.context_plan {
            let _ = self.store.append_trajectory_event(
                &run.id,
                "context.assembled",
                json!({
                    "capabilityDigest": bundle.cap_plan.digest,
                    "contextDigest": plan.plan_digest,
                    "cachePrefixDigest": plan.cache_prefix_digest,
                    "selectedCount": plan.selected_count,
                    "usedTokens": plan.used_tokens
                }),
            );
        }
        let system_prompt = bundle.system_prompt;

        let provider_label = model_provider_label(&model);
        let fixed_overhead_tokens = estimate_tokens(&system_prompt)
            + estimate_tokens(&serde_json::to_string(&tools).unwrap_or_default());
        // Reserve enough headroom (~18% of context window or output ceiling, whichever is larger)
        // so automatic compaction triggers smoothly around 80–82% before hitting hard limits.
        let reserve_tokens = (model.max_output_tokens as usize)
            .min(16_384)
            .max(2_048)
            .max((model.context_window as usize) * 18 / 100);
        let compaction_limit = (model.context_window as usize)
            .saturating_sub(reserve_tokens)
            .max(1_024);

        let max_tool_rounds = self.max_tool_rounds();
        let mut total_usage = TokenUsage::default();
        let mut final_status = RunStatus::Completed;
        let mut final_error: Option<String> = None;
        let mut overflow_retries: usize = 0;
        let mut pause_turn_continuations: usize = 0;
        let mut consecutive_empty_responses: usize = 0;
        let mut total_empty_retries: usize = 0;
        let mut pending_system_nudge: Option<String> = None;
        let mut loop_detector = ToolLoopDetector::default();
        let mut wrapup_request: Option<WrapupKind> = None;
        let mut last_observed_seq: i64 = current_user_item.seq.saturating_sub(1);
        let mut bg_subagent_hub = workflows::TurnSubagentHub::new(&cancel);

        for round in 0..max_tool_rounds {
            if cancel.is_cancelled() {
                final_status = RunStatus::Cancelled;
                break;
            }

            // Deliver any background subagent reports that completed while the main agent
            // was busy with local work so the next model call picks them up seamlessly.
            let pre_round_reports = bg_subagent_hub.try_drain_completed();
            if !pre_round_reports.is_empty() {
                let _ = self.persist_bg_subagent_reports(
                    &session.id,
                    &run.id,
                    &mut bg_subagent_hub,
                    pre_round_reports,
                )?;
                loop_detector.reset();
            }

            let transcript = self.store.list_transcript(&session.id)?;
            let mut compaction_state = self.store.get_session_compaction_state(&session.id);

            // Automatic preflight (round 0) and in-loop (round > 0) threshold compaction.
            // Both rounds combine local estimates with the provider's latest reported context
            // usage plus newly appended items so multi-round tool loops don't fly blind.
            let active_slice = active_transcript_slice(&transcript, &compaction_state);
            let active_count = active_slice.len();
            let est_active = fixed_overhead_tokens
                + estimate_active_transcript_tokens(&transcript, &compaction_state);
            let delta_since_observed: usize = active_slice
                .iter()
                .filter(|item| item.seq > last_observed_seq)
                .map(estimate_transcript_item_tokens)
                .sum();
            let observed_est = self
                .store
                .get_session_context_usage(&session.id)
                .filter(|cu| {
                    cu.model_provider == provider_label
                        && cu.model_id == model.model_id
                        && (cu.basis == "request" || cu.basis == "estimate")
                })
                .and_then(|cu| cu.tokens)
                .map(|t| t as usize + delta_since_observed)
                .unwrap_or(0);
            let effective_est = est_active.max(observed_est);
            if active_count >= 2 && effective_est > compaction_limit {
                if let Ok(_outcome) = self
                    .compact_session_inner(
                        &session.id,
                        "threshold",
                        None,
                        Some(&run.id),
                        Some(cancel.clone()),
                    )
                    .await
                {
                    compaction_state = self.store.get_session_compaction_state(&session.id);
                }
            }

            // Hydrate image attachments for all active historical user messages so follow-up
            // turns preserve both visual memory and byte-identical prompt-cache prefixes.
            for item in active_transcript_slice(&transcript, &compaction_state) {
                if item.role == TranscriptRole::User && !turn_image_cache.contains_key(&item.id) {
                    if let Some(ref raw_ids) = item.artifact_id {
                        let mut imgs = Vec::new();
                        for aid in raw_ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                            if let Ok(meta) = self.store.get_artifact_meta(aid) {
                                if meta.mime_type.starts_with("image/")
                                    && meta.size_bytes <= 20 * 1024 * 1024
                                {
                                    if let Ok((_, bytes)) = self.store.read_artifact(aid) {
                                        imgs.push(ImageAttachment::new(
                                            meta.mime_type,
                                            BASE64_STD.encode(&bytes),
                                        ));
                                    }
                                }
                            }
                        }
                        if !imgs.is_empty() {
                            turn_image_cache.insert(item.id.clone(), imgs);
                        }
                    }
                }
            }

            let round_nudge = pending_system_nudge.take();
            let build_round_messages = |comp: &CompactionState, nudge: Option<&str>| {
                let imgs = if turn_image_cache.is_empty() {
                    None
                } else {
                    Some(&turn_image_cache)
                };
                let mut msgs = build_active_messages(&transcript, comp, imgs);
                if let Some(note) = nudge {
                    msgs.push(ChatMessage::User {
                        content: note.to_string(),
                    });
                }
                msgs
            };

            let messages = build_round_messages(&compaction_state, round_nudge.as_deref());
            let mut req = CompletionRequest {
                model: model.clone(),
                api_key: api_key.clone(),
                official_auth: official_auth.clone(),
                system_prompt: system_prompt.clone(),
                messages,
                tools: tools.clone(),
                thinking_level: session.thinking_level,
                temperature: None,
                session_id: Some(session.id.clone()),
            };

            {
                let mut obs_map = self.cache_observers.lock().unwrap();
                obs_map
                    .entry(session.id.clone())
                    .or_default()
                    .begin_request();
            }
            let req_started_at = Utc::now().timestamp_millis();

            let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<StreamDelta>();
            let event_tx_clone = self.event_tx.clone();
            let team_runtime_clone = self.team_runtime.clone();
            let sid_clone = session.id.clone();
            let rid_clone = run.id.clone();
            let forwarder = tokio::spawn(async move {
                while let Some(delta) = delta_rx.recv().await {
                    let evt = match delta {
                        StreamDelta::Text(d) => {
                            team_runtime_clone.set_activity(
                                &sid_clone,
                                "responding",
                                "正在整理输出内容",
                                None,
                                None,
                                Some(1200),
                            );
                            SessionEvent::TextDelta {
                                session_id: sid_clone.clone(),
                                run_id: rid_clone.clone(),
                                delta: d,
                            }
                        }
                        StreamDelta::Reasoning(d) => {
                            team_runtime_clone.set_activity(
                                &sid_clone,
                                "thinking",
                                "正在思考方案",
                                None,
                                None,
                                Some(1200),
                            );
                            SessionEvent::ReasoningDelta {
                                session_id: sid_clone.clone(),
                                run_id: rid_clone.clone(),
                                delta: d,
                            }
                        }
                        StreamDelta::Retrying {
                            attempt,
                            next_attempt,
                            max_attempts,
                            delay_ms,
                            failure_kind,
                            error,
                        } => {
                            team_runtime_clone.set_activity(
                                &sid_clone,
                                "retrying",
                                format!("网络波动，正在自动重试（{next_attempt}/{max_attempts}）"),
                                None,
                                None,
                                None,
                            );
                            SessionEvent::Retrying {
                                session_id: sid_clone.clone(),
                                run_id: rid_clone.clone(),
                                attempt,
                                next_attempt,
                                max_attempts,
                                delay_ms,
                                failure_kind,
                                error,
                            }
                        }
                    };
                    let _ = event_tx_clone.send(evt);
                }
            });

            let mut resp = self
                .ai
                .complete_stream(&req, delta_tx.clone(), cancel.clone())
                .await;
            if let Err(AiError::ProviderStatus { status: 401, .. }) = &resp {
                if let Some((official_provider, _)) = parse_official_model_profile_id(&model.id) {
                    let prev_access = match &official_auth {
                        Some(OfficialAuth::AnthropicOAuth { access_token })
                        | Some(OfficialAuth::OpenAiCodex { access_token, .. })
                        | Some(OfficialAuth::XaiOAuth { access_token }) => access_token.as_str(),
                        Some(OfficialAuth::DeepSeekAccount { token }) => token.as_str(),
                        None => "",
                    };
                    if let Ok(Some(fresh_auth)) = self
                        .official
                        .force_refresh_auth(official_provider, prev_access)
                        .await
                    {
                        official_auth = Some(fresh_auth.clone());
                        req.official_auth = Some(fresh_auth);
                        resp = self
                            .ai
                            .complete_stream(&req, delta_tx.clone(), cancel.clone())
                            .await;
                    }
                }
            }
            // Automatic context-overflow recovery: handles both HTTP status errors and mid-stream
            // SSE error events (OpenAI Responses `response.failed`, Anthropic/OpenAI SSE `error`),
            // and allows multiple recoveries across long multi-round sessions.
            let is_overflow_err = match &resp {
                Err(AiError::ProviderStatus { status, body }) => {
                    is_context_overflow_error(*status, body)
                }
                Err(AiError::InvalidResponse(msg)) => is_context_overflow_message(msg),
                _ => false,
            };
            if is_overflow_err && overflow_retries < MAX_OVERFLOW_RETRIES_PER_TURN {
                overflow_retries += 1;
                if let Ok(_outcome) = self
                    .compact_session_inner(
                        &session.id,
                        "overflow",
                        None,
                        Some(&run.id),
                        Some(cancel.clone()),
                    )
                    .await
                {
                    compaction_state = self.store.get_session_compaction_state(&session.id);
                    req.messages = build_round_messages(&compaction_state, round_nudge.as_deref());
                    resp = self
                        .ai
                        .complete_stream(&req, delta_tx.clone(), cancel.clone())
                        .await;
                }
            }
            drop(delta_tx);
            let _ = forwarder.await;

            let resp = match resp {
                Ok(r) => r,
                Err(AiError::Cancelled) => {
                    final_status = RunStatus::Cancelled;
                    break;
                }
                Err(err) => {
                    let msg = err.to_string();
                    final_status = RunStatus::Failed;
                    final_error = Some(msg.clone());
                    let hint = friendly_model_error_hint(&err, official_auth.is_some());
                    let _ = self.store.append_transcript_item(NewTranscriptItem {
                        session_id: session.id.clone(),
                        run_id: Some(run.id.clone()),
                        role: TranscriptRole::Assistant,
                        content: format!("调用模型 `{}` 失败：{}\n\n{}", model.name, msg, hint),
                        prompt_context: None,
                        reasoning: None,
                        reasoning_signature: None,
                        tool_calls: vec![],
                        tool_call_id: None,
                        tool_name: None,
                        is_error: true,
                        artifact_id: None,
                    });
                    break;
                }
            };

            self.record_model_response_usage(
                &session.id,
                &run.id,
                &model,
                &provider_label,
                official_auth.as_ref(),
                req_started_at,
                &resp,
                &mut total_usage,
            );

            let is_truncated_finish = matches!(
                resp.finish_reason.as_str(),
                "length" | "max_tokens" | "incomplete"
            );
            let is_pause_turn = resp.finish_reason == "pause_turn";

            if resp.tool_calls.is_empty() {
                // Drain any background subagent reports that arrived while streaming this reply.
                let just_finished = bg_subagent_hub.try_drain_completed();
                let newly_delivered = if !just_finished.is_empty() {
                    self.persist_bg_subagent_reports(
                        &session.id,
                        &run.id,
                        &mut bg_subagent_hub,
                        just_finished,
                    )?
                } else {
                    0
                };

                if newly_delivered > 0 || bg_subagent_hub.has_pending() {
                    if !resp.text.trim().is_empty() || resp.reasoning.is_some() {
                        let assistant_item = self.store.append_transcript_item(NewTranscriptItem {
                            session_id: session.id.clone(),
                            run_id: Some(run.id.clone()),
                            role: TranscriptRole::Assistant,
                            content: resp.text.clone(),
                            prompt_context: None,
                            reasoning: resp.reasoning.clone(),
                            reasoning_signature: resp.reasoning_signature.clone(),
                            tool_calls: vec![],
                            tool_call_id: None,
                            tool_name: None,
                            is_error: false,
                            artifact_id: None,
                        })?;
                        last_observed_seq = assistant_item.seq;
                    }
                    consecutive_empty_responses = 0;

                    if newly_delivered > 0 && round + 1 < max_tool_rounds {
                        loop_detector.reset();
                        continue;
                    }

                    if bg_subagent_hub.has_pending() {
                        if round + 1 >= max_tool_rounds {
                            final_status = RunStatus::Failed;
                            final_error =
                                Some(format!("reached maximum tool rounds ({max_tool_rounds})"));
                            wrapup_request = Some(WrapupKind::MaxToolRounds {
                                max_rounds: max_tool_rounds,
                                skipped_tools: bg_subagent_hub.pending_count(),
                            });
                            break;
                        }
                        let waiting_list = bg_subagent_hub.pending_summaries(self);
                        let active_count = waiting_list.len();
                        let names_preview = waiting_list
                            .iter()
                            .map(|s| s.name.as_str())
                            .collect::<Vec<_>>()
                            .join("、");
                        self.team_runtime.set_activity(
                            &session.id,
                            "waiting_subagents",
                            format!("正在等待 {active_count} 个后台子助手完成（{names_preview}）"),
                            None,
                            Some("subagent_spawn".into()),
                            None,
                        );
                        let _ = self.event_tx.send(SessionEvent::WaitingForSubagents {
                            session_id: session.id.clone(),
                            run_id: run.id.clone(),
                            active_count,
                            subagents: waiting_list,
                        });

                        let woke_batch = bg_subagent_hub.wait_for_next_batch(&cancel).await;
                        let _ = self.event_tx.send(SessionEvent::WaitingForSubagents {
                            session_id: session.id.clone(),
                            run_id: run.id.clone(),
                            active_count: 0,
                            subagents: vec![],
                        });

                        match woke_batch {
                            Some(batch) if !batch.is_empty() => {
                                self.persist_bg_subagent_reports(
                                    &session.id,
                                    &run.id,
                                    &mut bg_subagent_hub,
                                    batch,
                                )?;
                                loop_detector.reset();
                                continue;
                            }
                            _ => {
                                if cancel.is_cancelled() {
                                    final_status = RunStatus::Cancelled;
                                    break;
                                }
                            }
                        }
                    }
                }

                if is_pause_turn
                    && pause_turn_continuations < MAX_PAUSE_TURN_CONTINUATIONS
                    && !cancel.is_cancelled()
                    && round + 1 < max_tool_rounds
                {
                    pause_turn_continuations += 1;
                    if !resp.text.trim().is_empty() || resp.reasoning.is_some() {
                        let assistant_item = self.store.append_transcript_item(NewTranscriptItem {
                            session_id: session.id.clone(),
                            run_id: Some(run.id.clone()),
                            role: TranscriptRole::Assistant,
                            content: resp.text.clone(),
                            prompt_context: None,
                            reasoning: resp.reasoning.clone(),
                            reasoning_signature: resp.reasoning_signature.clone(),
                            tool_calls: vec![],
                            tool_call_id: None,
                            tool_name: None,
                            is_error: false,
                            artifact_id: None,
                        })?;
                        last_observed_seq = assistant_item.seq;
                    }
                    continue;
                }

                if resp.text.trim().is_empty() {
                    if consecutive_empty_responses == 0
                        && total_empty_retries < MAX_EMPTY_RETRIES_PER_TURN
                        && !cancel.is_cancelled()
                        && round + 1 < max_tool_rounds
                    {
                        consecutive_empty_responses += 1;
                        total_empty_retries += 1;
                        pending_system_nudge = Some(if is_truncated_finish {
                            "[系统提示] 你上一轮在思考阶段就达到了单次最大输出长度上限，未能输出正文或工具调用。请简明扼要地直接输出最终答复，或直接调用下一步所需工具。".into()
                        } else {
                            "[系统提示] 你上一轮既未输出可见回复，也未调用工具。请直接向用户给出清晰回复，或继续调用工具完成任务。".into()
                        });
                        continue;
                    }

                    let fallback_text = if is_truncated_finish {
                        "模型本次在思考阶段达到了单次输出长度上限，未能生成可见正文。直接回复“继续”，我会接着把剩余内容补全。".to_string()
                    } else {
                        "模型本次未返回可见内容（可能是上游流意外中断或思考未收敛出正文）。直接回复“继续”即可接着处理。".to_string()
                    };
                    let _ = self.event_tx.send(SessionEvent::TextDelta {
                        session_id: session.id.clone(),
                        run_id: run.id.clone(),
                        delta: fallback_text.clone(),
                    });
                    self.store.append_transcript_item(NewTranscriptItem {
                        session_id: session.id.clone(),
                        run_id: Some(run.id.clone()),
                        role: TranscriptRole::Assistant,
                        content: fallback_text,
                        prompt_context: None,
                        reasoning: resp.reasoning.clone(),
                        reasoning_signature: resp.reasoning_signature.clone(),
                        tool_calls: vec![],
                        tool_call_id: None,
                        tool_name: None,
                        is_error: false,
                        artifact_id: None,
                    })?;
                    final_status = RunStatus::Failed;
                    final_error = Some(if is_truncated_finish {
                        "model hit output token limit before emitting visible text".into()
                    } else {
                        "model returned empty response".into()
                    });
                    break;
                }

                let mut final_text = resp.text.clone();
                if is_truncated_finish {
                    let suffix = "\n\n> ⚠️ 本次回复已达到模型单次输出长度上限而被截断，回复“继续”即可接着输出剩余内容。";
                    let _ = self.event_tx.send(SessionEvent::TextDelta {
                        session_id: session.id.clone(),
                        run_id: run.id.clone(),
                        delta: suffix.to_string(),
                    });
                    final_text.push_str(suffix);
                }
                self.store.append_transcript_item(NewTranscriptItem {
                    session_id: session.id.clone(),
                    run_id: Some(run.id.clone()),
                    role: TranscriptRole::Assistant,
                    content: final_text,
                    prompt_context: None,
                    reasoning: resp.reasoning.clone(),
                    reasoning_signature: resp.reasoning_signature.clone(),
                    tool_calls: vec![],
                    tool_call_id: None,
                    tool_name: None,
                    is_error: false,
                    artifact_id: None,
                })?;
                final_status = RunStatus::Completed;
                break;
            }

            consecutive_empty_responses = 0;
            let assistant_item = self.store.append_transcript_item(NewTranscriptItem {
                session_id: session.id.clone(),
                run_id: Some(run.id.clone()),
                role: TranscriptRole::Assistant,
                content: resp.text.clone(),
                prompt_context: None,
                reasoning: resp.reasoning.clone(),
                reasoning_signature: resp.reasoning_signature.clone(),
                tool_calls: resp.tool_calls.clone(),
                tool_call_id: None,
                tool_name: None,
                is_error: false,
                artifact_id: None,
            })?;
            last_observed_seq = assistant_item.seq;

            let mut recorded_tool_call_ids: HashSet<String> =
                HashSet::with_capacity(resp.tool_calls.len());
            let mut round_outcomes: Vec<(String, Value, bool, String)> =
                Vec::with_capacity(resp.tool_calls.len());
            let mut abort_reason: Option<String> = None;

            if round + 1 == max_tool_rounds {
                final_status = RunStatus::Failed;
                final_error = Some(format!("reached maximum tool rounds ({max_tool_rounds})"));
                abort_reason = Some(format!(
                    "工具未执行：已达到单次连续执行上限（{max_tool_rounds} 轮），本次自动执行已暂停。"
                ));
                wrapup_request = Some(WrapupKind::MaxToolRounds {
                    max_rounds: max_tool_rounds,
                    skipped_tools: resp.tool_calls.len(),
                });
            } else {
                let mut tc_idx = 0usize;
                while tc_idx < resp.tool_calls.len() {
                    if cancel.is_cancelled() {
                        final_status = RunStatus::Cancelled;
                        abort_reason = Some("工具执行已取消，未返回结果。".into());
                        break;
                    }

                    // Execute consecutive synchronous `subagent_spawn` calls (explicit `background: false`)
                    // concurrently (bounded to 4 at a time), splitting if two calls target the same
                    // `resume_session_id` to prevent concurrent writes.
                    let is_sync_subagent = |tc: &wuming_protocol::ToolCallSpec| {
                        tc.name == "subagent_spawn"
                            && tc
                                .arguments
                                .get("background")
                                .and_then(Value::as_bool)
                                == Some(false)
                    };
                    if is_sync_subagent(&resp.tool_calls[tc_idx])
                        && tc_idx + 1 < resp.tool_calls.len()
                        && is_sync_subagent(&resp.tool_calls[tc_idx + 1])
                    {
                        let mut batch_end = tc_idx;
                        let mut seen_resumes: HashSet<String> = HashSet::new();
                        while batch_end < resp.tool_calls.len()
                            && is_sync_subagent(&resp.tool_calls[batch_end])
                        {
                            if let Some(rid) = resp.tool_calls[batch_end]
                                .arguments
                                .get("resume_session_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                if !seen_resumes.insert(rid.to_string()) {
                                    break;
                                }
                            }
                            batch_end += 1;
                        }
                        if batch_end - tc_idx >= 2 {
                            let batch = &resp.tool_calls[tc_idx..batch_end];
                            self.team_runtime.set_activity(
                                &session.id,
                                "tool",
                                format!("正在并行执行 {} 个子任务", batch.len()),
                                None,
                                Some("subagent_spawn".into()),
                                None,
                            );
                            for item in batch {
                                let _ = self.event_tx.send(SessionEvent::ToolCallStarted {
                                    session_id: session.id.clone(),
                                    run_id: run.id.clone(),
                                    tool_call_id: item.id.clone(),
                                    tool_name: item.name.clone(),
                                    arguments: item.arguments.clone(),
                                });
                            }

                            let sem = Arc::new(Semaphore::new(4));
                            let mut join_set = tokio::task::JoinSet::new();
                            for (offset, item) in batch.iter().enumerate() {
                                let orch = self.clone();
                                let sid = session.id.clone();
                                let tc_id = item.id.clone();
                                let args = item.arguments.clone();
                                let tok = cancel.clone();
                                let permit_sem = sem.clone();
                                join_set.spawn(async move {
                                    let _permit = tokio::select! {
                                        biased;
                                        _ = tok.cancelled() => {
                                            return (offset, "子助手执行已取消。".to_string(), true);
                                        }
                                        p = permit_sem.acquire_owned() => match p {
                                            Ok(p) => p,
                                            Err(_) => return (offset, "并发调度器已关闭。".to_string(), true),
                                        }
                                    };
                                    let (text, is_err) = orch
                                        .execute_subagent_spawn_tool(&sid, &tc_id, &args, tok)
                                        .await;
                                    (offset, text, is_err)
                                });
                            }

                            let mut ordered: Vec<Option<(String, bool)>> = vec![None; batch.len()];
                            while let Some(res) = join_set.join_next().await {
                                if let Ok((offset, text, is_err)) = res {
                                    if offset < ordered.len() {
                                        ordered[offset] = Some((text, is_err));
                                    }
                                }
                            }

                            for (offset, item) in batch.iter().enumerate() {
                                let (out_text, is_err) = ordered[offset]
                                    .take()
                                    .unwrap_or_else(|| ("子助手任务意外中止。".to_string(), true));
                                self.record_tool_result(
                                    &session.id,
                                    &run.id,
                                    &item.id,
                                    &item.name,
                                    &out_text,
                                    is_err,
                                    None,
                                )?;
                                recorded_tool_call_ids.insert(item.id.clone());
                                round_outcomes.push((
                                    item.name.clone(),
                                    item.arguments.clone(),
                                    is_err,
                                    out_text,
                                ));
                            }

                            tc_idx = batch_end;
                            if cancel.is_cancelled() {
                                final_status = RunStatus::Cancelled;
                                abort_reason = Some("工具执行已取消，未返回结果。".into());
                                break;
                            }
                            continue;
                        }
                    }

                    let tc = &resp.tool_calls[tc_idx];
                    tc_idx += 1;

                    self.team_runtime
                        .set_tool_activity(&session.id, &tc.name, &tc.arguments);
                    let _ = self.event_tx.send(SessionEvent::ToolCallStarted {
                        session_id: session.id.clone(),
                        run_id: run.id.clone(),
                        tool_call_id: tc.id.clone(),
                        tool_name: tc.name.clone(),
                        arguments: tc.arguments.clone(),
                    });

                    // Default asynchronous `subagent_spawn` (unless explicitly `background: false`):
                    // spawns in background and returns immediately so the parent can continue
                    // independent work and receive results via inbox / silent wakeup.
                    if tc.name == "subagent_spawn"
                        && tc
                            .arguments
                            .get("background")
                            .and_then(Value::as_bool)
                            != Some(false)
                    {
                        let (out_text, is_err) = bg_subagent_hub.dispatch(
                            self,
                            &session.id,
                            &tc.id,
                            &tc.arguments,
                        );
                        self.record_tool_result(
                            &session.id,
                            &run.id,
                            &tc.id,
                            &tc.name,
                            &out_text,
                            is_err,
                            None,
                        )?;
                        recorded_tool_call_ids.insert(tc.id.clone());
                        round_outcomes.push((
                            tc.name.clone(),
                            tc.arguments.clone(),
                            is_err,
                            out_text,
                        ));
                        continue;
                    }

                    // Check user autonomy permissions & optional approval gate for self-modification tools
                    if let Some(denial_msg) = self.check_autonomy_permission(
                        &tc.name,
                        &tc.arguments,
                        session.sandbox_policy,
                    ) {
                        self.record_tool_result(
                            &session.id,
                            &run.id,
                            &tc.id,
                            &tc.name,
                            &denial_msg,
                            true,
                            None,
                        )?;
                        recorded_tool_call_ids.insert(tc.id.clone());
                        round_outcomes.push((tc.name.clone(), tc.arguments.clone(), true, denial_msg));
                        continue;
                    }
                    if let Some(summary) = self.autonomy_approval_summary(
                        &tc.name,
                        &tc.arguments,
                        session.approval_policy,
                    ) {
                        let approval = self.store.create_approval(
                            &session.id,
                            &run.id,
                            &tc.name,
                            &summary,
                            &tc.arguments,
                        )?;
                        let (tx, rx) = oneshot::channel();
                        {
                            let mut pending = self.pending_approvals.lock().unwrap();
                            pending.insert(approval.id.clone(), tx);
                        }
                        let _ = self.event_tx.send(SessionEvent::ApprovalRequested {
                            approval: approval.clone(),
                        });
                        let decision = tokio::select! {
                            _ = cancel.cancelled() => None,
                            res = rx => res.ok(),
                        };
                        {
                            let mut pending = self.pending_approvals.lock().unwrap();
                            pending.remove(&approval.id);
                        }
                        match decision {
                            Some(true) => {
                                let _ = self
                                    .store
                                    .resolve_approval(&approval.id, ApprovalStatus::Approved);
                                let _ = self.store.append_trajectory_event(
                                    &run.id,
                                    "approval.resolved",
                                    json!({ "tool": tc.name, "status": "approved" }),
                                );
                                let _ = self.event_tx.send(SessionEvent::ApprovalResolved {
                                    approval_id: approval.id.clone(),
                                    session_id: session.id.clone(),
                                    status: ApprovalStatus::Approved,
                                });
                            }
                            Some(false) => {
                                let _ = self
                                    .store
                                    .resolve_approval(&approval.id, ApprovalStatus::Denied);
                                let _ = self.store.append_trajectory_event(
                                    &run.id,
                                    "approval.resolved",
                                    json!({ "tool": tc.name, "status": "denied" }),
                                );
                                let _ = self.event_tx.send(SessionEvent::ApprovalResolved {
                                    approval_id: approval.id.clone(),
                                    session_id: session.id.clone(),
                                    status: ApprovalStatus::Denied,
                                });
                                let denied_msg = "操作已被用户拒绝，未修改规则、记忆或技能。";
                                self.record_tool_result(
                                    &session.id,
                                    &run.id,
                                    &tc.id,
                                    &tc.name,
                                    denied_msg,
                                    true,
                                    None,
                                )?;
                                recorded_tool_call_ids.insert(tc.id.clone());
                                round_outcomes.push((
                                    tc.name.clone(),
                                    tc.arguments.clone(),
                                    true,
                                    denied_msg.to_string(),
                                ));
                                continue;
                            }
                            None => {
                                let _ = self
                                    .store
                                    .resolve_approval(&approval.id, ApprovalStatus::Cancelled);
                                let _ = self.event_tx.send(SessionEvent::ApprovalResolved {
                                    approval_id: approval.id.clone(),
                                    session_id: session.id.clone(),
                                    status: ApprovalStatus::Cancelled,
                                });
                                final_status = RunStatus::Cancelled;
                                abort_reason = Some("工具执行已取消，未返回结果。".into());
                                break;
                            }
                        }
                    }

                    // Handle orchestrator meta-tools and Agent Team tools directly
                    let meta_outcome = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            final_status = RunStatus::Cancelled;
                            abort_reason = Some("工具执行已取消，未返回结果。".into());
                            break;
                        }
                        res = self.try_execute_meta_tool_with_cancel(
                            &session.id,
                            &tc.id,
                            ws_path,
                            &tc.name,
                            &tc.arguments,
                            cancel.clone(),
                        ) => res,
                    };
                    if let Some((out_text, is_err)) = meta_outcome {
                        self.record_tool_result(
                            &session.id,
                            &run.id,
                            &tc.id,
                            &tc.name,
                            &out_text,
                            is_err,
                            None,
                        )?;
                        recorded_tool_call_ids.insert(tc.id.clone());
                        round_outcomes.push((tc.name.clone(), tc.arguments.clone(), is_err, out_text));
                        continue;
                    }

                    if let Err(err) = check_sandbox_allowed(&tc.name, session.sandbox_policy) {
                        let msg = format!("沙盒策略拒绝执行：{}", err);
                        self.record_tool_result(
                            &session.id,
                            &run.id,
                            &tc.id,
                            &tc.name,
                            &msg,
                            true,
                            None,
                        )?;
                        recorded_tool_call_ids.insert(tc.id.clone());
                        round_outcomes.push((tc.name.clone(), tc.arguments.clone(), true, msg));
                        continue;
                    }

                    if requires_approval(&tc.name, session.approval_policy) {
                        let summary = summarize_tool_call(&tc.name, &tc.arguments);
                        let approval = self.store.create_approval(
                            &session.id,
                            &run.id,
                            &tc.name,
                            &summary,
                            &tc.arguments,
                        )?;
                        let (tx, rx) = oneshot::channel();
                        {
                            let mut pending = self.pending_approvals.lock().unwrap();
                            pending.insert(approval.id.clone(), tx);
                        }
                        let _ = self.event_tx.send(SessionEvent::ApprovalRequested {
                            approval: approval.clone(),
                        });

                        let decision = tokio::select! {
                            _ = cancel.cancelled() => None,
                            res = rx => res.ok(),
                        };

                        {
                            let mut pending = self.pending_approvals.lock().unwrap();
                            pending.remove(&approval.id);
                        }

                        match decision {
                            Some(true) => {
                                let _ = self
                                    .store
                                    .resolve_approval(&approval.id, ApprovalStatus::Approved);
                                let _ = self.store.append_trajectory_event(
                                    &run.id,
                                    "approval.resolved",
                                    json!({ "tool": tc.name, "status": "approved" }),
                                );
                                let _ = self.event_tx.send(SessionEvent::ApprovalResolved {
                                    approval_id: approval.id.clone(),
                                    session_id: session.id.clone(),
                                    status: ApprovalStatus::Approved,
                                });
                            }
                            Some(false) => {
                                let _ = self
                                    .store
                                    .resolve_approval(&approval.id, ApprovalStatus::Denied);
                                let _ = self.store.append_trajectory_event(
                                    &run.id,
                                    "approval.resolved",
                                    json!({ "tool": tc.name, "status": "denied" }),
                                );
                                let _ = self.event_tx.send(SessionEvent::ApprovalResolved {
                                    approval_id: approval.id.clone(),
                                    session_id: session.id.clone(),
                                    status: ApprovalStatus::Denied,
                                });
                                let denied_msg = "操作已被用户拒绝，请告知用户或改用其他安全方式。";
                                self.record_tool_result(
                                    &session.id,
                                    &run.id,
                                    &tc.id,
                                    &tc.name,
                                    denied_msg,
                                    true,
                                    None,
                                )?;
                                recorded_tool_call_ids.insert(tc.id.clone());
                                round_outcomes.push((
                                    tc.name.clone(),
                                    tc.arguments.clone(),
                                    true,
                                    denied_msg.to_string(),
                                ));
                                continue;
                            }
                            None => {
                                let _ = self
                                    .store
                                    .resolve_approval(&approval.id, ApprovalStatus::Cancelled);
                                let _ = self.event_tx.send(SessionEvent::ApprovalResolved {
                                    approval_id: approval.id.clone(),
                                    session_id: session.id.clone(),
                                    status: ApprovalStatus::Cancelled,
                                });
                                final_status = RunStatus::Cancelled;
                                abort_reason = Some("工具执行已取消，未返回结果。".into());
                                break;
                            }
                        }
                    }

                    match execute_tool(
                        &ws_guard,
                        Some((&self.store, &workspace.id)),
                        &tc.name,
                        &tc.arguments,
                        cancel.clone(),
                    )
                    .await
                    {
                        Ok(output) => {
                            self.record_tool_result(
                                &session.id,
                                &run.id,
                                &tc.id,
                                &tc.name,
                                &output.content,
                                output.is_error,
                                output.artifact_id,
                            )?;
                            recorded_tool_call_ids.insert(tc.id.clone());
                            round_outcomes.push((
                                tc.name.clone(),
                                tc.arguments.clone(),
                                output.is_error,
                                output.content,
                            ));
                        }
                        Err(SandboxError::Cancelled) => {
                            final_status = RunStatus::Cancelled;
                            abort_reason = Some("工具执行已取消，未返回结果。".into());
                            break;
                        }
                        Err(err) => {
                            // Support ApprovalPolicy::OnFailure one-shot approval & replay
                            if session.approval_policy == wuming_protocol::ApprovalPolicy::OnFailure
                                && !matches!(err, SandboxError::PolicyDenied(_))
                            {
                                let summary = format!(
                                    "失败后重试审批：{}（上次错误: {}）",
                                    summarize_tool_call(&tc.name, &tc.arguments),
                                    err
                                );
                                let approval = self.store.create_approval(
                                    &session.id,
                                    &run.id,
                                    &tc.name,
                                    &summary,
                                    &tc.arguments,
                                )?;
                                let (tx, rx) = oneshot::channel();
                                {
                                    let mut pending = self.pending_approvals.lock().unwrap();
                                    pending.insert(approval.id.clone(), tx);
                                }
                                let _ = self.event_tx.send(SessionEvent::ApprovalRequested {
                                    approval: approval.clone(),
                                });
                                let decision = tokio::select! {
                                    _ = cancel.cancelled() => None,
                                    res = rx => res.ok(),
                                };
                                {
                                    let mut pending = self.pending_approvals.lock().unwrap();
                                    pending.remove(&approval.id);
                                }
                                match decision {
                                    Some(true) => {
                                        let _ = self.store.resolve_approval(
                                            &approval.id,
                                            ApprovalStatus::Approved,
                                        );
                                        match execute_tool(
                                            &ws_guard,
                                            Some((&self.store, &workspace.id)),
                                            &tc.name,
                                            &tc.arguments,
                                            cancel.clone(),
                                        )
                                        .await
                                        {
                                            Ok(replayed) => {
                                                self.record_tool_result(
                                                    &session.id,
                                                    &run.id,
                                                    &tc.id,
                                                    &tc.name,
                                                    &replayed.content,
                                                    replayed.is_error,
                                                    replayed.artifact_id,
                                                )?;
                                                recorded_tool_call_ids.insert(tc.id.clone());
                                                round_outcomes.push((
                                                    tc.name.clone(),
                                                    tc.arguments.clone(),
                                                    replayed.is_error,
                                                    replayed.content,
                                                ));
                                                continue;
                                            }
                                            Err(SandboxError::Cancelled) => {
                                                final_status = RunStatus::Cancelled;
                                                abort_reason =
                                                    Some("工具执行已取消，未返回结果。".into());
                                                break;
                                            }
                                            Err(_) => {}
                                        }
                                    }
                                    Some(false) => {
                                        let _ = self.store.resolve_approval(
                                            &approval.id,
                                            ApprovalStatus::Denied,
                                        );
                                    }
                                    None => {
                                        let _ = self.store.resolve_approval(
                                            &approval.id,
                                            ApprovalStatus::Cancelled,
                                        );
                                        let _ = self.event_tx.send(SessionEvent::ApprovalResolved {
                                            approval_id: approval.id.clone(),
                                            session_id: session.id.clone(),
                                            status: ApprovalStatus::Cancelled,
                                        });
                                        final_status = RunStatus::Cancelled;
                                        abort_reason = Some("工具执行已取消，未返回结果。".into());
                                        break;
                                    }
                                }
                            }
                            let fail_msg = format!("工具执行失败：{}", err);
                            self.record_tool_result(
                                &session.id,
                                &run.id,
                                &tc.id,
                                &tc.name,
                                &fail_msg,
                                true,
                                None,
                            )?;
                            recorded_tool_call_ids.insert(tc.id.clone());
                            round_outcomes.push((
                                tc.name.clone(),
                                tc.arguments.clone(),
                                true,
                                fail_msg,
                            ));
                        }
                    }
                }
            }

            // Guarantee every persisted tool_call has a matching tool_result so neither
            // the UI nor subsequent provider requests ever observe dangling tool calls.
            if recorded_tool_call_ids.len() < resp.tool_calls.len() {
                let fallback = abort_reason
                    .as_deref()
                    .unwrap_or("工具执行已中止，未返回结果。");
                for tc in &resp.tool_calls {
                    if !recorded_tool_call_ids.contains(&tc.id) {
                        let _ = self.record_tool_result(
                            &session.id,
                            &run.id,
                            &tc.id,
                            &tc.name,
                            fallback,
                            true,
                            None,
                        );
                    }
                }
            }

            if final_status != RunStatus::Completed {
                break;
            }

            match loop_detector.observe(&round_outcomes) {
                LoopVerdict::Continue => {}
                LoopVerdict::Nudge(streak) => {
                    pending_system_nudge = Some(format!(
                        "[系统提示] 检测到你已连续 {streak} 轮以完全相同的参数调用相同工具且结果没有变化。请立即停止重复相同调用，换一种排查或修改方式，或直接向用户说明当前卡点。"
                    ));
                }
                LoopVerdict::Break(streak) => {
                    final_status = RunStatus::Failed;
                    final_error = Some(format!(
                        "stopped after {streak} repeated identical tool rounds"
                    ));
                    wrapup_request = Some(WrapupKind::StuckToolLoop {
                        repeat_count: streak,
                    });
                    break;
                }
            }
        }

        // Graceful wrap-up: whenever execution stops due to max tool rounds or stuck-loop
        // protection, ask the model for one final summary turn (or fall back to a clear
        // deterministic notice) so the conversation NEVER goes silently idle.
        if let Some(wrapup) = wrapup_request {
            if !cancel.is_cancelled() {
                let (wrapup_prompt, fallback_notice) = match wrapup {
                    WrapupKind::MaxToolRounds {
                        max_rounds,
                        skipped_tools,
                    } => (
                        format!(
                            "[系统提示] 本次单轮连续执行已达到上限（{max_rounds} 轮），最后 {skipped_tools} 个工具调用未执行，系统已自动暂停。请不要再调用任何工具，直接用简洁、通俗的中文向用户汇报：1）前面已完成的主要改动和验证结果；2）刚才因触达上限而未执行的是哪些步骤；3）提示用户直接回复“继续”即可接着完成剩余工作。"
                        ),
                        format!(
                            "本次连续执行已达到单次上限（{max_rounds} 轮），系统已自动暂停。前面已执行的改动均已保存，最后 {skipped_tools} 个操作尚未执行。\n\n直接回复“继续”，我会接着把剩余步骤补完。"
                        ),
                    ),
                    WrapupKind::StuckToolLoop { repeat_count } => (
                        format!(
                            "[系统提示] 系统检测到你已连续 {repeat_count} 轮以完全相同的参数调用同一工具且结果没有任何变化，为避免死循环已自动暂停工具执行。请不要再调用任何工具，直接用简洁、通俗的中文向用户说明当前卡在什么问题、刚才尝试了什么，以及需要用户如何协助或决定。"
                        ),
                        format!(
                            "检测到连续 {repeat_count} 轮重复执行相同操作且结果无变化，系统已自动暂停以避免死循环。请告诉我希望如何调整，或补充信息后继续。"
                        ),
                    ),
                };

                let mut delivered_visible_notice = false;
                if let Ok(transcript) = self.store.list_transcript(&session.id) {
                    let compaction_state = self.store.get_session_compaction_state(&session.id);
                    let imgs = if turn_image_cache.is_empty() {
                        None
                    } else {
                        Some(&turn_image_cache)
                    };
                    let mut wrapup_messages =
                        build_active_messages(&transcript, &compaction_state, imgs);
                    wrapup_messages.push(ChatMessage::User {
                        content: wrapup_prompt,
                    });
                    let wrapup_req = CompletionRequest {
                        model: model.clone(),
                        api_key: api_key.clone(),
                        official_auth: official_auth.clone(),
                        system_prompt: system_prompt.clone(),
                        messages: wrapup_messages,
                        tools: tools.clone(),
                        thinking_level: session.thinking_level,
                        temperature: None,
                        session_id: Some(session.id.clone()),
                    };

                    {
                        let mut obs_map = self.cache_observers.lock().unwrap();
                        obs_map
                            .entry(session.id.clone())
                            .or_default()
                            .begin_request();
                    }
                    let wrapup_started_at = Utc::now().timestamp_millis();
                    let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<StreamDelta>();
                    let event_tx_clone = self.event_tx.clone();
                    let sid_clone = session.id.clone();
                    let rid_clone = run.id.clone();
                    let forwarder = tokio::spawn(async move {
                        while let Some(delta) = delta_rx.recv().await {
                            let evt = match delta {
                                StreamDelta::Text(d) => SessionEvent::TextDelta {
                                    session_id: sid_clone.clone(),
                                    run_id: rid_clone.clone(),
                                    delta: d,
                                },
                                StreamDelta::Reasoning(d) => SessionEvent::ReasoningDelta {
                                    session_id: sid_clone.clone(),
                                    run_id: rid_clone.clone(),
                                    delta: d,
                                },
                                StreamDelta::Retrying {
                                    attempt,
                                    next_attempt,
                                    max_attempts,
                                    delay_ms,
                                    failure_kind,
                                    error,
                                } => SessionEvent::Retrying {
                                    session_id: sid_clone.clone(),
                                    run_id: rid_clone.clone(),
                                    attempt,
                                    next_attempt,
                                    max_attempts,
                                    delay_ms,
                                    failure_kind,
                                    error,
                                },
                            };
                            let _ = event_tx_clone.send(evt);
                        }
                    });
                    let wrapup_res = self
                        .ai
                        .complete_stream(&wrapup_req, delta_tx.clone(), cancel.clone())
                        .await;
                    drop(delta_tx);
                    let _ = forwarder.await;

                    match wrapup_res {
                        Ok(wrapup_resp) => {
                            self.record_model_response_usage(
                                &session.id,
                                &run.id,
                                &model,
                                &provider_label,
                                official_auth.as_ref(),
                                wrapup_started_at,
                                &wrapup_resp,
                                &mut total_usage,
                            );
                            let has_text = !wrapup_resp.text.trim().is_empty();
                            if !wrapup_resp.tool_calls.is_empty() {
                                let _ = self.store.append_transcript_item(NewTranscriptItem {
                                    session_id: session.id.clone(),
                                    run_id: Some(run.id.clone()),
                                    role: TranscriptRole::Assistant,
                                    content: wrapup_resp.text.clone(),
                                    prompt_context: None,
                                    reasoning: wrapup_resp.reasoning.clone(),
                                    reasoning_signature: wrapup_resp.reasoning_signature.clone(),
                                    tool_calls: wrapup_resp.tool_calls.clone(),
                                    tool_call_id: None,
                                    tool_name: None,
                                    is_error: false,
                                    artifact_id: None,
                                });
                                for tc in &wrapup_resp.tool_calls {
                                    let _ = self.record_tool_result(
                                        &session.id,
                                        &run.id,
                                        &tc.id,
                                        &tc.name,
                                        "本次自动执行已暂停，不再执行工具。",
                                        true,
                                        None,
                                    );
                                }
                                if has_text {
                                    delivered_visible_notice = true;
                                }
                            } else if has_text {
                                let _ = self.store.append_transcript_item(NewTranscriptItem {
                                    session_id: session.id.clone(),
                                    run_id: Some(run.id.clone()),
                                    role: TranscriptRole::Assistant,
                                    content: wrapup_resp.text,
                                    prompt_context: None,
                                    reasoning: wrapup_resp.reasoning,
                                    reasoning_signature: wrapup_resp.reasoning_signature,
                                    tool_calls: vec![],
                                    tool_call_id: None,
                                    tool_name: None,
                                    is_error: false,
                                    artifact_id: None,
                                });
                                delivered_visible_notice = true;
                            }
                        }
                        Err(AiError::Cancelled) => {
                            final_status = RunStatus::Cancelled;
                            delivered_visible_notice = true;
                        }
                        Err(err) => {
                            tracing::warn!(
                                session_id = %session.id,
                                error = %err,
                                "wrap-up summary call failed; falling back to deterministic pause notice"
                            );
                        }
                    }
                }

                if !delivered_visible_notice {
                    let _ = self.event_tx.send(SessionEvent::TextDelta {
                        session_id: session.id.clone(),
                        run_id: run.id.clone(),
                        delta: fallback_notice.clone(),
                    });
                    let _ = self.store.append_transcript_item(NewTranscriptItem {
                        session_id: session.id.clone(),
                        run_id: Some(run.id.clone()),
                        role: TranscriptRole::Assistant,
                        content: fallback_notice,
                        prompt_context: None,
                        reasoning: None,
                        reasoning_signature: None,
                        tool_calls: vec![],
                        tool_call_id: None,
                        tool_name: None,
                        is_error: false,
                        artifact_id: None,
                    });
                }
            }
        }

        // Dropping the hub cancels any remaining background subagents when the turn exits early.
        drop(bg_subagent_hub);

        cancel_guard.release();

        self.store.finish_run(
            &run.id,
            final_status,
            &total_usage,
            final_error.as_deref(),
        )?;
        let _ = self.store.append_trajectory_event(
            &run.id,
            "run.finished",
            json!({
                "status": final_status.as_str(),
                "inputTokens": total_usage.input_tokens,
                "outputTokens": total_usage.output_tokens,
                "cacheReadTokens": total_usage.cache_read_tokens,
                "cacheWriteTokens": total_usage.cache_write_tokens
            }),
        );

        self.team_runtime.clear_activity(&session.id);
        let _ = self.event_tx.send(SessionEvent::RunFinished {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            status: final_status,
            error_message: final_error.clone(),
        });

        // Stage 2 automatic session title (non-blocking background AI refinement):
        // After the first turn completes, ask the active model with thinking disabled to distill
        // a concise topic title (ChatGPT/Claude style). Strictly non-blocking & non-fatal; any
        // manual user rename locks `title_source = 'user'` and prevents overwriting.
        if final_status == RunStatus::Completed
            && model.provider != ProviderKind::Demo
            && session.parent_session_id.is_none()
            && team_ctx.is_none()
        {
            if let Some(expected_fallback) = stage1_title {
                let assistant_preview = self
                    .store
                    .list_transcript(&session.id)
                    .ok()
                    .and_then(|items| {
                        items
                            .into_iter()
                            .rev()
                            .find(|item| {
                                item.run_id.as_deref() == Some(run.id.as_str())
                                    && item.role == TranscriptRole::Assistant
                                    && !item.content.trim().is_empty()
                            })
                            .map(|item| item.content)
                    });
                self.spawn_ai_session_title(
                    session.id.clone(),
                    expected_fallback,
                    prompt.to_string(),
                    stage1_attachment_names,
                    assistant_preview,
                    model.clone(),
                    api_key.clone(),
                    official_auth.clone(),
                );
            }
        }

        let updated_run = self
            .store
            .list_runs(&session.id, 1)?
            .into_iter()
            .next()
            .unwrap_or(run);
        Ok(updated_run)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_ai_session_title(
        &self,
        session_id: String,
        expected_fallback_title: String,
        user_prompt: String,
        attachment_names: Vec<String>,
        assistant_preview: Option<String>,
        model: ModelProfile,
        api_key: Option<String>,
        official_auth: Option<OfficialAuth>,
    ) {
        let orch = self.clone();
        tokio::spawn(async move {
            let cancel = CancellationToken::new();
            let cancel_on_timeout = cancel.clone();
            let fut = orch.generate_ai_session_title_inner(
                &session_id,
                &expected_fallback_title,
                &user_prompt,
                &attachment_names,
                assistant_preview.as_deref(),
                &model,
                api_key,
                official_auth,
                cancel,
            );
            if tokio::time::timeout(std::time::Duration::from_secs(15), fut)
                .await
                .is_err()
            {
                cancel_on_timeout.cancel();
                tracing::debug!(
                    session_id = %session_id,
                    "background AI session title generation timed out; keeping fallback title"
                );
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn generate_ai_session_title_inner(
        &self,
        session_id: &str,
        expected_fallback_title: &str,
        user_prompt: &str,
        attachment_names: &[String],
        assistant_preview: Option<&str>,
        model: &ModelProfile,
        api_key: Option<String>,
        official_auth: Option<OfficialAuth>,
        cancel: CancellationToken,
    ) {
        // Fast bail-out if the user already renamed the session before we even send the request.
        match self.store.get_session_title_source(session_id) {
            Ok(src) if src == "fallback" || src == "default" => {}
            _ => return,
        }

        let user_excerpt = extract_clean_prompt_excerpt(user_prompt, 420);
        let assistant_excerpt: String = assistant_preview
            .unwrap_or("")
            .trim()
            .chars()
            .take(320)
            .collect();
        let attachments_line = if attachment_names.is_empty() {
            String::new()
        } else {
            format!("\n附件：{}", attachment_names.join("、"))
        };
        if user_excerpt.is_empty() && assistant_excerpt.is_empty() && attachments_line.is_empty() {
            return;
        }

        let mut summary_input = String::new();
        if !user_excerpt.is_empty() {
            summary_input.push_str("用户首条消息：\n");
            summary_input.push_str(&user_excerpt);
        }
        if !attachments_line.is_empty() {
            summary_input.push_str(&attachments_line);
        }
        if !assistant_excerpt.is_empty() {
            if !summary_input.is_empty() {
                summary_input.push_str("\n\n");
            }
            summary_input.push_str("助手回复摘录：\n");
            summary_input.push_str(&assistant_excerpt);
        }

        let mut title_model = model.clone();
        let model_lower = title_model.model_id.to_ascii_lowercase();
        let is_always_reasoning = model_lower.contains("reasoner")
            || model_lower.starts_with("o1")
            || model_lower.starts_with("o3")
            || model_lower.starts_with("o4");
        let max_out = if is_always_reasoning { 256 } else { 96 };
        title_model.max_output_tokens = title_model.max_output_tokens.min(max_out).max(32);

        let mut req = CompletionRequest {
            model: title_model,
            api_key,
            official_auth: official_auth.clone(),
            system_prompt: "你是对话标题生成器。根据用户的首条消息与助手回复摘录，生成一个极简、直观、能概括核心主题的对话标题。\n要求：\n1. 与用户消息使用相同语言（中文提问出中文标题，英文提问出英文标题）。\n2. 中文控制在 4~14 个字，英文控制在 3~6 个词。\n3. 直接提炼核心意图或任务，不要照抄口头禅或废话。\n4. 只输出标题纯文本本身，不要引号、书名号、序号、前缀（如“标题：”）或末尾标点。".into(),
            messages: vec![ChatMessage::User {
                content: summary_input,
            }],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            temperature: None,
            session_id: None,
        };

        let (tx, _rx) = mpsc::unbounded_channel();
        let mut resp_res = self.ai.complete_stream(&req, tx.clone(), cancel.clone()).await;
        if let Err(AiError::ProviderStatus { status: 401, .. }) = &resp_res {
            if let Some((official_provider, _)) = parse_official_model_profile_id(&model.id) {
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
                    req.official_auth = Some(fresh);
                    resp_res = self.ai.complete_stream(&req, tx, cancel).await;
                }
            }
        }

        let resp = match resp_res {
            Ok(r) => r,
            Err(err) => {
                tracing::debug!(
                    session_id = %session_id,
                    error = %err,
                    "background AI session title generation failed; keeping fallback title"
                );
                return;
            }
        };

        if resp.usage.total_tokens() > 0 {
            let cost = estimate_usage_cost_usd(&model.model_id, &resp.usage);
            let _ = self
                .store
                .add_session_usage_with_cost(session_id, &resp.usage, cost);
        }

        let Some(clean_title) = sanitize_ai_session_title(&resp.text) else {
            return;
        };
        if clean_title == expected_fallback_title {
            // Mark as AI-finalized without emitting a redundant UI flash.
            let _ = self.store.apply_auto_session_title(
                session_id,
                &clean_title,
                "ai",
                Some(expected_fallback_title),
                false,
            );
            return;
        }

        if let Ok(Some(updated)) = self.store.apply_auto_session_title(
            session_id,
            &clean_title,
            "ai",
            Some(expected_fallback_title),
            false,
        ) {
            let _ = self.event_tx.send(SessionEvent::SessionTitleUpdated {
                session_id: session_id.to_string(),
                title: updated.title,
            });
        }
    }

    pub(crate) fn build_session_prompt_bundle(
        &self,
        session: &wuming_protocol::SessionRecord,
        workspace: &wuming_protocol::WorkspaceRecord,
        model: &ModelProfile,
        discovered_skills: &[wuming_protocol::SkillSummary],
        team_ctx: Option<&(
            wuming_protocol::PersistentAgentTeam,
            wuming_protocol::PersistentTeamMember,
        )>,
    ) -> SessionPromptBundle {
        let ws_path = Path::new(&workspace.root_path);
        let mut tools: Vec<AiToolDefinition> = builtin_tool_definitions()
            .into_iter()
            .map(|t| AiToolDefinition {
                name: t.name,
                description: t.description,
                parameters: t.parameters,
            })
            .collect();
        tools.extend(meta_tool_definitions());
        tools.extend(pi_dive_tool_definitions());
        if let Some((_, member)) = team_ctx {
            let team_tools: Vec<AiToolDefinition> = teams::team_tool_definitions()
                .into_iter()
                .filter(|t| {
                    if !member.lead
                        && matches!(
                            t.name.as_str(),
                            "TeamCreate" | "Agent" | "TaskCreate" | "TeamFinish"
                        )
                    {
                        return false;
                    }
                    true
                })
                .collect();
            tools.extend(team_tools);
            tools.retain(|t| t.name != "subagent_spawn");
            tools = teams::filter_team_tools(tools, member.template.as_ref());
        } else {
            if session.depth == 0 {
                // Outside an active team, only expose team-launch discovery/creation tools so the
                // model never mistakenly calls team-only member tools like `Agent` or `TaskCreate`.
                tools.extend(
                    teams::team_tool_definitions()
                        .into_iter()
                        .filter(|t| matches!(t.name.as_str(), "TeamCreate" | "AgentTemplates")),
                );
            }
            if session.depth >= 3 {
                tools.retain(|t| t.name != "subagent_spawn");
            }
        }
        let tools = stabilize_tool_definitions(tools);

        let skill_ids: Vec<String> = discovered_skills
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.id.clone())
            .collect();
        let mcp_ids: Vec<String> = self
            .mcp
            .list_servers(Some(ws_path))
            .into_iter()
            .filter(|m| m.trusted && m.enabled)
            .map(|m| m.id)
            .collect();
        let cap_plan = build_capability_plan(
            tools.iter().map(|t| t.name.clone()).collect(),
            skill_ids,
            mcp_ids,
            vec![],
            session.sandbox_policy.as_str(),
        );

        let base_prompt = build_base_system_prompt(
            &workspace.name,
            &workspace.root_path,
            session.sandbox_policy.as_str(),
            session.approval_policy.as_str(),
        );

        let mut fragments = vec![ContextFragmentInput {
            id: "base_system".into(),
            kind: "system".into(),
            source: "system".into(),
            body: base_prompt.clone(),
            required: true,
            priority: 100,
            cache_scope: CacheScope::Stable,
            allow_truncate: false,
        }];
        if let Some(discovery_body) = skill_discovery_prompt(discovered_skills, 6_000, &[]) {
            fragments.push(ContextFragmentInput {
                id: "skills_discovery".into(),
                kind: "skill".into(),
                source: "wuming:skill-catalog".into(),
                body: discovery_body,
                required: false,
                priority: 82,
                cache_scope: CacheScope::Stable,
                allow_truncate: false,
            });
        }
        if let Ok(global_rules) = self.store.read_global_rules() {
            let trimmed_rules = global_rules.trim();
            if !trimmed_rules.is_empty() {
                fragments.push(ContextFragmentInput {
                    id: "user_global_rules".into(),
                    kind: "policy".into(),
                    source: "user:USER_RULES.md".into(),
                    body: format!(
                        "以下是用户自定义的全局长期规则（跨所有对话与项目自动生效，请优先遵守）：\n\n{trimmed_rules}"
                    ),
                    required: false,
                    priority: 92,
                    cache_scope: CacheScope::Session,
                    allow_truncate: true,
                });
            }
        }

        // Volatile reference data (README.md, user long-term memories, live team board state)
        // are collected into a single deduplicated tail snapshot instead of the system prompt,
        // so editing README.md or calling `user_memory` mid-session never invalidates earlier
        // conversation KV caches.
        let mut reference_sections: Vec<String> = Vec::new();
        if let Ok(mut user_mems) = self.store.list_user_memories(Some(&workspace.id), false) {
            if !user_mems.is_empty() {
                // Sort deterministically by (scope, id) instead of `updated_at DESC` so updating
                // one entry does not shuffle the entire memory list.
                user_mems.sort_by(|a, b| {
                    let a_rank = if a.scope == "global" { 0u8 } else { 1u8 };
                    let b_rank = if b.scope == "global" { 0u8 } else { 1u8 };
                    a_rank.cmp(&b_rank).then_with(|| a.id.cmp(&b.id))
                });
                let mut lines = Vec::with_capacity(user_mems.len().min(40) + 1);
                lines.push("### 用户长期记忆与个人偏好（跨对话自动生效，请在回答与操作时参考和遵守）".to_string());
                for m in user_mems.iter().take(40) {
                    let scope_label = if m.scope == "workspace" { "当前项目" } else { "全局" };
                    lines.push(format!(
                        "- [{} | {} | {}] **{}**：{}",
                        m.id, scope_label, m.category, m.title, m.content
                    ));
                }
                reference_sections.push(lines.join("\n"));
            }
        }
        if let Ok(ws_docs) = load_workspace_context_fragments(ws_path) {
            for doc in ws_docs {
                if doc.source.eq_ignore_ascii_case("README.md") {
                    let body: String = doc.body.chars().take(16_000).collect();
                    reference_sections.push(format!(
                        "### 工作区参考文档：README.md（已自动附带，无需重复读取）\n{body}"
                    ));
                } else {
                    fragments.push(doc);
                }
            }
        }
        if let Some((team, member)) = team_ctx {
            if let Some(state_snapshot) = self.build_team_state_snapshot(team, member) {
                reference_sections.push(format!("### Agent Team 实时协作状态\n{state_snapshot}"));
            }
        }

        // Only inject user-pinned (Retained) memories into the system prompt; sort by stable ID.
        if let Ok(memories) = self.store.list_memories(&session.id, false) {
            let mut retained: Vec<_> = memories
                .into_iter()
                .filter(|m| m.lifecycle == MemoryLifecycle::Retained)
                .collect();
            retained.sort_by(|a, b| a.id.cmp(&b.id));
            for mem in retained.into_iter().take(5) {
                if let Some(body) = mem.summary {
                    fragments.push(ContextFragmentInput {
                        id: format!("mem_{}", mem.id),
                        kind: "memory".into(),
                        source: format!("session-memory:{}", mem.id),
                        body,
                        required: false,
                        priority: 40,
                        cache_scope: CacheScope::Session,
                        allow_truncate: true,
                    });
                }
            }
        }
        if let Some((team, member)) = team_ctx {
            fragments.push(ContextFragmentInput {
                id: "agent_team_policy".into(),
                kind: "system".into(),
                source: format!("agent-team:{}", team.id),
                body: self.build_team_policy_prompt(team, member),
                required: true,
                priority: 95,
                cache_scope: CacheScope::Session,
                allow_truncate: false,
            });
        }

        let budget = (model.context_window as usize)
            .saturating_sub(model.max_output_tokens as usize)
            .clamp(2_000, 32_000);
        let (system_prompt, context_plan) = match assemble_context(fragments, budget) {
            Ok(plan) => {
                let prompt = plan.assembled_prompt.clone();
                (prompt, Some(plan))
            }
            Err(_) => (base_prompt, None),
        };

        let reference_snapshot = if reference_sections.is_empty() {
            None
        } else {
            Some(reference_sections.join("\n\n"))
        };

        SessionPromptBundle {
            system_prompt,
            tools,
            cap_plan,
            context_plan,
            reference_snapshot,
        }
    }

    fn check_autonomy_permission(
        &self,
        tool_name: &str,
        args: &Value,
        sandbox: wuming_protocol::SandboxPolicy,
    ) -> Option<String> {
        let settings = self.store.get_autonomy_settings();
        match tool_name {
            "user_rules" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("get");
                if action == "get" {
                    return None;
                }
                if !settings.allow_agent_write_rules {
                    return Some(
                        "用户已在「设置 -> 规则与记忆」中关闭 AI 修改规则权限，无法自动写入。请告知用户可在设置页手动编辑或开启权限。"
                            .into(),
                    );
                }
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("global");
                if scope == "workspace" && sandbox == wuming_protocol::SandboxPolicy::ReadOnly {
                    return Some("当前会话处于只读沙盒模式，不能写入当前项目的 AGENTS.md（可改为写入 global 全局规则或切换写入权限）。".into());
                }
                None
            }
            "user_memory" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
                if action == "list" {
                    return None;
                }
                if !settings.allow_agent_write_rules {
                    return Some(
                        "用户已在「设置 -> 规则与记忆」中关闭 AI 修改长期记忆权限，无法自动保存。请告知用户可在设置页手动添加或开启权限。"
                            .into(),
                    );
                }
                None
            }
            "skill_save" | "skill_delete" => {
                if !settings.allow_agent_write_skills {
                    return Some(
                        "用户已在「设置 -> 规则与记忆」中关闭 AI 创建/删除技能权限。请告知用户可在「技能管理」手动操作或在设置页开启权限。"
                            .into(),
                    );
                }
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("global");
                if scope == "workspace" && sandbox == wuming_protocol::SandboxPolicy::ReadOnly {
                    return Some("当前会话处于只读沙盒模式，不能修改当前项目目录内的技能（可改用 global 全局范围或切换写入权限）。".into());
                }
                None
            }
            _ => None,
        }
    }

    fn autonomy_approval_summary(
        &self,
        tool_name: &str,
        args: &Value,
        approval_policy: wuming_protocol::ApprovalPolicy,
    ) -> Option<String> {
        let settings = self.store.get_autonomy_settings();
        if !settings.require_approval_for_changes
            && approval_policy != wuming_protocol::ApprovalPolicy::Always
        {
            return None;
        }
        match tool_name {
            "user_rules" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("get");
                if action == "get" {
                    return None;
                }
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("global");
                let scope_zh = if scope == "workspace" { "当前项目规则 (AGENTS.md)" } else { "全局个人规则" };
                Some(format!("修改{}（操作：{}）", scope_zh, action))
            }
            "user_memory" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
                if action == "list" {
                    return None;
                }
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .or_else(|| args.get("id").and_then(Value::as_str))
                    .unwrap_or("未命名");
                Some(format!("修改长期记忆「{}」（操作：{}）", title, action))
            }
            "skill_save" => {
                let id = args.get("id").and_then(Value::as_str).unwrap_or("?");
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("global");
                let scope_zh = if scope == "workspace" { "当前项目" } else { "用户全局" };
                Some(format!("保存{}技能「{}」", scope_zh, id))
            }
            "skill_delete" => {
                let id = args
                    .get("skillId")
                    .and_then(Value::as_str)
                    .or_else(|| args.get("id").and_then(Value::as_str))
                    .unwrap_or("?");
                Some(format!("删除自定义技能「{}」", id))
            }
            "automation_manage" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
                if action == "list" {
                    return None;
                }
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .or_else(|| args.get("id").and_then(Value::as_str))
                    .unwrap_or("定时任务");
                Some(format!("修改定时任务「{}」（操作：{}）", name, action))
            }
            _ => None,
        }
    }

    #[cfg(test)]
    async fn try_execute_meta_tool(
        &self,
        session_id: &str,
        tool_call_id: &str,
        ws_path: &Path,
        tool_name: &str,
        args: &Value,
    ) -> Option<(String, bool)> {
        self.try_execute_meta_tool_with_cancel(
            session_id,
            tool_call_id,
            ws_path,
            tool_name,
            args,
            CancellationToken::new(),
        )
        .await
    }

    async fn try_execute_meta_tool_with_cancel(
        &self,
        session_id: &str,
        tool_call_id: &str,
        ws_path: &Path,
        tool_name: &str,
        args: &Value,
        cancel: CancellationToken,
    ) -> Option<(String, bool)> {
        if let Some(res) = self.try_execute_team_tool(session_id, tool_call_id, tool_name, args) {
            return Some(res);
        }
        if tool_name.starts_with("pi_dive_") {
            let model_ctx = self.resolve_session_model_for_pi_dive(session_id).await;
            let res = match tool_name {
                "pi_dive_run_task" => {
                    let text = args.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                    let mode = args
                        .get("mode")
                        .and_then(Value::as_str)
                        .and_then(wuming_pi_dive::Mode::parse);
                    let provider = args.get("provider").and_then(Value::as_str).map(ToString::to_string);
                    self.pi_dive
                        .start_task(text, mode, provider, model_ctx)
                        .await
                        .map(|t| serde_json::to_string_pretty(&t).unwrap_or_default())
                }
                "pi_dive_decide" => {
                    let qs: Result<Vec<wuming_pi_dive::DecisionQuestion>, _> =
                        serde_json::from_value(args.get("questions").cloned().unwrap_or(json!([])));
                    match qs {
                        Ok(list) => self
                            .pi_dive
                            .decide(&list, model_ctx)
                            .await
                            .map(|a| serde_json::to_string_pretty(&a).unwrap_or_default()),
                        Err(e) => Err(format!("invalid questions: {e}")),
                    }
                }
                "pi_dive_point" => {
                    let inst = args.get("instruction").and_then(Value::as_str).unwrap_or("");
                    self.pi_dive
                        .point_instruction_with_model(inst, model_ctx)
                        .await
                        .map(|r| serde_json::to_string_pretty(&r).unwrap_or_default())
                }
                _ => wuming_pi_dive::call_pi_dive_tool(&self.pi_dive, tool_name, args)
                    .await
                    .map(|items| {
                        items
                            .into_iter()
                            .filter_map(|v| {
                                if v.get("type").and_then(Value::as_str) == Some("image") {
                                    Some("[captured JPEG frame]".to_string())
                                } else {
                                    v.get("text").and_then(Value::as_str).map(ToString::to_string)
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    }),
            };
            return Some(match res {
                Ok(text) => (text, false),
                Err(err) => (err, true),
            });
        }
        match tool_name {
            "user_rules" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("get");
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("global");
                let content_arg = args.get("content").and_then(Value::as_str).unwrap_or("");
                let ws_rules_path = ws_path.join("AGENTS.md");

                match action {
                    "get" => {
                        let global_text = self.store.read_global_rules().unwrap_or_default();
                        let ws_text = std::fs::read_to_string(&ws_rules_path).unwrap_or_default();
                        let out = json!({
                            "globalRules": {
                                "path": self.store.global_rules_path().to_string_lossy(),
                                "content": global_text
                            },
                            "workspaceRules": {
                                "path": ws_rules_path.to_string_lossy(),
                                "content": ws_text
                            }
                        });
                        Some((serde_json::to_string_pretty(&out).unwrap_or_default(), false))
                    }
                    "append" | "replace" | "remove" => {
                        let existing = if scope == "workspace" {
                            std::fs::read_to_string(&ws_rules_path).unwrap_or_default()
                        } else {
                            self.store.read_global_rules().unwrap_or_default()
                        };
                        let trimmed_in = content_arg.trim();
                        if trimmed_in.is_empty() && action != "replace" {
                            return Some(("content 不能为空".into(), true));
                        }
                        let next_text = match action {
                            "replace" => trimmed_in.to_string(),
                            "append" => {
                                if existing.trim().is_empty() {
                                    trimmed_in.to_string()
                                } else if existing.contains(trimmed_in) {
                                    return Some((
                                        format!(
                                            "规则中已包含相同内容，无需重复写入（范围：{}）。",
                                            if scope == "workspace" { "当前项目 AGENTS.md" } else { "全局规则 USER_RULES.md" }
                                        ),
                                        false,
                                    ));
                                } else {
                                    format!("{}\n\n{}\n", existing.trim_end(), trimmed_in)
                                }
                            }
                            "remove" => {
                                if !existing.contains(trimmed_in) {
                                    return Some(("未在现有规则中找到要删除的文本。".into(), true));
                                }
                                existing
                                    .replace(trimmed_in, "")
                                    .replace("\n\n\n", "\n\n")
                                    .trim()
                                    .to_string()
                            }
                            _ => existing,
                        };

                        if scope == "workspace" {
                            let safe_ws_path = match WorkspaceGuard::new(
                                ws_path,
                                wuming_protocol::SandboxPolicy::WorkspaceWrite,
                            )
                            .and_then(|g| g.resolve_for_write("AGENTS.md"))
                            {
                                Ok(p) => p,
                                Err(e) => return Some((format!("项目规则路径校验失败：{e}"), true)),
                            };
                            match std::fs::write(&safe_ws_path, &next_text) {
                                Ok(_) => Some((
                                    format!(
                                        "已更新当前项目规则文件（{}），后续新对话在当前工作区将自动生效。你也可以随时在「设置 -> 规则与记忆」中查看或修改。",
                                        safe_ws_path.display()
                                    ),
                                    false,
                                )),
                                Err(e) => Some((format!("写入项目规则失败：{e}"), true)),
                            }
                        } else {
                            match self.store.write_global_rules(&next_text) {
                                Ok(p) => Some((
                                    format!(
                                        "已更新全局个人规则（{}），跨所有新对话与工作区永久生效。你也可以随时在「设置 -> 规则与记忆」中查看、编辑或清空。",
                                        p.display()
                                    ),
                                    false,
                                )),
                                Err(e) => Some((format!("写入全局规则失败：{e}"), true)),
                            }
                        }
                    }
                    other => Some((format!("不支持的 user_rules 操作：{other}"), true)),
                }
            }
            "user_memory" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
                let ws_id = self
                    .store
                    .get_session(session_id)
                    .ok()
                    .map(|s| s.workspace_id);
                match action {
                    "list" => {
                        let include_disabled = args
                            .get("includeDisabled")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let query = args
                            .get("query")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_lowercase();
                        match self.store.list_user_memories(ws_id.as_deref(), include_disabled) {
                            Ok(mut list) => {
                                if !query.is_empty() {
                                    list.retain(|m| {
                                        m.title.to_lowercase().contains(&query)
                                            || m.content.to_lowercase().contains(&query)
                                            || m.category.to_lowercase().contains(&query)
                                    });
                                }
                                Some((serde_json::to_string_pretty(&list).unwrap_or_default(), false))
                            }
                            Err(e) => Some((e.to_string(), true)),
                        }
                    }
                    "save" => {
                        let id = args.get("id").and_then(Value::as_str);
                        let scope = args.get("scope").and_then(Value::as_str).unwrap_or("global");
                        let category = args
                            .get("category")
                            .and_then(Value::as_str)
                            .unwrap_or("preference");
                        let title = args.get("title").and_then(Value::as_str).unwrap_or("");
                        let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                        match self.store.save_user_memory(
                            id,
                            scope,
                            ws_id.as_deref(),
                            category,
                            title,
                            content,
                            true,
                            "agent",
                        ) {
                            Ok(rec) => Some((
                                format!(
                                    "已保存长期记忆（id={}，范围：{}，分类：{}）：{} — {}。\n后续所有新对话都会自动带上这条记忆；你也可以随时在「设置 -> 规则与记忆」中查看、修改、停用或删除。",
                                    rec.id,
                                    if rec.scope == "workspace" { "当前项目" } else { "全局" },
                                    rec.category,
                                    rec.title,
                                    rec.content
                                ),
                                false,
                            )),
                            Err(e) => Some((format!("保存长期记忆失败：{e}"), true)),
                        }
                    }
                    "toggle" => {
                        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                        let enabled = args.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                        match self.store.set_user_memory_enabled(id, enabled) {
                            Ok(rec) => Some((
                                format!(
                                    "已{}长期记忆「{}」（{}）。",
                                    if rec.enabled { "启用" } else { "停用" },
                                    rec.title,
                                    rec.id
                                ),
                                false,
                            )),
                            Err(e) => Some((format!("切换记忆状态失败：{e}"), true)),
                        }
                    }
                    "delete" => {
                        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                        match self.store.delete_user_memory(id) {
                            Ok(_) => Some((format!("已删除长期记忆 {id}。"), false)),
                            Err(e) => Some((format!("删除长期记忆失败：{e}"), true)),
                        }
                    }
                    other => Some((format!("不支持的 user_memory 操作：{other}"), true)),
                }
            }
            "skill_save" => {
                let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                let name = args.get("name").and_then(Value::as_str).unwrap_or(id);
                let description = args.get("description").and_then(Value::as_str).unwrap_or("");
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("global");
                let mut extra_files = Vec::new();
                if let Some(arr) = args.get("files").and_then(Value::as_array) {
                    for item in arr {
                        let p = item.get("path").and_then(Value::as_str).unwrap_or("").trim();
                        let c = item.get("content").and_then(Value::as_str).unwrap_or("");
                        if !p.is_empty() {
                            extra_files.push((p.to_string(), c.to_string()));
                        }
                    }
                }
                match self.skills.save_skill(
                    Some(ws_path),
                    scope,
                    id,
                    name,
                    description,
                    body,
                    &extra_files,
                ) {
                    Ok(summary) => Some((
                        format!(
                            "已保存自定义技能「{}」（id={}，范围：{}，路径：{}），已自动启用并在未来所有对话生效。你也可以随时在「技能管理」中预览、启停或卸载。",
                            summary.name,
                            summary.id,
                            if summary.scope == "workspace" { "当前项目" } else { "用户全局" },
                            summary.path
                        ),
                        false,
                    )),
                    Err(e) => Some((format!("保存技能失败：{e}"), true)),
                }
            }
            "skill_delete" => {
                let skill_id = args
                    .get("skillId")
                    .and_then(Value::as_str)
                    .or_else(|| args.get("id").and_then(Value::as_str))
                    .unwrap_or("");
                let scope = args.get("scope").and_then(Value::as_str);
                match self.skills.uninstall_skill(Some(ws_path), skill_id, scope) {
                    Ok(_) => Some((format!("已删除自定义技能「{skill_id}」。"), false)),
                    Err(e) => Some((format!("删除技能失败：{e}"), true)),
                }
            }
            "artifact_read" => {
                let art_id = args
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .or_else(|| args.get("artifactId").and_then(Value::as_str))
                    .unwrap_or("")
                    .trim();
                if art_id.is_empty() {
                    return Some(("请提供 artifact_id（例如 art_xxx）".into(), true));
                }
                let ws_id = self
                    .store
                    .get_session(session_id)
                    .map(|s| s.workspace_id)
                    .unwrap_or_default();
                let meta = match self.store.get_artifact_meta(art_id) {
                    Ok(m) => m,
                    Err(err) => {
                        return Some((format!("读取附件失败：{err}"), true));
                    }
                };
                if meta.workspace_id != ws_id {
                    return Some(("无权读取其他工作区的附件。".into(), true));
                }
                const MAX_INLINE_ARTIFACT_READ_BYTES: u64 = 16 * 1024 * 1024;
                if meta.size_bytes > MAX_INLINE_ARTIFACT_READ_BYTES {
                    let stored_path = self.store.artifact_storage_path(&meta);
                    return Some((
                        format!(
                            "附件 {} ({}, {} 字节) 超过 16 MB 纯文本直接读取上限，未整份载入内存。文件路径：{}，请使用脚本或命令按需分段读取/解析。",
                            meta.id,
                            meta.filename,
                            meta.size_bytes,
                            stored_path.display()
                        ),
                        false,
                    ));
                }
                match self.store.read_artifact(art_id) {
                    Ok((meta, bytes)) => {
                        if bytes.iter().take(4096).any(|&b| b == 0) {
                            return Some((
                                format!(
                                    "附件 {} 是二进制文件（{}，{} 字节），无法按纯文本读取。",
                                    meta.id, meta.mime_type, meta.size_bytes
                                ),
                                false,
                            ));
                        }
                        let text = String::from_utf8_lossy(&bytes);
                        let lines: Vec<&str> = text.lines().collect();
                        let total_lines = lines.len();
                        let query = args
                            .get("query")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());

                        let mut out = format!(
                            "Artifact: {} ({}, {} bytes, {} lines)\n",
                            meta.id, meta.filename, meta.size_bytes, total_lines
                        );
                        const MAX_OUT: usize = 32 * 1024;
                        if let Some(q) = query {
                            let q_lower = q.to_lowercase();
                            let mut hit_indices = Vec::new();
                            for (idx, line) in lines.iter().enumerate() {
                                if line.to_lowercase().contains(&q_lower) {
                                    hit_indices.push(idx);
                                    if hit_indices.len() >= 40 {
                                        break;
                                    }
                                }
                            }
                            if hit_indices.is_empty() {
                                out.push_str(&format!("未在附件中找到匹配 \"{q}\" 的内容。\n"));
                            } else {
                                out.push_str(&format!("关键词 \"{q}\" 匹配 {} 处（附上下各 2 行上下文）：\n", hit_indices.len()));
                                let mut emitted = std::collections::BTreeSet::new();
                                for h in hit_indices {
                                    let lo = h.saturating_sub(2);
                                    let hi = (h + 2).min(total_lines.saturating_sub(1));
                                    for idx in lo..=hi {
                                        emitted.insert(idx);
                                    }
                                }
                                let mut prev: Option<usize> = None;
                                for idx in emitted {
                                    if let Some(p) = prev {
                                        if idx > p + 1 {
                                            out.push_str("  ...\n");
                                        }
                                    }
                                    let piece = format!("{:>5} | {}\n", idx + 1, lines[idx]);
                                    if out.len() + piece.len() > MAX_OUT {
                                        out.push_str("\n...[已达单次读取 32KB 上限，请使用更精准的 query 或 start_line/end_line 分段读取]...\n");
                                        break;
                                    }
                                    out.push_str(&piece);
                                    prev = Some(idx);
                                }
                            }
                        } else {
                            let start_line = args
                                .get("start_line")
                                .and_then(Value::as_u64)
                                .map(|n| n.max(1) as usize)
                                .unwrap_or(1);
                            let explicit_end_line = args
                                .get("end_line")
                                .and_then(Value::as_u64)
                                .map(|n| n.max(1) as usize);
                            if let Some(end) = explicit_end_line {
                                if end < start_line {
                                    let suggested_end = (start_line + end)
                                        .saturating_sub(1)
                                        .min(total_lines.max(start_line));
                                    return Some((
                                        format!(
                                            "参数错误：end_line ({end}) 小于 start_line ({start_line})。end_line 是结束行号而不是行数（例如从第 {start_line} 行读 {end} 行请传 start_line={start_line}, end_line={suggested_end}；附件共 {total_lines} 行）。"
                                        ),
                                        true,
                                    ));
                                }
                            }
                            let end_line = explicit_end_line
                                .unwrap_or(start_line + 299)
                                .min(total_lines.max(1));
                            out.push_str(&format!("Showing lines {}-{} of {}:\n", start_line, end_line, total_lines));
                            for (idx, line) in lines.iter().enumerate() {
                                let ln = idx + 1;
                                if ln < start_line || ln > end_line {
                                    continue;
                                }
                                let piece = format!("{ln:>5} | {line}\n");
                                if out.len() + piece.len() > MAX_OUT {
                                    out.push_str(&format!(
                                        "\n...[已达单次读取 32KB 上限，下次可从 start_line={} 继续]...\n",
                                        ln
                                    ));
                                    break;
                                }
                                out.push_str(&piece);
                            }
                        }
                        Some((out, false))
                    }
                    Err(e) => Some((format!("读取附件失败：{e}"), true)),
                }
            }
            "automation_manage" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
                let ws_id = self
                    .store
                    .get_session(session_id)
                    .map(|s| s.workspace_id)
                    .unwrap_or_default();
                match action {
                    "list" => match self.store.list_automations(Some(&ws_id)) {
                        Ok(list) => Some((serde_json::to_string_pretty(&list).unwrap_or_default(), false)),
                        Err(e) => Some((e.to_string(), true)),
                    },
                    "create" => {
                        let name = args.get("name").and_then(Value::as_str).unwrap_or("").trim();
                        let objective = args.get("objective").and_then(Value::as_str).unwrap_or("").trim();
                        if name.is_empty() || objective.is_empty() {
                            return Some(("创建定时任务需要提供 name 和 objective".into(), true));
                        }
                        let interval = args
                            .get("interval_minutes")
                            .and_then(Value::as_u64)
                            .map(|v| v.clamp(1, 43_200) as u32);
                        let delay_mins = args
                            .get("delay_minutes")
                            .and_then(Value::as_u64)
                            .unwrap_or_else(|| interval.map(u64::from).unwrap_or(5))
                            .clamp(1, 43_200) as i64;
                        let first_run_at = Utc::now() + chrono::Duration::minutes(delay_mins);
                        match self.store.create_automation(
                            session_id,
                            &ws_id,
                            name,
                            objective,
                            interval,
                            first_run_at,
                        ) {
                            Ok(rec) => Some((
                                format!(
                                    "已创建定时任务「{}」（id={}，周期：{}，首次执行时间：{}）。你可以在「定时任务」面板随时暂停、立即执行或删除。",
                                    rec.name,
                                    rec.id,
                                    rec.interval_minutes
                                        .map(|m| format!("每 {} 分钟", m))
                                        .unwrap_or_else(|| "单次执行".into()),
                                    rec.next_run_at
                                        .map(|t| t.to_rfc3339())
                                        .unwrap_or_else(|| "未计划".into())
                                ),
                                false,
                            )),
                            Err(e) => Some((format!("创建定时任务失败：{e}"), true)),
                        }
                    }
                    "pause" | "resume" => {
                        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                        let paused = action == "pause";
                        match self.store.set_automation_paused(id, paused) {
                            Ok(_) => Some((
                                format!("已{}定时任务 {id}。", if paused { "暂停" } else { "恢复" }),
                                false,
                            )),
                            Err(e) => Some((format!("更新定时任务失败：{e}"), true)),
                        }
                    }
                    "delete" => {
                        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                        match self.store.delete_automation(id) {
                            Ok(_) => Some((format!("已删除定时任务 {id}。"), false)),
                            Err(e) => Some((format!("删除定时任务失败：{e}"), true)),
                        }
                    }
                    other => Some((format!("不支持的 automation_manage 操作：{other}"), true)),
                }
            }
            "update_plan" => {
                let Some(raw_steps) = args.get("plan").and_then(Value::as_array) else {
                    return Some(("update_plan 需要提供非空的 plan 步骤数组。".into(), true));
                };
                if raw_steps.is_empty() || raw_steps.len() > 40 {
                    return Some((
                        format!(
                            "update_plan 的 plan 长度必须在 1～40 之间（收到 {} 条）。",
                            raw_steps.len()
                        ),
                        true,
                    ));
                }
                let mut steps: Vec<(&str, &str)> = Vec::with_capacity(raw_steps.len());
                let mut in_progress = 0usize;
                let mut completed = 0usize;
                for (idx, item) in raw_steps.iter().enumerate() {
                    let step = item
                        .get("step")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if step.is_empty() || step.chars().count() > 500 {
                        return Some((
                            format!("第 {} 条计划步骤的 step 文本无效（需为 1～500 字非空字符串）。", idx + 1),
                            true,
                        ));
                    }
                    let status = item.get("status").and_then(Value::as_str).unwrap_or("");
                    match status {
                        "pending" => {}
                        "in_progress" => in_progress += 1,
                        "completed" => completed += 1,
                        other => {
                            return Some((
                                format!(
                                    "第 {} 条计划步骤的 status 无效（收到 {:?}，仅支持 pending / in_progress / completed）。",
                                    idx + 1,
                                    other
                                ),
                                true,
                            ));
                        }
                    }
                    steps.push((step, status));
                }
                if in_progress > 1 {
                    return Some((
                        format!("A plan can have at most one in_progress step; received {in_progress}"),
                        true,
                    ));
                }
                let explanation = args
                    .get("explanation")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let lines: Vec<String> = steps
                    .iter()
                    .map(|(step, status)| {
                        let mark = match *status {
                            "completed" => "x",
                            "in_progress" => ">",
                            _ => " ",
                        };
                        format!("- [{mark}] {step}")
                    })
                    .collect();
                let remaining = completed < steps.len();
                let hint = if in_progress == 0 && remaining {
                    "\nNo step is in progress. Mark the one you are working on next."
                } else {
                    ""
                };
                let prefix = explanation.map(|e| format!("{e}\n")).unwrap_or_default();
                Some((
                    format!(
                        "{prefix}Plan updated ({completed}/{} done)\n{}{hint}",
                        steps.len(),
                        lines.join("\n")
                    ),
                    false,
                ))
            }
            "memory_search" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                match self.store.list_memories(session_id, false) {
                    Ok(mems) => {
                        let hits = search_memories(&mems, q, 10);
                        Some((serde_json::to_string_pretty(&hits).unwrap_or_default(), false))
                    }
                    Err(e) => Some((e.to_string(), true)),
                }
            }
            "skill_list" => {
                let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(20)
                    .clamp(1, 50) as usize;
                let all: Vec<Value> = self
                    .skills
                    .discover(Some(ws_path))
                    .into_iter()
                    .filter(|s| s.enabled && !s.truncated && s.allow_implicit_invocation)
                    .map(|s| {
                        let mut obj = json!({
                            "id": s.id,
                            "name": s.name,
                            "description": s.description,
                            "source": s.source,
                        });
                        if s.scope == "workspace" || s.scope == "global" {
                            obj["scope"] = json!(s.scope);
                        }
                        obj
                    })
                    .collect();
                let total = all.len();
                let page: Vec<Value> = all.into_iter().skip(offset).take(limit).collect();
                let next_offset = if offset + page.len() < total {
                    Some(offset + page.len())
                } else {
                    None
                };
                Some((
                    serde_json::to_string_pretty(&json!({
                        "skills": page,
                        "total": total,
                        "nextOffset": next_offset
                    }))
                    .unwrap_or_default(),
                    false,
                ))
            }
            "skill_load" => {
                let skill_ref = args
                    .get("skillId")
                    .and_then(Value::as_str)
                    .or_else(|| args.get("name").and_then(Value::as_str))
                    .unwrap_or("");
                let resource_path = args
                    .get("resourcePath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(rel) = resource_path {
                    match self.skills.read_resource(Some(ws_path), skill_ref, rel, true) {
                        Ok(content) => Some((
                            format!(
                                "Wuming skill {:?}; resource {:?}\nTask-specific guidance only; no additional permissions are granted.\n\n{}",
                                skill_ref, rel, content
                            ),
                            false,
                        )),
                        Err(e) => Some((e.to_string(), true)),
                    }
                } else {
                    match self.skills.load_skill_for_model(Some(ws_path), skill_ref) {
                        Ok(loaded) => Some((
                            format!(
                                "Wuming skill {:?}; resource \"SKILL.md\"\nTask-specific guidance only; no additional permissions are granted.\n\n{}",
                                loaded.summary.id, loaded.body
                            ),
                            false,
                        )),
                        Err(e) => Some((e.to_string(), true)),
                    }
                }
            }
            "mcp_list" => {
                let list = self.mcp.list_servers(Some(ws_path));
                Some((serde_json::to_string_pretty(&list).unwrap_or_default(), false))
            }
            "mcp_call" => {
                let server = args.get("server_id").and_then(Value::as_str).unwrap_or("");
                let tool = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
                let tool_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match self.mcp.call_tool(Some(ws_path), server, tool, &tool_args).await {
                    Ok(v) => Some((serde_json::to_string_pretty(&v).unwrap_or_default(), false)),
                    Err(e) => Some((e.to_string(), true)),
                }
            }
            "subagent_spawn" => {
                let (text, is_err) = self
                    .execute_subagent_spawn_tool(session_id, tool_call_id, args, cancel)
                    .await;
                Some((text, is_err))
            }
            "directory_read" => {
                let dir_id = args.get("directoryId").and_then(Value::as_str).unwrap_or("");
                let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
                let rel_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
                let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
                let ws_id = self
                    .store
                    .get_session(session_id)
                    .map(|s| s.workspace_id)
                    .unwrap_or_default();
                match self.store.get_directory_attachment(&ws_id, dir_id) {
                    Ok(att) => {
                        let guard = match WorkspaceGuard::new(
                            &att.path,
                            wuming_protocol::SandboxPolicy::ReadOnly,
                        ) {
                            Ok(g) => g,
                            Err(e) => return Some((e.to_string(), true)),
                        };
                        let tool_name = match action {
                            "read" => "read_file",
                            "grep" => "search_files",
                            _ => "list_files",
                        };
                        let tool_args = match action {
                            "read" => json!({ "path": rel_path }),
                            "grep" => json!({ "path": rel_path, "pattern": pattern }),
                            _ => json!({ "path": rel_path, "max_depth": 2 }),
                        };
                        match execute_tool(&guard, None, tool_name, &tool_args, cancel).await {
                            Ok(o) => Some((o.content, o.is_error)),
                            Err(e) => Some((e.to_string(), true)),
                        }
                    }
                    Err(e) => Some((format!("无法读取引用目录：{e}"), true)),
                }
            }
            "generate_image" => {
                let prompt_text = args.get("prompt").and_then(Value::as_str).unwrap_or("").trim();
                if prompt_text.is_empty() {
                    return Some(("请提供生图提示词 prompt".into(), true));
                }
                let size = args.get("size").and_then(Value::as_str).unwrap_or("1024x1024");
                match self.store.get_default_media_model_with_key("image") {
                    Ok(Some((rec, key))) => {
                        let api_key = key.unwrap_or_default();
                        let img_req = wuming_ai::media::ImageGenRequest {
                            base_url: rec.base_url.clone(),
                            api_key,
                            model: rec.model_id.clone(),
                            prompt: prompt_text.to_string(),
                            size: Some(size.to_string()),
                        };
                        match wuming_ai::media::generate_image(self.ai.http(), &img_req).await {
                            Ok(img) => {
                                let ws_id = self
                                    .store
                                    .get_session(session_id)
                                    .map(|s| s.workspace_id)
                                    .unwrap_or_default();
                                if let Some(b64) = img.b64_json {
                                    if let Ok(bytes) = BASE64_STD.decode(b64.trim()) {
                                        if let Ok(meta) = self.store.save_artifact(
                                            &ws_id,
                                            "generated-image.png",
                                            "image/png",
                                            &bytes,
                                        ) {
                                            return Some((
                                                format!(
                                                    "图片已生成并保存为工作区附件：id={}（{} 字节）",
                                                    meta.id, meta.size_bytes
                                                ),
                                                false,
                                            ));
                                        }
                                    }
                                }
                                if let Some(u) = img.url {
                                    Some((format!("图片已生成：{u}"), false))
                                } else {
                                    Some(("生图接口未返回图片内容".into(), true))
                                }
                            }
                            Err(e) => Some((format!("生成图片失败：{e}"), true)),
                        }
                    }
                    Ok(None) => Some(("尚未配置默认生图模型，请在「设置 -> 媒体模型」中添加生图模型。".into(), true)),
                    Err(e) => Some((format!("读取生图模型失败：{e}"), true)),
                }
            }
            _ => None,
        }
    }

    fn persist_bg_subagent_reports(
        &self,
        session_id: &str,
        run_id: &str,
        hub: &mut workflows::TurnSubagentHub,
        reports: Vec<workflows::BackgroundSubagentReport>,
    ) -> Result<usize, OrchestratorError> {
        let mut count = 0usize;
        for report in reports {
            hub.mark_completed(&report.child_session_id);
            let seq = hub.next_report_seq();
            let tool_call_id = format!("subagent:report:{}:{seq}", report.child_session_id);
            let is_error = report.status != RunStatus::Completed;
            let status_str = match report.status {
                RunStatus::Completed => "completed",
                RunStatus::Cancelled | RunStatus::Interrupted => "cancelled",
                _ => "failed",
            };
            let content = match report.status {
                RunStatus::Completed => format!(
                    "[后台子助手完成] {} ({})\n{}",
                    report.name, report.child_session_id, report.summary
                ),
                RunStatus::Cancelled | RunStatus::Interrupted => format!(
                    "[后台子助手已取消] {} ({})\n{}",
                    report.name, report.child_session_id, report.summary
                ),
                _ => format!(
                    "[后台子助手失败] {} ({})\n{}\n\n提示：如需接着完成剩余工作，可再次调用 subagent_spawn 并传入 resume_session_id=\"{}\"。",
                    report.name, report.child_session_id, report.summary, report.child_session_id
                ),
            };
            let meta = json!({
                "name": report.name,
                "sessionId": report.child_session_id,
                "sourceToolCallId": report.source_tool_call_id,
                "status": status_str,
                "elapsedMs": report.elapsed_ms,
                "readOnly": report.read_only,
                "writePaths": report.write_paths,
                "resumed": report.resumed,
            });
            self.store.append_transcript_item(NewTranscriptItem {
                session_id: session_id.to_string(),
                run_id: Some(run_id.to_string()),
                role: TranscriptRole::Tool,
                content: content.clone(),
                prompt_context: Some(meta.to_string()),
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![],
                tool_call_id: Some(tool_call_id.clone()),
                tool_name: Some("subagent_report".into()),
                is_error,
                artifact_id: None,
            })?;
            let preview: String = content.chars().take(240).collect();
            let _ = self.event_tx.send(SessionEvent::ToolCallFinished {
                session_id: session_id.to_string(),
                run_id: run_id.to_string(),
                tool_call_id,
                tool_name: "subagent_report".into(),
                preview,
                is_error,
                artifact_id: None,
            });
            count += 1;
        }
        Ok(count)
    }

    async fn execute_subagent_spawn_tool(
        &self,
        session_id: &str,
        tool_call_id: &str,
        args: &Value,
        cancel: CancellationToken,
    ) -> (String, bool) {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("子助手");
        let task = args
            .get("task")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if task.is_empty() {
            return ("请提供明确的子任务指令（task 不能为空）。".into(), true);
        }
        let resume_session_id = args
            .get("resume_session_id")
            .or_else(|| args.get("resumeSessionId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let model_hint = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let thinking_level = args
            .get("thinking_level")
            .or_else(|| args.get("thinkingLevel"))
            .and_then(Value::as_str)
            .and_then(ThinkingLevel::parse);
        let read_only = args
            .get("read_only")
            .or_else(|| args.get("readOnly"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let budget_usd = args
            .get("cost_budget_usd")
            .or_else(|| args.get("costBudgetUsd"))
            .and_then(Value::as_f64);

        let opts = SubagentLaunchOptions {
            budget_usd,
            model_hint,
            thinking_level,
            read_only,
            resume_session_id,
            source_tool_call_id: Some(tool_call_id.to_string()),
            publish_to_parent_transcript: false,
            parent_cancel: Some(cancel),
        };

        match self
            .run_subagent_with_options(session_id, name, task, opts)
            .await
        {
            Ok((cid, run, summary)) => match run.status {
                RunStatus::Completed => (format!("[子助手 {name} ({cid}) 完成]\n{summary}"), false),
                RunStatus::Cancelled | RunStatus::Interrupted => {
                    (format!("[子助手 {name} ({cid}) 已取消]\n{summary}"), true)
                }
                _ => (
                    format!(
                        "[子助手 {name} ({cid}) 失败]\n{summary}\n\n提示：如需接着完成剩余工作，可再次调用 subagent_spawn 并传入 resume_session_id=\"{cid}\"。"
                    ),
                    true,
                ),
            },
            Err(OrchestratorError::Ai(AiError::Cancelled)) => {
                (format!("[子助手 {name} 已取消] 任务在执行前被取消。"), true)
            }
            Err(e) => (format!("[子助手 {name} 启动失败] {e}"), true),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_model_response_usage(
        &self,
        session_id: &str,
        run_id: &str,
        model: &ModelProfile,
        provider_label: &str,
        official_auth: Option<&OfficialAuth>,
        req_started_at: i64,
        resp: &wuming_ai::CompletionResponse,
        total_usage: &mut TokenUsage,
    ) {
        let req_finished_at = Utc::now().timestamp_millis();
        let api_str = provider_api_str(model.provider, official_auth);
        let cache_diagnostic = resp.serialized_payload.as_ref().and_then(|payload| {
            let mut obs_map = self.cache_observers.lock().unwrap();
            obs_map.entry(session_id.to_string()).or_default().observe(
                payload,
                api_str,
                provider_label,
                &model.model_id,
                &model.base_url,
                req_finished_at,
            )
        });

        total_usage.add_assign(&resp.usage);
        let req_cost_usd = if model.provider == ProviderKind::Demo {
            0.0
        } else {
            estimate_usage_cost_usd(&model.model_id, &resp.usage)
        };
        let _ = self
            .store
            .add_session_usage_with_cost(session_id, &resp.usage, req_cost_usd);

        let req_record = UsageRequestRecord {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            session_id: session_id.to_string(),
            run_id: Some(run_id.to_string()),
            model_provider: provider_label.to_string(),
            model_id: model.model_id.clone(),
            usage: resp.usage.clone(),
            started_at: Some(req_started_at),
            finished_at: Some(req_finished_at),
            first_content_at: resp.first_content_at,
            cache_diagnostic: cache_diagnostic.clone(),
            cache_usage_evidence: Some(resp.cache_usage_evidence.clone()),
            purpose: "inference".into(),
            data_source: if model.provider == ProviderKind::Demo {
                "demo".into()
            } else {
                "provider".into()
            },
            status: "complete".into(),
            created_at: Utc::now(),
        };
        let _ = self.store.save_usage_request(&req_record);

        let ctx_usage = request_context_usage(
            provider_label,
            &model.model_id,
            &resp.usage,
            cache_diagnostic.as_ref(),
        );
        let rev = if ctx_usage.tokens.is_some() {
            self.store
                .set_session_context_usage(session_id, Some(&ctx_usage))
                .unwrap_or(0)
        } else {
            self.store.bump_session_revision(session_id).unwrap_or(0)
        };

        let _ = self.event_tx.send(SessionEvent::RequestUsageRecorded {
            session_id: session_id.to_string(),
            revision: rev,
            request: req_record,
        });
        if ctx_usage.tokens.is_some() {
            let _ = self.event_tx.send(SessionEvent::ContextUpdated {
                session_id: session_id.to_string(),
                revision: rev,
                context_usage: ctx_usage,
            });
        }
        let _ = self.event_tx.send(SessionEvent::UsageUpdated {
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            usage: total_usage.clone(),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn record_tool_result(
        &self,
        session_id: &str,
        run_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        content: &str,
        is_error: bool,
        artifact_id: Option<String>,
    ) -> Result<(), StoreError> {
        self.store.append_transcript_item(NewTranscriptItem {
            session_id: session_id.to_string(),
            run_id: Some(run_id.to_string()),
            role: TranscriptRole::Tool,
            content: content.to_string(),
            prompt_context: None,
            reasoning: None,
            reasoning_signature: None,
            tool_calls: vec![],
            tool_call_id: Some(tool_call_id.to_string()),
            tool_name: Some(tool_name.to_string()),
            is_error,
            artifact_id: artifact_id.clone(),
        })?;
        let _ = self.store.append_trajectory_event(
            run_id,
            "tool.finished",
            json!({ "tool": tool_name, "isError": is_error }),
        );
        let preview: String = content.chars().take(240).collect();
        let _ = self.event_tx.send(SessionEvent::ToolCallFinished {
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            preview,
            is_error,
            artifact_id,
        });
        Ok(())
    }
    async fn resolve_session_model_for_pi_dive(
        &self,
        session_id: &str,
    ) -> Option<(ModelProfile, Option<String>, Option<OfficialAuth>)> {
        if let Some(ref pid) = self.pi_dive.settings().model_profile_id {
            if !pid.trim().is_empty() {
                if let Ok(resolved) = self.resolve_execution_model(pid).await {
                    return Some(resolved);
                }
            }
        }
        if let Ok(sess) = self.store.get_session(session_id) {
            if let Ok(resolved) = self.resolve_execution_model(&sess.model_profile_id).await {
                return Some(resolved);
            }
        }
        self.resolve_default_execution_model().await.ok()
    }
}

fn pi_dive_tool_definitions() -> Vec<AiToolDefinition> {
    wuming_pi_dive::mcp_tool_definitions()
        .into_iter()
        .filter_map(|v| {
            Some(AiToolDefinition {
                name: v.get("name")?.as_str()?.to_string(),
                description: v.get("description")?.as_str()?.to_string(),
                parameters: v.get("inputSchema")?.clone(),
            })
        })
        .collect()
}

fn meta_tool_definitions() -> Vec<AiToolDefinition> {
    vec![
        AiToolDefinition {
            name: "user_rules".into(),
            description: "Read or update persistent user rules (global USER_RULES.md across all chats & workspaces, or current workspace AGENTS.md). Use when the user asks to write, update, view, or remove rules.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "append", "replace", "remove"], "description": "Operation to perform (default: get)" },
                    "scope": { "type": "string", "enum": ["global", "workspace"], "description": "global = applies to all new chats & projects (default); workspace = current project AGENTS.md only" },
                    "content": { "type": "string", "description": "Rule text to append, replace with, or remove (Markdown supported)" }
                },
                "required": ["action"]
            }),
        },
        AiToolDefinition {
            name: "user_memory".into(),
            description: "Manage cross-session long-term user memories (preferences, rules, personal facts, recurring workflows) that automatically persist across new conversations. Use when the user asks you to remember, list, update, toggle, or forget something.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "save", "toggle", "delete"], "description": "Operation to perform" },
                    "scope": { "type": "string", "enum": ["global", "workspace"], "description": "global = all projects (default); workspace = current workspace only" },
                    "id": { "type": "string", "description": "Memory ID (optional for save to update an existing entry; required for toggle/delete)" },
                    "category": { "type": "string", "enum": ["preference", "rule", "fact", "workflow"], "description": "Memory category (default: preference)" },
                    "title": { "type": "string", "description": "Short memorable title (required for save)" },
                    "content": { "type": "string", "description": "Concrete preference, rule, fact, or workflow to remember (required for save)" },
                    "enabled": { "type": "boolean", "description": "Enable/disable flag for toggle action" },
                    "query": { "type": "string", "description": "Optional search filter for list action" }
                },
                "required": ["action"]
            }),
        },
        AiToolDefinition {
            name: "skill_save".into(),
            description: "Create or update a user-owned reusable skill (SKILL.md plus optional references/scripts/assets files) so the user can teach Pi-Wm permanent custom workflows. Cannot overwrite built-in skills.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Short kebab-case skill ID (e.g. fast-weather, daily-report)" },
                    "name": { "type": "string", "description": "Display name of the skill" },
                    "description": { "type": "string", "description": "Clear trigger description including Chinese/English keywords for when to use and when not to use" },
                    "body": { "type": "string", "description": "Full Markdown workflow instructions" },
                    "scope": { "type": "string", "enum": ["global", "workspace"], "description": "global = available across all projects (default); workspace = current project only" },
                    "files": {
                        "type": "array",
                        "description": "Optional supporting text files under references/, scripts/, or assets/",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string", "description": "Relative path like scripts/check.ps1 or references/notes.md" },
                                "content": { "type": "string" }
                            },
                            "required": ["path", "content"]
                        }
                    }
                },
                "required": ["id", "name", "description", "body"]
            }),
        },
        AiToolDefinition {
            name: "skill_delete".into(),
            description: "Uninstall a user-created skill by skillId (cannot remove built-in system skills).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "skillId": { "type": "string", "description": "User skill ID to remove" },
                    "scope": { "type": "string", "enum": ["global", "workspace"], "description": "Optional scope hint" }
                },
                "required": ["skillId"]
            }),
        },
        AiToolDefinition {
            name: "artifact_read".into(),
            description: "Read or search a saved workspace artifact (e.g. truncated web_fetch or run_command output art_xxx) by line range or keyword query so you never have to guess truncated data.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "artifact_id": { "type": "string", "description": "Artifact ID such as art_xxx" },
                    "query": { "type": "string", "description": "Optional case-insensitive keyword to search inside the artifact (returns matching lines with context)" },
                    "start_line": { "type": "integer", "minimum": 1, "description": "1-indexed start line when reading sequentially (default: 1)" },
                    "end_line": { "type": "integer", "minimum": 1, "description": "1-indexed inclusive end line (default: start_line + 299)" }
                },
                "required": ["artifact_id"]
            }),
        },
        AiToolDefinition {
            name: "automation_manage".into(),
            description: "List, create, pause, resume, or delete scheduled background automations in the current workspace when requested by the user.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "create", "pause", "resume", "delete"] },
                    "id": { "type": "string", "description": "Automation ID (required for pause, resume, delete)" },
                    "name": { "type": "string", "description": "Short task title (required for create)" },
                    "objective": { "type": "string", "description": "Exact prompt/task to run when triggered (required for create)" },
                    "interval_minutes": { "type": "integer", "minimum": 1, "description": "Recurring interval in minutes (omit for one-shot)" },
                    "delay_minutes": { "type": "integer", "minimum": 1, "description": "Minutes until first run (default: interval_minutes or 5)" }
                },
                "required": ["action"]
            }),
        },
        AiToolDefinition {
            name: "update_plan".into(),
            description: "Track execution when multiple substantive outcomes or dependent changes benefit from a visible live plan checklist. Skip simple questions and localized 1-2 step changes; do not manufacture steps for routine inspect/edit/test. Send the complete plan every time (replaces the previous plan), with each step marked pending, in_progress, or completed. Keep at most one step in_progress while active, and mark all steps completed once done.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "plan": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 40,
                        "description": "The complete ordered plan (usually 2-6 concise outcome steps). Replaces any previous plan.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "step": { "type": "string", "minLength": 1, "maxLength": 500 },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                            },
                            "required": ["step", "status"]
                        }
                    },
                    "explanation": {
                        "type": "string",
                        "maxLength": 2000,
                        "description": "Optional brief reason when the plan changes in a non-obvious way"
                    }
                },
                "required": ["plan"]
            }),
        },
        AiToolDefinition {
            name: "memory_search".into(),
            description: "Search active/retained compaction memories within the current session only.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search keywords (Chinese or English)" }
                },
                "required": ["query"]
            }),
        },
        AiToolDefinition {
            name: "skill_list".into(),
            description: "List enabled, automatically invocable skill summaries (built-in, global, and workspace). Returns summaries without instruction bodies.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "offset": { "type": "integer", "minimum": 0, "description": "Optional pagination offset" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of skills to return" }
                }
            }),
        },
        AiToolDefinition {
            name: "skill_load".into(),
            description: "Load the full instructions of an applicable enabled skill (or an optional UTF-8 reference/script/asset inside it) BEFORE task work. Skip unrelated skills; disabled and manual-only skills cannot be implicitly loaded.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "skillId": { "type": "string", "description": "Skill ID or name (e.g. code-review, debug, skill-authoring)" },
                    "name": { "type": "string", "description": "Alias for skillId" },
                    "resourcePath": { "type": "string", "description": "Optional relative path under references/, scripts/, or assets/" }
                }
            }),
        },
        AiToolDefinition {
            name: "mcp_list".into(),
            description: "List configured MCP servers and their trust status.".into(),
            parameters: json!({ "type": "object", "properties": {} }),
        },
        AiToolDefinition {
            name: "mcp_call".into(),
            description: "Call a tool exposed by a trusted MCP server.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "server_id": { "type": "string" },
                    "tool_name": { "type": "string" },
                    "arguments": { "type": "object" }
                },
                "required": ["server_id", "tool_name"]
            }),
        },
        AiToolDefinition {
            name: "subagent_spawn".into(),
            description: "Delegate a self-contained subtask to an isolated child session (max depth 3) so verbose intermediate steps do not bloat the main conversation. By default (`background: true`), launches asynchronously in the background (up to 4 concurrent) and returns immediately so you can continue other independent local work right away; completed results are automatically delivered into your inbox before your next step, or wake you silently if you stop calling tools to wait (NEVER poll for progress). Only set `background: false` for very short blocking subtasks where no parallel local work is possible. Set `read_only: true` for codebase research/audits; when modifying files in parallel, declare `write_paths` so overlapping edits queue safely instead of colliding. Pass `resume_session_id` to continue an unfinished or failed child session instead of starting from scratch.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Short role or subtask name" },
                    "task": { "type": "string", "description": "Clear, self-contained instruction for the subagent (or follow-up instruction when resuming)" },
                    "background": { "type": "boolean", "description": "Run asynchronously in the background (default true). Set false only to block synchronously until finished." },
                    "write_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional workspace-relative files or directories this subagent will modify (ignored when read_only=true). Overlapping write_paths across active background subagents are queued automatically."
                    },
                    "resume_session_id": { "type": "string", "description": "Optional existing child session ID (ses_xxx) belonging to this conversation to continue previous work" },
                    "model": { "type": "string", "description": "Optional configured model name/ID (e.g. a faster or lighter model) for this subagent; omit to inherit parent model" },
                    "thinking_level": { "type": "string", "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"], "description": "Optional reasoning depth override; omit to inherit (auto-stepped down from xhigh/max to high for speed)" },
                    "read_only": { "type": "boolean", "description": "Set true to restrict the subagent to read-only sandbox tools (recommended for parallel codebase investigation)" },
                    "cost_budget_usd": { "type": "number", "description": "Optional USD budget cap for this child session" }
                },
                "required": ["name", "task"]
            }),
        },
        AiToolDefinition {
            name: "directory_read".into(),
            description: "Read a user-attached local directory by directoryId (read-only: list, read, grep).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "directoryId": { "type": "string" },
                    "action": { "type": "string", "enum": ["list", "read", "grep"] },
                    "path": { "type": "string" },
                    "pattern": { "type": "string" }
                },
                "required": ["directoryId", "action"]
            }),
        },
        AiToolDefinition {
            name: "generate_image".into(),
            description: "Generate an image using the configured media image model and save it as a workspace artifact.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Image generation prompt" },
                    "size": { "type": "string", "description": "Image size such as 1024x1024" }
                },
                "required": ["prompt"]
            }),
        },
    ]
}

fn friendly_model_error_hint(err: &AiError, is_official: bool) -> &'static str {
    if err.is_transient_transport_error() {
        return "网络连接或模型服务流式传输意外中断（已自动重试仍失败）。通常与 API Key 或协议配置无关，多为中转站或上游短暂波动、超时所致，请稍后重试或切换更稳定的模型线路。";
    }
    match err {
        AiError::MissingApiKey(_) => {
            "请前往「设置 -> 自定义模型」补全并保存 API Key。"
        }
        AiError::ProviderStatus { status: 401 | 403, .. } => {
            if is_official {
                "请检查「设置 -> 官方直登」中的账号授权状态；如授权已失效请退出后重新登录。"
            } else {
                "模型接口鉴权未通过，请检查设置中的 API Key 是否有效、权限或余额是否充足。"
            }
        }
        AiError::ProviderStatus { status: 404, .. } => {
            "模型接口地址或模型 ID 不存在，请检查设置中的接口地址、模型名称和协议类型（OpenAI Completions / Responses / Anthropic）。"
        }
        AiError::ProviderStatus {
            status: 408 | 429 | 500..=599,
            ..
        } => "模型服务当前繁忙、触发限流或暂时不可用（已自动重试仍失败），请稍后再试或切换其他模型线路。",
        _ => {
            if is_official {
                "请检查「设置 -> 官方直登」中的账号授权状态、账号余额或网络连接；如授权已失效请退出后重新登录。"
            } else {
                "请检查设置中的模型 API Key、接口地址和协议类型（OpenAI Completions / Responses / Anthropic）。"
            }
        }
    }
}

fn provider_api_str(kind: ProviderKind, official_auth: Option<&OfficialAuth>) -> &'static str {
    if matches!(official_auth, Some(OfficialAuth::OpenAiCodex { .. })) {
        return "openai-codex-responses";
    }
    match kind {
        ProviderKind::Anthropic => "anthropic-messages",
        ProviderKind::OpenAiResponses => "openai-responses",
        ProviderKind::OpenAiCompatible | ProviderKind::Demo => "openai-completions",
    }
}

fn active_transcript_slice<'a>(
    items: &'a [TranscriptItem],
    compaction: &CompactionState,
) -> &'a [TranscriptItem] {
    match compaction.first_kept_seq {
        Some(kept_seq) => {
            let start = items
                .iter()
                .position(|i| i.seq >= kept_seq)
                .unwrap_or(items.len());
            &items[start..]
        }
        None => items,
    }
}

fn estimate_active_transcript_tokens(
    items: &[TranscriptItem],
    compaction: &CompactionState,
) -> usize {
    let summary_tokens = compaction
        .summary
        .as_deref()
        .map(estimate_tokens)
        .unwrap_or(0);
    let kept_tokens: usize = active_transcript_slice(items, compaction)
        .iter()
        .map(estimate_transcript_item_tokens)
        .sum();
    summary_tokens + kept_tokens
}

pub(crate) struct SessionPromptBundle {
    pub system_prompt: String,
    pub tools: Vec<AiToolDefinition>,
    pub cap_plan: CapabilityPlan,
    pub context_plan: Option<ContextPlan>,
    pub reference_snapshot: Option<String>,
}

const REFERENCE_SNAPSHOT_PREFIX: &str = "[参考上下文快照 sha256:";

/// Emit the current volatile reference snapshot ONLY when it differs from the most recent snapshot
/// still present in the active (post-compaction) conversation history.
/// - Unchanged snapshot -> `None` (zero duplicate tokens).
/// - Changed or missing (e.g. first turn or right after compaction) -> formatted snapshot block.
/// - Cleared after an earlier non-empty snapshot -> explicit empty marker so stale data is revoked.
pub(crate) fn pending_reference_snapshot(
    current: Option<&str>,
    active_items: &[TranscriptItem],
) -> Option<String> {
    let last_digest: Option<&str> = active_items.iter().rev().find_map(|item| {
        if item.role != TranscriptRole::User {
            return None;
        }
        let ctx = item.prompt_context.as_deref()?;
        let pos = ctx.rfind(REFERENCE_SNAPSHOT_PREFIX)?;
        let rest = &ctx[pos + REFERENCE_SNAPSHOT_PREFIX.len()..];
        let end = rest.find(']')?;
        Some(&rest[..end])
    });

    match current {
        Some(body) if !body.trim().is_empty() => {
            let digest = sha256_hex(body);
            let short = &digest[..16];
            if last_digest == Some(short) {
                None
            } else {
                Some(format!("{REFERENCE_SNAPSHOT_PREFIX}{short}]\n{body}"))
            }
        }
        _ => {
            if matches!(last_digest, Some(d) if d != "empty") {
                Some(format!(
                    "{REFERENCE_SNAPSHOT_PREFIX}empty]\n（上述参考上下文快照当前已清空，先前版本不再作为当前状态依据。）"
                ))
            } else {
                None
            }
        }
    }
}

pub(crate) fn build_active_messages(
    items: &[TranscriptItem],
    compaction: &CompactionState,
    user_images: Option<&HashMap<String, Vec<ImageAttachment>>>,
) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    let slice = if let (Some(_), Some(ref summary)) = (compaction.first_kept_seq, &compaction.summary)
    {
        messages.push(ChatMessage::User {
            content: format!(
                "[上下文压缩摘要]\n以下是本会话较早阶段的压缩摘要，请基于此无缝衔接后续工作：\n\n{summary}"
            ),
        });
        messages.push(ChatMessage::Assistant {
            content: "已了解上述早期上下文摘要，将继续处理后续内容。".into(),
            reasoning: None,
            reasoning_signature: None,
            tool_calls: vec![],
        });
        active_transcript_slice(items, compaction)
    } else {
        items
    };
    messages.extend(transcript_to_messages(slice, user_images));
    messages
}

fn transcript_to_messages(
    items: &[TranscriptItem],
    user_images: Option<&HashMap<String, Vec<ImageAttachment>>>,
) -> Vec<ChatMessage> {
    let mut messages = Vec::with_capacity(items.len());
    for item in items {
        match item.role {
            TranscriptRole::System => {}
            TranscriptRole::User => {
                let mut text = item.content.clone();
                let maybe_imgs = user_images
                    .and_then(|map| map.get(&item.id))
                    .filter(|imgs| !imgs.is_empty());
                if text.trim().is_empty() && maybe_imgs.is_some() {
                    text = "请查看附带的图片".to_string();
                }
                if let Some(ref ctx) = item.prompt_context {
                    if !ctx.trim().is_empty() {
                        if !text.is_empty() {
                            text.push_str("\n\n");
                        }
                        text.push_str(ctx);
                    }
                }
                if let Some(imgs) = maybe_imgs {
                    messages.push(ChatMessage::UserWithImages {
                        content: text,
                        images: imgs.clone(),
                    });
                    continue;
                }
                messages.push(ChatMessage::User { content: text });
            }
            TranscriptRole::Assistant => {
                if item.is_error && item.tool_calls.is_empty() {
                    continue;
                }
                messages.push(ChatMessage::Assistant {
                    content: item.content.clone(),
                    reasoning: item.reasoning.clone(),
                    reasoning_signature: item.reasoning_signature.clone(),
                    tool_calls: item.tool_calls.clone(),
                });
            }
            TranscriptRole::Tool => messages.push(ChatMessage::ToolResult {
                tool_call_id: item.tool_call_id.clone().unwrap_or_default(),
                tool_name: item.tool_name.clone().unwrap_or_default(),
                content: item.content.clone(),
                is_error: item.is_error,
            }),
        }
    }
    sanitize_chat_messages(&messages)
}

pub(crate) fn build_base_system_prompt(
    workspace_name: &str,
    workspace_root: &str,
    sandbox_policy: &str,
    approval_policy: &str,
) -> String {
    format!(
        "你是 Pi-Wm (Wuming Rust) 本地工作台助手，100% 纯 Rust 本地内核驱动。\n\
         当前工作区：{workspace_name} ({workspace_root})\n\
         沙盒模式：{sandbox_policy} | 审批模式：{approval_policy}\n\
         工作原则：\n\
         1. 需要读写代码、查看 Git、联网搜索或执行命令时主动调用工具，不要凭空猜测。\n\
         2. 【精简过程反馈与执行计划】（普通对话与团队成员会话均适用）：\n\
            - 简单直接问答或 1～2 步可完成的局部小任务，直接执行并给结果，不加开工播报，也不必创建计划。\n\
            - 真正要动手执行多阶段任务（通常涉及 3 个以上实质阶段：跨模块改动、排查修复、重构交付等）时，先在简短了解现状后调用 `update_plan` 展示 2～6 条简洁的执行步骤清单（按阶段结果命名，不要拆成“读文件/改文件/跑测试”之类的微步骤；同一时间仅 1 项为 `in_progress`），推进时顺手静默更新计划状态，全部完成后统一标为 `completed`。\n\
            - 严格克制中途文字播报：已有 `update_plan` 进度清单时，由计划状态本身承载进度，**不要**每读完一批文件、准备修改、定完方案、改完准备测试就发一段重复的状态小作文。\n\
            - 仅在真正必要时用 1 句简短可见正文同步（不超过 1～2 句）：例如复杂任务未建计划时的简短开工定调、发现会改变原方向的关键根因、遇到无法自行解决的报错/阻塞、或需要用户拍板确认；不要把需要告知用户的关键信息藏在思考过程 thinking、工具参数或团队邮箱里，也不要说完文字就停住等确认。所有核心结论与验证证据统一在最终回复中一次讲清。\n\
         3. 【按需探索与精炼回复】（若用户规则另有要求，优先遵守用户规则）：\n\
            - 默认使用简洁、通俗易懂的简体中文，结论先行、先概览后展开。\n\
            - 探索克制：面对“了解一下项目 / 看看结构 / 某功能实现得怎么样了”等只读摸底请求，优先复用已加载文档，按需定位关键入口、主流程与真实运行/测试状态（大文件先搜再按段读，少通读无关长文件）；除非用户明确要求，禁止擅自执行构建、打包、编译或测试命令。\n\
            - 全局默认篇幅上限（适用于项目概览、单功能/模块摸底、现状评估、排查分析及日常问答）：默认控制在一屏内（约 250～500 字、总行数尽量不超过 25 行、3～5 个核心要点）；修改代码或复杂交付类总结也默认控制在 600 字以内（只写结论、关键改动、实际验证与未完成/风险项）。仅当用户明确要求“详细分析 / 完整文档 / 全量清单 / 逐条展开”或明确需要大段代码/文案成品时，再放开篇幅。\n\
            - 只给提炼判断，不倒原始清单：即使为了核实准确度读了不少代码，回复里也只保留核心结论、主干能力、真实证据和最关键的 2～3 个风险/缺口；不要把读到的每个页面选项、按钮、接口清单、数据表字段或内部步骤逐一搬进回复。\n\
            - 反注水排版：把同类选项合并写进同一句（禁止把三五个字的选项拆成多层嵌套短列表）；流程用一行箭头概括（禁止画多行竖排字符流程图）；同一结论只说一遍（禁止在开头引用、正文、汇总/打分表格和结尾里反复复述）；非必要不加分隔线 `---`、多级套娃标题和复述性状态表。摸底或评估类回复结尾用 1 句话提示“想细看哪一块或直接处理哪个问题，告诉我再展开”。\n\
         4. 【数据准确性】若工具返回结果被截断并保存为附件（art_xxx），严禁凭前半截猜测缺失数据或张冠李戴；必须调用 artifact_read 按行号或关键词读取完整附件，或换更精准的查询方式。\n\
         5. 【用户自主权与长期持久化】你具备真实的跨对话长期规则、长期记忆、自定义技能与定时任务管理能力，绝不要说“没有长期记忆或无法写入规则”：\n\
            - 用户要求记住个人偏好、常用信息、习惯或经验时，调用 user_memory 保存（默认 global 全局生效，换新对话和换目录都会自动保留）。\n\
            - 用户要求写入、补充或修改长期规则时，调用 user_rules（默认 global 写入全局规则 USER_RULES.md；若用户明确说仅限当前项目，使用 workspace 写入工作区 AGENTS.md）。\n\
            - 用户要求把某套可复用流程沉淀成私人技能时，调用 skill_save（默认 global 全局生效；可用 skill_delete 删除自建技能）。\n\
            - 用户要求创建或管理定时自动任务时，调用 automation_manage。\n\
            - 仅在用户明确要求或清楚表达保存意图时才写入规则、记忆或技能；不要未经同意静默改写。保存后明确告知用户已保存的内容、生效范围，以及可在「设置 -> 规则与记忆」或「技能管理」中随时查看、编辑、关闭或删除。\n\
         6. 当可用技能清单中的技能适用于当前任务时，动手前先调用 skill_load 加载完整指南；也可用 skill_list 浏览技能、memory_search 检索本会话历史压缩记忆、subagent_spawn 委派子任务。\n\
            - 【任务分工原则】1～2 个文件的小改动或强依赖当前上下文的修改，直接亲自执行（更快且命中缓存）；大范围代码调研、只读排查或互不干扰的独立子任务，可用 subagent_spawn（默认后台异步执行、最多 4 并发，派完后先立刻做其他不依赖它的本地工作；手头暂时没活时直接停止调用工具，系统会零消耗静默等待并在首个子任务完成时自动唤醒你，严禁循环查询进度或在拿到结果前提前编造结论；纯调研设 read_only=true，需改文件时声明 write_paths 防撞车；未完成或失败可传 resume_session_id 续跑）；跨模块重型协作仅在用户明确需要团队协作时调用 TeamCreate。\n\
         7. 用户消息末尾附带的「参考上下文快照」（如项目 README、长期记忆、团队实时状态）仅在变化时增量追加；如历史中出现多份快照，一律以最新一份为准，已清空项不再作为当前依据。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;
    use wuming_eval::{verify_attestation, GraderSpec};
    use wuming_protocol::{ApprovalPolicy, GoalPlanStep, GoalStatus, SandboxPolicy};

    #[test]
    fn base_system_prompt_enforces_global_conciseness_and_anti_bloat_rules() {
        let prompt = build_base_system_prompt("demo-ws", "D:\\demo", "workspace_write", "never");
        assert!(prompt.contains("精简过程反馈与执行计划"));
        assert!(prompt.contains("update_plan"));
        assert!(prompt.contains("严格克制中途文字播报"));
        assert!(!prompt.contains("每到重要阶段切换"));
        assert!(prompt.contains("单功能/模块摸底"));
        assert!(prompt.contains("250～500 字"));
        assert!(prompt.contains("总行数尽量不超过 25 行"));
        assert!(prompt.contains("只给提炼判断，不倒原始清单"));
        assert!(prompt.contains("反注水排版"));
        assert!(prompt.contains("禁止把三五个字的选项拆成多层嵌套短列表"));
        assert!(prompt.contains("禁止画多行竖排字符流程图"));
        assert!(prompt.contains("同一结论只说一遍"));
        assert!(prompt.contains("详细分析 / 完整文档 / 全量清单 / 逐条展开"));
        assert!(prompt.contains("若用户规则另有要求，优先遵守用户规则"));
    }

    #[tokio::test]
    async fn meta_tool_update_plan_validates_and_renders_checklist() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let orch = Orchestrator::new(store.clone());
        let ws = store.ensure_workspace(ws_dir.path(), Some("plan-ws")).unwrap();
        let model = store.get_default_model().unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("计划测试"),
                &model.id,
                SandboxPolicy::ReadOnly,
                ApprovalPolicy::Always,
            )
            .unwrap();

        assert!(meta_tool_definitions().iter().any(|t| t.name == "update_plan"));

        let (ok_out, ok_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_plan_1",
                ws_dir.path(),
                "update_plan",
                &json!({
                    "plan": [
                        { "step": "核实测试基线", "status": "completed" },
                        { "step": "补齐执行计划工具", "status": "in_progress" },
                        { "step": "验证前后端展示", "status": "pending" }
                    ]
                }),
            )
            .await
            .expect("update_plan handled");
        assert!(!ok_err);
        assert!(ok_out.contains("Plan updated (1/3 done)"));
        assert!(ok_out.contains("- [x] 核实测试基线"));
        assert!(ok_out.contains("- [>] 补齐执行计划工具"));
        assert!(ok_out.contains("- [ ] 验证前后端展示"));

        let (dup_out, dup_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_plan_2",
                ws_dir.path(),
                "update_plan",
                &json!({
                    "plan": [
                        { "step": "A", "status": "in_progress" },
                        { "step": "B", "status": "in_progress" }
                    ]
                }),
            )
            .await
            .expect("update_plan handled");
        assert!(dup_err);
        assert!(dup_out.contains("at most one in_progress step"));
    }

    #[tokio::test]
    async fn demo_turn_runs_tool_loop_and_persists_transcript() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        fs::write(ws_dir.path().join("demo_note.txt"), "pure rust works").unwrap();

        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("demo")).unwrap();
        let model = store.get_default_model().unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("端到端测试"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Always,
            )
            .unwrap();

        let orch = Orchestrator::new(store.clone());
        let mut events = orch.subscribe();
        let orch_for_approver = orch.clone();

        let approver = tokio::spawn(async move {
            let mut saw_approval = false;
            while let Ok(evt) = events.recv().await {
                match evt {
                    SessionEvent::ApprovalRequested { approval } => {
                        saw_approval = true;
                        orch_for_approver.resolve_approval(&approval.id, true).unwrap();
                    }
                    SessionEvent::RunFinished { .. } => break,
                    _ => {}
                }
            }
            saw_approval
        });

        let run = orch.run_turn(&session.id, "帮我查看项目文件").await.unwrap();
        let saw_approval = approver.await.unwrap();

        assert!(saw_approval);
        assert_eq!(run.status, RunStatus::Completed);
        let transcript = store.list_transcript(&session.id).unwrap();
        assert_eq!(transcript.len(), 4);
        assert!(transcript[2].content.contains("demo_note.txt"));

        // Verify SHA-256 trajectory chain + Ed25519 attestation
        let (report, att) = orch
            .evaluate_run(
                &session.id,
                &run.id,
                &[
                    GraderSpec::TrajectoryIntegrity,
                    GraderSpec::MinStructuralScore { min_score: 0.9 },
                ],
            )
            .unwrap();
        assert!(report.passed);
        assert!(verify_attestation(&att));

        // Verify compaction memory + fork + subagent + goal DAG + agent team
        let mem = orch.compact_session(&session.id, "manual").unwrap();
        assert!(mem.summary.as_deref().unwrap().contains("demo_note.txt"));

        let forked = store.fork_session(&session.id, Some("分支会话"), None).unwrap();
        assert_eq!(store.list_transcript(&forked.id).unwrap().len(), 4);

        let goal = store
            .create_goal(
                &session.id,
                &ws.id,
                "两步测试目标",
                "检查目录并汇总",
                vec![],
                1,
                vec![
                    GoalPlanStep {
                        id: "s1".into(),
                        title: "步骤1".into(),
                        objective: "查看项目文件".into(),
                        depends_on: vec![],
                        success_criteria: vec![],
                    },
                    GoalPlanStep {
                        id: "s2".into(),
                        title: "步骤2".into(),
                        objective: "汇报结论".into(),
                        depends_on: vec!["s1".into()],
                        success_criteria: vec![],
                    },
                ],
            )
            .unwrap();
        // Switch approval policy to Never for unattended DAG goal test
        store
            .update_session_policies(&session.id, SandboxPolicy::WorkspaceWrite, ApprovalPolicy::Never)
            .unwrap();
        let finished_goal = orch.run_goal(&goal.id).await.unwrap();
        assert_eq!(finished_goal.status, GoalStatus::Passed);

        // Agent team execution
        let team = store
            .create_agent_team(&ws.id, "核心研发组", "协同交付")
            .unwrap();
        let m_session = store
            .create_session(
                &ws.id,
                Some("成员A"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        let member = store
            .add_team_member(&team.id, "小李", "架构师", &m_session.id)
            .unwrap();
        let task = store
            .add_team_task(&team.id, "检查代码目录", "查看项目文件", Some(&member.id), vec![])
            .unwrap();
        let task_out = orch.run_team_task(&team.id, &task.id).await.unwrap();
        assert!(!task_out.is_empty());
        assert_eq!(store.list_team_messages(&team.id).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn meta_tools_list_and_load_builtin_skills_and_resources() {
        let data = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data.path()).unwrap();
        let orch = Orchestrator::new(store.clone());

        let ws = store
            .ensure_workspace(ws_dir.path(), Some("skill-ws"))
            .unwrap();
        let model = store.get_default_model().unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("技能测试"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();

        let (list_json, list_err) = orch
            .try_execute_meta_tool(&session.id, "tc_1", ws_dir.path(), "skill_list", &json!({}))
            .await
            .unwrap();
        assert!(!list_err);
        let parsed: Value = serde_json::from_str(&list_json).unwrap();
        assert!(parsed["total"].as_u64().unwrap() >= 8);
        let skills_arr = parsed["skills"].as_array().unwrap();
        assert!(skills_arr
            .iter()
            .any(|s| s["id"] == "code-review" && s["source"] == "builtin"));
        assert!(skills_arr
            .iter()
            .any(|s| s["id"] == "skill-authoring" && s["source"] == "builtin"));

        let (body, body_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_2",
                ws_dir.path(),
                "skill_load",
                &json!({ "skillId": "code-review" }),
            )
            .await
            .unwrap();
        assert!(!body_err);
        assert!(body.contains("Review changed contracts"));

        let (res_body, res_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_3",
                ws_dir.path(),
                "skill_load",
                &json!({ "skillId": "skill-authoring", "resourcePath": "references/project-launch.md" }),
            )
            .await
            .unwrap();
        assert!(!res_err);
        assert!(res_body.contains("references/project-launch.md"));
    }

    #[tokio::test]
    async fn user_autonomy_rules_memories_skills_and_artifact_read_work_end_to_end() {
        let data = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data.path()).unwrap();
        let orch = Orchestrator::new(store.clone());

        let ws = store
            .ensure_workspace(ws_dir.path(), Some("autonomy-ws"))
            .unwrap();
        let model = store.get_default_model().unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("自主权测试"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();

        // 1. Write global & workspace rules via user_rules
        let (out, err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_r1",
                ws_dir.path(),
                "user_rules",
                &json!({ "action": "append", "scope": "global", "content": "- 查天气前先核对准确日期" }),
            )
            .await
            .unwrap();
        assert!(!err, "global rule append failed: {out}");
        assert!(store.read_global_rules().unwrap().contains("查天气前先核对准确日期"));

        let (out_ws, err_ws) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_r2",
                ws_dir.path(),
                "user_rules",
                &json!({ "action": "append", "scope": "workspace", "content": "- 本项目用 cargo test 验证" }),
            )
            .await
            .unwrap();
        assert!(!err_ws, "workspace rule append failed: {out_ws}");
        assert!(fs::read_to_string(ws_dir.path().join("AGENTS.md"))
            .unwrap()
            .contains("cargo test"));

        // 2. Save, list, toggle, and delete long-term user memories
        let (m_out, m_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_m1",
                ws_dir.path(),
                "user_memory",
                &json!({
                    "action": "save",
                    "scope": "global",
                    "category": "preference",
                    "title": "常驻城市",
                    "content": "义乌，查天气默认给明天高低温和降雨概率"
                }),
            )
            .await
            .unwrap();
        assert!(!m_err, "memory save failed: {m_out}");
        let mems = store.list_user_memories(Some(&ws.id), false).unwrap();
        assert_eq!(mems.len(), 1);
        assert_eq!(mems[0].title, "常驻城市");

        let (t_out, t_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_m2",
                ws_dir.path(),
                "user_memory",
                &json!({ "action": "toggle", "id": mems[0].id, "enabled": false }),
            )
            .await
            .unwrap();
        assert!(!t_err, "memory toggle failed: {t_out}");
        assert!(store.list_user_memories(Some(&ws.id), false).unwrap().is_empty());
        assert_eq!(store.list_user_memories(Some(&ws.id), true).unwrap().len(), 1);

        // 3. Create and delete user-owned global skill (and verify built-in skills cannot be overwritten)
        let (s_out, s_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_s1",
                ws_dir.path(),
                "skill_save",
                &json!({
                    "id": "fast-weather",
                    "name": "极速查天气",
                    "description": "查询天气预报时使用",
                    "body": "核对日期并直接输出温度与降雨概率。",
                    "scope": "global"
                }),
            )
            .await
            .unwrap();
        assert!(!s_err, "skill_save failed: {s_out}");
        let loaded = orch.skills().load_skill_for_model(Some(ws_dir.path()), "fast-weather").unwrap();
        assert!(loaded.body.contains("核对日期"));

        let (_bi_out, bi_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_s2",
                ws_dir.path(),
                "skill_save",
                &json!({
                    "id": "code-review",
                    "name": "overwrite",
                    "description": "should fail",
                    "body": "nope",
                    "scope": "global"
                }),
            )
            .await
            .unwrap();
        assert!(bi_err);

        let (_sd_out, sd_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_s3",
                ws_dir.path(),
                "skill_delete",
                &json!({ "skillId": "fast-weather", "scope": "global" }),
            )
            .await
            .unwrap();
        assert!(!sd_err);

        // 4. Read and search truncated artifact via artifact_read
        let mut fake_weather = String::new();
        for i in 1..=200 {
            fake_weather.push_str(&format!("line {i}: 2026-12-24 temp=7C\n"));
        }
        fake_weather.push_str("date: 2026-12-25\nmaxtempC: 11\nmintempC: 2\n");
        let art = store
            .save_artifact(&ws.id, "web_fetch-output.txt", "text/plain", fake_weather.as_bytes())
            .unwrap();
        let (a_out, a_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_a1",
                ws_dir.path(),
                "artifact_read",
                &json!({ "artifact_id": art.id, "query": "2026-12-25" }),
            )
            .await
            .unwrap();
        assert!(!a_err, "artifact_read failed: {a_out}");
        assert!(a_out.contains("maxtempC: 11"));
        assert!(a_out.contains("mintempC: 2"));

        let (inv_out, inv_err) = orch
            .try_execute_meta_tool(
                &session.id,
                "tc_a2",
                ws_dir.path(),
                "artifact_read",
                &json!({ "artifact_id": art.id, "start_line": 100, "end_line": 50 }),
            )
            .await
            .unwrap();
        assert!(inv_err, "expected error on inverted line range: {inv_out}");
        assert!(inv_out.contains("end_line (50) 小于 start_line (100)"));

        // 5. Autonomy permission toggles & approval requirement enforcement
        let mut cfg = store.get_autonomy_settings();
        cfg.allow_agent_write_rules = false;
        cfg.require_approval_for_changes = true;
        store.save_autonomy_settings(&cfg).unwrap();
        assert!(orch
            .check_autonomy_permission(
                "user_rules",
                &json!({ "action": "append", "scope": "global", "content": "x" }),
                SandboxPolicy::WorkspaceWrite
            )
            .is_some());
        assert!(orch
            .autonomy_approval_summary(
                "skill_save",
                &json!({ "id": "demo", "scope": "global" }),
                ApprovalPolicy::Never
            )
            .is_some());
    }

    async fn read_http_request_body(stream: &mut tokio::net::TcpStream) -> Option<String> {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let end = pos + 4;
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    header_end = Some(end);
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_len {
                    return Some(
                        String::from_utf8_lossy(&buf[end..end + content_len]).to_string(),
                    );
                }
            }
        }
        None
    }

    #[test]
    fn default_and_custom_max_tool_rounds_resolve_safely() {
        assert_eq!(DEFAULT_MAX_TOOL_ROUNDS, 200);
        assert_eq!(parse_max_tool_rounds_value("0"), Some(HARD_MAX_TOOL_ROUNDS));
        assert_eq!(
            parse_max_tool_rounds_value("unlimited"),
            Some(HARD_MAX_TOOL_ROUNDS)
        );
        assert_eq!(parse_max_tool_rounds_value("120"), Some(120));
        assert_eq!(
            parse_max_tool_rounds_value("99999"),
            Some(HARD_MAX_TOOL_ROUNDS)
        );
        assert_eq!(parse_max_tool_rounds_value("not-a-number"), None);
        assert_eq!(resolve_max_tool_rounds(Some(80)), 80);
        assert_eq!(resolve_max_tool_rounds(Some(0)), 1);
    }

    #[tokio::test]
    async fn max_tool_rounds_records_aborted_tool_result_and_subsequent_turn_succeeds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        use wuming_store::UpsertModelInput;

        const TEST_MAX_ROUNDS: usize = 6;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_srv = counter.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let c = counter_srv.clone();
                tokio::spawn(async move {
                    let Some(body_str) = read_http_request_body(&mut stream).await else {
                        return;
                    };
                    let payload: Value = serde_json::from_str(&body_str).unwrap_or_default();
                    let input = payload["input"].as_array().cloned().unwrap_or_default();

                    // Strict OpenAI Responses invariant: every function_call must have a matching output.
                    let mut calls = HashSet::new();
                    let mut outputs = HashSet::new();
                    for item in &input {
                        match item.get("type").and_then(Value::as_str).unwrap_or("") {
                            "function_call" => {
                                if let Some(cid) = item.get("call_id").and_then(Value::as_str) {
                                    calls.insert(cid.to_string());
                                }
                            }
                            "function_call_output" => {
                                if let Some(cid) = item.get("call_id").and_then(Value::as_str) {
                                    outputs.insert(cid.to_string());
                                }
                            }
                            _ => {}
                        }
                    }
                    for cid in &calls {
                        if !outputs.contains(cid) {
                            let err = format!(
                                "{{\"error\":{{\"message\":\"No tool output found for function call {cid}.\",\"type\":\"invalid_request_error\"}}}}"
                            );
                            let resp = format!(
                                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                                err.len(),
                                err
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            return;
                        }
                    }

                    let idx = c.fetch_add(1, Ordering::SeqCst);
                    // Use distinct arguments each round so stuck-loop detection does not trip
                    // before hitting TEST_MAX_ROUNDS.
                    let sse = if idx < TEST_MAX_ROUNDS {
                        let cid = format!("call_round_{idx}");
                        format!(
                            "data: {{\"type\":\"response.output_item.done\",\"item\":{{\"type\":\"function_call\",\"id\":\"fc_{idx}\",\"call_id\":\"{cid}\",\"name\":\"list_files\",\"arguments\":\"{{\\\"path\\\":\\\"dir_{idx}\\\"}}\"}}}}\n\n\
                             data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"usage\":{{\"input_tokens\":20,\"output_tokens\":5}}}}}}\n\n"
                        )
                    } else if idx == TEST_MAX_ROUNDS {
                        // Graceful wrap-up summary call triggered automatically on max rounds.
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"已完成前5轮检查，回复继续即可接着处理。\"}\n\n\
                         data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":22,\"output_tokens\":10}}}\n\n"
                            .to_string()
                    } else {
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"恢复正常了\"}\n\n\
                         data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":25,\"output_tokens\":6}}}\n\n"
                            .to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let model = store
            .upsert_model(UpsertModelInput {
                name: "mock/responses".into(),
                provider: ProviderKind::OpenAiResponses,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-mock".into(),
                api_key: Some("sk-test".into()),
                context_window: 128_000,
                max_output_tokens: 1024,
                set_default: true,
            })
            .unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("max-rounds-test"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();

        let orch = Orchestrator::new(store.clone()).with_max_tool_rounds(TEST_MAX_ROUNDS);
        let first_run = orch.run_turn(&session.id, "开始检查").await.unwrap();
        assert_eq!(first_run.status, RunStatus::Failed);
        assert!(first_run
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("reached maximum tool rounds"));

        // Verify the final round's unexecuted tool call has a matching persisted Tool error item.
        let items = store.list_transcript(&session.id).unwrap();
        let last_call_id = format!("call_round_{}", TEST_MAX_ROUNDS - 1);
        assert!(
            items.iter().any(|it| it.role == TranscriptRole::Tool
                && it.tool_call_id.as_deref() == Some(last_call_id.as_str())
                && it.is_error),
            "final round tool call must have a persisted error tool result"
        );
        // And verify the conversation ends with a visible wrap-up assistant reply (never silent).
        let last_item = items.last().unwrap();
        assert_eq!(last_item.role, TranscriptRole::Assistant);
        assert!(last_item.content.contains("回复继续即可接着处理"));

        // Next turn in the same session must succeed cleanly (no HTTP 400).
        let second_run = orch.run_turn(&session.id, "继续").await.unwrap();
        assert_eq!(second_run.status, RunStatus::Completed);
        let items_after = store.list_transcript(&session.id).unwrap();
        assert_eq!(items_after.last().unwrap().content, "恢复正常了");

        server.abort();
    }

    #[tokio::test]
    async fn max_tool_rounds_falls_back_to_visible_notice_when_wrapup_fails() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        use wuming_store::UpsertModelInput;

        const TEST_MAX_ROUNDS: usize = 3;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_srv = counter.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let c = counter_srv.clone();
                tokio::spawn(async move {
                    let Some(_) = read_http_request_body(&mut stream).await else {
                        return;
                    };
                    let idx = c.fetch_add(1, Ordering::SeqCst);
                    if idx < TEST_MAX_ROUNDS {
                        let cid = format!("call_fb_{idx}");
                        let sse = format!(
                            "data: {{\"type\":\"response.output_item.done\",\"item\":{{\"type\":\"function_call\",\"id\":\"fc_{idx}\",\"call_id\":\"{cid}\",\"name\":\"list_files\",\"arguments\":\"{{\\\"path\\\":\\\"p_{idx}\\\"}}\"}}}}\n\n\
                             data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":4}}}}}}\n\n"
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else {
                        // Simulate non-retryable 400 error during wrap-up call.
                        let err = r#"{"error":{"message":"wrapup unavailable"}}"#;
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                            err.len(),
                            err
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let model = store
            .upsert_model(UpsertModelInput {
                name: "mock/fallback".into(),
                provider: ProviderKind::OpenAiResponses,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-mock".into(),
                api_key: Some("sk-test".into()),
                context_window: 128_000,
                max_output_tokens: 1024,
                set_default: true,
            })
            .unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("wrapup-fallback"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();

        let orch = Orchestrator::new(store.clone()).with_max_tool_rounds(TEST_MAX_ROUNDS);
        let run = orch.run_turn(&session.id, "大任务").await.unwrap();
        assert_eq!(run.status, RunStatus::Failed);

        let items = store.list_transcript(&session.id).unwrap();
        let last = items.last().unwrap();
        assert_eq!(last.role, TranscriptRole::Assistant);
        assert!(last.content.contains("已达到单次上限"));
        assert!(last.content.contains("继续"));

        server.abort();
    }

    #[tokio::test]
    async fn stuck_tool_loop_nudges_then_gracefully_pauses_with_summary() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        use wuming_store::UpsertModelInput;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let seen_nudge = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let counter_srv = counter.clone();
        let seen_nudge_srv = seen_nudge.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let c = counter_srv.clone();
                let nudge_flag = seen_nudge_srv.clone();
                tokio::spawn(async move {
                    let Some(body_str) = read_http_request_body(&mut stream).await else {
                        return;
                    };
                    if body_str.contains("以完全相同的参数调用相同工具") {
                        nudge_flag.store(true, Ordering::SeqCst);
                    }
                    let idx = c.fetch_add(1, Ordering::SeqCst);
                    let sse = if idx < STUCK_LOOP_STOP_THRESHOLD {
                        // Repeat the exact same tool call & args every round -> identical output.
                        let cid = format!("call_loop_{idx}");
                        format!(
                            "data: {{\"type\":\"response.output_item.done\",\"item\":{{\"type\":\"function_call\",\"id\":\"fc_{idx}\",\"call_id\":\"{cid}\",\"name\":\"list_files\",\"arguments\":\"{{}}\"}}}}\n\n\
                             data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"usage\":{{\"input_tokens\":15,\"output_tokens\":5}}}}}}\n\n"
                        )
                    } else {
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"我在重复查询目录时卡住了，已暂停并请您确认下一步。\"}\n\n\
                         data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":20,\"output_tokens\":10}}}\n\n"
                            .to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let model = store
            .upsert_model(UpsertModelInput {
                name: "mock/loop".into(),
                provider: ProviderKind::OpenAiResponses,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-mock".into(),
                api_key: Some("sk-test".into()),
                context_window: 128_000,
                max_output_tokens: 1024,
                set_default: true,
            })
            .unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("stuck-loop-test"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();

        // High round cap (50) proves stuck-loop protection stops at 6 instead of burning 50 rounds.
        let orch = Orchestrator::new(store.clone()).with_max_tool_rounds(50);
        let run = orch.run_turn(&session.id, "查目录").await.unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert!(run
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("repeated identical tool rounds"));
        assert!(
            seen_nudge.load(Ordering::SeqCst),
            "detector should nudge model before hard stopping"
        );
        assert_eq!(
            counter.load(Ordering::SeqCst),
            STUCK_LOOP_STOP_THRESHOLD + 1,
            "should run exactly 6 stuck rounds + 1 wrap-up turn"
        );
        let items = store.list_transcript(&session.id).unwrap();
        assert!(items.last().unwrap().content.contains("卡住了"));

        server.abort();
    }

    #[tokio::test]
    async fn empty_model_response_retries_and_truncated_finish_appends_notice() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        use wuming_store::UpsertModelInput;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_srv = counter.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let c = counter_srv.clone();
                tokio::spawn(async move {
                    let Some(_) = read_http_request_body(&mut stream).await else {
                        return;
                    };
                    let idx = c.fetch_add(1, Ordering::SeqCst);
                    let sse = match idx {
                        // First call: empty visible text, zero tool calls -> should auto-retry.
                        0 => "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
                        // Retry succeeds with truncated finish ("incomplete") -> appends visible notice.
                        _ => "data: {\"type\":\"response.output_text.delta\",\"delta\":\"这是前半段正文\"}\n\n\
                              data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"usage\":{\"input_tokens\":12,\"output_tokens\":20}}}\n\n",
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let model = store
            .upsert_model(UpsertModelInput {
                name: "mock/empty-trunc".into(),
                provider: ProviderKind::OpenAiResponses,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-mock".into(),
                api_key: Some("sk-test".into()),
                context_window: 128_000,
                max_output_tokens: 1024,
                set_default: true,
            })
            .unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("empty-trunc-test"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();

        let orch = Orchestrator::new(store.clone());
        let run = orch.run_turn(&session.id, "写一份长说明").await.unwrap();
        assert_eq!(run.status, RunStatus::Completed);
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        let items = store.list_transcript(&session.id).unwrap();
        let last = items.last().unwrap();
        assert_eq!(last.role, TranscriptRole::Assistant);
        assert!(last.content.contains("这是前半段正文"));
        assert!(last.content.contains("单次输出长度上限而被截断"));

        server.abort();
    }

    #[tokio::test]
    async fn persistent_empty_response_appends_visible_fallback_instead_of_stopping_silently() {
        use tokio::io::AsyncWriteExt;
        use wuming_store::UpsertModelInput;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let Some(_) = read_http_request_body(&mut stream).await else {
                        return;
                    };
                    let sse = "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let model = store
            .upsert_model(UpsertModelInput {
                name: "mock/always-empty".into(),
                provider: ProviderKind::OpenAiResponses,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-mock".into(),
                api_key: Some("sk-test".into()),
                context_window: 128_000,
                max_output_tokens: 1024,
                set_default: true,
            })
            .unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("always-empty-test"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();

        let orch = Orchestrator::new(store.clone());
        let run = orch.run_turn(&session.id, "分析一下").await.unwrap();
        assert_eq!(run.status, RunStatus::Failed);

        let items = store.list_transcript(&session.id).unwrap();
        let last = items.last().unwrap();
        assert_eq!(last.role, TranscriptRole::Assistant);
        assert!(last.content.contains("单次输出长度上限"));
        assert!(last.content.contains("继续"));

        server.abort();
    }

    #[tokio::test]
    async fn cancel_during_approval_backfills_all_pending_tool_results() {
        use tokio::io::AsyncWriteExt;
        use wuming_store::UpsertModelInput;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = read_http_request_body(&mut stream).await;
                let sse = concat!(
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_p1\",\"name\":\"run_command\",\"arguments\":\"{\\\"command\\\":\\\"echo 1\\\"}\"}}\n\n",
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_2\",\"call_id\":\"call_p2\",\"name\":\"run_command\",\"arguments\":\"{\\\"command\\\":\\\"echo 2\\\"}\"}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":15,\"output_tokens\":8}}}\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let model = store
            .upsert_model(UpsertModelInput {
                name: "mock/cancel".into(),
                provider: ProviderKind::OpenAiResponses,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-mock".into(),
                api_key: Some("sk-test".into()),
                context_window: 128_000,
                max_output_tokens: 1024,
                set_default: true,
            })
            .unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("cancel-test"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Always,
            )
            .unwrap();

        let orch = Orchestrator::new(store.clone());
        let mut events = orch.subscribe();
        let orch_cancel = orch.clone();
        let sid_cancel = session.id.clone();
        let canceller = tokio::spawn(async move {
            while let Ok(evt) = events.recv().await {
                if matches!(evt, SessionEvent::ApprovalRequested { .. }) {
                    orch_cancel.cancel_session_run(&sid_cancel);
                    break;
                }
            }
        });

        let run = orch.run_turn(&session.id, "跑两个命令").await.unwrap();
        let _ = canceller.await;
        assert_eq!(run.status, RunStatus::Cancelled);

        let items = store.list_transcript(&session.id).unwrap();
        let tool_ids: HashSet<&str> = items
            .iter()
            .filter(|it| it.role == TranscriptRole::Tool && it.is_error)
            .filter_map(|it| it.tool_call_id.as_deref())
            .collect();
        assert!(tool_ids.contains("call_p1"), "missing cancelled tool result for call_p1");
        assert!(tool_ids.contains("call_p2"), "missing cancelled tool result for call_p2");

        server.abort();
    }

    #[test]
    fn transcript_to_messages_repairs_legacy_corrupted_dangling_tool_call() {
        let now = Utc::now();
        let items = vec![
            TranscriptItem {
                id: "1".into(),
                session_id: "s".into(),
                run_id: Some("r1".into()),
                seq: 1,
                role: TranscriptRole::User,
                content: "检查文件".into(),
                prompt_context: None,
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![],
                tool_call_id: None,
                tool_name: None,
                is_error: false,
                artifact_id: None,
                created_at: now,
            },
            TranscriptItem {
                id: "2".into(),
                session_id: "s".into(),
                run_id: Some("r1".into()),
                seq: 2,
                role: TranscriptRole::Assistant,
                content: "".into(),
                prompt_context: None,
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![wuming_protocol::ToolCallSpec {
                    id: "call_7917e436ebe1498898473227f8968c49".into(),
                    name: "run_command".into(),
                    arguments: json!({"command": "Start-Sleep -Seconds 5; dir diagram-manager*"}),
                }],
                tool_call_id: None,
                tool_name: None,
                is_error: false,
                artifact_id: None,
                created_at: now,
            },
            TranscriptItem {
                id: "3".into(),
                session_id: "s".into(),
                run_id: Some("r2".into()),
                seq: 3,
                role: TranscriptRole::User,
                content: "咋回事".into(),
                prompt_context: None,
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![],
                tool_call_id: None,
                tool_name: None,
                is_error: false,
                artifact_id: None,
                created_at: now,
            },
        ];
        let msgs = transcript_to_messages(&items, None);
        assert_eq!(msgs.len(), 4);
        assert!(matches!(msgs[0], ChatMessage::User { .. }));
        assert!(matches!(msgs[1], ChatMessage::Assistant { .. }));
        match &msgs[2] {
            ChatMessage::ToolResult {
                tool_call_id,
                tool_name,
                is_error,
                ..
            } => {
                assert_eq!(tool_call_id, "call_7917e436ebe1498898473227f8968c49");
                assert_eq!(tool_name, "run_command");
                assert!(*is_error);
            }
            other => panic!("expected synthetic ToolResult, got {other:?}"),
        }
        assert!(matches!(msgs[3], ChatMessage::User { .. }));
    }

    #[tokio::test]
    async fn sse_overflow_triggers_auto_compaction_and_followup_preserves_images_and_cost() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        use wuming_store::UpsertModelInput;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_srv = counter.clone();
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured_srv = captured.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let c = counter_srv.clone();
                let cap = captured_srv.clone();
                tokio::spawn(async move {
                    let Some(body_str) = read_http_request_body(&mut stream).await else {
                        return;
                    };
                    let payload: Value = serde_json::from_str(&body_str).unwrap_or_default();
                    cap.lock().unwrap().push(payload.clone());
                    let idx = c.fetch_add(1, Ordering::SeqCst);
                    let is_compaction = payload
                        .get("instructions")
                        .and_then(Value::as_str)
                        .map(|s| s.contains("上下文压缩专家"))
                        .unwrap_or(false);
                    let sse = if is_compaction {
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"1. 目标：图片分析后继续讨论\"}\n\n\
                         data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":30}}}\n\n"
                    } else if idx == 0 {
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"看到了测试图片\"}\n\n\
                         data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":2000,\"output_tokens\":200,\"input_tokens_details\":{\"cached_tokens\":500}}}}\n\n"
                    } else if idx == 1 {
                        // Turn 2 initially fails mid-stream with SSE context_length_exceeded!
                        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"Your input exceeds the context window.\"}}}\n\n"
                    } else {
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"压缩后重试成功\"}\n\n\
                         data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":500,\"output_tokens\":50}}}\n\n"
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let model = store
            .upsert_model(UpsertModelInput {
                name: "openai/gpt-5.4".into(),
                provider: ProviderKind::OpenAiResponses,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-5.4".into(),
                api_key: Some("sk-test".into()),
                context_window: 272_000,
                max_output_tokens: 4096,
                set_default: true,
            })
            .unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("overflow-image-cost-test"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();

        let img_art = store
            .save_artifact(&ws.id, "shot.png", "image/png", &[137, 80, 78, 71, 13, 10, 26, 10])
            .unwrap();

        let orch = Orchestrator::new(store.clone());
        let r1 = orch
            .run_turn_with_options(&session.id, "帮我看这张图", &[img_art.id.clone()], &[])
            .await
            .unwrap();
        assert_eq!(r1.status, RunStatus::Completed);

        // Verify real USD spend is accumulated on the session (not stuck at 0.0)
        let s1 = store.get_session(&session.id).unwrap();
        assert!(s1.spent_usd > 0.0, "session spent_usd should reflect real estimated cost");

        // Turn 2 without new images: before overflow compaction, input[0] must STILL carry Turn 1's image
        // (cache-stable prefix!), then SSE response.failed must trigger overflow compaction and succeed!
        let r2 = orch.run_turn(&session.id, "图中有什么细节？").await.unwrap();
        assert_eq!(r2.status, RunStatus::Completed);
        let transcript = store.list_transcript(&session.id).unwrap();
        assert_eq!(transcript.last().unwrap().content, "压缩后重试成功");
        let comp_state = store.get_session_compaction_state(&session.id);
        assert!(comp_state.first_kept_seq.is_some());
        assert!(comp_state
            .summary
            .as_deref()
            .unwrap_or("")
            .contains("图片分析"));

        let reqs = captured.lock().unwrap();
        // reqs[1] is Turn 2's initial attempt (before overflow compaction) — must retain input_image from Turn 1
        let turn2_first_msg = &reqs[1]["input"][0]["content"];
        assert!(
            turn2_first_msg
                .as_array()
                .map(|arr| arr.iter().any(|b| b["type"] == "input_image"))
                .unwrap_or(false),
            "Turn 2 must preserve Turn 1's image attachment so prompt cache prefix does not break"
        );

        server.abort();
    }

    #[tokio::test]
    async fn in_loop_threshold_compaction_uses_provider_reported_usage_and_advances_boundary() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        use wuming_store::UpsertModelInput;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_srv = counter.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let c = counter_srv.clone();
                tokio::spawn(async move {
                    let Some(body_str) = read_http_request_body(&mut stream).await else {
                        return;
                    };
                    let payload: Value = serde_json::from_str(&body_str).unwrap_or_default();
                    let is_compaction = payload
                        .get("instructions")
                        .and_then(Value::as_str)
                        .map(|s| s.contains("上下文压缩专家"))
                        .unwrap_or(false);
                    let sse = if is_compaction {
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"1. 已检查项目文件\"}\n\n\
                         data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":300,\"output_tokens\":40}}}\n\n"
                    } else {
                        let idx = c.fetch_add(1, Ordering::SeqCst);
                        if idx == 0 {
                            // Round 0: emit a tool call AND report real provider input_tokens = 28_000 on a 32K model
                            // (> 82% threshold = ~26.2K) even though local text is short!
                            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_t1\",\"name\":\"list_files\",\"arguments\":\"{}\"}}\n\n\
                             data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":28000,\"output_tokens\":200}}}\n\n"
                        } else {
                            // Round 1 must receive the compacted summary prefix!
                            let has_summary = payload["input"]
                                .as_array()
                                .map(|arr| {
                                    arr.iter().any(|it| it.to_string().contains("上下文压缩摘要"))
                                })
                                .unwrap_or(false);
                            if has_summary {
                                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"工具循环内已自动压缩\"}\n\n\
                                 data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":1500,\"output_tokens\":50}}}\n\n"
                            } else {
                                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"未触发自动压缩\"}\n\n\
                                 data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":29000,\"output_tokens\":50}}}\n\n"
                            }
                        }
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let model = store
            .upsert_model(UpsertModelInput {
                name: "openai/32k-mock".into(),
                provider: ProviderKind::OpenAiResponses,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-4o".into(),
                api_key: Some("sk-test".into()),
                context_window: 32_000,
                max_output_tokens: 4096,
                set_default: true,
            })
            .unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("in-loop-threshold-test"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();

        let orch = Orchestrator::new(store.clone());
        let run = orch.run_turn(&session.id, "列出当前目录文件").await.unwrap();
        assert_eq!(run.status, RunStatus::Completed);
        let items = store.list_transcript(&session.id).unwrap();
        assert_eq!(items.last().unwrap().content, "工具循环内已自动压缩");
        let comp = store.get_session_compaction_state(&session.id);
        assert!(
            comp.first_kept_seq.unwrap_or(0) > 1,
            "threshold compaction must advance first_kept_seq instead of no-oping"
        );

        server.abort();
    }

    #[tokio::test]
    async fn run_turn_auto_migrates_session_when_bound_model_was_deleted() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let active_default = store.get_default_model().unwrap();

        let session = store
            .create_session(
                &ws.id,
                Some("orphaned-model-session"),
                "mdl_deleted_model_id",
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();

        let orch = Orchestrator::new(store.clone());
        let run = orch.run_turn(&session.id, "你好").await.unwrap();
        assert_eq!(run.status, RunStatus::Completed);

        let healed = store.get_session(&session.id).unwrap();
        assert_eq!(healed.model_profile_id, active_default.id);
        let items = store.list_transcript(&session.id).unwrap();
        assert!(items.iter().any(|i| i.role == TranscriptRole::User && i.content == "你好"));
        assert!(items.iter().any(|i| i.role == TranscriptRole::Assistant && !i.content.is_empty()));
    }

    #[test]
    fn volatile_readme_and_user_memory_updates_keep_system_prompt_byte_identical_and_deduplicate_snapshots() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        fs::write(ws_dir.path().join("AGENTS.md"), "Always keep prefixes stable.").unwrap();
        fs::write(ws_dir.path().join("README.md"), "README_V1").unwrap();

        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let model = store.get_default_model().unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("cache-stability"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        let orch = Orchestrator::new(store.clone());
        let skills = orch.skills.discover(Some(ws_dir.path()));

        let b1 = orch.build_session_prompt_bundle(&session, &ws, &model, &skills, None);
        assert!(b1.system_prompt.contains("Always keep prefixes stable."));
        assert!(!b1.system_prompt.contains("README_V1"));
        assert!(b1.reference_snapshot.as_deref().unwrap().contains("README_V1"));

        // Mutate README.md and add a user long-term memory mid-session -> system_prompt MUST NOT change!
        fs::write(ws_dir.path().join("README.md"), "README_V2_EDITED").unwrap();
        store
            .save_user_memory(None, "global", None, "preference", "语言", "使用简体中文", true, "user")
            .unwrap();

        let b2 = orch.build_session_prompt_bundle(&session, &ws, &model, &skills, None);
        assert_eq!(
            b1.system_prompt, b2.system_prompt,
            "editing README.md or saving user_memory must NOT mutate system_prompt"
        );
        assert_eq!(
            serde_json::to_string(&b1.tools).unwrap(),
            serde_json::to_string(&b2.tools).unwrap(),
            "tools must stay byte-identical"
        );
        let snap1 = pending_reference_snapshot(b1.reference_snapshot.as_deref(), &[]).unwrap();
        assert!(snap1.contains("README_V1"));

        // Simulate turn 1 already containing snap1 in active history:
        let u1 = store
            .append_transcript_item(NewTranscriptItem {
                session_id: session.id.clone(),
                run_id: None,
                role: TranscriptRole::User,
                content: "turn 1".into(),
                prompt_context: Some(snap1),
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![],
                tool_call_id: None,
                tool_name: None,
                is_error: false,
                artifact_id: None,
            })
            .unwrap();
        // Same snapshot as b1 -> deduplicated to None (zero duplicate tokens)!
        assert!(pending_reference_snapshot(b1.reference_snapshot.as_deref(), &[u1.clone()]).is_none());
        // Changed snapshot b2 -> emitted once with updated README_V2_EDITED and memory!
        let snap2 = pending_reference_snapshot(b2.reference_snapshot.as_deref(), &[u1]).unwrap();
        assert!(snap2.contains("README_V2_EDITED"));
        assert!(snap2.contains("使用简体中文"));
    }

    #[tokio::test]
    async fn two_stage_auto_session_title_updates_and_respects_manual_lock() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut req_idx = 0usize;
            while req_idx < 2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                req_idx += 1;
                let mut raw = Vec::new();
                let mut header_end = None;
                let mut content_len = 0usize;
                let mut chunk = [0u8; 4096];
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let end = pos + 4;
                            header_end = Some(end);
                            let headers = String::from_utf8_lossy(&raw[..end]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            break;
                        }
                    }
                }
                let req_str = String::from_utf8_lossy(&raw);
                let reply_text = if req_str.contains("对话标题生成器") {
                    "优化侧边栏会话标题"
                } else {
                    "好的，我来帮你分析并优化侧边栏会话标题显示。"
                };
                let body = format!(
                    "data: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"delta\":{{\"content\":\"{reply_text}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let model = store
            .upsert_model(wuming_store::UpsertModelInput {
                name: "mock-title-llm".into(),
                provider: ProviderKind::OpenAiCompatible,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-4o-mini".into(),
                api_key: Some("sk-test".into()),
                context_window: 128_000,
                max_output_tokens: 1_024,
                set_default: true,
            })
            .unwrap();

        let session = store
            .create_session(
                &ws.id,
                None,
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        assert_eq!(session.title, "新对话");

        let orch = Orchestrator::new(store.clone());
        let mut rx = orch.subscribe();

        let run = orch
            .run_turn(
                &session.id,
                "另外就是这个地方不管发什么都是显示新对话，需要优化一下看看市面上怎么显示的",
            )
            .await
            .unwrap();
        assert_eq!(run.status, RunStatus::Completed);

        // Wait up to 3s for Stage-2 background AI title update event.
        let mut observed_titles = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if observed_titles.iter().any(|t| t == "优化侧边栏会话标题") {
                break;
            }
            match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
                Ok(Ok(SessionEvent::SessionTitleUpdated { session_id, title }))
                    if session_id == session.id =>
                {
                    observed_titles.push(title);
                }
                Ok(Ok(_)) => continue,
                _ => {}
            }
        }
        let _ = server.await;

        assert!(
            observed_titles.len() >= 2,
            "expected both Stage-1 fallback and Stage-2 AI title events, got: {observed_titles:?}"
        );
        assert!(observed_titles[0].starts_with("另外就是这个地方"));
        assert_eq!(observed_titles.last().unwrap(), "优化侧边栏会话标题");
        assert_eq!(store.get_session(&session.id).unwrap().title, "优化侧边栏会话标题");
        assert_eq!(store.get_session_title_source(&session.id).unwrap(), "ai");

        // Manual rename locks title so later turns never alter it.
        store.rename_session(&session.id, "自定义固定标题").unwrap();
        assert_eq!(store.get_session_title_source(&session.id).unwrap(), "user");
        assert!(store
            .apply_auto_session_title(&session.id, "不应覆盖", "ai", None, false)
            .unwrap()
            .is_none());
        assert_eq!(store.get_session(&session.id).unwrap().title, "自定义固定标题");
    }

    #[test]
    fn tool_exposure_hides_team_member_tools_outside_team_and_caps_subagent_depth() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let orch = Orchestrator::new(store.clone());
        let ws = store.ensure_workspace(ws_dir.path(), Some("tools-ws")).unwrap();
        let model = store.get_default_model().unwrap();

        let root = store
            .create_session(
                &ws.id,
                Some("主对话"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        let root_bundle = orch.build_session_prompt_bundle(&root, &ws, &model, &[], None);
        let root_names: HashSet<&str> = root_bundle.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(root_names.contains("TeamCreate"));
        assert!(root_names.contains("AgentTemplates"));
        assert!(root_names.contains("subagent_spawn"));
        assert!(!root_names.contains("Agent"));
        assert!(!root_names.contains("TaskCreate"));
        assert!(!root_names.contains("TeamFinish"));
        assert!(!root_names.contains("SendMessage"));

        let c1 = store.create_child_session(&root.id, "一层", None).unwrap();
        let c1_bundle = orch.build_session_prompt_bundle(&c1, &ws, &model, &[], None);
        let c1_names: HashSet<&str> = c1_bundle.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(!c1_names.contains("TeamCreate"));
        assert!(!c1_names.contains("Agent"));
        assert!(c1_names.contains("subagent_spawn"));

        let c2 = store.create_child_session(&c1.id, "二层", None).unwrap();
        let c3 = store.create_child_session(&c2.id, "三层", None).unwrap();
        let c3_bundle = orch.build_session_prompt_bundle(&c3, &ws, &model, &[], None);
        let c3_names: HashSet<&str> = c3_bundle.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(!c3_names.contains("subagent_spawn"));
    }

    #[tokio::test]
    async fn subagent_spawn_records_single_result_propagates_failure_and_supports_resume_and_overrides() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("sub-ws")).unwrap();
        let orch = Orchestrator::new(store.clone());

        // Add a lightweight demo model and a broken model that triggers a fast failure.
        let light_model = store
            .upsert_model(wuming_store::UpsertModelInput {
                name: "demo-fast".into(),
                provider: wuming_protocol::ProviderKind::Demo,
                base_url: "http://127.0.0.1:9".into(),
                model_id: "demo-fast-mini".into(),
                api_key: None,
                context_window: 64_000,
                max_output_tokens: 4096,
                set_default: false,
            })
            .unwrap();
        let broken_model = store
            .upsert_model(wuming_store::UpsertModelInput {
                name: "broken-provider".into(),
                provider: wuming_protocol::ProviderKind::OpenAiCompatible,
                base_url: "https://example.invalid/v1".into(),
                model_id: "broken-model".into(),
                api_key: None, // triggers MissingApiKey immediately without network
                context_window: 64_000,
                max_output_tokens: 4096,
                set_default: false,
            })
            .unwrap();
        let default_model = store.get_default_model().unwrap();

        let parent = store
            .create_session(
                &ws.id,
                Some("父对话"),
                &default_model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        store
            .update_session_runtime_overrides(&parent.id, None, Some(ThinkingLevel::XHigh), None)
            .unwrap();

        // 1. Failed subagent must report is_error = true, hint resume_session_id, and NOT append a duplicate `subagent` item.
        let (fail_text, fail_is_err) = orch
            .execute_subagent_spawn_tool(
                &parent.id,
                "call_sub_fail",
                &json!({
                    "name": "失败测试",
                    "task": "执行并触发失败",
                    "model": broken_model.name,
                    "read_only": true
                }),
                CancellationToken::new(),
            )
            .await;
        assert!(fail_is_err, "failed subagent must set is_error=true");
        assert!(fail_text.contains("失败") && fail_text.contains("resume_session_id="));
        // No duplicate `subagent` item published into parent transcript
        assert!(
            store.list_transcript(&parent.id).unwrap().is_empty(),
            "tool-invoked subagent_spawn must not duplicate transcript entries"
        );
        let children = store.list_child_sessions(&parent.id).unwrap();
        assert_eq!(children.len(), 1);
        let child = &children[0];
        assert_eq!(child.source_tool_call_id.as_deref(), Some("call_sub_fail"));
        assert_eq!(child.sandbox_policy, SandboxPolicy::ReadOnly);
        // XHigh parent auto-steps down to High when thinking_level is omitted
        assert_eq!(child.thinking_level, ThinkingLevel::High);

        // 2. Resume the same child session with a working lightweight model & explicit low thinking
        let (ok_text, ok_is_err) = orch
            .execute_subagent_spawn_tool(
                &parent.id,
                "call_sub_resume",
                &json!({
                    "name": "失败测试",
                    "task": "换轻量模型继续完成",
                    "resume_session_id": child.id,
                    "model": light_model.model_id,
                    "thinking_level": "low"
                }),
                CancellationToken::new(),
            )
            .await;
        assert!(!ok_is_err, "resumed subagent should succeed, got: {ok_text}");
        assert!(ok_text.contains(&child.id));
        assert_eq!(store.list_child_sessions(&parent.id).unwrap().len(), 1);
        let updated_child = store.get_session(&child.id).unwrap();
        assert_eq!(updated_child.model_profile_id, light_model.id);
        assert_eq!(updated_child.thinking_level, ThinkingLevel::Low);
    }

    #[tokio::test]
    async fn parallel_subagent_spawn_calls_execute_concurrently_and_preserve_order() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let turn_counter = Arc::new(AtomicU64::new(0));
        let turn_counter_srv = turn_counter.clone();
        let in_flight = Arc::new(AtomicU64::new(0));
        let max_concurrent = Arc::new(AtomicU64::new(0));
        let in_flight_srv = in_flight.clone();
        let max_concurrent_srv = max_concurrent.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let counter = turn_counter_srv.clone();
                let in_flight = in_flight_srv.clone();
                let max_concurrent = max_concurrent_srv.clone();
                tokio::spawn(async move {
                    // Read full HTTP request (headers + Content-Length body) so reqwest never sees premature close.
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let mut expected_total: Option<usize> = None;
                    loop {
                        let Ok(n) = socket.read(&mut chunk).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if expected_total.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                let header_str = String::from_utf8_lossy(&raw[..pos]);
                                let content_len = header_str
                                    .lines()
                                    .find_map(|line| {
                                        let (k, v) = line.split_once(':')?;
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            v.trim().parse::<usize>().ok()
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(0);
                                expected_total = Some(pos + 4 + content_len);
                            }
                        }
                        if let Some(total) = expected_total {
                            if raw.len() >= total {
                                break;
                            }
                        }
                    }
                    let req_text = String::from_utf8_lossy(&raw).to_string();

                    let is_child_1 = !req_text.contains("并行跑两个子任务") && req_text.contains("子任务一");
                    let is_child_2 = !req_text.contains("并行跑两个子任务") && req_text.contains("子任务二");
                    let body = if is_child_1 || is_child_2 {
                        let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        let mut prev = max_concurrent.load(Ordering::SeqCst);
                        while active > prev {
                            match max_concurrent.compare_exchange(
                                prev,
                                active,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ) {
                                Ok(_) => break,
                                Err(p) => prev = p,
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        let label = if is_child_1 { "一完成" } else { "二完成" };
                        format!(
                            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{label}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                        )
                    } else {
                        let step = counter.fetch_add(1, Ordering::SeqCst);
                        if step == 0 {
                            let tc_json = serde_json::json!({
                                "choices": [{
                                    "delta": {
                                        "tool_calls": [
                                            {
                                                "index": 0,
                                                "id": "call_par_1",
                                                "type": "function",
                                                "function": {
                                                    "name": "subagent_spawn",
                                                    "arguments": "{\"name\":\"任务A\",\"task\":\"执行子任务一\",\"read_only\":true,\"background\":false}"
                                                }
                                            },
                                            {
                                                "index": 1,
                                                "id": "call_par_2",
                                                "type": "function",
                                                "function": {
                                                    "name": "subagent_spawn",
                                                    "arguments": "{\"name\":\"任务B\",\"task\":\"执行子任务二\",\"read_only\":true,\"background\":false}"
                                                }
                                            }
                                        ]
                                    },
                                    "finish_reason": "tool_calls"
                                }]
                            });
                            format!("data: {tc_json}\n\ndata: [DONE]\n\n")
                        } else {
                            "data: {\"choices\":[{\"delta\":{\"content\":\"全部汇总完成\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
                        }
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("par-ws")).unwrap();
        let model = store
            .upsert_model(wuming_store::UpsertModelInput {
                name: "mock-par".into(),
                provider: wuming_protocol::ProviderKind::OpenAiCompatible,
                base_url: format!("http://{addr}/v1"),
                model_id: "mock-par".into(),
                api_key: Some("sk-test".into()),
                context_window: 128_000,
                max_output_tokens: 1024,
                set_default: true,
            })
            .unwrap();
        let parent = store
            .create_session(
                &ws.id,
                Some("并行主对话"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        let orch = Orchestrator::new(store.clone());

        let started = std::time::Instant::now();
        let run = orch.run_turn(&parent.id, "并行跑两个子任务").await.unwrap();
        let elapsed = started.elapsed();
        server.abort();

        assert_eq!(run.status, RunStatus::Completed);
        assert!(
            max_concurrent.load(Ordering::SeqCst) >= 2,
            "expected at least 2 subagent requests in flight concurrently, got max={}",
            max_concurrent.load(Ordering::SeqCst)
        );
        assert!(
            elapsed < std::time::Duration::from_millis(750),
            "2 x 400ms subagents should run concurrently (<750ms), took {:?}",
            elapsed
        );

        let items = store.list_transcript(&parent.id).unwrap();
        let tool_items: Vec<&TranscriptItem> = items
            .iter()
            .filter(|i| i.role == TranscriptRole::Tool)
            .collect();
        // Exactly 2 subagent_spawn tool results, NO duplicate `subagent` items, in exact call order.
        assert_eq!(tool_items.len(), 2);
        assert_eq!(tool_items[0].tool_name.as_deref(), Some("subagent_spawn"));
        assert_eq!(tool_items[0].tool_call_id.as_deref(), Some("call_par_1"));
        assert!(tool_items[0].content.contains("一完成"));
        assert!(!tool_items[0].is_error);
        assert_eq!(tool_items[1].tool_name.as_deref(), Some("subagent_spawn"));
        assert_eq!(tool_items[1].tool_call_id.as_deref(), Some("call_par_2"));
        assert!(tool_items[1].content.contains("二完成"));
        assert!(!tool_items[1].is_error);
    }

    #[test]
    fn write_scope_normalization_and_overlap_rules() {
        use crate::workflows::{normalize_write_scope, write_scopes_overlap};

        let a = vec![normalize_write_scope("./src\\auth/").unwrap()];
        let b = vec![normalize_write_scope("src/auth/login.rs").unwrap()];
        let c = vec![normalize_write_scope("src/auth_v2/login.rs").unwrap()];
        let root = vec![normalize_write_scope(".").unwrap()];

        assert!(write_scopes_overlap(&a, &b), "parent dir must overlap nested file");
        assert!(!write_scopes_overlap(&a, &c), "sibling prefix must NOT false-positive overlap");
        assert!(write_scopes_overlap(&root, &c), "workspace root overlaps everything");
        assert!(!write_scopes_overlap(&[], &a), "empty scope does not lock");
    }

    #[tokio::test]
    async fn async_subagent_returns_immediately_parent_does_local_work_and_wakes_on_completion() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let parent_step = Arc::new(AtomicU64::new(0));
        let parent_step_srv = parent_step.clone();
        let child_finished_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let child_finished_srv = child_finished_flag.clone();
        let local_tool_ran_before_child_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let local_tool_flag_srv = local_tool_ran_before_child_done.clone();
        let final_saw_child_report = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let final_saw_srv = final_saw_child_report.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let step_ctr = parent_step_srv.clone();
                let child_done = child_finished_srv.clone();
                let local_before_done = local_tool_flag_srv.clone();
                let saw_report = final_saw_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let mut expected_total: Option<usize> = None;
                    loop {
                        let Ok(n) = socket.read(&mut chunk).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if expected_total.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                let header_str = String::from_utf8_lossy(&raw[..pos]);
                                let content_len = header_str
                                    .lines()
                                    .find_map(|line| {
                                        let (k, v) = line.split_once(':')?;
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            v.trim().parse::<usize>().ok()
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(0);
                                expected_total = Some(pos + 4 + content_len);
                            }
                        }
                        if let Some(total) = expected_total {
                            if raw.len() >= total {
                                break;
                            }
                        }
                    }
                    let req_text = String::from_utf8_lossy(&raw).to_string();

                    let is_child = !req_text.contains("主控任务入口") && req_text.contains("后台查后端日志");
                    let body = if is_child {
                        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                        child_done.store(true, Ordering::SeqCst);
                        "data: {\"choices\":[{\"delta\":{\"content\":\"后端根因：连接池超时\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
                    } else {
                        let step = step_ctr.fetch_add(1, Ordering::SeqCst);
                        match step {
                            0 => {
                                // Step 0: dispatch async subagent (default background=true)
                                let tc_json = serde_json::json!({
                                    "choices": [{
                                        "delta": {
                                            "tool_calls": [{
                                                "index": 0,
                                                "id": "call_bg_1",
                                                "type": "function",
                                                "function": {
                                                    "name": "subagent_spawn",
                                                    "arguments": "{\"name\":\"后端排查\",\"task\":\"后台查后端日志\",\"read_only\":true}"
                                                }
                                            }]
                                        },
                                        "finish_reason": "tool_calls"
                                    }]
                                });
                                format!("data: {tc_json}\n\ndata: [DONE]\n\n")
                            }
                            1 => {
                                // Step 1: parent immediately runs local read_file BEFORE child finishes!
                                if !child_done.load(Ordering::SeqCst) {
                                    local_before_done.store(true, Ordering::SeqCst);
                                }
                                let tc_json = serde_json::json!({
                                    "choices": [{
                                        "delta": {
                                            "tool_calls": [{
                                                "index": 0,
                                                "id": "call_local_read",
                                                "type": "function",
                                                "function": {
                                                    "name": "read_file",
                                                    "arguments": "{\"path\":\"local.txt\"}"
                                                }
                                            }]
                                        },
                                        "finish_reason": "tool_calls"
                                    }]
                                });
                                format!("data: {tc_json}\n\ndata: [DONE]\n\n")
                            }
                            2 => {
                                // Step 2: parent has finished local work and yields silently while child still runs
                                "data: {\"choices\":[{\"delta\":{\"content\":\"本地文件已读完，等后台子助手回报。\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
                            }
                            _ => {
                                // Step 3: woken up after child finishes — must see child's report in messages!
                                if req_text.contains("后端根因：连接池超时") {
                                    saw_report.store(true, Ordering::SeqCst);
                                }
                                "data: {\"choices\":[{\"delta\":{\"content\":\"已结合本地与后台子助手结论完成收尾。\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
                            }
                        }
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        fs::write(ws_dir.path().join("local.txt"), "local frontend button fix").unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("async-ws")).unwrap();
        let model = store
            .upsert_model(wuming_store::UpsertModelInput {
                name: "mock-async".into(),
                provider: wuming_protocol::ProviderKind::OpenAiCompatible,
                base_url: format!("http://{addr}/v1"),
                model_id: "mock-async".into(),
                api_key: Some("sk-test".into()),
                context_window: 128_000,
                max_output_tokens: 1024,
                set_default: true,
            })
            .unwrap();
        let parent = store
            .create_session(
                &ws.id,
                Some("异步主对话"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        let orch = Orchestrator::new(store.clone());
        let mut rx = orch.subscribe();
        let waiting_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiting_seen_task = waiting_seen.clone();
        let evt_task = tokio::spawn(async move {
            while let Ok(evt) = rx.recv().await {
                if let SessionEvent::WaitingForSubagents { active_count, .. } = evt {
                    if active_count > 0 {
                        waiting_seen_task.store(true, Ordering::SeqCst);
                    }
                }
            }
        });

        let run = orch.run_turn(&parent.id, "主控任务入口").await.unwrap();
        evt_task.abort();
        server.abort();

        assert_eq!(run.status, RunStatus::Completed);
        assert!(
            local_tool_ran_before_child_done.load(Ordering::SeqCst),
            "parent must proceed to local tool work BEFORE background subagent finishes"
        );
        assert!(
            waiting_seen.load(Ordering::SeqCst),
            "parent must emit WaitingForSubagents when parked silently waiting for background child"
        );
        assert!(
            final_saw_child_report.load(Ordering::SeqCst),
            "woken parent round must receive the background subagent's report"
        );

        let items = store.list_transcript(&parent.id).unwrap();
        let report_item = items
            .iter()
            .find(|i| i.tool_name.as_deref() == Some("subagent_report"))
            .expect("persisted subagent_report item");
        assert!(!report_item.is_error);
        assert!(report_item.content.contains("后端根因：连接池超时"));
        let meta: Value = serde_json::from_str(
            report_item
                .prompt_context
                .as_deref()
                .expect("structured report metadata in prompt_context"),
        )
        .unwrap();
        assert_eq!(meta["name"], "后端排查");
        assert_eq!(meta["status"], "completed");
        assert_eq!(meta["readOnly"], true);
    }

    #[tokio::test]
    async fn async_subagent_first_completed_wakes_parent_and_write_paths_serialize() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let parent_step = Arc::new(AtomicU64::new(0));
        let parent_step_srv = parent_step.clone();
        let overlap_in_flight = Arc::new(AtomicU64::new(0));
        let overlap_max = Arc::new(AtomicU64::new(0));
        let overlap_in_flight_srv = overlap_in_flight.clone();
        let overlap_max_srv = overlap_max.clone();
        let slow_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let slow_done_srv = slow_done.clone();
        let woke_before_slow_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let woke_before_slow_srv = woke_before_slow_done.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let step_ctr = parent_step_srv.clone();
                let in_flight = overlap_in_flight_srv.clone();
                let max_conc = overlap_max_srv.clone();
                let slow_done = slow_done_srv.clone();
                let woke_early = woke_before_slow_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let mut expected_total: Option<usize> = None;
                    loop {
                        let Ok(n) = socket.read(&mut chunk).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if expected_total.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                let header_str = String::from_utf8_lossy(&raw[..pos]);
                                let content_len = header_str
                                    .lines()
                                    .find_map(|line| {
                                        let (k, v) = line.split_once(':')?;
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            v.trim().parse::<usize>().ok()
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(0);
                                expected_total = Some(pos + 4 + content_len);
                            }
                        }
                        if let Some(total) = expected_total {
                            if raw.len() >= total {
                                break;
                            }
                        }
                    }
                    let req_text = String::from_utf8_lossy(&raw).to_string();

                    let is_fast = !req_text.contains("测试先到先醒与写范围串行") && req_text.contains("快写任务");
                    let is_slow = !req_text.contains("测试先到先醒与写范围串行") && req_text.contains("慢写任务");
                    let body = if is_fast || is_slow {
                        let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        let mut prev = max_conc.load(Ordering::SeqCst);
                        while active > prev {
                            match max_conc.compare_exchange(
                                prev,
                                active,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ) {
                                Ok(_) => break,
                                Err(p) => prev = p,
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(if is_fast { 150 } else { 320 })).await;
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        if is_slow {
                            slow_done.store(true, Ordering::SeqCst);
                        }
                        let msg = if is_fast { "快写已完成" } else { "慢写已完成" };
                        format!(
                            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{msg}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                        )
                    } else {
                        let step = step_ctr.fetch_add(1, Ordering::SeqCst);
                        match step {
                            0 => {
                                // Dispatch two overlapping write_paths background subagents
                                let tc_json = serde_json::json!({
                                    "choices": [{
                                        "delta": {
                                            "tool_calls": [
                                                {
                                                    "index": 0,
                                                    "id": "call_w_1",
                                                    "type": "function",
                                                    "function": {
                                                        "name": "subagent_spawn",
                                                        "arguments": "{\"name\":\"写手A\",\"task\":\"快写任务\",\"write_paths\":[\"src/auth\"]}"
                                                    }
                                                },
                                                {
                                                    "index": 1,
                                                    "id": "call_w_2",
                                                    "type": "function",
                                                    "function": {
                                                        "name": "subagent_spawn",
                                                        "arguments": "{\"name\":\"写手B\",\"task\":\"慢写任务\",\"write_paths\":[\"src/auth/login.rs\"]}"
                                                    }
                                                }
                                            ]
                                        },
                                        "finish_reason": "tool_calls"
                                    }]
                                });
                                format!("data: {tc_json}\n\ndata: [DONE]\n\n")
                            }
                            1 => {
                                // Immediately yield to wait for first completion
                                "data: {\"choices\":[{\"delta\":{\"content\":\"等待子助手依次回报\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
                            }
                            2 => {
                                // Woke up right after fast finished while slow is STILL running!
                                if !slow_done.load(Ordering::SeqCst) && req_text.contains("快写已完成") {
                                    woke_early.store(true, Ordering::SeqCst);
                                }
                                "data: {\"choices\":[{\"delta\":{\"content\":\"已先收到写手A结果，继续等写手B\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
                            }
                            _ => {
                                "data: {\"choices\":[{\"delta\":{\"content\":\"写手A与写手B全部汇总完毕\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
                            }
                        }
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });

        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("scope-ws")).unwrap();
        let model = store
            .upsert_model(wuming_store::UpsertModelInput {
                name: "mock-scope".into(),
                provider: wuming_protocol::ProviderKind::OpenAiCompatible,
                base_url: format!("http://{addr}/v1"),
                model_id: "mock-scope".into(),
                api_key: Some("sk-test".into()),
                context_window: 128_000,
                max_output_tokens: 1024,
                set_default: true,
            })
            .unwrap();
        let parent = store
            .create_session(
                &ws.id,
                Some("写范围主对话"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        let orch = Orchestrator::new(store.clone());

        let run = orch
            .run_turn(&parent.id, "测试先到先醒与写范围串行")
            .await
            .unwrap();
        server.abort();

        assert_eq!(run.status, RunStatus::Completed);
        assert_eq!(
            overlap_max.load(Ordering::SeqCst),
            1,
            "overlapping write_paths must serialize (max concurrent == 1)"
        );
        assert!(
            woke_before_slow_done.load(Ordering::SeqCst),
            "parent must wake immediately upon first child completion before slower child finishes"
        );
    }

    #[tokio::test]
    async fn async_subagent_parent_abort_cascades_and_descendant_approvals_bubble_up() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("appr-ws")).unwrap();
        let model = store.get_default_model().unwrap();
        let parent = store
            .create_session(
                &ws.id,
                Some("主对话"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::OnRisk,
            )
            .unwrap();
        let child = store
            .create_child_session(&parent.id, "高危排查子助手", None)
            .unwrap();
        let grandchild = store
            .create_child_session(&child.id, "二级子助手", None)
            .unwrap();
        let run = store.create_run(&grandchild.id).unwrap();
        let appr = store
            .create_approval(
                &grandchild.id,
                &run.id,
                "exec",
                "执行命令 cargo test",
                &json!({"command": "cargo test"}),
            )
            .unwrap();

        let orch = Orchestrator::new(store.clone());
        assert!(orch.is_descendant_of(&grandchild.id, &parent.id));
        assert_eq!(orch.ancestor_session_ids(&grandchild.id), vec![child.id.clone(), parent.id.clone()]);

        let bubbled = orch.list_descendant_pending_approvals(&parent.id);
        assert_eq!(bubbled.len(), 1);
        assert_eq!(bubbled[0].0, "二级子助手");
        assert_eq!(bubbled[0].1.id, appr.id);

        // Register a queued background subagent entry and verify cancel_session_cascade cancels it cleanly
        let child_tok = CancellationToken::new();
        {
            let mut reg = orch.bg_subagents.lock().unwrap();
            reg.insert(
                child.id.clone(),
                workflows::BgSubagentRuntimeEntry {
                    child_session_id: child.id.clone(),
                    parent_session_id: parent.id.clone(),
                    name: "高危排查子助手".into(),
                    status: workflows::BgSubagentStatus::Queued,
                    started_at: Utc::now().timestamp_millis(),
                    cancel: child_tok.clone(),
                },
            );
        }
        assert_eq!(orch.bg_subagent_status(&child.id), Some("queued"));
        let cancelled = orch.cancel_session_cascade(&parent.id);
        assert!(cancelled >= 1);
        assert!(child_tok.is_cancelled());
    }
}
