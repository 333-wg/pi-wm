use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;
use wuming_protocol::{
    AgentTeamMember, AgentTeamMessage, AgentTeamRecord, AgentTeamTask, AgentTemplate,
    AgentTemplateTools, ApprovalRequest, ApprovalStatus, AutomationRecord, AutomationRunRecord,
    CacheUsageEvidence, CompactionState, ContextUsageState, CustomModelServiceRecord,
    DirectoryAttachmentRecord, EvaluationDatasetRecord, GoalPlanStep, GoalRecord, GoalStatus,
    MediaModelRecord, MemoryLifecycle, ModelRef, OfficialCredential, PersistentAgentTeam,
    PhoneDeviceRecord, PromptCacheDiagnostic, QueuedFollowUpRecord, RunRecord,
    RunStatus, SandboxPolicy, SessionMemory, SessionRecord, TeamMemberTemplate, ThinkingLevel,
    TokenUsage, TrajectoryEvent, UsageRequestRecord, UserAutonomySettings, UserMemoryRecord,
    is_official_provider,
};

use crate::{crypto, parse_dt, Store, StoreError};

#[derive(Debug, Default, Clone)]
pub struct ChildSessionOptions {
    pub budget_usd: Option<f64>,
    pub model_profile_id: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
    pub sandbox_policy: Option<SandboxPolicy>,
    pub source_tool_call_id: Option<String>,
}

fn sandbox_rank(policy: SandboxPolicy) -> u8 {
    match policy {
        SandboxPolicy::ReadOnly => 0,
        SandboxPolicy::WorkspaceWrite => 1,
        SandboxPolicy::Unrestricted => 2,
    }
}

fn clamp_child_sandbox(parent: SandboxPolicy, requested: SandboxPolicy) -> SandboxPolicy {
    if sandbox_rank(requested) <= sandbox_rank(parent) {
        requested
    } else {
        parent
    }
}

fn default_child_thinking_level(parent: ThinkingLevel) -> ThinkingLevel {
    match parent {
        ThinkingLevel::Max | ThinkingLevel::XHigh => ThinkingLevel::High,
        other => other,
    }
}

pub fn init_extended_schema(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS session_memories (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES sessions(id),
            trigger TEXT NOT NULL,
            summary TEXT,
            digest TEXT NOT NULL,
            source_revision INTEGER NOT NULL,
            first_seq INTEGER NOT NULL,
            last_seq INTEGER NOT NULL,
            lifecycle TEXT NOT NULL DEFAULT 'active',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS goals (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES sessions(id),
            workspace_id TEXT NOT NULL REFERENCES workspaces(id),
            title TEXT NOT NULL,
            objective TEXT NOT NULL,
            success_criteria_json TEXT NOT NULL DEFAULT '[]',
            max_rounds INTEGER NOT NULL DEFAULT 3,
            current_round INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'pending',
            plan_steps_json TEXT NOT NULL DEFAULT '[]',
            result_summary TEXT,
            worker_session_id TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS automations (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES sessions(id),
            workspace_id TEXT NOT NULL REFERENCES workspaces(id),
            name TEXT NOT NULL,
            objective TEXT NOT NULL,
            interval_minutes INTEGER,
            next_run_at TEXT,
            paused INTEGER NOT NULL DEFAULT 0,
            run_count INTEGER NOT NULL DEFAULT 0,
            last_run_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS team_templates (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            role TEXT NOT NULL,
            system_prompt TEXT NOT NULL,
            model_profile_id TEXT,
            sandbox_policy TEXT NOT NULL DEFAULT 'workspace_write',
            created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS agent_teams (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL REFERENCES workspaces(id),
            name TEXT NOT NULL,
            goal TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'active',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS agent_team_members (
            id TEXT PRIMARY KEY,
            team_id TEXT NOT NULL REFERENCES agent_teams(id),
            name TEXT NOT NULL,
            role TEXT NOT NULL,
            session_id TEXT NOT NULL REFERENCES sessions(id),
            status TEXT NOT NULL DEFAULT 'idle',
            created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS agent_team_tasks (
            id TEXT PRIMARY KEY,
            team_id TEXT NOT NULL REFERENCES agent_teams(id),
            title TEXT NOT NULL,
            description TEXT NOT NULL,
            assignee_member_id TEXT,
            depends_on_json TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL DEFAULT 'pending',
            result_summary TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS agent_team_messages (
            id TEXT PRIMARY KEY,
            team_id TEXT NOT NULL REFERENCES agent_teams(id),
            from_member TEXT NOT NULL,
            to_member TEXT,
            body TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS trajectory_events (
            id TEXT PRIMARY KEY,
            run_id TEXT NOT NULL REFERENCES runs(id),
            seq INTEGER NOT NULL,
            kind TEXT NOT NULL,
            summary_json TEXT NOT NULL,
            prev_digest TEXT NOT NULL,
            event_digest TEXT NOT NULL,
            created_at TEXT NOT NULL,
            UNIQUE(run_id, seq)
        );

        CREATE TABLE IF NOT EXISTS phone_devices (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            token_hash TEXT NOT NULL UNIQUE,
            full_chat_enabled INTEGER NOT NULL DEFAULT 0,
            paired_at TEXT NOT NULL,
            revoked INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS idempotency_keys (
            key TEXT PRIMARY KEY,
            command_hash TEXT NOT NULL,
            response_json TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS custom_model_services (
            provider TEXT PRIMARY KEY,
            base_url TEXT NOT NULL,
            api TEXT NOT NULL,
            encrypted_api_key TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS official_accounts (
            provider TEXT PRIMARY KEY,
            encrypted_payload TEXT NOT NULL,
            expires_at INTEGER NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS media_models (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            provider TEXT NOT NULL,
            base_url TEXT NOT NULL,
            model_id TEXT NOT NULL,
            models_json TEXT NOT NULL DEFAULT '[]',
            encrypted_api_key TEXT NOT NULL,
            encrypted_api_secret TEXT,
            protocol TEXT,
            reference_format TEXT,
            is_default INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE(kind, provider, model_id)
        );

        CREATE TABLE IF NOT EXISTS evaluation_datasets (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
            name TEXT NOT NULL,
            graders_json TEXT NOT NULL DEFAULT '[]',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS run_evaluations (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
            run_id TEXT NOT NULL,
            workspace_id TEXT NOT NULL,
            dataset_id TEXT,
            name TEXT NOT NULL,
            report_json TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS run_attestations (
            id TEXT PRIMARY KEY,
            evaluation_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            run_id TEXT NOT NULL,
            attestation_json TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS automation_runs (
            id TEXT PRIMARY KEY,
            automation_id TEXT NOT NULL REFERENCES automations(id) ON DELETE CASCADE,
            session_id TEXT NOT NULL,
            trigger_kind TEXT NOT NULL DEFAULT 'scheduled',
            status TEXT NOT NULL DEFAULT 'running',
            summary TEXT,
            error_message TEXT,
            input_tokens INTEGER NOT NULL DEFAULT 0,
            output_tokens INTEGER NOT NULL DEFAULT 0,
            scheduled_for TEXT NOT NULL,
            started_at TEXT NOT NULL,
            finished_at TEXT
        );

        CREATE TABLE IF NOT EXISTS directory_attachments (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
            path TEXT NOT NULL,
            name TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS queued_followups (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
            mode TEXT NOT NULL DEFAULT 'follow_up',
            content_json TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS session_usage_requests (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
            run_id TEXT,
            model_provider TEXT NOT NULL,
            model_id TEXT NOT NULL,
            input_tokens INTEGER NOT NULL DEFAULT 0,
            output_tokens INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens INTEGER NOT NULL DEFAULT 0,
            cache_write_tokens INTEGER NOT NULL DEFAULT 0,
            started_at INTEGER,
            finished_at INTEGER,
            first_content_at INTEGER,
            cache_diagnostic_json TEXT,
            cache_usage_evidence_json TEXT,
            purpose TEXT NOT NULL DEFAULT 'inference',
            data_source TEXT NOT NULL DEFAULT 'provider',
            status TEXT NOT NULL DEFAULT 'complete',
            created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS persistent_agent_teams (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL UNIQUE,
            workspace_id TEXT NOT NULL,
            launch_id TEXT,
            state_json TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS persistent_agent_team_history (
            team_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            state_json TEXT NOT NULL,
            PRIMARY KEY(team_id, revision)
        );

        CREATE TABLE IF NOT EXISTS persistent_agent_team_actions (
            team_id TEXT NOT NULL,
            action_id TEXT NOT NULL,
            result_json TEXT NOT NULL,
            PRIMARY KEY(team_id, action_id)
        );

        CREATE TABLE IF NOT EXISTS user_memories (
            id TEXT PRIMARY KEY,
            scope TEXT NOT NULL DEFAULT 'global',
            workspace_id TEXT,
            category TEXT NOT NULL DEFAULT 'preference',
            title TEXT NOT NULL,
            content TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            source TEXT NOT NULL DEFAULT 'user',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_memories_session ON session_memories(session_id, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_user_memories_scope ON user_memories(scope, workspace_id, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_goals_workspace ON goals(workspace_id, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_automations_due ON automations(paused, next_run_at);
        CREATE INDEX IF NOT EXISTS idx_trajectory_run ON trajectory_events(run_id, seq ASC);
        CREATE INDEX IF NOT EXISTS idx_usage_requests_session ON session_usage_requests(session_id, created_at ASC);
        CREATE INDEX IF NOT EXISTS idx_persistent_teams_ws ON persistent_agent_teams(workspace_id, updated_at DESC);
        ",
    )?;

    // Safe additive migrations AFTER table creation so both fresh and upgraded DBs get every column.
    for alter in [
        "ALTER TABLE sessions ADD COLUMN thinking_level TEXT NOT NULL DEFAULT 'off'",
        "ALTER TABLE sessions ADD COLUMN parent_session_id TEXT",
        "ALTER TABLE sessions ADD COLUMN source_tool_call_id TEXT",
        "ALTER TABLE sessions ADD COLUMN depth INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE sessions ADD COLUMN budget_usd REAL",
        "ALTER TABLE sessions ADD COLUMN spent_usd REAL NOT NULL DEFAULT 0.0",
        "ALTER TABLE sessions ADD COLUMN total_cache_read_tokens INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE sessions ADD COLUMN total_cache_write_tokens INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE sessions ADD COLUMN context_usage_json TEXT",
        "ALTER TABLE sessions ADD COLUMN compaction_first_kept_seq INTEGER",
        "ALTER TABLE sessions ADD COLUMN compaction_summary TEXT",
        "ALTER TABLE sessions ADD COLUMN title_source TEXT NOT NULL DEFAULT 'default'",
        "ALTER TABLE models ADD COLUMN model_kind TEXT NOT NULL DEFAULT 'chat'",
        "ALTER TABLE models ADD COLUMN context_mode TEXT",
        "ALTER TABLE models ADD COLUMN thinking_override_json TEXT",
        "ALTER TABLE models ADD COLUMN display_name TEXT",
        "ALTER TABLE custom_model_services ADD COLUMN display_name TEXT",
        "ALTER TABLE custom_model_services ADD COLUMN preset_id TEXT",
        "ALTER TABLE automations ADD COLUMN schedule_json TEXT",
        "ALTER TABLE automations ADD COLUMN execution_json TEXT",
        "ALTER TABLE team_templates ADD COLUMN scope TEXT NOT NULL DEFAULT 'user'",
        "ALTER TABLE team_templates ADD COLUMN color TEXT NOT NULL DEFAULT 'green'",
        "ALTER TABLE team_templates ADD COLUMN tools_json TEXT NOT NULL DEFAULT '{\"mode\":\"all\"}'",
        "ALTER TABLE team_templates ADD COLUMN thinking_level TEXT",
        "ALTER TABLE team_templates ADD COLUMN revision INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE team_templates ADD COLUMN updated_at TEXT",
        "ALTER TABLE team_templates ADD COLUMN workspace_id TEXT",
        "ALTER TABLE agent_teams ADD COLUMN model_policy_json TEXT",
        "ALTER TABLE transcript_items ADD COLUMN reasoning_signature TEXT",
        "ALTER TABLE transcript_items ADD COLUMN prompt_context TEXT",
    ] {
        let _ = conn.execute(alter, []);
    }

    Ok(())
}

impl Store {
    // ---- Extended Session Operations ----

    pub fn set_session_archived(
        &self,
        session_id: &str,
        archived: bool,
    ) -> Result<SessionRecord, StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE sessions SET archived = ?1, updated_at = ?2 WHERE id = ?3",
            params![if archived { 1 } else { 0 }, now, session_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {session_id}")));
        }
        drop(conn);
        self.get_session(session_id)
    }

    pub fn update_session_thinking(
        &self,
        session_id: &str,
        level: ThinkingLevel,
    ) -> Result<SessionRecord, StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE sessions SET thinking_level = ?1, updated_at = ?2 WHERE id = ?3",
            params![level.as_str(), now, session_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {session_id}")));
        }
        drop(conn);
        self.get_session(session_id)
    }

    pub fn set_session_budget(
        &self,
        session_id: &str,
        budget_usd: Option<f64>,
    ) -> Result<SessionRecord, StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE sessions SET budget_usd = ?1, updated_at = ?2 WHERE id = ?3",
            params![budget_usd, now, session_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {session_id}")));
        }
        drop(conn);
        self.get_session(session_id)
    }

    pub fn fork_session(
        &self,
        source_session_id: &str,
        new_title: Option<&str>,
        up_to_seq: Option<i64>,
    ) -> Result<SessionRecord, StoreError> {
        let src = self.get_session(source_session_id)?;
        let title = match new_title.map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => Some(explicit.to_string()),
            None if crate::is_default_session_title(&src.title) => None,
            None => Some(format!("{} (分支)", src.title)),
        };

        let forked = self.create_session(
            &src.workspace_id,
            title.as_deref(),
            &src.model_profile_id,
            src.sandbox_policy,
            src.approval_policy,
        )?;
        self.update_session_thinking(&forked.id, src.thinking_level)?;

        let items = self.list_transcript(&src.id)?;
        let mut last_copied_seq = 0i64;
        for item in items {
            if let Some(limit) = up_to_seq {
                if item.seq > limit {
                    break;
                }
            }
            last_copied_seq = item.seq;
            self.append_transcript_item(crate::NewTranscriptItem {
                session_id: forked.id.clone(),
                run_id: None,
                role: item.role,
                content: item.content,
                prompt_context: item.prompt_context,
                reasoning: item.reasoning,
                reasoning_signature: item.reasoning_signature,
                tool_calls: item.tool_calls,
                tool_call_id: item.tool_call_id,
                tool_name: item.tool_name,
                is_error: item.is_error,
                artifact_id: item.artifact_id,
            })?;
        }
        let comp = self.get_session_compaction_state(&src.id);
        if let (Some(kept), Some(summary)) = (comp.first_kept_seq, comp.summary) {
            if up_to_seq.map(|limit| limit >= kept || last_copied_seq >= kept).unwrap_or(true) {
                let _ = self.set_session_compaction_state(&forked.id, Some(kept), Some(&summary));
            }
        }
        if up_to_seq.is_none() {
            if let Some(cu) = self.get_session_context_usage(&src.id) {
                let _ = self.set_session_context_usage(&forked.id, Some(&cu));
            }
        }
        self.get_session(&forked.id)
    }

    pub fn search_sessions(
        &self,
        workspace_id: Option<&str>,
        query: &str,
        archived: bool,
    ) -> Result<Vec<SessionRecord>, StoreError> {
        let q = query.trim().to_lowercase();
        let all = self.list_sessions(workspace_id, true)?;
        Ok(all
            .into_iter()
            .filter(|s| s.archived == archived && s.parent_session_id.is_none())
            .filter(|s| {
                q.is_empty()
                    || s.title.to_lowercase().contains(&q)
                    || s.id.to_lowercase().contains(&q)
            })
            .collect())
    }

    pub fn create_child_session(
        &self,
        parent_session_id: &str,
        title: &str,
        budget_usd: Option<f64>,
    ) -> Result<SessionRecord, StoreError> {
        self.create_child_session_with_options(
            parent_session_id,
            title,
            ChildSessionOptions {
                budget_usd,
                ..Default::default()
            },
        )
    }

    pub fn create_child_session_with_options(
        &self,
        parent_session_id: &str,
        title: &str,
        opts: ChildSessionOptions,
    ) -> Result<SessionRecord, StoreError> {
        let parent = self.get_session(parent_session_id)?;
        if parent.depth >= 3 {
            return Err(StoreError::InvalidState(
                "maximum subagent nesting depth (3) reached".into(),
            ));
        }
        let model_profile_id = opts
            .model_profile_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&parent.model_profile_id);
        let sandbox_policy = match opts.sandbox_policy {
            Some(requested) => clamp_child_sandbox(parent.sandbox_policy, requested),
            None => parent.sandbox_policy,
        };
        let thinking_level = opts
            .thinking_level
            .unwrap_or_else(|| default_child_thinking_level(parent.thinking_level));
        let child = self.create_session(
            &parent.workspace_id,
            Some(title),
            model_profile_id,
            sandbox_policy,
            parent.approval_policy,
        )?;
        let effective_budget = match (parent.budget_usd, opts.budget_usd) {
            (Some(p), Some(c)) => Some(p.min(c)),
            (Some(p), None) => Some((p - parent.spent_usd).max(0.0)),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        };
        let source_tool_call_id = opts
            .source_tool_call_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions
             SET parent_session_id = ?1, depth = ?2, thinking_level = ?3, budget_usd = ?4, source_tool_call_id = ?5
             WHERE id = ?6",
            params![
                parent.id,
                parent.depth + 1,
                thinking_level.as_str(),
                effective_budget,
                source_tool_call_id,
                child.id
            ],
        )?;
        drop(conn);
        self.get_session(&child.id)
    }

    pub fn update_session_runtime_overrides(
        &self,
        session_id: &str,
        model_profile_id: Option<&str>,
        thinking_level: Option<ThinkingLevel>,
        sandbox_policy: Option<SandboxPolicy>,
    ) -> Result<SessionRecord, StoreError> {
        let current = self.get_session(session_id)?;
        let next_model = model_profile_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&current.model_profile_id);
        let next_thinking = thinking_level.unwrap_or(current.thinking_level);
        let next_sandbox = match sandbox_policy {
            Some(requested) => clamp_child_sandbox(current.sandbox_policy, requested),
            None => current.sandbox_policy,
        };
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions
             SET model_profile_id = ?1, thinking_level = ?2, sandbox_policy = ?3, updated_at = ?4
             WHERE id = ?5",
            params![
                next_model,
                next_thinking.as_str(),
                next_sandbox.as_str(),
                now,
                session_id
            ],
        )?;
        drop(conn);
        self.get_session(session_id)
    }

    pub fn first_user_prompt(&self, session_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT content FROM transcript_items
             WHERE session_id = ?1 AND role = 'user'
             ORDER BY seq ASC LIMIT 1",
            params![session_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn list_child_sessions(&self, parent_session_id: &str) -> Result<Vec<SessionRecord>, StoreError> {
        let all = self.list_sessions(None, true)?;
        Ok(all
            .into_iter()
            .filter(|s| s.parent_session_id.as_deref() == Some(parent_session_id))
            .collect())
    }

    // ---- Compaction Memories ----

    pub fn save_memory(
        &self,
        session_id: &str,
        trigger: &str,
        summary: &str,
        digest: &str,
        source_revision: i64,
        first_seq: i64,
        last_seq: i64,
    ) -> Result<SessionMemory, StoreError> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let mem = SessionMemory {
            id: format!("mem_{}", Uuid::new_v4().simple()),
            session_id: session_id.to_string(),
            trigger: trigger.to_string(),
            summary: Some(summary.to_string()),
            digest: digest.to_string(),
            source_revision,
            first_seq,
            last_seq,
            lifecycle: MemoryLifecycle::Active,
            created_at: now,
            updated_at: now,
        };
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        // Supersede older active (non-retained) memories covered by this revision
        tx.execute(
            "UPDATE session_memories
             SET lifecycle = 'superseded', updated_at = ?1
             WHERE session_id = ?2 AND lifecycle = 'active' AND source_revision <= ?3",
            params![now_str, session_id, source_revision],
        )?;
        tx.execute(
            "INSERT INTO session_memories (
                id, session_id, trigger, summary, digest, source_revision,
                first_seq, last_seq, lifecycle, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'active', ?9, ?10)",
            params![
                mem.id,
                mem.session_id,
                mem.trigger,
                mem.summary,
                mem.digest,
                mem.source_revision,
                mem.first_seq,
                mem.last_seq,
                now_str,
                now_str
            ],
        )?;
        tx.commit()?;
        Ok(mem)
    }

    pub fn list_memories(
        &self,
        session_id: &str,
        include_all: bool,
    ) -> Result<Vec<SessionMemory>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let sql = if include_all {
            "SELECT id, session_id, trigger, summary, digest, source_revision, first_seq, last_seq, lifecycle, created_at, updated_at
             FROM session_memories WHERE session_id = ?1
             ORDER BY CASE lifecycle WHEN 'retained' THEN 0 WHEN 'active' THEN 1 ELSE 2 END, created_at DESC
             LIMIT 50"
        } else {
            "SELECT id, session_id, trigger, summary, digest, source_revision, first_seq, last_seq, lifecycle, created_at, updated_at
             FROM session_memories WHERE session_id = ?1 AND lifecycle IN ('active', 'retained')
             ORDER BY CASE lifecycle WHEN 'retained' THEN 0 ELSE 1 END, created_at DESC
             LIMIT 20"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt
            .query_map(params![session_id], row_to_memory)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn manage_memory(
        &self,
        memory_id: &str,
        action: &str,
    ) -> Result<SessionMemory, StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        match action {
            "promote" => {
                conn.execute(
                    "UPDATE session_memories SET lifecycle = 'retained', updated_at = ?1
                     WHERE id = ?2 AND lifecycle != 'forgotten'",
                    params![now, memory_id],
                )?;
            }
            "release" => {
                conn.execute(
                    "UPDATE session_memories SET lifecycle = 'active', updated_at = ?1
                     WHERE id = ?2 AND lifecycle = 'retained'",
                    params![now, memory_id],
                )?;
            }
            "forget" => {
                // Physically clear body while keeping body-free tombstone for audit
                conn.execute(
                    "UPDATE session_memories SET summary = NULL, lifecycle = 'forgotten', updated_at = ?1
                     WHERE id = ?2",
                    params![now, memory_id],
                )?;
            }
            other => {
                return Err(StoreError::InvalidState(format!(
                    "unsupported memory action: {other}"
                )))
            }
        }
        conn.query_row(
            "SELECT id, session_id, trigger, summary, digest, source_revision, first_seq, last_seq, lifecycle, created_at, updated_at
             FROM session_memories WHERE id = ?1",
            params![memory_id],
            row_to_memory,
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("memory {memory_id}")))
    }

    // ---- Goals ----

    pub fn create_goal(
        &self,
        session_id: &str,
        workspace_id: &str,
        title: &str,
        objective: &str,
        success_criteria: Vec<String>,
        max_rounds: u32,
        plan_steps: Vec<GoalPlanStep>,
    ) -> Result<GoalRecord, StoreError> {
        validate_plan_dag(&plan_steps)?;
        let now = Utc::now();
        let goal = GoalRecord {
            id: format!("goal_{}", Uuid::new_v4().simple()),
            session_id: session_id.to_string(),
            workspace_id: workspace_id.to_string(),
            title: title.trim().to_string(),
            objective: objective.trim().to_string(),
            success_criteria,
            max_rounds: max_rounds.clamp(1, 5),
            current_round: 0,
            status: GoalStatus::Pending,
            plan_steps,
            result_summary: None,
            worker_session_id: None,
            created_at: now,
            updated_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO goals (
                id, session_id, workspace_id, title, objective,
                success_criteria_json, max_rounds, current_round, status,
                plan_steps_json, result_summary, worker_session_id, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 'pending', ?8, NULL, NULL, ?9, ?10)",
            params![
                goal.id,
                goal.session_id,
                goal.workspace_id,
                goal.title,
                goal.objective,
                serde_json::to_string(&goal.success_criteria)?,
                goal.max_rounds,
                serde_json::to_string(&goal.plan_steps)?,
                goal.created_at.to_rfc3339(),
                goal.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(goal)
    }

    pub fn get_goal(&self, id: &str) -> Result<GoalRecord, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, session_id, workspace_id, title, objective, success_criteria_json,
                    max_rounds, current_round, status, plan_steps_json, result_summary,
                    worker_session_id, created_at, updated_at
             FROM goals WHERE id = ?1",
            params![id],
            row_to_goal,
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("goal {id}")))
    }

    pub fn list_goals(&self, workspace_id: Option<&str>) -> Result<Vec<GoalRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        if let Some(ws) = workspace_id {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, workspace_id, title, objective, success_criteria_json,
                        max_rounds, current_round, status, plan_steps_json, result_summary,
                        worker_session_id, created_at, updated_at
                 FROM goals WHERE workspace_id = ?1 ORDER BY created_at DESC",
            )?;
            for item in stmt.query_map(params![ws], row_to_goal)? {
                out.push(item?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, workspace_id, title, objective, success_criteria_json,
                        max_rounds, current_round, status, plan_steps_json, result_summary,
                        worker_session_id, created_at, updated_at
                 FROM goals ORDER BY created_at DESC",
            )?;
            for item in stmt.query_map([], row_to_goal)? {
                out.push(item?);
            }
        }
        Ok(out)
    }

    pub fn update_goal(
        &self,
        goal_id: &str,
        status: GoalStatus,
        current_round: u32,
        worker_session_id: Option<&str>,
        result_summary: Option<&str>,
    ) -> Result<GoalRecord, StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE goals
             SET status = ?1, current_round = ?2,
                 worker_session_id = COALESCE(?3, worker_session_id),
                 result_summary = COALESCE(?4, result_summary),
                 updated_at = ?5
             WHERE id = ?6",
            params![
                status.as_str(),
                current_round,
                worker_session_id,
                result_summary,
                now,
                goal_id
            ],
        )?;
        drop(conn);
        self.get_goal(goal_id)
    }

    // ---- Automations ----

    pub fn create_automation(
        &self,
        session_id: &str,
        workspace_id: &str,
        name: &str,
        objective: &str,
        interval_minutes: Option<u32>,
        first_run_at: DateTime<Utc>,
    ) -> Result<AutomationRecord, StoreError> {
        let now = Utc::now();
        let rec = AutomationRecord {
            id: format!("auto_{}", Uuid::new_v4().simple()),
            session_id: session_id.to_string(),
            workspace_id: workspace_id.to_string(),
            name: name.trim().to_string(),
            objective: objective.trim().to_string(),
            interval_minutes,
            next_run_at: Some(first_run_at),
            paused: false,
            run_count: 0,
            last_run_at: None,
            created_at: now,
            updated_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO automations (
                id, session_id, workspace_id, name, objective,
                interval_minutes, next_run_at, paused, run_count,
                last_run_at, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, NULL, ?8, ?9)",
            params![
                rec.id,
                rec.session_id,
                rec.workspace_id,
                rec.name,
                rec.objective,
                rec.interval_minutes,
                rec.next_run_at.map(|t| t.to_rfc3339()),
                rec.created_at.to_rfc3339(),
                rec.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(rec)
    }

    pub fn list_automations(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<AutomationRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        if let Some(ws) = workspace_id {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, workspace_id, name, objective, interval_minutes,
                        next_run_at, paused, run_count, last_run_at, created_at, updated_at
                 FROM automations WHERE workspace_id = ?1 ORDER BY created_at DESC",
            )?;
            for item in stmt.query_map(params![ws], row_to_automation)? {
                out.push(item?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, workspace_id, name, objective, interval_minutes,
                        next_run_at, paused, run_count, last_run_at, created_at, updated_at
                 FROM automations ORDER BY created_at DESC",
            )?;
            for item in stmt.query_map([], row_to_automation)? {
                out.push(item?);
            }
        }
        Ok(out)
    }

    pub fn set_automation_paused(&self, id: &str, paused: bool) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE automations SET paused = ?1, updated_at = ?2 WHERE id = ?3",
            params![if paused { 1 } else { 0 }, Utc::now().to_rfc3339(), id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("automation {id}")));
        }
        Ok(())
    }

    /// Atomically claim all due automations (coalescing missed intervals to a single compensating run).
    pub fn claim_due_automations(&self, now: DateTime<Utc>) -> Result<Vec<AutomationRecord>, StoreError> {
        let now_str = now.to_rfc3339();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let due: Vec<AutomationRecord> = {
            let mut stmt = tx.prepare(
                "SELECT a.id, a.session_id, a.workspace_id, a.name, a.objective, a.interval_minutes,
                        a.next_run_at, a.paused, a.run_count, a.last_run_at, a.created_at, a.updated_at
                 FROM automations a
                 JOIN sessions s ON s.id = a.session_id
                 WHERE a.paused = 0 AND s.archived = 0
                   AND a.next_run_at IS NOT NULL AND a.next_run_at <= ?1",
            )?;
            let mapped = stmt
                .query_map(params![now_str], row_to_automation)?
                .collect::<Result<Vec<_>, _>>()?;
            mapped
        };

        for item in &due {
            let next_slot = item.interval_minutes.map(|mins| {
                let step = Duration::minutes(mins.max(1) as i64);
                let mut candidate = item.next_run_at.unwrap_or(now) + step;
                while candidate <= now {
                    candidate += step;
                }
                candidate.to_rfc3339()
            });
            tx.execute(
                "UPDATE automations
                 SET next_run_at = ?1, run_count = run_count + 1, last_run_at = ?2, updated_at = ?2
                 WHERE id = ?3",
                params![next_slot, now_str, item.id],
            )?;
        }
        tx.commit()?;
        Ok(due)
    }

    // ---- Agent Teams & Member Templates ----

    pub fn upsert_team_template(
        &self,
        name: &str,
        role: &str,
        system_prompt: &str,
        model_profile_id: Option<&str>,
        sandbox_policy: SandboxPolicy,
    ) -> Result<TeamMemberTemplate, StoreError> {
        let now = Utc::now();
        let tpl = TeamMemberTemplate {
            id: format!("tpl_{}", Uuid::new_v4().simple()),
            name: name.trim().to_string(),
            role: role.trim().to_string(),
            system_prompt: system_prompt.to_string(),
            model_profile_id: model_profile_id.map(ToOwned::to_owned),
            sandbox_policy,
            created_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO team_templates (id, name, role, system_prompt, model_profile_id, sandbox_policy, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(name) DO UPDATE SET role=excluded.role, system_prompt=excluded.system_prompt,
             model_profile_id=excluded.model_profile_id, sandbox_policy=excluded.sandbox_policy",
            params![
                tpl.id,
                tpl.name,
                tpl.role,
                tpl.system_prompt,
                tpl.model_profile_id,
                tpl.sandbox_policy.as_str(),
                tpl.created_at.to_rfc3339(),
            ],
        )?;
        Ok(tpl)
    }

    pub fn list_team_templates(&self) -> Result<Vec<TeamMemberTemplate>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, role, system_prompt, model_profile_id, sandbox_policy, created_at
             FROM team_templates ORDER BY name ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let sp: String = row.get(5)?;
                Ok(TeamMemberTemplate {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    role: row.get(2)?,
                    system_prompt: row.get(3)?,
                    model_profile_id: row.get(4)?,
                    sandbox_policy: SandboxPolicy::parse(&sp).unwrap_or_default(),
                    created_at: parse_dt(&row.get::<_, String>(6)?),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_agent_team(
        &self,
        workspace_id: &str,
        name: &str,
        goal: &str,
    ) -> Result<AgentTeamRecord, StoreError> {
        let now = Utc::now();
        let rec = AgentTeamRecord {
            id: format!("team_{}", Uuid::new_v4().simple()),
            workspace_id: workspace_id.to_string(),
            name: name.trim().to_string(),
            goal: goal.trim().to_string(),
            status: "active".into(),
            created_at: now,
            updated_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO agent_teams (id, workspace_id, name, goal, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?6)",
            params![
                rec.id,
                rec.workspace_id,
                rec.name,
                rec.goal,
                rec.created_at.to_rfc3339(),
                rec.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(rec)
    }

    pub fn list_agent_teams(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<AgentTeamRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        if let Some(ws) = workspace_id {
            let mut stmt = conn.prepare(
                "SELECT id, workspace_id, name, goal, status, created_at, updated_at
                 FROM agent_teams WHERE workspace_id = ?1 ORDER BY updated_at DESC",
            )?;
            for r in stmt.query_map(params![ws], row_to_team)? {
                out.push(r?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, workspace_id, name, goal, status, created_at, updated_at
                 FROM agent_teams ORDER BY updated_at DESC",
            )?;
            for r in stmt.query_map([], row_to_team)? {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn add_team_member(
        &self,
        team_id: &str,
        name: &str,
        role: &str,
        session_id: &str,
    ) -> Result<AgentTeamMember, StoreError> {
        let now = Utc::now();
        let member = AgentTeamMember {
            id: format!("mbr_{}", Uuid::new_v4().simple()),
            team_id: team_id.to_string(),
            name: name.trim().to_string(),
            role: role.trim().to_string(),
            session_id: session_id.to_string(),
            status: "idle".into(),
            created_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO agent_team_members (id, team_id, name, role, session_id, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'idle', ?6)",
            params![
                member.id,
                member.team_id,
                member.name,
                member.role,
                member.session_id,
                member.created_at.to_rfc3339()
            ],
        )?;
        Ok(member)
    }

    pub fn list_team_members(&self, team_id: &str) -> Result<Vec<AgentTeamMember>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, team_id, name, role, session_id, status, created_at
             FROM agent_team_members WHERE team_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![team_id], |row| {
                Ok(AgentTeamMember {
                    id: row.get(0)?,
                    team_id: row.get(1)?,
                    name: row.get(2)?,
                    role: row.get(3)?,
                    session_id: row.get(4)?,
                    status: row.get(5)?,
                    created_at: parse_dt(&row.get::<_, String>(6)?),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn add_team_task(
        &self,
        team_id: &str,
        title: &str,
        description: &str,
        assignee_member_id: Option<&str>,
        depends_on: Vec<String>,
    ) -> Result<AgentTeamTask, StoreError> {
        let now = Utc::now();
        let task = AgentTeamTask {
            id: format!("tsk_{}", Uuid::new_v4().simple()),
            team_id: team_id.to_string(),
            title: title.trim().to_string(),
            description: description.trim().to_string(),
            assignee_member_id: assignee_member_id.map(ToOwned::to_owned),
            depends_on,
            status: "pending".into(),
            result_summary: None,
            created_at: now,
            updated_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO agent_team_tasks (
                id, team_id, title, description, assignee_member_id,
                depends_on_json, status, result_summary, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', NULL, ?7, ?8)",
            params![
                task.id,
                task.team_id,
                task.title,
                task.description,
                task.assignee_member_id,
                serde_json::to_string(&task.depends_on)?,
                task.created_at.to_rfc3339(),
                task.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(task)
    }

    pub fn update_team_task(
        &self,
        task_id: &str,
        status: &str,
        result_summary: Option<&str>,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE agent_team_tasks
             SET status = ?1, result_summary = COALESCE(?2, result_summary), updated_at = ?3
             WHERE id = ?4",
            params![status, result_summary, Utc::now().to_rfc3339(), task_id],
        )?;
        Ok(())
    }

    pub fn list_team_tasks(&self, team_id: &str) -> Result<Vec<AgentTeamTask>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, team_id, title, description, assignee_member_id, depends_on_json,
                    status, result_summary, created_at, updated_at
             FROM agent_team_tasks WHERE team_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![team_id], |row| {
                let deps_json: String = row.get(5)?;
                Ok(AgentTeamTask {
                    id: row.get(0)?,
                    team_id: row.get(1)?,
                    title: row.get(2)?,
                    description: row.get(3)?,
                    assignee_member_id: row.get(4)?,
                    depends_on: serde_json::from_str(&deps_json).unwrap_or_default(),
                    status: row.get(6)?,
                    result_summary: row.get(7)?,
                    created_at: parse_dt(&row.get::<_, String>(8)?),
                    updated_at: parse_dt(&row.get::<_, String>(9)?),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn post_team_message(
        &self,
        team_id: &str,
        from_member: &str,
        to_member: Option<&str>,
        body: &str,
    ) -> Result<AgentTeamMessage, StoreError> {
        let now = Utc::now();
        let msg = AgentTeamMessage {
            id: format!("tmsg_{}", Uuid::new_v4().simple()),
            team_id: team_id.to_string(),
            from_member: from_member.to_string(),
            to_member: to_member.map(ToOwned::to_owned),
            body: body.to_string(),
            created_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO agent_team_messages (id, team_id, from_member, to_member, body, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                msg.id,
                msg.team_id,
                msg.from_member,
                msg.to_member,
                msg.body,
                msg.created_at.to_rfc3339()
            ],
        )?;
        Ok(msg)
    }

    pub fn list_team_messages(&self, team_id: &str) -> Result<Vec<AgentTeamMessage>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, team_id, from_member, to_member, body, created_at
             FROM agent_team_messages WHERE team_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![team_id], |row| {
                Ok(AgentTeamMessage {
                    id: row.get(0)?,
                    team_id: row.get(1)?,
                    from_member: row.get(2)?,
                    to_member: row.get(3)?,
                    body: row.get(4)?,
                    created_at: parse_dt(&row.get::<_, String>(5)?),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- Trajectory Ledger ----

    pub fn append_trajectory_event(
        &self,
        run_id: &str,
        kind: &str,
        summary: Value,
    ) -> Result<TrajectoryEvent, StoreError> {
        use sha2::{Digest, Sha256};

        let now = Utc::now();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let (next_seq, prev_digest): (i64, String) = tx
            .query_row(
                "SELECT seq, event_digest FROM trajectory_events
                 WHERE run_id = ?1 ORDER BY seq DESC LIMIT 1",
                params![run_id],
                |row| Ok((row.get::<_, i64>(0)? + 1, row.get::<_, String>(1)?)),
            )
            .optional()?
            .unwrap_or_else(|| (1, "0".repeat(64)));

        let payload = format!("{run_id}|{next_seq}|{kind}|{summary}|{prev_digest}");
        let mut hasher = Sha256::new();
        hasher.update(payload.as_bytes());
        let event_digest = hex::encode(hasher.finalize());

        let evt = TrajectoryEvent {
            id: format!("trj_{}", Uuid::new_v4().simple()),
            run_id: run_id.to_string(),
            seq: next_seq,
            kind: kind.to_string(),
            summary,
            prev_digest,
            event_digest,
            created_at: now,
        };
        tx.execute(
            "INSERT INTO trajectory_events (
                id, run_id, seq, kind, summary_json, prev_digest, event_digest, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                evt.id,
                evt.run_id,
                evt.seq,
                evt.kind,
                serde_json::to_string(&evt.summary)?,
                evt.prev_digest,
                evt.event_digest,
                evt.created_at.to_rfc3339(),
            ],
        )?;
        tx.commit()?;
        Ok(evt)
    }

    pub fn list_trajectory_events(&self, run_id: &str) -> Result<Vec<TrajectoryEvent>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, run_id, seq, kind, summary_json, prev_digest, event_digest, created_at
             FROM trajectory_events WHERE run_id = ?1 ORDER BY seq ASC LIMIT 2000",
        )?;
        let rows = stmt
            .query_map(params![run_id], |row| {
                let s_json: String = row.get(4)?;
                Ok(TrajectoryEvent {
                    id: row.get(0)?,
                    run_id: row.get(1)?,
                    seq: row.get(2)?,
                    kind: row.get(3)?,
                    summary: serde_json::from_str(&s_json).unwrap_or(Value::Null),
                    prev_digest: row.get(5)?,
                    event_digest: row.get(6)?,
                    created_at: parse_dt(&row.get::<_, String>(7)?),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- Phone Devices ----

    pub fn register_phone_device(
        &self,
        name: &str,
        token_hash: &str,
        full_chat_enabled: bool,
    ) -> Result<PhoneDeviceRecord, StoreError> {
        let now = Utc::now();
        let rec = PhoneDeviceRecord {
            id: format!("phn_{}", Uuid::new_v4().simple()),
            name: name.trim().to_string(),
            full_chat_enabled,
            paired_at: now,
            revoked: false,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO phone_devices (id, name, token_hash, full_chat_enabled, paired_at, revoked)
             VALUES (?1, ?2, ?3, ?4, ?5, 0)",
            params![
                rec.id,
                rec.name,
                token_hash,
                if rec.full_chat_enabled { 1 } else { 0 },
                rec.paired_at.to_rfc3339()
            ],
        )?;
        Ok(rec)
    }

    pub fn find_phone_device_by_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<PhoneDeviceRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, name, full_chat_enabled, paired_at, revoked
             FROM phone_devices WHERE token_hash = ?1 AND revoked = 0",
            params![token_hash],
            |row| {
                Ok(PhoneDeviceRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    full_chat_enabled: row.get::<_, i64>(2)? != 0,
                    paired_at: parse_dt(&row.get::<_, String>(3)?),
                    revoked: row.get::<_, i64>(4)? != 0,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_phone_devices(&self) -> Result<Vec<PhoneDeviceRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, full_chat_enabled, paired_at, revoked
             FROM phone_devices ORDER BY paired_at DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(PhoneDeviceRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    full_chat_enabled: row.get::<_, i64>(2)? != 0,
                    paired_at: parse_dt(&row.get::<_, String>(3)?),
                    revoked: row.get::<_, i64>(4)? != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn revoke_phone_device(&self, id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE phone_devices SET revoked = 1 WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ---- Idempotency Keys ----

    pub fn lookup_idempotency(
        &self,
        key: &str,
        command_hash: &str,
    ) -> Result<Option<Value>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT command_hash, response_json FROM idempotency_keys WHERE key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((stored_hash, resp_json)) => {
                if stored_hash != command_hash {
                    return Err(StoreError::InvalidState(
                        "idempotency key reused with a different request payload".into(),
                    ));
                }
                let val: Value = serde_json::from_str(&resp_json)?;
                Ok(Some(val))
            }
        }
    }

    pub fn save_idempotency(
        &self,
        key: &str,
        command_hash: &str,
        response: &Value,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO idempotency_keys (key, command_hash, response_json, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                key,
                command_hash,
                serde_json::to_string(response)?,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }
}

fn validate_plan_dag(steps: &[GoalPlanStep]) -> Result<(), StoreError> {
    if steps.len() > 20 {
        return Err(StoreError::InvalidState("plan cannot exceed 20 steps".into()));
    }
    let mut ids = HashSet::new();
    let mut deps: HashMap<&str, &[String]> = HashMap::new();
    for s in steps {
        if !ids.insert(s.id.as_str()) {
            return Err(StoreError::InvalidState(format!(
                "duplicate plan step id '{}'",
                s.id
            )));
        }
        deps.insert(s.id.as_str(), &s.depends_on);
    }
    for s in steps {
        for dep in &s.depends_on {
            if !ids.contains(dep.as_str()) {
                return Err(StoreError::InvalidState(format!(
                    "step '{}' depends on unknown step '{}'",
                    s.id, dep
                )));
            }
        }
    }
    // Cycle detection (DFS 3-color)
    let mut state: HashMap<&str, u8> = HashMap::new();
    fn dfs<'a>(
        node: &'a str,
        deps: &HashMap<&'a str, &'a [String]>,
        state: &mut HashMap<&'a str, u8>,
    ) -> bool {
        state.insert(node, 1);
        if let Some(children) = deps.get(node) {
            for dep in *children {
                match state.get(dep.as_str()).copied().unwrap_or(0) {
                    1 => return true,
                    0 => {
                        if dfs(dep.as_str(), deps, state) {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
        }
        state.insert(node, 2);
        false
    }
    for s in steps {
        if state.get(s.id.as_str()).copied().unwrap_or(0) == 0
            && dfs(s.id.as_str(), &deps, &mut state)
        {
            return Err(StoreError::InvalidState(
                "cycle detected in goal plan dependencies".into(),
            ));
        }
    }
    Ok(())
}

fn row_to_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionMemory> {
    let lc: String = row.get(8)?;
    Ok(SessionMemory {
        id: row.get(0)?,
        session_id: row.get(1)?,
        trigger: row.get(2)?,
        summary: row.get(3)?,
        digest: row.get(4)?,
        source_revision: row.get(5)?,
        first_seq: row.get(6)?,
        last_seq: row.get(7)?,
        lifecycle: MemoryLifecycle::parse(&lc),
        created_at: parse_dt(&row.get::<_, String>(9)?),
        updated_at: parse_dt(&row.get::<_, String>(10)?),
    })
}

fn row_to_goal(row: &rusqlite::Row<'_>) -> rusqlite::Result<GoalRecord> {
    let criteria_json: String = row.get(5)?;
    let status_str: String = row.get(8)?;
    let steps_json: String = row.get(9)?;
    Ok(GoalRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        workspace_id: row.get(2)?,
        title: row.get(3)?,
        objective: row.get(4)?,
        success_criteria: serde_json::from_str(&criteria_json).unwrap_or_default(),
        max_rounds: row.get(6)?,
        current_round: row.get(7)?,
        status: GoalStatus::parse(&status_str),
        plan_steps: serde_json::from_str(&steps_json).unwrap_or_default(),
        result_summary: row.get(10)?,
        worker_session_id: row.get(11)?,
        created_at: parse_dt(&row.get::<_, String>(12)?),
        updated_at: parse_dt(&row.get::<_, String>(13)?),
    })
}

fn row_to_automation(row: &rusqlite::Row<'_>) -> rusqlite::Result<AutomationRecord> {
    Ok(AutomationRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        workspace_id: row.get(2)?,
        name: row.get(3)?,
        objective: row.get(4)?,
        interval_minutes: row.get(5)?,
        next_run_at: row.get::<_, Option<String>>(6)?.map(|s| parse_dt(&s)),
        paused: row.get::<_, i64>(7)? != 0,
        run_count: row.get(8)?,
        last_run_at: row.get::<_, Option<String>>(9)?.map(|s| parse_dt(&s)),
        created_at: parse_dt(&row.get::<_, String>(10)?),
        updated_at: parse_dt(&row.get::<_, String>(11)?),
    })
}

fn row_to_team(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentTeamRecord> {
    Ok(AgentTeamRecord {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        name: row.get(2)?,
        goal: row.get(3)?,
        status: row.get(4)?,
        created_at: parse_dt(&row.get::<_, String>(5)?),
        updated_at: parse_dt(&row.get::<_, String>(6)?),
    })
}

impl Store {
    // ---- Custom Model Services (Encrypted Service Credentials) ----

    pub fn upsert_custom_service(
        &self,
        provider: &str,
        base_url: &str,
        api: &str,
        api_key: &str,
    ) -> Result<CustomModelServiceRecord, StoreError> {
        self.upsert_custom_service_with_meta(provider, base_url, api, api_key, None, None)
    }

    pub fn upsert_custom_service_with_meta(
        &self,
        provider: &str,
        base_url: &str,
        api: &str,
        api_key: &str,
        display_name: Option<&str>,
        preset_id: Option<&str>,
    ) -> Result<CustomModelServiceRecord, StoreError> {
        let provider = provider.trim();
        let base_url = base_url.trim().trim_end_matches('/');
        let api = api.trim();
        let api_key = api_key.trim();
        let clean_name = display_name.map(str::trim).filter(|s| !s.is_empty());
        let clean_preset = preset_id.map(str::trim).filter(|s| !s.is_empty());
        if provider.is_empty() || base_url.is_empty() {
            return Err(StoreError::InvalidState(
                "provider and base_url are required".into(),
            ));
        }
        let encrypted_key = if api_key.is_empty() {
            String::new()
        } else {
            crypto::encrypt_secret(&self.master_key, api_key)?
        };
        let now = Utc::now();
        let now_str = now.to_rfc3339();

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;

        let existing_row: Option<(String, String, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT created_at, encrypted_api_key, display_name, preset_id
                 FROM custom_model_services WHERE provider = ?1",
                params![provider],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        let (created_at, final_enc, final_name, final_preset) = match existing_row {
            Some((c, old_enc, old_name, old_preset)) => {
                let chosen_enc = if encrypted_key.is_empty() {
                    old_enc
                } else {
                    encrypted_key
                };
                let chosen_name = clean_name.map(ToOwned::to_owned).or(old_name);
                let chosen_preset = clean_preset.map(ToOwned::to_owned).or(old_preset);
                tx.execute(
                    "UPDATE custom_model_services
                     SET base_url = ?1, api = ?2, encrypted_api_key = ?3,
                         display_name = ?4, preset_id = ?5, updated_at = ?6
                     WHERE provider = ?7",
                    params![
                        base_url,
                        api,
                        chosen_enc,
                        chosen_name,
                        chosen_preset,
                        now_str,
                        provider
                    ],
                )?;
                (parse_dt(&c), chosen_enc, chosen_name, chosen_preset)
            }
            None => {
                let chosen_name = clean_name.map(ToOwned::to_owned);
                let chosen_preset = clean_preset.map(ToOwned::to_owned);
                tx.execute(
                    "INSERT INTO custom_model_services
                     (provider, base_url, api, encrypted_api_key, display_name, preset_id, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        provider,
                        base_url,
                        api,
                        encrypted_key,
                        chosen_name,
                        chosen_preset,
                        now_str,
                        now_str
                    ],
                )?;
                (now, encrypted_key, chosen_name, chosen_preset)
            }
        };

        // Propagate refreshed base_url & credentials to existing models under this provider
        // WITHOUT overwriting each model's explicit API protocol (crucial for mixed-protocol relays).
        let prefix_like = format!("{provider}/%");
        if !final_enc.is_empty() {
            tx.execute(
                "UPDATE models
                 SET base_url = ?1, encrypted_api_key = ?2, updated_at = ?3
                 WHERE name = ?4 OR name LIKE ?5",
                params![base_url, final_enc, now_str, provider, prefix_like],
            )?;
        } else {
            tx.execute(
                "UPDATE models
                 SET base_url = ?1, updated_at = ?2
                 WHERE name = ?3 OR name LIKE ?4",
                params![base_url, now_str, provider, prefix_like],
            )?;
        }

        tx.commit()?;
        Ok(CustomModelServiceRecord {
            provider: provider.to_string(),
            base_url: base_url.to_string(),
            api: api.to_string(),
            has_api_key: !final_enc.is_empty(),
            name: final_name,
            preset_id: final_preset,
            created_at,
            updated_at: now,
        })
    }

    pub fn get_custom_service(
        &self,
        provider: &str,
    ) -> Result<Option<(CustomModelServiceRecord, Option<String>)>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            String,
            String,
        )> = conn
            .query_row(
                "SELECT provider, base_url, api, encrypted_api_key, display_name, preset_id, created_at, updated_at
                 FROM custom_model_services WHERE provider = ?1",
                params![provider.trim()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .optional()?;
        let Some((p, base_url, api, enc, name, preset_id, c, u)) = row else {
            return Ok(None);
        };
        let key = if enc.is_empty() {
            None
        } else {
            Some(crypto::decrypt_secret(&self.master_key, &enc)?)
        };
        Ok(Some((
            CustomModelServiceRecord {
                provider: p,
                base_url,
                api,
                has_api_key: key.is_some(),
                name,
                preset_id,
                created_at: parse_dt(&c),
                updated_at: parse_dt(&u),
            },
            key,
        )))
    }

    pub fn find_custom_service_api_key(
        &self,
        provider: &str,
        base_url: &str,
    ) -> Result<Option<String>, StoreError> {
        if let Some((_, Some(key))) = self.get_custom_service(provider)? {
            return Ok(Some(key));
        }
        let normalized = base_url.trim().trim_end_matches('/');
        let conn = self.conn.lock().unwrap();
        let enc: Option<String> = conn
            .query_row(
                "SELECT encrypted_api_key FROM custom_model_services
                 WHERE base_url = ?1 AND encrypted_api_key != '' LIMIT 1",
                params![normalized],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(e) = enc {
            if !e.is_empty() {
                return Ok(Some(crypto::decrypt_secret(&self.master_key, &e)?));
            }
        }
        // Fallback: check any existing model under the same provider/base_url
        let prefix_like = format!("{}/%", provider.trim());
        let model_enc: Option<String> = conn
            .query_row(
                "SELECT encrypted_api_key FROM models
                 WHERE (name = ?1 OR name LIKE ?2 OR base_url = ?3)
                   AND encrypted_api_key IS NOT NULL AND encrypted_api_key != ''
                 LIMIT 1",
                params![provider.trim(), prefix_like, normalized],
                |r| r.get(0),
            )
            .optional()?;
        match model_enc {
            Some(e) if !e.is_empty() => Ok(Some(crypto::decrypt_secret(&self.master_key, &e)?)),
            _ => Ok(None),
        }
    }

    pub fn list_custom_services(&self) -> Result<Vec<CustomModelServiceRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT provider, base_url, api, encrypted_api_key, display_name, preset_id, created_at, updated_at
             FROM custom_model_services ORDER BY updated_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let enc: String = r.get(3)?;
                Ok(CustomModelServiceRecord {
                    provider: r.get(0)?,
                    base_url: r.get(1)?,
                    api: r.get(2)?,
                    has_api_key: !enc.is_empty(),
                    name: r.get(4)?,
                    preset_id: r.get(5)?,
                    created_at: parse_dt(&r.get::<_, String>(6)?),
                    updated_at: parse_dt(&r.get::<_, String>(7)?),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_custom_service(&self, provider: &str) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let prefix_like = format!("{}/%", provider.trim());
        tx.execute(
            "DELETE FROM models WHERE name = ?1 OR name LIKE ?2",
            params![provider.trim(), prefix_like],
        )?;
        tx.execute(
            "DELETE FROM custom_model_services WHERE provider = ?1",
            params![provider.trim()],
        )?;
        Self::reconcile_default_and_orphaned_sessions_tx(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Rebind any sessions still pointing to the built-in `demo` model onto a real configured model.
    pub fn migrate_demo_sessions_to_model(&self, model_profile_id: &str) -> Result<usize, StoreError> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE sessions
             SET model_profile_id = ?1
             WHERE model_profile_id IN (SELECT id FROM models WHERE provider = 'demo')",
            params![model_profile_id],
        )?;
        Ok(changed)
    }

    /// Rebind any sessions whose non-official model profile no longer exists in `models`.
    pub fn migrate_orphaned_sessions_to_model(
        &self,
        model_profile_id: &str,
    ) -> Result<usize, StoreError> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE sessions
             SET model_profile_id = ?1
             WHERE model_profile_id NOT LIKE 'official:%'
               AND model_profile_id NOT IN (SELECT id FROM models)",
            params![model_profile_id],
        )?;
        Ok(changed)
    }

    /// Rebind any sessions bound to a logged-out official provider onto a fallback model.
    pub fn migrate_sessions_for_official_provider(
        &self,
        provider: &str,
        model_profile_id: &str,
    ) -> Result<usize, StoreError> {
        let conn = self.conn.lock().unwrap();
        let prefix_like = format!("official:{}:%", provider.trim());
        let changed = conn.execute(
            "UPDATE sessions
             SET model_profile_id = ?1
             WHERE model_profile_id LIKE ?2",
            params![model_profile_id, prefix_like],
        )?;
        Ok(changed)
    }

    pub fn set_model_kind(&self, model_id: &str, kind: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE models SET model_kind = ?1 WHERE id = ?2",
            params![kind, model_id],
        )?;
        Ok(())
    }

    pub fn set_model_display_name(
        &self,
        model_id: &str,
        display_name: Option<&str>,
    ) -> Result<(), StoreError> {
        let clean = display_name.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE models SET display_name = ?1 WHERE id = ?2",
            params![clean, model_id],
        )?;
        Ok(())
    }

    pub fn get_model_display_name(&self, model_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT display_name FROM models WHERE id = ?1",
            params![model_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
    }

    pub fn get_model_kind(&self, model_id: &str) -> String {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT model_kind FROM models WHERE id = ?1",
            params![model_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap_or_else(|_| "chat".into())
    }

    // ---- Media Models (Image & Video Generation) ----

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_media_model(
        &self,
        kind: &str,
        provider: &str,
        base_url: &str,
        model_id: &str,
        models: &[String],
        api_key: Option<&str>,
        api_secret: Option<&str>,
        protocol: Option<&str>,
        reference_format: Option<&str>,
        set_default: bool,
    ) -> Result<MediaModelRecord, StoreError> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let clean_url = base_url.trim().trim_end_matches('/');
        let models_json = serde_json::to_string(models)?;
        let enc_key = match api_key.map(str::trim).filter(|s| !s.is_empty()) {
            Some(k) => Some(crypto::encrypt_secret(&self.master_key, k)?),
            None => None,
        };
        let enc_secret = match api_secret.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => Some(crypto::encrypt_secret(&self.master_key, s)?),
            None => None,
        };

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        if set_default {
            tx.execute(
                "UPDATE media_models SET is_default = 0 WHERE kind = ?1",
                params![kind],
            )?;
        }
        let existing: Option<(String, String, Option<String>, String)> = tx
            .query_row(
                "SELECT id, encrypted_api_key, encrypted_api_secret, created_at
                 FROM media_models WHERE kind = ?1 AND provider = ?2 AND model_id = ?3",
                params![kind, provider, model_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        let (id, final_key, created_at) = match existing {
            Some((id, old_k, old_s, created_str)) => {
                let fk = enc_key.unwrap_or(old_k);
                let fs = enc_secret.or(old_s);
                tx.execute(
                    "UPDATE media_models
                     SET base_url = ?1, models_json = ?2, encrypted_api_key = ?3,
                         encrypted_api_secret = ?4, protocol = ?5, reference_format = ?6,
                         is_default = CASE WHEN ?7 THEN 1 ELSE is_default END,
                         updated_at = ?8
                     WHERE id = ?9",
                    params![
                        clean_url,
                        models_json,
                        fk,
                        fs,
                        protocol,
                        reference_format,
                        set_default,
                        now_str,
                        id
                    ],
                )?;
                (id, fk, parse_dt(&created_str))
            }
            None => {
                let id = format!("media_{}", Uuid::new_v4().simple());
                let fk = enc_key.unwrap_or_default();
                tx.execute(
                    "INSERT INTO media_models
                     (id, kind, provider, base_url, model_id, models_json, encrypted_api_key,
                      encrypted_api_secret, protocol, reference_format, is_default, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        id,
                        kind,
                        provider,
                        clean_url,
                        model_id,
                        models_json,
                        fk,
                        enc_secret,
                        protocol,
                        reference_format,
                        if set_default { 1 } else { 0 },
                        now_str,
                        now_str
                    ],
                )?;
                (id, fk, now)
            }
        };
        tx.commit()?;
        Ok(MediaModelRecord {
            id,
            kind: kind.to_string(),
            provider: provider.to_string(),
            base_url: clean_url.to_string(),
            model_id: model_id.to_string(),
            models: models.to_vec(),
            protocol: protocol.map(ToOwned::to_owned),
            reference_format: reference_format.map(ToOwned::to_owned),
            has_api_key: !final_key.is_empty(),
            is_default: set_default,
            created_at,
            updated_at: now,
        })
    }

    pub fn list_media_models(&self, kind: Option<&str>) -> Result<Vec<MediaModelRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let sql = match kind {
            Some(_) => {
                "SELECT id, kind, provider, base_url, model_id, models_json, encrypted_api_key,
                        protocol, reference_format, is_default, created_at, updated_at
                 FROM media_models WHERE kind = ?1 ORDER BY is_default DESC, updated_at DESC"
            }
            None => {
                "SELECT id, kind, provider, base_url, model_id, models_json, encrypted_api_key,
                        protocol, reference_format, is_default, created_at, updated_at
                 FROM media_models ORDER BY is_default DESC, updated_at DESC"
            }
        };
        let mut stmt = conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<MediaModelRecord> {
            let models_json: String = r.get(5)?;
            let enc: String = r.get(6)?;
            Ok(MediaModelRecord {
                id: r.get(0)?,
                kind: r.get(1)?,
                provider: r.get(2)?,
                base_url: r.get(3)?,
                model_id: r.get(4)?,
                models: serde_json::from_str(&models_json).unwrap_or_default(),
                protocol: r.get(7)?,
                reference_format: r.get(8)?,
                has_api_key: !enc.is_empty(),
                is_default: r.get::<_, i64>(9)? != 0,
                created_at: parse_dt(&r.get::<_, String>(10)?),
                updated_at: parse_dt(&r.get::<_, String>(11)?),
            })
        };
        let rows = match kind {
            Some(k) => stmt.query_map(params![k], map_row)?.collect::<Result<Vec<_>, _>>()?,
            None => stmt.query_map([], map_row)?.collect::<Result<Vec<_>, _>>()?,
        };
        Ok(rows)
    }

    pub fn get_default_media_model_with_key(
        &self,
        kind: &str,
    ) -> Result<Option<(MediaModelRecord, Option<String>)>, StoreError> {
        let list = self.list_media_models(Some(kind))?;
        let Some(rec) = list.into_iter().next() else {
            return Ok(None);
        };
        let conn = self.conn.lock().unwrap();
        let enc: Option<String> = conn
            .query_row(
                "SELECT encrypted_api_key FROM media_models WHERE id = ?1",
                params![rec.id],
                |r| r.get(0),
            )
            .optional()?;
        let key = match enc {
            Some(e) if !e.is_empty() => Some(crypto::decrypt_secret(&self.master_key, &e)?),
            _ => None,
        };
        Ok(Some((rec, key)))
    }

    pub fn set_default_media_model(
        &self,
        kind: &str,
        provider: &str,
        model_id: &str,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("UPDATE media_models SET is_default = 0 WHERE kind = ?1", params![kind])?;
        tx.execute(
            "UPDATE media_models SET is_default = 1, updated_at = ?1
             WHERE kind = ?2 AND provider = ?3 AND model_id = ?4",
            params![Utc::now().to_rfc3339(), kind, provider, model_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove_media_model(
        &self,
        kind: &str,
        provider: &str,
        model_id: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM media_models WHERE kind = ?1 AND provider = ?2 AND model_id = ?3",
            params![kind, provider, model_id],
        )?;
        Ok(())
    }

    pub fn remove_media_kind(&self, kind: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM media_models WHERE kind = ?1", params![kind])?;
        Ok(())
    }

    // ---- Evaluation Datasets, Evaluations & Attestations ----

    pub fn list_eval_datasets(&self, workspace_id: &str) -> Result<Vec<EvaluationDatasetRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, workspace_id, name, graders_json, created_at, updated_at
             FROM evaluation_datasets WHERE workspace_id = ?1 ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map(params![workspace_id], |r| {
                let g: String = r.get(3)?;
                Ok(EvaluationDatasetRecord {
                    id: r.get(0)?,
                    workspace_id: r.get(1)?,
                    name: r.get(2)?,
                    graders: serde_json::from_str(&g).unwrap_or_else(|_| serde_json::json!([])),
                    created_at: parse_dt(&r.get::<_, String>(4)?),
                    updated_at: parse_dt(&r.get::<_, String>(5)?),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_eval_dataset(
        &self,
        workspace_id: &str,
        name: &str,
        graders: &Value,
    ) -> Result<EvaluationDatasetRecord, StoreError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidState("dataset name is required".into()));
        }
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let id = format!("ds_{}", Uuid::new_v4().simple());
        let g_json = serde_json::to_string(graders)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO evaluation_datasets (id, workspace_id, name, graders_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, workspace_id, trimmed, g_json, now_str, now_str],
        )?;
        Ok(EvaluationDatasetRecord {
            id,
            workspace_id: workspace_id.to_string(),
            name: trimmed.to_string(),
            graders: graders.clone(),
            created_at: now,
            updated_at: now,
        })
    }

    pub fn get_eval_dataset(&self, dataset_id: &str) -> Result<EvaluationDatasetRecord, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, workspace_id, name, graders_json, created_at, updated_at
             FROM evaluation_datasets WHERE id = ?1",
            params![dataset_id],
            |r| {
                let g: String = r.get(3)?;
                Ok(EvaluationDatasetRecord {
                    id: r.get(0)?,
                    workspace_id: r.get(1)?,
                    name: r.get(2)?,
                    graders: serde_json::from_str(&g).unwrap_or_else(|_| serde_json::json!([])),
                    created_at: parse_dt(&r.get::<_, String>(4)?),
                    updated_at: parse_dt(&r.get::<_, String>(5)?),
                })
            },
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("dataset {dataset_id}")))
    }

    pub fn delete_eval_dataset(&self, workspace_id: &str, dataset_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "DELETE FROM evaluation_datasets WHERE id = ?1 AND workspace_id = ?2",
            params![dataset_id, workspace_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("dataset {dataset_id}")));
        }
        Ok(())
    }

    pub fn save_run_evaluation(
        &self,
        eval_id: &str,
        session_id: &str,
        run_id: &str,
        workspace_id: &str,
        dataset_id: Option<&str>,
        name: &str,
        report: &Value,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO run_evaluations
             (id, session_id, run_id, workspace_id, dataset_id, name, report_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                eval_id,
                session_id,
                run_id,
                workspace_id,
                dataset_id,
                name,
                serde_json::to_string(report)?,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn list_run_evaluations(
        &self,
        session_id: &str,
        run_id: &str,
        limit: usize,
    ) -> Result<Vec<Value>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT report_json FROM run_evaluations
             WHERE session_id = ?1 AND run_id = ?2
             ORDER BY created_at DESC LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![session_id, run_id, limit as i64], |r| {
                let s: String = r.get(0)?;
                Ok(serde_json::from_str::<Value>(&s).unwrap_or(Value::Null))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn save_run_attestation(
        &self,
        att_id: &str,
        evaluation_id: &str,
        session_id: &str,
        run_id: &str,
        att: &Value,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO run_attestations
             (id, evaluation_id, session_id, run_id, attestation_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                att_id,
                evaluation_id,
                session_id,
                run_id,
                serde_json::to_string(att)?,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    // ---- Goals, Automations & Scheduled Tasks Extended CRUD ----

    pub fn delete_goal(&self, goal_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute("DELETE FROM goals WHERE id = ?1", params![goal_id])?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("goal {goal_id}")));
        }
        Ok(())
    }

    pub fn get_automation(&self, automation_id: &str) -> Result<AutomationRecord, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, session_id, workspace_id, name, objective, interval_minutes,
                    next_run_at, paused, run_count, last_run_at, created_at, updated_at
             FROM automations WHERE id = ?1",
            params![automation_id],
            row_to_automation,
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("automation {automation_id}")))
    }

    pub fn set_automation_metadata(
        &self,
        automation_id: &str,
        schedule: Option<&Value>,
        execution: Option<&Value>,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let s_json = schedule.map(serde_json::to_string).transpose()?;
        let e_json = execution.map(serde_json::to_string).transpose()?;
        conn.execute(
            "UPDATE automations
             SET schedule_json = COALESCE(?1, schedule_json),
                 execution_json = COALESCE(?2, execution_json),
                 updated_at = ?3
             WHERE id = ?4",
            params![s_json, e_json, Utc::now().to_rfc3339(), automation_id],
        )?;
        Ok(())
    }

    pub fn get_automation_metadata(
        &self,
        automation_id: &str,
    ) -> Result<(Option<Value>, Option<Value>), StoreError> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT schedule_json, execution_json FROM automations WHERE id = ?1",
                params![automation_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            Some((s, e)) => Ok((
                s.and_then(|x| serde_json::from_str(&x).ok()),
                e.and_then(|x| serde_json::from_str(&x).ok()),
            )),
            None => Ok((None, None)),
        }
    }

    pub fn update_automation_full(
        &self,
        automation_id: &str,
        title: Option<&str>,
        objective: Option<&str>,
        interval_minutes: Option<u32>,
        next_run_at: Option<DateTime<Utc>>,
        schedule: Option<&Value>,
        execution: Option<&Value>,
        workspace_id: Option<&str>,
        model_profile_id: Option<&str>,
    ) -> Result<AutomationRecord, StoreError> {
        let now = Utc::now().to_rfc3339();
        let s_json = schedule.map(serde_json::to_string).transpose()?;
        let e_json = execution.map(serde_json::to_string).transpose()?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE automations
             SET name = COALESCE(?1, name),
                 objective = COALESCE(?2, objective),
                 interval_minutes = ?3,
                 next_run_at = COALESCE(?4, next_run_at),
                 schedule_json = COALESCE(?5, schedule_json),
                 execution_json = COALESCE(?6, execution_json),
                 workspace_id = COALESCE(?7, workspace_id),
                 updated_at = ?8
             WHERE id = ?9",
            params![
                title,
                objective,
                interval_minutes,
                next_run_at.map(|t| t.to_rfc3339()),
                s_json,
                e_json,
                workspace_id,
                now,
                automation_id
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("automation {automation_id}")));
        }
        if workspace_id.is_some() || model_profile_id.is_some() {
            let standalone_session: Option<String> = tx
                .query_row(
                    "SELECT session_id FROM automations WHERE id = ?1 AND execution_json IS NOT NULL",
                    params![automation_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(sid) = standalone_session {
                tx.execute(
                    "UPDATE sessions
                     SET workspace_id = COALESCE(?1, workspace_id),
                         model_profile_id = COALESCE(?2, model_profile_id),
                         updated_at = ?3
                     WHERE id = ?4",
                    params![workspace_id, model_profile_id, now, sid],
                )?;
            }
        }
        tx.commit()?;
        drop(conn);
        self.get_automation(automation_id)
    }

    pub fn delete_automation(&self, automation_id: &str) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let standalone_session: Option<String> = tx
            .query_row(
                "SELECT session_id FROM automations WHERE id = ?1 AND execution_json IS NOT NULL",
                params![automation_id],
                |r| r.get(0),
            )
            .optional()?;
        let changed = tx.execute("DELETE FROM automations WHERE id = ?1", params![automation_id])?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("automation {automation_id}")));
        }
        if let Some(sid) = standalone_session {
            // Archive standalone scheduled-task internal session so it never leaks into sidebar chats
            let _ = tx.execute(
                "UPDATE sessions SET archived = 1, updated_at = ?1 WHERE id = ?2",
                params![Utc::now().to_rfc3339(), sid],
            );
        }
        tx.commit()?;
        Ok(())
    }

    pub fn record_automation_run(
        &self,
        automation_id: &str,
        session_id: &str,
        trigger_kind: &str,
        status: &str,
        summary: Option<&str>,
        error_message: Option<&str>,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Result<AutomationRunRecord, StoreError> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let id = format!("arun_{}", Uuid::new_v4().simple());
        let finished = if matches!(status, "completed" | "failed" | "cancelled") {
            Some(now)
        } else {
            None
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO automation_runs
             (id, automation_id, session_id, trigger_kind, status, summary, error_message,
              input_tokens, output_tokens, scheduled_for, started_at, finished_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                id,
                automation_id,
                session_id,
                trigger_kind,
                status,
                summary,
                error_message,
                input_tokens as i64,
                output_tokens as i64,
                now_str,
                now_str,
                finished.map(|t| t.to_rfc3339())
            ],
        )?;
        Ok(AutomationRunRecord {
            id,
            automation_id: automation_id.to_string(),
            session_id: session_id.to_string(),
            trigger_kind: trigger_kind.to_string(),
            status: status.to_string(),
            summary: summary.map(ToOwned::to_owned),
            error_message: error_message.map(ToOwned::to_owned),
            input_tokens,
            output_tokens,
            scheduled_for: now,
            started_at: now,
            finished_at: finished,
        })
    }

    pub fn finish_automation_run(
        &self,
        run_id: &str,
        status: &str,
        summary: Option<&str>,
        error_message: Option<&str>,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE automation_runs
             SET status = ?1, summary = ?2, error_message = ?3,
                 input_tokens = ?4, output_tokens = ?5, finished_at = ?6
             WHERE id = ?7",
            params![
                status,
                summary,
                error_message,
                input_tokens as i64,
                output_tokens as i64,
                Utc::now().to_rfc3339(),
                run_id
            ],
        )?;
        Ok(())
    }

    pub fn list_automation_runs(
        &self,
        automation_id: &str,
        limit: usize,
    ) -> Result<Vec<AutomationRunRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, automation_id, session_id, trigger_kind, status, summary, error_message,
                    input_tokens, output_tokens, scheduled_for, started_at, finished_at
             FROM automation_runs WHERE automation_id = ?1
             ORDER BY started_at DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![automation_id, limit as i64], |r| {
                Ok(AutomationRunRecord {
                    id: r.get(0)?,
                    automation_id: r.get(1)?,
                    session_id: r.get(2)?,
                    trigger_kind: r.get(3)?,
                    status: r.get(4)?,
                    summary: r.get(5)?,
                    error_message: r.get(6)?,
                    input_tokens: r.get::<_, i64>(7)? as u64,
                    output_tokens: r.get::<_, i64>(8)? as u64,
                    scheduled_for: parse_dt(&r.get::<_, String>(9)?),
                    started_at: parse_dt(&r.get::<_, String>(10)?),
                    finished_at: r.get::<_, Option<String>>(11)?.map(|s| parse_dt(&s)),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- Extended Team Templates & Agent Teams ----

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_team_template_full(
        &self,
        name: &str,
        description: &str,
        system_prompt: &str,
        scope: &str,
        color: &str,
        tools: &Value,
        model_ref: Option<&Value>,
        thinking_level: Option<&str>,
    ) -> Result<(), StoreError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidState("template name is required".into()));
        }
        let now = Utc::now().to_rfc3339();
        let tools_json = serde_json::to_string(tools)?;
        let model_json = model_ref.map(serde_json::to_string).transpose()?;
        let conn = self.conn.lock().unwrap();
        let existing_rev: Option<i64> = conn
            .query_row(
                "SELECT revision FROM team_templates WHERE name = ?1",
                params![trimmed],
                |r| r.get(0),
            )
            .optional()?;
        match existing_rev {
            Some(rev) => {
                conn.execute(
                    "UPDATE team_templates
                     SET role = ?1, system_prompt = ?2, scope = ?3, color = ?4,
                         tools_json = ?5, model_profile_id = ?6, thinking_level = ?7,
                         revision = ?8, updated_at = ?9
                     WHERE name = ?10",
                    params![
                        description,
                        system_prompt,
                        scope,
                        color,
                        tools_json,
                        model_json,
                        thinking_level,
                        rev + 1,
                        now,
                        trimmed
                    ],
                )?;
            }
            None => {
                let id = format!("tpl_{}", Uuid::new_v4().simple());
                conn.execute(
                    "INSERT INTO team_templates
                     (id, name, role, system_prompt, model_profile_id, sandbox_policy, created_at,
                      scope, color, tools_json, thinking_level, revision, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'workspace_write', ?6, ?7, ?8, ?9, ?10, 1, ?11)",
                    params![
                        id,
                        trimmed,
                        description,
                        system_prompt,
                        model_json,
                        now,
                        scope,
                        color,
                        tools_json,
                        thinking_level,
                        now
                    ],
                )?;
            }
        }
        Ok(())
    }

    pub fn list_team_templates_wire(&self) -> Result<Vec<Value>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT name, role, system_prompt, scope, color, tools_json,
                    model_profile_id, thinking_level, revision, COALESCE(updated_at, created_at)
             FROM team_templates ORDER BY name ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let tools_str: String = r.get(5)?;
                let model_str: Option<String> = r.get(6)?;
                let thinking: Option<String> = r.get(7)?;
                let rev: i64 = r.get(8)?;
                let ts = parse_dt(&r.get::<_, String>(9)?).timestamp_millis();
                let mut obj = serde_json::json!({
                    "name": r.get::<_, String>(0)?,
                    "description": r.get::<_, String>(1)?,
                    "systemPrompt": r.get::<_, String>(2)?,
                    "scope": r.get::<_, String>(3)?,
                    "color": r.get::<_, String>(4)?,
                    "tools": serde_json::from_str::<Value>(&tools_str).unwrap_or_else(|_| serde_json::json!({"mode":"all"})),
                    "revision": rev.max(1),
                    "updatedAt": ts
                });
                if let Some(ms) = model_str {
                    if let Ok(mv) = serde_json::from_str::<Value>(&ms) {
                        if mv.is_object() {
                            obj["model"] = mv;
                        }
                    }
                }
                if let Some(th) = thinking {
                    if !th.is_empty() {
                        obj["thinkingLevel"] = serde_json::json!(th);
                    }
                }
                Ok(obj)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_team_template(&self, name: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute("DELETE FROM team_templates WHERE name = ?1", params![name.trim()])?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("template {name}")));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_team_template_scoped(
        &self,
        workspace_id: Option<&str>,
        name: &str,
        description: &str,
        system_prompt: &str,
        scope: &str,
        color: &str,
        tools: &Value,
        model_ref: Option<&Value>,
        thinking_level: Option<&str>,
    ) -> Result<(), StoreError> {
        self.upsert_team_template_full(
            name,
            description,
            system_prompt,
            scope,
            color,
            tools,
            model_ref,
            thinking_level,
        )?;
        let ws_val = if scope == "project" { workspace_id } else { None };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE team_templates SET workspace_id = ?1 WHERE name = ?2",
            params![ws_val, name.trim()],
        )?;
        Ok(())
    }

    pub fn list_saved_agent_templates(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<AgentTemplate>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT name, role, system_prompt, scope, color, tools_json,
                    model_profile_id, thinking_level, revision, COALESCE(updated_at, created_at), workspace_id
             FROM team_templates ORDER BY name ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let name: String = r.get(0)?;
                let description: String = r.get(1)?;
                let system_prompt: String = r.get(2)?;
                let scope: String = r.get(3)?;
                let color: String = r.get(4)?;
                let tools_str: String = r.get(5)?;
                let model_str: Option<String> = r.get(6)?;
                let thinking: Option<String> = r.get(7)?;
                let rev: i64 = r.get(8)?;
                let ts = parse_dt(&r.get::<_, String>(9)?).timestamp_millis();
                let ws_col: Option<String> = r.get(10)?;
                let tools: AgentTemplateTools =
                    serde_json::from_str(&tools_str).unwrap_or_default();
                let model: Option<ModelRef> =
                    model_str.and_then(|s| serde_json::from_str::<ModelRef>(&s).ok());
                Ok((
                    ws_col,
                    AgentTemplate {
                        name,
                        description,
                        system_prompt,
                        model,
                        thinking_level: thinking.filter(|s| !s.is_empty()),
                        tools,
                        color,
                        scope,
                        revision: rev.max(1) as u64,
                        updated_at: ts,
                    },
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let filtered = rows
            .into_iter()
            .filter(|(ws_col, tpl)| {
                if tpl.scope != "project" {
                    return true;
                }
                match (workspace_id, ws_col.as_deref()) {
                    (Some(req_ws), Some(saved_ws)) => req_ws == saved_ws,
                    (_, None) => true,
                    (None, Some(_)) => true,
                }
            })
            .map(|(_, tpl)| tpl)
            .collect();
        Ok(filtered)
    }

    // ---- Persistent Agent Teams (Transactional State + History Replay + Action Idempotency) ----

    pub fn create_persistent_team(&self, team: &PersistentAgentTeam) -> Result<(), StoreError> {
        let json = serde_json::to_string(team)?;
        let ws_id = team.workspace_id.as_deref().unwrap_or("");
        let now = Utc::now().to_rfc3339();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO persistent_agent_teams (id, session_id, workspace_id, launch_id, state_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![team.id, team.session_id, ws_id, team.launch_id, json, now],
        )?;
        tx.execute(
            "INSERT INTO persistent_agent_team_history (team_id, revision, state_json)
             VALUES (?1, ?2, ?3)",
            params![team.id, team.revision as i64, json],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_persistent_teams(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<PersistentAgentTeam>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        if let Some(ws) = workspace_id {
            let mut stmt = conn.prepare(
                "SELECT state_json FROM persistent_agent_teams WHERE workspace_id = ?1 ORDER BY updated_at DESC",
            )?;
            for row in stmt.query_map(params![ws], |r| r.get::<_, String>(0))? {
                if let Ok(team) = serde_json::from_str::<PersistentAgentTeam>(&row?) {
                    out.push(team);
                }
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT state_json FROM persistent_agent_teams ORDER BY updated_at DESC",
            )?;
            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                if let Ok(team) = serde_json::from_str::<PersistentAgentTeam>(&row?) {
                    out.push(team);
                }
            }
        }
        Ok(out)
    }

    pub fn get_persistent_team(
        &self,
        id_or_session_id: &str,
    ) -> Result<Option<PersistentAgentTeam>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let direct: Option<String> = conn
            .query_row(
                "SELECT state_json FROM persistent_agent_teams WHERE id = ?1 OR session_id = ?1",
                params![id_or_session_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(raw) = direct {
            return Ok(Some(serde_json::from_str(&raw)?));
        }
        let mut stmt = conn.prepare("SELECT state_json FROM persistent_agent_teams")?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            if let Ok(team) = serde_json::from_str::<PersistentAgentTeam>(&row?) {
                if team
                    .members
                    .iter()
                    .any(|m| m.session_id == id_or_session_id)
                {
                    return Ok(Some(team));
                }
            }
        }
        Ok(None)
    }

    pub fn find_persistent_team_by_launch_id(
        &self,
        launch_id: &str,
    ) -> Result<Option<PersistentAgentTeam>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row(
                "SELECT state_json FROM persistent_agent_teams WHERE launch_id = ?1",
                params![launch_id],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn get_persistent_team_history(
        &self,
        team_id: &str,
        revision: u64,
    ) -> Result<Option<PersistentAgentTeam>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row(
                "SELECT state_json FROM persistent_agent_team_history WHERE team_id = ?1 AND revision = ?2",
                params![team_id, revision as i64],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn get_persistent_team_action<T: serde::de::DeserializeOwned>(
        &self,
        team_id: &str,
        action_id: &str,
    ) -> Result<Option<T>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row(
                "SELECT result_json FROM persistent_agent_team_actions WHERE team_id = ?1 AND action_id = ?2",
                params![team_id, action_id],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn change_persistent_team<T, F>(
        &self,
        team_id: &str,
        action_id: Option<&str>,
        mutator: F,
    ) -> Result<T, StoreError>
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
        F: FnOnce(&mut PersistentAgentTeam) -> Result<T, StoreError>,
    {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        if let Some(aid) = action_id {
            let cached: Option<String> = tx
                .query_row(
                    "SELECT result_json FROM persistent_agent_team_actions WHERE team_id = ?1 AND action_id = ?2",
                    params![team_id, aid],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(raw) = cached {
                tx.commit()?;
                return Ok(serde_json::from_str(&raw)?);
            }
        }
        let raw: String = tx
            .query_row(
                "SELECT state_json FROM persistent_agent_teams WHERE id = ?1",
                params![team_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {team_id}")))?;
        let mut team: PersistentAgentTeam = serde_json::from_str(&raw)?;
        let out = mutator(&mut team)?;
        team.revision += 1;
        team.updated_at = Utc::now().timestamp_millis();
        let next_json = serde_json::to_string(&team)?;
        let now_str = Utc::now().to_rfc3339();
        tx.execute(
            "UPDATE persistent_agent_teams SET session_id = ?1, state_json = ?2, updated_at = ?3 WHERE id = ?4",
            params![team.session_id, next_json, now_str, team.id],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO persistent_agent_team_history (team_id, revision, state_json)
             VALUES (?1, ?2, ?3)",
            params![team.id, team.revision as i64, next_json],
        )?;
        if let Some(aid) = action_id {
            let out_json = serde_json::to_string(&out)?;
            tx.execute(
                "INSERT INTO persistent_agent_team_actions (team_id, action_id, result_json)
                 VALUES (?1, ?2, ?3)",
                params![team.id, aid, out_json],
            )?;
        }
        tx.commit()?;
        Ok(out)
    }

    pub fn find_transcript_delivery(
        &self,
        session_id: &str,
        marker_prefix: &str,
    ) -> Result<Option<(String, Option<RunRecord>)>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let found: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT id, run_id FROM transcript_items
                 WHERE session_id = ?1 AND role = 'user' AND content LIKE ?2
                 ORDER BY seq DESC LIMIT 1",
                params![session_id, format!("{marker_prefix}%")],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((item_id, run_id_opt)) = found else {
            return Ok(None);
        };
        let run = if let Some(rid) = run_id_opt {
            conn.query_row(
                "SELECT id, session_id, status, attempts, input_tokens, output_tokens,
                        cache_read_tokens, cache_write_tokens,
                        error_message, started_at, finished_at, created_at
                 FROM runs WHERE id = ?1",
                params![rid],
                |r| {
                    let st: String = r.get(2)?;
                    Ok(RunRecord {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        status: match st.as_str() {
                            "running" => RunStatus::Running,
                            "completed" => RunStatus::Completed,
                            "failed" => RunStatus::Failed,
                            "cancelled" => RunStatus::Cancelled,
                            "interrupted" => RunStatus::Interrupted,
                            _ => RunStatus::Queued,
                        },
                        attempts: r.get::<_, i64>(3)? as u32,
                        usage: TokenUsage {
                            input_tokens: r.get::<_, i64>(4)? as u64,
                            output_tokens: r.get::<_, i64>(5)? as u64,
                            cache_read_tokens: r.get::<_, i64>(6)? as u64,
                            cache_write_tokens: r.get::<_, i64>(7)? as u64,
                        },
                        error_message: r.get(8)?,
                        started_at: r.get::<_, Option<String>>(9)?.map(|s| parse_dt(&s)),
                        finished_at: r.get::<_, Option<String>>(10)?.map(|s| parse_dt(&s)),
                        created_at: parse_dt(&r.get::<_, String>(11)?),
                    })
                },
            )
            .optional()?
        } else {
            None
        };
        Ok(Some((item_id, run)))
    }

    pub fn update_agent_team_status(&self, team_id: &str, status: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE agent_teams SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![status, Utc::now().to_rfc3339(), team_id],
        )?;
        Ok(())
    }

    pub fn set_agent_team_model_policy(&self, team_id: &str, policy: &Value) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE agent_teams SET model_policy_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![serde_json::to_string(policy)?, Utc::now().to_rfc3339(), team_id],
        )?;
        Ok(())
    }

    pub fn get_agent_team_model_policy(&self, team_id: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT model_policy_json FROM agent_teams WHERE id = ?1",
            params![team_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn reset_team_tasks_for_retry(
        &self,
        team_id: &str,
        member_id: Option<&str>,
    ) -> Result<Vec<String>, StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        match member_id {
            Some(mid) => {
                conn.execute(
                    "UPDATE agent_team_tasks SET status = 'pending', updated_at = ?1
                     WHERE team_id = ?2 AND assignee_member_id = ?3 AND status != 'completed'",
                    params![now, team_id, mid],
                )?;
            }
            None => {
                conn.execute(
                    "UPDATE agent_team_tasks SET status = 'pending', updated_at = ?1
                     WHERE team_id = ?2 AND status != 'completed'",
                    params![now, team_id],
                )?;
            }
        }
        let mut stmt = conn.prepare(
            "SELECT id FROM agent_team_tasks WHERE team_id = ?1 AND status = 'pending' ORDER BY created_at ASC",
        )?;
        let ids = stmt
            .query_map(params![team_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    // ---- Directory Attachments ----

    pub fn add_directory_attachment(
        &self,
        workspace_id: &str,
        dir_path: &str,
    ) -> Result<DirectoryAttachmentRecord, StoreError> {
        let canonical = dunce::canonicalize(std::path::Path::new(dir_path))?;
        if !canonical.is_dir() {
            return Err(StoreError::InvalidState("path is not a directory".into()));
        }
        let name = canonical
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "folder".into());
        let path_str = canonical.to_string_lossy().to_string();
        let now = Utc::now();
        let id = Uuid::new_v4().to_string();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO directory_attachments (id, workspace_id, path, name, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, workspace_id, path_str, name, now.to_rfc3339()],
        )?;
        Ok(DirectoryAttachmentRecord {
            id,
            workspace_id: workspace_id.to_string(),
            path: path_str,
            name,
            created_at: now,
        })
    }

    pub fn get_directory_attachment(
        &self,
        workspace_id: &str,
        directory_id: &str,
    ) -> Result<DirectoryAttachmentRecord, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, workspace_id, path, name, created_at
             FROM directory_attachments WHERE id = ?1 AND workspace_id = ?2",
            params![directory_id, workspace_id],
            |r| {
                Ok(DirectoryAttachmentRecord {
                    id: r.get(0)?,
                    workspace_id: r.get(1)?,
                    path: r.get(2)?,
                    name: r.get(3)?,
                    created_at: parse_dt(&r.get::<_, String>(4)?),
                })
            },
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("directory attachment {directory_id}")))
    }

    // ---- Queued Follow-ups & Steer ----

    pub fn enqueue_followup(
        &self,
        session_id: &str,
        mode: &str,
        content: &Value,
    ) -> Result<QueuedFollowUpRecord, StoreError> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let id = format!("q_{}", Uuid::new_v4().simple());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO queued_followups (id, session_id, mode, content_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, session_id, mode, serde_json::to_string(content)?, now_str, now_str],
        )?;
        Ok(QueuedFollowUpRecord {
            id,
            session_id: session_id.to_string(),
            mode: mode.to_string(),
            content: content.clone(),
            created_at: now,
            updated_at: now,
        })
    }

    pub fn list_queued_followups(&self, session_id: &str) -> Result<Vec<QueuedFollowUpRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, mode, content_json, created_at, updated_at
             FROM queued_followups WHERE session_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id], |r| {
                let cj: String = r.get(3)?;
                Ok(QueuedFollowUpRecord {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    mode: r.get(2)?,
                    content: serde_json::from_str(&cj).unwrap_or_else(|_| serde_json::json!([])),
                    created_at: parse_dt(&r.get::<_, String>(4)?),
                    updated_at: parse_dt(&r.get::<_, String>(5)?),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn count_queued_followups(&self) -> Result<usize, StoreError> {
        let conn = self.conn.lock().unwrap();
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM queued_followups", [], |r| r.get(0))?;
        Ok(count.max(0) as usize)
    }

    pub fn pop_next_followup(&self, session_id: &str) -> Result<Option<QueuedFollowUpRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let next = conn
            .query_row(
                "SELECT id, session_id, mode, content_json, created_at, updated_at
                 FROM queued_followups
                 WHERE session_id = ?1
                 ORDER BY CASE WHEN mode = 'steer' THEN 0 ELSE 1 END,
                          CASE WHEN mode = 'steer' THEN updated_at ELSE created_at END ASC
                 LIMIT 1",
                params![session_id],
                |r| {
                    let cj: String = r.get(3)?;
                    Ok(QueuedFollowUpRecord {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        mode: r.get(2)?,
                        content: serde_json::from_str(&cj).unwrap_or_else(|_| serde_json::json!([])),
                        created_at: parse_dt(&r.get::<_, String>(4)?),
                        updated_at: parse_dt(&r.get::<_, String>(5)?),
                    })
                },
            )
            .optional()?;
        if let Some(ref item) = next {
            conn.execute("DELETE FROM queued_followups WHERE id = ?1", params![item.id])?;
        }
        Ok(next)
    }

    pub fn promote_queued_followup_to_steer(
        &self,
        session_id: &str,
        entry_id: &str,
    ) -> Result<QueuedFollowUpRecord, StoreError> {
        let conn = self.conn.lock().unwrap();
        let existing = conn
            .query_row(
                "SELECT id, session_id, mode, content_json, created_at, updated_at
                 FROM queued_followups WHERE id = ?1 AND session_id = ?2",
                params![entry_id, session_id],
                |r| {
                    let cj: String = r.get(3)?;
                    Ok(QueuedFollowUpRecord {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        mode: r.get(2)?,
                        content: serde_json::from_str(&cj).unwrap_or_else(|_| serde_json::json!([])),
                        created_at: parse_dt(&r.get::<_, String>(4)?),
                        updated_at: parse_dt(&r.get::<_, String>(5)?),
                    })
                },
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("queued entry {entry_id}")))?;
        let now = Utc::now();
        conn.execute(
            "UPDATE queued_followups SET mode = 'steer', updated_at = ?1
             WHERE id = ?2 AND session_id = ?3",
            params![now.to_rfc3339(), entry_id, session_id],
        )?;
        Ok(QueuedFollowUpRecord {
            mode: "steer".to_string(),
            updated_at: now,
            ..existing
        })
    }

    pub fn demote_queued_steers_to_followup(&self, session_id: &str) -> Result<usize, StoreError> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE queued_followups SET mode = 'follow_up', updated_at = ?1
             WHERE session_id = ?2 AND mode = 'steer'",
            params![Utc::now().to_rfc3339(), session_id],
        )?;
        Ok(changed)
    }

    pub fn update_queued_followup(
        &self,
        session_id: &str,
        entry_id: &str,
        new_text: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let existing_json: Option<String> = conn
            .query_row(
                "SELECT content_json FROM queued_followups WHERE id = ?1 AND session_id = ?2",
                params![entry_id, session_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(existing_json) = existing_json else {
            return Err(StoreError::NotFound(format!("queued entry {entry_id}")));
        };
        let mut parts: Vec<Value> = Vec::new();
        if !new_text.trim().is_empty() {
            parts.push(serde_json::json!({ "type": "text", "text": new_text.trim() }));
        }
        if let Ok(Value::Array(old_parts)) = serde_json::from_str::<Value>(&existing_json) {
            for part in old_parts {
                if part.get("type").and_then(Value::as_str) == Some("artifact") {
                    parts.push(part);
                }
            }
        }
        if parts.is_empty() {
            return Err(StoreError::InvalidState("请输入消息或保留附件".into()));
        }
        let content = Value::Array(parts);
        let changed = conn.execute(
            "UPDATE queued_followups SET content_json = ?1, updated_at = ?2
             WHERE id = ?3 AND session_id = ?4",
            params![serde_json::to_string(&content)?, Utc::now().to_rfc3339(), entry_id, session_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("queued entry {entry_id}")));
        }
        Ok(())
    }

    pub fn delete_queued_followup(&self, session_id: &str, entry_id: &str) -> Result<Option<QueuedFollowUpRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let existing = conn
            .query_row(
                "SELECT id, session_id, mode, content_json, created_at, updated_at
                 FROM queued_followups WHERE id = ?1 AND session_id = ?2",
                params![entry_id, session_id],
                |r| {
                    let cj: String = r.get(3)?;
                    Ok(QueuedFollowUpRecord {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        mode: r.get(2)?,
                        content: serde_json::from_str(&cj).unwrap_or_else(|_| serde_json::json!([])),
                        created_at: parse_dt(&r.get::<_, String>(4)?),
                        updated_at: parse_dt(&r.get::<_, String>(5)?),
                    })
                },
            )
            .optional()?;
        conn.execute(
            "DELETE FROM queued_followups WHERE id = ?1 AND session_id = ?2",
            params![entry_id, session_id],
        )?;
        Ok(existing)
    }

    // ---- Session Helpers: Rewind (Edit Turn), Pending Approvals & Internal Session Exclusion ----

    pub fn rewind_session_from_item(&self, session_id: &str, item_id: &str) -> Result<usize, StoreError> {
        let conn = self.conn.lock().unwrap();
        let seq: Option<i64> = conn
            .query_row(
                "SELECT seq FROM transcript_items WHERE id = ?1 AND session_id = ?2",
                params![item_id, session_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(target_seq) = seq else {
            return Ok(0);
        };
        let deleted = conn.execute(
            "DELETE FROM transcript_items WHERE session_id = ?1 AND seq >= ?2",
            params![session_id, target_seq],
        )?;
        // If we rewound into or before a compaction boundary, clear stale compaction state.
        let prev_kept: Option<i64> = conn
            .query_row(
                "SELECT compaction_first_kept_seq FROM sessions WHERE id = ?1",
                params![session_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten();
        if prev_kept.map(|k| target_seq <= k).unwrap_or(false) {
            let _ = conn.execute(
                "UPDATE sessions SET compaction_first_kept_seq = NULL, compaction_summary = NULL WHERE id = ?1",
                params![session_id],
            );
        }
        conn.execute(
            "UPDATE sessions SET revision = revision + 1, context_usage_json = NULL, updated_at = ?1 WHERE id = ?2",
            params![Utc::now().to_rfc3339(), session_id],
        )?;
        Ok(deleted)
    }

    // ---- Model Context Mode & Thinking Override ----

    pub fn set_model_context_mode(
        &self,
        model_id: &str,
        context_mode: Option<&str>,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE models SET context_mode = ?1 WHERE id = ?2",
            params![context_mode, model_id],
        )?;
        Ok(())
    }

    pub fn get_model_context_mode(&self, model_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT context_mode FROM models WHERE id = ?1",
            params![model_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
    }

    pub fn set_model_thinking_override(
        &self,
        model_id: &str,
        thinking_override: Option<&Value>,
    ) -> Result<(), StoreError> {
        let serialized = thinking_override
            .map(serde_json::to_string)
            .transpose()?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE models SET thinking_override_json = ?1 WHERE id = ?2",
            params![serialized, model_id],
        )?;
        Ok(())
    }

    pub fn get_model_thinking_override(&self, model_id: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT thinking_override_json FROM models WHERE id = ?1",
            params![model_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    }

    // ---- Session Context Usage, Compaction State & Per-Request Cache Telemetry ----

    pub fn bump_session_revision(&self, session_id: &str) -> Result<i64, StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
            params![now, session_id],
        )?;
        let rev: i64 = conn.query_row(
            "SELECT revision FROM sessions WHERE id = ?1",
            params![session_id],
            |r| r.get(0),
        )?;
        Ok(rev)
    }

    pub fn set_session_context_usage(
        &self,
        session_id: &str,
        usage: Option<&ContextUsageState>,
    ) -> Result<i64, StoreError> {
        let serialized = usage.map(serde_json::to_string).transpose()?;
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions
             SET context_usage_json = ?1, revision = revision + 1, updated_at = ?2
             WHERE id = ?3",
            params![serialized, now, session_id],
        )?;
        let rev: i64 = conn
            .query_row(
                "SELECT revision FROM sessions WHERE id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok(rev)
    }

    pub fn get_session_context_usage(&self, session_id: &str) -> Option<ContextUsageState> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT context_usage_json FROM sessions WHERE id = ?1",
            params![session_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<ContextUsageState>(&s).ok())
    }

    pub fn set_session_compaction_state(
        &self,
        session_id: &str,
        first_kept_seq: Option<i64>,
        summary: Option<&str>,
    ) -> Result<(), StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions
             SET compaction_first_kept_seq = ?1, compaction_summary = ?2, updated_at = ?3
             WHERE id = ?4",
            params![first_kept_seq, summary, now, session_id],
        )?;
        Ok(())
    }

    pub fn get_session_compaction_state(&self, session_id: &str) -> CompactionState {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT compaction_first_kept_seq, compaction_summary FROM sessions WHERE id = ?1",
            params![session_id],
            |r| {
                Ok(CompactionState {
                    first_kept_seq: r.get(0)?,
                    summary: r.get(1)?,
                })
            },
        )
        .unwrap_or_default()
    }

    pub fn save_usage_request(&self, req: &UsageRequestRecord) -> Result<(), StoreError> {
        let diag_json = req
            .cache_diagnostic
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let ev_json = req
            .cache_usage_evidence
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO session_usage_requests (
                id, session_id, run_id, model_provider, model_id,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                started_at, finished_at, first_content_at,
                cache_diagnostic_json, cache_usage_evidence_json,
                purpose, data_source, status, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(id) DO UPDATE SET
                input_tokens = excluded.input_tokens,
                output_tokens = excluded.output_tokens,
                cache_read_tokens = excluded.cache_read_tokens,
                cache_write_tokens = excluded.cache_write_tokens,
                finished_at = excluded.finished_at,
                first_content_at = excluded.first_content_at,
                cache_diagnostic_json = excluded.cache_diagnostic_json,
                cache_usage_evidence_json = excluded.cache_usage_evidence_json,
                status = excluded.status",
            params![
                req.request_id,
                req.session_id,
                req.run_id,
                req.model_provider,
                req.model_id,
                req.usage.input_tokens as i64,
                req.usage.output_tokens as i64,
                req.usage.cache_read_tokens as i64,
                req.usage.cache_write_tokens as i64,
                req.started_at,
                req.finished_at,
                req.first_content_at,
                diag_json,
                ev_json,
                req.purpose,
                req.data_source,
                req.status,
                req.created_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn list_usage_requests(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<UsageRequestRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, run_id, model_provider, model_id,
                    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                    started_at, finished_at, first_content_at,
                    cache_diagnostic_json, cache_usage_evidence_json,
                    purpose, data_source, status, created_at
             FROM session_usage_requests
             WHERE session_id = ?1
             ORDER BY created_at ASC, rowid ASC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![session_id, limit as i64], row_to_usage_request)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_usage_requests_by_workspace(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<UsageRequestRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        if let Some(ws) = workspace_id {
            let mut stmt = conn.prepare(
                "SELECT r.id, r.session_id, r.run_id, r.model_provider, r.model_id,
                        r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_write_tokens,
                        r.started_at, r.finished_at, r.first_content_at,
                        r.cache_diagnostic_json, r.cache_usage_evidence_json,
                        r.purpose, r.data_source, r.status, r.created_at
                 FROM session_usage_requests r
                 INNER JOIN sessions s ON s.id = r.session_id
                 WHERE s.workspace_id = ?1
                 ORDER BY r.created_at ASC, r.rowid ASC",
            )?;
            for item in stmt.query_map(params![ws], row_to_usage_request)? {
                out.push(item?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, run_id, model_provider, model_id,
                        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                        started_at, finished_at, first_content_at,
                        cache_diagnostic_json, cache_usage_evidence_json,
                        purpose, data_source, status, created_at
                 FROM session_usage_requests
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            for item in stmt.query_map([], row_to_usage_request)? {
                out.push(item?);
            }
        }
        Ok(out)
    }

    pub fn list_pending_approvals(&self, session_id: &str) -> Result<Vec<ApprovalRequest>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, run_id, tool_name, summary, arguments_json, status, created_at, resolved_at
             FROM approvals WHERE session_id = ?1 AND status = 'pending' ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id], |r| {
                let args_s: String = r.get(5)?;
                let st_s: String = r.get(6)?;
                Ok(ApprovalRequest {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    run_id: r.get(2)?,
                    tool_name: r.get(3)?,
                    summary: r.get(4)?,
                    arguments: serde_json::from_str(&args_s).unwrap_or_else(|_| serde_json::json!({})),
                    status: match st_s.as_str() {
                        "approved" => ApprovalStatus::Approved,
                        "denied" => ApprovalStatus::Denied,
                        "cancelled" => ApprovalStatus::Cancelled,
                        _ => ApprovalStatus::Pending,
                    },
                    created_at: parse_dt(&r.get::<_, String>(7)?),
                    resolved_at: r.get::<_, Option<String>>(8)?.map(|s| parse_dt(&s)),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_internal_session_ids(&self) -> HashSet<String> {
        let conn = self.conn.lock().unwrap();
        let mut set = HashSet::new();
        if let Ok(mut stmt) = conn.prepare("SELECT session_id FROM agent_team_members") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for id in rows.flatten() {
                    set.insert(id);
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare("SELECT state_json FROM persistent_agent_teams") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for raw in rows.flatten() {
                    if let Ok(team) = serde_json::from_str::<PersistentAgentTeam>(&raw) {
                        for m in &team.members {
                            if Some(m.session_id.as_str()) != team.source_session_id.as_deref()
                                && (!m.lead || team.source_session_id.is_some())
                            {
                                set.insert(m.session_id.clone());
                            }
                        }
                    }
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare("SELECT session_id FROM automations WHERE execution_json IS NOT NULL") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for id in rows.flatten() {
                    set.insert(id);
                }
            }
        }
        set
    }

    // ---- Official Direct-Login Account Credentials (Encrypted & Strictly Isolated) ----

    pub fn save_official_credential(
        &self,
        provider: &str,
        cred: &OfficialCredential,
    ) -> Result<(), StoreError> {
        if !is_official_provider(provider) {
            return Err(StoreError::InvalidState(format!(
                "unknown official provider: {provider}"
            )));
        }
        if cred.access.is_empty() || cred.refresh.is_empty() || cred.expires_at < 0 {
            return Err(StoreError::InvalidState(
                "invalid official account credential".into(),
            ));
        }
        let serialized = serde_json::to_string(cred)?;
        let encrypted = crypto::encrypt_secret(&self.master_key, &serialized)?;
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO official_accounts (provider, encrypted_payload, expires_at, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(provider) DO UPDATE SET
                 encrypted_payload = excluded.encrypted_payload,
                 expires_at = excluded.expires_at,
                 updated_at = excluded.updated_at",
            params![provider, encrypted, cred.expires_at, now],
        )?;
        Ok(())
    }

    pub fn get_official_credential(
        &self,
        provider: &str,
    ) -> Result<Option<OfficialCredential>, StoreError> {
        if !is_official_provider(provider) {
            return Ok(None);
        }
        let conn = self.conn.lock().unwrap();
        let encrypted: Option<String> = conn
            .query_row(
                "SELECT encrypted_payload FROM official_accounts WHERE provider = ?1",
                params![provider],
                |r| r.get(0),
            )
            .optional()?;
        match encrypted {
            Some(enc) => {
                let raw = crypto::decrypt_secret(&self.master_key, &enc)?;
                let cred: OfficialCredential = serde_json::from_str(&raw)?;
                Ok(Some(cred))
            }
            None => Ok(None),
        }
    }

    pub fn list_official_credentials(&self) -> Result<Vec<(String, OfficialCredential)>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT provider, encrypted_payload FROM official_accounts ORDER BY provider ASC",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::new();
        for (provider, enc) in rows {
            if !is_official_provider(&provider) {
                continue;
            }
            let raw = crypto::decrypt_secret(&self.master_key, &enc)?;
            let cred: OfficialCredential = serde_json::from_str(&raw)?;
            out.push((provider, cred));
        }
        Ok(out)
    }

    pub fn delete_official_credential(&self, provider: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM official_accounts WHERE provider = ?1",
            params![provider],
        )?;
        Ok(())
    }

    // ---- Global User Rules, Autonomy Settings & Long-Term User Memories ----

    pub fn global_rules_path(&self) -> std::path::PathBuf {
        self.data_dir.join("USER_RULES.md")
    }

    pub fn read_global_rules(&self) -> Result<String, StoreError> {
        let path = self.global_rules_path();
        if !path.exists() {
            return Ok(String::new());
        }
        let bytes = std::fs::read(&path)?;
        let bounded = if bytes.len() > 64 * 1024 {
            &bytes[..64 * 1024]
        } else {
            &bytes[..]
        };
        Ok(String::from_utf8_lossy(bounded).to_string())
    }

    pub fn write_global_rules(&self, content: &str) -> Result<std::path::PathBuf, StoreError> {
        if content.len() > 64 * 1024 {
            return Err(StoreError::InvalidState(
                "全局规则内容不能超过 64 KB".into(),
            ));
        }
        std::fs::create_dir_all(&self.data_dir)?;
        let path = self.global_rules_path();
        std::fs::write(&path, content)?;
        Ok(path)
    }

    fn autonomy_settings_path(&self) -> std::path::PathBuf {
        self.data_dir.join("autonomy-settings.json")
    }

    pub fn get_autonomy_settings(&self) -> UserAutonomySettings {
        let path = self.autonomy_settings_path();
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<UserAutonomySettings>(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_autonomy_settings(
        &self,
        settings: &UserAutonomySettings,
    ) -> Result<UserAutonomySettings, StoreError> {
        std::fs::create_dir_all(&self.data_dir)?;
        let path = self.autonomy_settings_path();
        std::fs::write(&path, serde_json::to_string_pretty(settings)?)?;
        Ok(settings.clone())
    }

    pub fn list_user_memories(
        &self,
        workspace_id: Option<&str>,
        include_disabled: bool,
    ) -> Result<Vec<UserMemoryRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let enabled_clause = if include_disabled {
            ""
        } else {
            " AND enabled = 1"
        };
        let mut out = Vec::new();
        if let Some(ws) = workspace_id.filter(|s| !s.trim().is_empty()) {
            let sql = format!(
                "SELECT id, scope, workspace_id, category, title, content, enabled, source, created_at, updated_at
                 FROM user_memories
                 WHERE (scope = 'global' OR (scope = 'workspace' AND workspace_id = ?1)){enabled_clause}
                 ORDER BY CASE scope WHEN 'global' THEN 0 ELSE 1 END, updated_at DESC
                 LIMIT 200"
            );
            let mut stmt = conn.prepare(&sql)?;
            for row in stmt.query_map(params![ws], row_to_user_memory)? {
                out.push(row?);
            }
        } else {
            let sql = format!(
                "SELECT id, scope, workspace_id, category, title, content, enabled, source, created_at, updated_at
                 FROM user_memories
                 WHERE scope = 'global'{enabled_clause}
                 ORDER BY updated_at DESC
                 LIMIT 200"
            );
            let mut stmt = conn.prepare(&sql)?;
            for row in stmt.query_map([], row_to_user_memory)? {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn get_user_memory(&self, id: &str) -> Result<UserMemoryRecord, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, scope, workspace_id, category, title, content, enabled, source, created_at, updated_at
             FROM user_memories WHERE id = ?1",
            params![id],
            row_to_user_memory,
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("user memory {id}")))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_user_memory(
        &self,
        id: Option<&str>,
        scope: &str,
        workspace_id: Option<&str>,
        category: &str,
        title: &str,
        content: &str,
        enabled: bool,
        source: &str,
    ) -> Result<UserMemoryRecord, StoreError> {
        let title = title.trim();
        let content = content.trim();
        if title.is_empty() || content.is_empty() {
            return Err(StoreError::InvalidState(
                "记忆标题和内容不能为空".into(),
            ));
        }
        if content.len() > 16 * 1024 {
            return Err(StoreError::InvalidState(
                "单条长期记忆内容不能超过 16 KB".into(),
            ));
        }
        let norm_scope = if scope == "workspace" && workspace_id.map(|s| !s.trim().is_empty()).unwrap_or(false) {
            "workspace"
        } else {
            "global"
        };
        let norm_ws = if norm_scope == "workspace" {
            workspace_id.map(|s| s.trim().to_string())
        } else {
            None
        };
        let norm_category = match category.trim() {
            "rule" | "preference" | "fact" | "workflow" => category.trim(),
            _ => "preference",
        };
        let norm_source = if source == "agent" { "agent" } else { "user" };
        let now = Utc::now();
        let now_str = now.to_rfc3339();

        let conn = self.conn.lock().unwrap();
        // Resolve explicit id or upsert by matching (scope, workspace_id, lower(title))
        let existing_id: Option<String> = if let Some(explicit_id) = id.map(str::trim).filter(|s| !s.is_empty()) {
            conn.query_row(
                "SELECT id FROM user_memories WHERE id = ?1",
                params![explicit_id],
                |r| r.get(0),
            )
            .optional()?
        } else if let Some(ref ws) = norm_ws {
            conn.query_row(
                "SELECT id FROM user_memories WHERE scope = 'workspace' AND workspace_id = ?1 AND lower(title) = lower(?2) LIMIT 1",
                params![ws, title],
                |r| r.get(0),
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT id FROM user_memories WHERE scope = 'global' AND lower(title) = lower(?1) LIMIT 1",
                params![title],
                |r| r.get(0),
            )
            .optional()?
        };

        let target_id = if let Some(found_id) = existing_id {
            conn.execute(
                "UPDATE user_memories
                 SET scope = ?1, workspace_id = ?2, category = ?3, title = ?4, content = ?5,
                     enabled = ?6, source = ?7, updated_at = ?8
                 WHERE id = ?9",
                params![
                    norm_scope,
                    norm_ws,
                    norm_category,
                    title,
                    content,
                    if enabled { 1 } else { 0 },
                    norm_source,
                    now_str,
                    found_id
                ],
            )?;
            found_id
        } else {
            let new_id = format!("umem_{}", Uuid::new_v4().simple());
            conn.execute(
                "INSERT INTO user_memories (
                    id, scope, workspace_id, category, title, content, enabled, source, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    new_id,
                    norm_scope,
                    norm_ws,
                    norm_category,
                    title,
                    content,
                    if enabled { 1 } else { 0 },
                    norm_source,
                    now_str,
                    now_str
                ],
            )?;
            new_id
        };
        drop(conn);
        self.get_user_memory(&target_id)
    }

    pub fn set_user_memory_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<UserMemoryRecord, StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE user_memories SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
            params![if enabled { 1 } else { 0 }, now, id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("user memory {id}")));
        }
        drop(conn);
        self.get_user_memory(id)
    }

    pub fn delete_user_memory(&self, id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute("DELETE FROM user_memories WHERE id = ?1", params![id])?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("user memory {id}")));
        }
        Ok(())
    }
}

fn row_to_user_memory(r: &rusqlite::Row<'_>) -> rusqlite::Result<UserMemoryRecord> {
    Ok(UserMemoryRecord {
        id: r.get(0)?,
        scope: r.get(1)?,
        workspace_id: r.get(2)?,
        category: r.get(3)?,
        title: r.get(4)?,
        content: r.get(5)?,
        enabled: r.get::<_, i64>(6)? != 0,
        source: r.get(7)?,
        created_at: parse_dt(&r.get::<_, String>(8)?),
        updated_at: parse_dt(&r.get::<_, String>(9)?),
    })
}

fn row_to_usage_request(r: &rusqlite::Row<'_>) -> rusqlite::Result<UsageRequestRecord> {
    let diag_str: Option<String> = r.get(12)?;
    let ev_str: Option<String> = r.get(13)?;
    Ok(UsageRequestRecord {
        request_id: r.get(0)?,
        session_id: r.get(1)?,
        run_id: r.get(2)?,
        model_provider: r.get(3)?,
        model_id: r.get(4)?,
        usage: TokenUsage {
            input_tokens: r.get::<_, i64>(5)? as u64,
            output_tokens: r.get::<_, i64>(6)? as u64,
            cache_read_tokens: r.get::<_, i64>(7)? as u64,
            cache_write_tokens: r.get::<_, i64>(8)? as u64,
        },
        started_at: r.get(9)?,
        finished_at: r.get(10)?,
        first_content_at: r.get(11)?,
        cache_diagnostic: diag_str
            .and_then(|s| serde_json::from_str::<PromptCacheDiagnostic>(&s).ok()),
        cache_usage_evidence: ev_str
            .and_then(|s| serde_json::from_str::<CacheUsageEvidence>(&s).ok()),
        purpose: r.get(14)?,
        data_source: r.get(15)?,
        status: r.get(16)?,
        created_at: parse_dt(&r.get::<_, String>(17)?),
    })
}
