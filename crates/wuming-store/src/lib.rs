mod crypto;
mod extended;
pub mod session_title;

pub use extended::ChildSessionOptions;
pub use session_title::{
    extract_clean_prompt_excerpt, is_default_session_title, sanitize_ai_session_title,
    suggest_fallback_session_title, DEFAULT_SESSION_TITLE,
};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use uuid::Uuid;
use wuming_protocol::{
    ApprovalPolicy, ApprovalRequest, ApprovalStatus, ArtifactMetadata, ModelProfile, ProviderKind,
    RunRecord, RunStatus, SandboxPolicy, SessionRecord, ThinkingLevel, TokenUsage, ToolCallSpec,
    TranscriptItem, TranscriptRole, WorkspaceRecord,
};

pub const IMPLICIT_WORKSPACE_ID: &str = "local-workspace";

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("crypto error: {0}")]
    Crypto(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
}

#[derive(Debug, Clone)]
pub struct UpsertModelInput {
    pub name: String,
    pub provider: ProviderKind,
    pub base_url: String,
    pub model_id: String,
    pub api_key: Option<String>,
    pub context_window: u32,
    pub max_output_tokens: u32,
    pub set_default: bool,
}

#[derive(Debug, Clone)]
pub struct NewTranscriptItem {
    pub session_id: String,
    pub run_id: Option<String>,
    pub role: TranscriptRole,
    pub content: String,
    pub prompt_context: Option<String>,
    pub reasoning: Option<String>,
    pub reasoning_signature: Option<String>,
    pub tool_calls: Vec<ToolCallSpec>,
    pub tool_call_id: Option<String>,
    pub tool_name: Option<String>,
    pub is_error: bool,
    pub artifact_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RecoveryReport {
    pub interrupted_runs: usize,
    pub cancelled_approvals: usize,
}

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    data_dir: PathBuf,
    artifacts_dir: PathBuf,
    master_key: [u8; 32],
}

impl Store {
    pub fn open(data_dir: impl AsRef<Path>) -> Result<(Self, RecoveryReport), StoreError> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let artifacts_dir = data_dir.join("artifacts");
        fs::create_dir_all(&artifacts_dir)?;

        let master_key = crypto::load_or_create_master_key(&data_dir)?;
        let db_path = data_dir.join("wuming-rust.db");
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16000;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;

        init_schema(&conn)?;
        extended::init_extended_schema(&conn)?;

        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            data_dir,
            artifacts_dir,
            master_key,
        };

        store.ensure_default_demo_model()?;
        if let Ok(default_model) = store.get_default_model() {
            let _ = store.migrate_orphaned_sessions_to_model(&default_model.id);
        }
        let report = store.reconcile_interrupted_runs()?;
        let _ = store.backfill_default_session_titles();
        Ok((store, report))
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn artifacts_dir(&self) -> &Path {
        &self.artifacts_dir
    }

    pub fn artifact_storage_path(&self, meta: &ArtifactMetadata) -> PathBuf {
        self.artifacts_dir.join(&meta.sha256)
    }

    pub fn checkpoint_wal(&self) {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    fn ensure_default_demo_model(&self) -> Result<(), StoreError> {
        let count: i64 = {
            let conn = self.conn.lock().unwrap();
            conn.query_row("SELECT COUNT(*) FROM models", [], |row| row.get(0))?
        };
        if count == 0 {
            self.upsert_model(UpsertModelInput {
                name: "demo".into(),
                provider: ProviderKind::Demo,
                base_url: "local://demo".into(),
                model_id: "wuming-rust-demo-v1".into(),
                api_key: None,
                context_window: 128_000,
                max_output_tokens: 4_096,
                set_default: true,
            })?;
        }
        Ok(())
    }

    pub fn reconcile_interrupted_runs(&self) -> Result<RecoveryReport, StoreError> {
        let now = Utc::now().to_rfc3339();
        let (interrupted_runs, cancelled_approvals, affected_sessions) = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "SELECT DISTINCT session_id FROM runs WHERE status IN ('queued', 'running')",
            )?;
            let sessions: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            drop(stmt);

            let interrupted_runs = conn.execute(
                "UPDATE runs
                 SET status = 'interrupted',
                     error_message = COALESCE(error_message, 'Interrupted due to process restart'),
                     finished_at = COALESCE(finished_at, ?1)
                 WHERE status IN ('queued', 'running')",
                params![now],
            )?;
            let cancelled_approvals = conn.execute(
                "UPDATE approvals
                 SET status = 'cancelled',
                     resolved_at = COALESCE(resolved_at, ?1)
                 WHERE status = 'pending'",
                params![now],
            )?;
            (interrupted_runs, cancelled_approvals, sessions)
        };

        // Heal any dangling tool_calls left at the tail of interrupted sessions so
        // restarted sessions neither get stuck in "queued" UI state nor fail on next turn.
        for session_id in affected_sessions {
            let Ok(items) = self.list_transcript(&session_id) else {
                continue;
            };
            let mut completed_ids: HashSet<String> = HashSet::new();
            let mut tail_assistant: Option<&TranscriptItem> = None;
            for item in items.iter().rev() {
                if item.role == TranscriptRole::Tool {
                    if let Some(ref tid) = item.tool_call_id {
                        completed_ids.insert(tid.clone());
                    }
                    continue;
                }
                if item.role == TranscriptRole::Assistant && !item.tool_calls.is_empty() {
                    tail_assistant = Some(item);
                }
                break;
            }
            if let Some(assistant) = tail_assistant {
                for tc in &assistant.tool_calls {
                    if !tc.id.trim().is_empty() && !completed_ids.contains(&tc.id) {
                        let _ = self.append_transcript_item(NewTranscriptItem {
                            session_id: session_id.clone(),
                            run_id: assistant.run_id.clone(),
                            role: TranscriptRole::Tool,
                            content: "工具执行因程序重启中断，未返回结果。".into(),
                            prompt_context: None,
                            reasoning: None,
                            reasoning_signature: None,
                            tool_calls: vec![],
                            tool_call_id: Some(tc.id.clone()),
                            tool_name: Some(tc.name.clone()),
                            is_error: true,
                            artifact_id: None,
                        });
                    }
                }
            }
        }

        Ok(RecoveryReport {
            interrupted_runs,
            cancelled_approvals,
        })
    }

    // ---- Workspaces ----

    pub fn ensure_workspace(
        &self,
        root_path: impl AsRef<Path>,
        name: Option<&str>,
    ) -> Result<WorkspaceRecord, StoreError> {
        let canonical = dunce::canonicalize(root_path.as_ref())?;
        if !canonical.is_dir() {
            return Err(StoreError::InvalidState(format!(
                "workspace path is not a directory: {}",
                canonical.display()
            )));
        }
        let root_str = canonical.to_string_lossy().to_string();
        let conn = self.conn.lock().unwrap();

        if let Some(existing) = conn
            .query_row(
                "SELECT id, name, root_path, created_at, updated_at FROM workspaces WHERE root_path = ?1",
                params![root_str],
                row_to_workspace,
            )
            .optional()?
        {
            return Ok(existing);
        }

        let now = Utc::now();
        let derived_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                canonical
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| "workspace".into());

        let record = WorkspaceRecord {
            id: format!("ws_{}", Uuid::new_v4().simple()),
            name: derived_name,
            root_path: root_str,
            created_at: now,
            updated_at: now,
        };

        conn.execute(
            "INSERT INTO workspaces (id, name, root_path, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                record.id,
                record.name,
                record.root_path,
                record.created_at.to_rfc3339(),
                record.updated_at.to_rfc3339(),
            ],
        )?;

        Ok(record)
    }

    pub fn ensure_default_workspace(&self) -> Result<WorkspaceRecord, StoreError> {
        let dir = self.data_dir.join("workspace");
        fs::create_dir_all(&dir)?;
        let canonical = dunce::canonicalize(&dir)?;
        let root_str = canonical.to_string_lossy().to_string();
        let conn = self.conn.lock().unwrap();

        if let Some(existing) = conn
            .query_row(
                "SELECT id, name, root_path, created_at, updated_at FROM workspaces WHERE id = ?1",
                params![IMPLICIT_WORKSPACE_ID],
                row_to_workspace,
            )
            .optional()?
        {
            return Ok(existing);
        }

        if let Some(existing) = conn
            .query_row(
                "SELECT id, name, root_path, created_at, updated_at FROM workspaces WHERE root_path = ?1",
                params![root_str],
                row_to_workspace,
            )
            .optional()?
        {
            return Ok(existing);
        }

        let now = Utc::now();
        let record = WorkspaceRecord {
            id: IMPLICIT_WORKSPACE_ID.to_string(),
            name: "Local workspace".to_string(),
            root_path: root_str,
            created_at: now,
            updated_at: now,
        };

        conn.execute(
            "INSERT INTO workspaces (id, name, root_path, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                record.id,
                record.name,
                record.root_path,
                record.created_at.to_rfc3339(),
                record.updated_at.to_rfc3339(),
            ],
        )?;

        Ok(record)
    }

    pub fn get_workspace(&self, id: &str) -> Result<WorkspaceRecord, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, name, root_path, created_at, updated_at FROM workspaces WHERE id = ?1",
            params![id],
            row_to_workspace,
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("workspace {id}")))
    }

    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, root_path, created_at, updated_at
             FROM workspaces
             ORDER BY CASE WHEN id = ?1 THEN 1 ELSE 0 END, updated_at DESC",
        )?;
        let rows = stmt
            .query_map(params![IMPLICIT_WORKSPACE_ID], row_to_workspace)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn rename_workspace(&self, id: &str, name: &str) -> Result<WorkspaceRecord, StoreError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidState("workspace name cannot be empty".into()));
        }
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE workspaces SET name = ?1, updated_at = ?2 WHERE id = ?3",
            params![trimmed, now, id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("workspace {id}")));
        }
        drop(conn);
        self.get_workspace(id)
    }

    pub fn delete_workspace(&self, id: &str) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM artifacts WHERE workspace_id = ?1", params![id])?;
        tx.execute("DELETE FROM goals WHERE workspace_id = ?1", params![id])?;
        tx.execute("DELETE FROM automations WHERE workspace_id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM approvals WHERE session_id IN (SELECT id FROM sessions WHERE workspace_id = ?1)",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM trajectory_events WHERE run_id IN (SELECT id FROM runs WHERE session_id IN (SELECT id FROM sessions WHERE workspace_id = ?1))",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM runs WHERE session_id IN (SELECT id FROM sessions WHERE workspace_id = ?1)",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM transcript_items WHERE session_id IN (SELECT id FROM sessions WHERE workspace_id = ?1)",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM session_memories WHERE session_id IN (SELECT id FROM sessions WHERE workspace_id = ?1)",
            params![id],
        )?;
        tx.execute("DELETE FROM user_memories WHERE workspace_id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM agent_team_messages WHERE team_id IN (SELECT id FROM agent_teams WHERE workspace_id = ?1)",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM agent_team_tasks WHERE team_id IN (SELECT id FROM agent_teams WHERE workspace_id = ?1)",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM agent_team_members WHERE team_id IN (SELECT id FROM agent_teams WHERE workspace_id = ?1)",
            params![id],
        )?;
        tx.execute("DELETE FROM agent_teams WHERE workspace_id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM persistent_agent_team_history WHERE team_id IN (SELECT id FROM persistent_agent_teams WHERE workspace_id = ?1)",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM persistent_agent_team_actions WHERE team_id IN (SELECT id FROM persistent_agent_teams WHERE workspace_id = ?1)",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM persistent_agent_teams WHERE workspace_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM run_attestations WHERE session_id IN (SELECT id FROM sessions WHERE workspace_id = ?1)",
            params![id],
        )?;
        tx.execute("DELETE FROM sessions WHERE workspace_id = ?1", params![id])?;
        tx.execute("DELETE FROM workspaces WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    // ---- Models ----

    pub fn upsert_model(&self, input: UpsertModelInput) -> Result<ModelProfile, StoreError> {
        let name = input.name.trim().to_string();
        if name.is_empty() {
            return Err(StoreError::InvalidState("model name cannot be empty".into()));
        }
        let encrypted_key = match input.api_key {
            Some(ref k) if !k.trim().is_empty() => {
                Some(crypto::encrypt_secret(&self.master_key, k.trim())?)
            }
            _ => None,
        };

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;

        if input.set_default {
            tx.execute("UPDATE models SET is_default = 0", [])?;
        }

        let existing: Option<(String, Option<String>, i64, String)> = tx
            .query_row(
                "SELECT id, encrypted_api_key, is_default, created_at FROM models WHERE name = ?1",
                params![name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;

        let profile = if let Some((id, old_key, old_default, created_at_str)) = existing {
            let final_key = encrypted_key.or(old_key);
            let is_default = input.set_default || old_default != 0;
            tx.execute(
                "UPDATE models
                 SET provider = ?1, base_url = ?2, model_id = ?3,
                     context_window = ?4, max_output_tokens = ?5,
                     encrypted_api_key = ?6, is_default = ?7, updated_at = ?8
                 WHERE id = ?9",
                params![
                    input.provider.as_str(),
                    input.base_url.trim(),
                    input.model_id.trim(),
                    input.context_window,
                    input.max_output_tokens,
                    final_key,
                    if is_default { 1 } else { 0 },
                    now_str,
                    id,
                ],
            )?;
            ModelProfile {
                id,
                name,
                provider: input.provider,
                base_url: input.base_url.trim().to_string(),
                model_id: input.model_id.trim().to_string(),
                context_window: input.context_window,
                max_output_tokens: input.max_output_tokens,
                has_api_key: final_key.is_some(),
                is_default,
                created_at: parse_dt(&created_at_str),
                updated_at: now,
            }
        } else {
            let has_default: i64 = tx.query_row(
                "SELECT COUNT(*) FROM models WHERE is_default = 1",
                [],
                |row| row.get(0),
            )?;
            let is_default = input.set_default || has_default == 0;
            let id = format!("mdl_{}", Uuid::new_v4().simple());
            tx.execute(
                "INSERT INTO models (
                    id, name, provider, base_url, model_id,
                    context_window, max_output_tokens, encrypted_api_key,
                    is_default, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    id,
                    name,
                    input.provider.as_str(),
                    input.base_url.trim(),
                    input.model_id.trim(),
                    input.context_window,
                    input.max_output_tokens,
                    encrypted_key,
                    if is_default { 1 } else { 0 },
                    now_str,
                    now_str,
                ],
            )?;
            ModelProfile {
                id,
                name,
                provider: input.provider,
                base_url: input.base_url.trim().to_string(),
                model_id: input.model_id.trim().to_string(),
                context_window: input.context_window,
                max_output_tokens: input.max_output_tokens,
                has_api_key: encrypted_key.is_some(),
                is_default,
                created_at: now,
                updated_at: now,
            }
        };

        tx.commit()?;
        Ok(profile)
    }

    pub fn list_models(&self) -> Result<Vec<ModelProfile>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, provider, base_url, model_id, context_window, max_output_tokens,
                    encrypted_api_key IS NOT NULL, is_default, created_at, updated_at
             FROM models
             ORDER BY is_default DESC, name ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_model)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_model(&self, id_or_name: &str) -> Result<ModelProfile, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, name, provider, base_url, model_id, context_window, max_output_tokens,
                    encrypted_api_key IS NOT NULL, is_default, created_at, updated_at
             FROM models
             WHERE id = ?1 OR name = ?1",
            params![id_or_name],
            row_to_model,
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("model {id_or_name}")))
    }

    pub fn get_default_model(&self) -> Result<ModelProfile, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, name, provider, base_url, model_id, context_window, max_output_tokens,
                    encrypted_api_key IS NOT NULL, is_default, created_at, updated_at
             FROM models
             ORDER BY
                 CASE WHEN COALESCE(model_kind, 'chat') = 'chat' THEN 0 ELSE 1 END ASC,
                 is_default DESC,
                 CASE WHEN provider != 'demo' THEN 0 ELSE 1 END ASC,
                 updated_at DESC,
                 created_at ASC
             LIMIT 1",
            [],
            row_to_model,
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound("default model".into()))
    }

    pub fn get_model_api_key(&self, id_or_name: &str) -> Result<Option<String>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let encrypted: Option<String> = conn
            .query_row(
                "SELECT encrypted_api_key FROM models WHERE id = ?1 OR name = ?1",
                params![id_or_name],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        match encrypted {
            Some(enc) => Ok(Some(crypto::decrypt_secret(&self.master_key, &enc)?)),
            None => Ok(None),
        }
    }

    pub fn set_default_model(&self, id_or_name: &str) -> Result<ModelProfile, StoreError> {
        let target = self.get_model(id_or_name)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("UPDATE models SET is_default = 0", [])?;
        tx.execute(
            "UPDATE models SET is_default = 1, updated_at = ?1 WHERE id = ?2",
            params![Utc::now().to_rfc3339(), target.id],
        )?;
        tx.commit()?;
        drop(conn);
        self.get_model(&target.id)
    }

    pub(crate) fn reconcile_default_and_orphaned_sessions_tx(
        tx: &rusqlite::Transaction<'_>,
    ) -> Result<Option<String>, StoreError> {
        let has_default_chat: i64 = tx.query_row(
            "SELECT COUNT(*) FROM models WHERE is_default = 1 AND COALESCE(model_kind, 'chat') = 'chat'",
            [],
            |row| row.get(0),
        )?;
        let fallback_id: Option<String> = tx
            .query_row(
                "SELECT id
                 FROM models
                 ORDER BY
                     CASE WHEN COALESCE(model_kind, 'chat') = 'chat' THEN 0 ELSE 1 END ASC,
                     is_default DESC,
                     CASE WHEN provider != 'demo' THEN 0 ELSE 1 END ASC,
                     updated_at DESC,
                     created_at ASC
                 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(ref fid) = fallback_id {
            if has_default_chat == 0 {
                tx.execute("UPDATE models SET is_default = 0", [])?;
                tx.execute(
                    "UPDATE models SET is_default = 1 WHERE id = ?1",
                    params![fid],
                )?;
            }
            tx.execute(
                "UPDATE sessions
                 SET model_profile_id = ?1
                 WHERE model_profile_id NOT LIKE 'official:%'
                   AND model_profile_id NOT IN (SELECT id FROM models)",
                params![fid],
            )?;
        }
        Ok(fallback_id)
    }

    pub fn delete_model(&self, id_or_name: &str) -> Result<(), StoreError> {
        let target = self.get_model(id_or_name)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM models WHERE id = ?1", params![target.id])?;
        Self::reconcile_default_and_orphaned_sessions_tx(&tx)?;
        tx.commit()?;
        Ok(())
    }

    // ---- Sessions ----

    pub fn create_session(
        &self,
        workspace_id: &str,
        title: Option<&str>,
        model_profile_id: &str,
        sandbox_policy: SandboxPolicy,
        approval_policy: ApprovalPolicy,
    ) -> Result<SessionRecord, StoreError> {
        let now = Utc::now();
        let trimmed = title.map(str::trim).filter(|s| !s.is_empty());
        let (title, title_source) = match trimmed {
            Some(explicit) if !is_default_session_title(explicit) => {
                (explicit.to_string(), "user")
            }
            _ => (DEFAULT_SESSION_TITLE.to_string(), "default"),
        };

        let record = SessionRecord {
            id: format!("ses_{}", Uuid::new_v4().simple()),
            workspace_id: workspace_id.to_string(),
            title,
            model_profile_id: model_profile_id.to_string(),
            sandbox_policy,
            approval_policy,
            thinking_level: ThinkingLevel::Off,
            parent_session_id: None,
            source_tool_call_id: None,
            depth: 0,
            budget_usd: None,
            spent_usd: 0.0,
            revision: 0,
            archived: false,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cache_read_tokens: 0,
            total_cache_write_tokens: 0,
            created_at: now,
            updated_at: now,
        };

        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (
                id, workspace_id, title, title_source, model_profile_id,
                sandbox_policy, approval_policy, revision, archived,
                total_input_tokens, total_output_tokens, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, 0, 0, ?8, ?9)",
            params![
                record.id,
                record.workspace_id,
                record.title,
                title_source,
                record.model_profile_id,
                record.sandbox_policy.as_str(),
                record.approval_policy.as_str(),
                record.created_at.to_rfc3339(),
                record.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(record)
    }

    pub fn get_session(&self, id: &str) -> Result<SessionRecord, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, workspace_id, title, model_profile_id, sandbox_policy, approval_policy,
                    revision, archived, total_input_tokens, total_output_tokens, created_at, updated_at,
                    thinking_level, parent_session_id, depth, budget_usd, spent_usd,
                    total_cache_read_tokens, total_cache_write_tokens, source_tool_call_id
             FROM sessions WHERE id = ?1",
            params![id],
            row_to_session,
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("session {id}")))
    }

    pub fn list_sessions(
        &self,
        workspace_id: Option<&str>,
        include_archived: bool,
    ) -> Result<Vec<SessionRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut results = Vec::new();
        let base = "SELECT id, workspace_id, title, model_profile_id, sandbox_policy, approval_policy,
                           revision, archived, total_input_tokens, total_output_tokens, created_at, updated_at,
                           thinking_level, parent_session_id, depth, budget_usd, spent_usd,
                           total_cache_read_tokens, total_cache_write_tokens, source_tool_call_id
                    FROM sessions";
        match (workspace_id, include_archived) {
            (Some(ws), true) => {
                let mut stmt = conn.prepare(&format!("{base} WHERE workspace_id = ?1 ORDER BY updated_at DESC"))?;
                for item in stmt.query_map(params![ws], row_to_session)? {
                    results.push(item?);
                }
            }
            (Some(ws), false) => {
                let mut stmt = conn.prepare(&format!("{base} WHERE workspace_id = ?1 AND archived = 0 ORDER BY updated_at DESC"))?;
                for item in stmt.query_map(params![ws], row_to_session)? {
                    results.push(item?);
                }
            }
            (None, true) => {
                let mut stmt = conn.prepare(&format!("{base} ORDER BY updated_at DESC"))?;
                for item in stmt.query_map([], row_to_session)? {
                    results.push(item?);
                }
            }
            (None, false) => {
                let mut stmt = conn.prepare(&format!("{base} WHERE archived = 0 ORDER BY updated_at DESC"))?;
                for item in stmt.query_map([], row_to_session)? {
                    results.push(item?);
                }
            }
        }
        Ok(results)
    }

    pub fn update_session_policies(
        &self,
        session_id: &str,
        sandbox_policy: SandboxPolicy,
        approval_policy: ApprovalPolicy,
    ) -> Result<SessionRecord, StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE sessions
             SET sandbox_policy = ?1, approval_policy = ?2, updated_at = ?3
             WHERE id = ?4",
            params![
                sandbox_policy.as_str(),
                approval_policy.as_str(),
                now,
                session_id
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {session_id}")));
        }
        drop(conn);
        self.get_session(session_id)
    }

    pub fn update_session_model(
        &self,
        session_id: &str,
        model_profile_id: &str,
    ) -> Result<SessionRecord, StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE sessions SET model_profile_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![model_profile_id, now, session_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {session_id}")));
        }
        drop(conn);
        self.get_session(session_id)
    }

    /// Rebind a session's model profile without altering `updated_at` (used for automatic
    /// migration/healing so sidebar ordering stays stable).
    pub fn update_session_model_silent(
        &self,
        session_id: &str,
        model_profile_id: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET model_profile_id = ?1 WHERE id = ?2",
            params![model_profile_id, session_id],
        )?;
        Ok(())
    }

    pub fn rename_session(
        &self,
        session_id: &str,
        title: &str,
    ) -> Result<SessionRecord, StoreError> {
        let now = Utc::now().to_rfc3339();
        let trimmed = title.trim();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE sessions
             SET title = ?1, title_source = 'user', revision = revision + 1, updated_at = ?2
             WHERE id = ?3",
            params![trimmed, now, session_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {session_id}")));
        }
        drop(conn);
        self.get_session(session_id)
    }

    pub fn get_session_title_source(&self, session_id: &str) -> Result<String, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COALESCE(title_source, 'default') FROM sessions WHERE id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("session {session_id}")))
    }

    /// Atomically apply an automatic session title (`new_source` is `"fallback"` or `"ai"`).
    /// Respects user-locked titles (`title_source == "user"`) and optional CAS check against
    /// `expected_current_title` so stale background AI summaries never clobber a manual rename.
    pub fn apply_auto_session_title(
        &self,
        session_id: &str,
        new_title: &str,
        new_source: &str,
        expected_current_title: Option<&str>,
        touch_updated_at: bool,
    ) -> Result<Option<SessionRecord>, StoreError> {
        let trimmed = new_title.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let changed = {
            let conn = self.conn.lock().unwrap();
            let row: Option<(String, String)> = conn
                .query_row(
                    "SELECT title, COALESCE(title_source, 'default') FROM sessions WHERE id = ?1",
                    params![session_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((current_title, current_source)) = row else {
                return Ok(None);
            };
            if current_source == "user" {
                return Ok(None);
            }
            if new_source == "fallback" {
                if current_source != "default" || !is_default_session_title(&current_title) {
                    return Ok(None);
                }
            } else if new_source == "ai" {
                if current_source == "ai" {
                    return Ok(None);
                }
                if let Some(expected) = expected_current_title {
                    if current_title != expected && !is_default_session_title(&current_title) {
                        return Ok(None);
                    }
                } else if current_source == "default" && !is_default_session_title(&current_title) {
                    return Ok(None);
                }
            }
            if touch_updated_at {
                let now = Utc::now().to_rfc3339();
                conn.execute(
                    "UPDATE sessions
                     SET title = ?1, title_source = ?2, revision = revision + 1, updated_at = ?3
                     WHERE id = ?4 AND COALESCE(title_source, 'default') = ?5 AND title = ?6",
                    params![
                        trimmed,
                        new_source,
                        now,
                        session_id,
                        current_source,
                        current_title
                    ],
                )?
            } else {
                conn.execute(
                    "UPDATE sessions
                     SET title = ?1, title_source = ?2, revision = revision + 1
                     WHERE id = ?3 AND COALESCE(title_source, 'default') = ?4 AND title = ?5",
                    params![
                        trimmed,
                        new_source,
                        session_id,
                        current_source,
                        current_title
                    ],
                )?
            }
        };
        if changed == 0 {
            return Ok(None);
        }
        Ok(Some(self.get_session(session_id)?))
    }

    /// Backfill legacy/default sessions (`"新会话"`, `"新对话"`, etc.) that already have user
    /// messages, and normalize empty legacy `"新会话"` titles to `"新对话"`, without mutating
    /// historical `updated_at` timestamps.
    pub fn backfill_default_session_titles(&self) -> Result<usize, StoreError> {
        let candidates: Vec<(String, String)> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "SELECT id, title FROM sessions
                 WHERE parent_session_id IS NULL
                   AND COALESCE(title_source, 'default') = 'default'",
            )?;
            let rows = stmt
                .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .filter_map(Result::ok)
                .filter(|(_, title)| is_default_session_title(title))
                .collect();
            rows
        };

        let mut updated_count = 0usize;
        for (session_id, current_title) in candidates {
            let user_items: Vec<(String, Option<String>)> = {
                let conn = self.conn.lock().unwrap();
                let mut stmt = conn.prepare(
                    "SELECT content, artifact_id FROM transcript_items
                     WHERE session_id = ?1 AND role = 'user'
                     ORDER BY seq ASC
                     LIMIT 5",
                )?;
                let rows = stmt
                    .query_map(params![session_id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                    })?
                    .filter_map(Result::ok)
                    .collect();
                rows
            };

            let mut derived: Option<String> = None;
            for (content, artifact_ids_raw) in &user_items {
                let mut attachment_names = Vec::new();
                let mut image_count = 0usize;
                if let Some(raw_ids) = artifact_ids_raw {
                    for aid in raw_ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        if let Ok(meta) = self.get_artifact_meta(aid) {
                            if meta.mime_type.starts_with("image/") {
                                image_count += 1;
                            }
                            attachment_names.push(meta.filename);
                        } else {
                            image_count += 1;
                        }
                    }
                }
                if let Some(suggested) =
                    suggest_fallback_session_title(content, &attachment_names, image_count)
                {
                    derived = Some(suggested);
                    break;
                }
            }

            if let Some(suggested) = derived {
                if self
                    .apply_auto_session_title(&session_id, &suggested, "fallback", None, false)?
                    .is_some()
                {
                    updated_count += 1;
                }
            } else if current_title.trim() != DEFAULT_SESSION_TITLE {
                let conn = self.conn.lock().unwrap();
                let changed = conn.execute(
                    "UPDATE sessions
                     SET title = ?1
                     WHERE id = ?2 AND COALESCE(title_source, 'default') = 'default' AND title = ?3",
                    params![DEFAULT_SESSION_TITLE, session_id, current_title],
                )?;
                if changed > 0 {
                    updated_count += 1;
                }
            }
        }
        Ok(updated_count)
    }

    pub fn add_session_usage(
        &self,
        session_id: &str,
        usage: &TokenUsage,
    ) -> Result<(), StoreError> {
        self.add_session_usage_with_cost(session_id, usage, 0.0)
    }

    pub fn add_session_usage_with_cost(
        &self,
        session_id: &str,
        usage: &TokenUsage,
        cost_usd: f64,
    ) -> Result<(), StoreError> {
        let now = Utc::now().to_rfc3339();
        let safe_cost = if cost_usd.is_finite() && cost_usd > 0.0 {
            cost_usd
        } else {
            0.0
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions
             SET total_input_tokens = total_input_tokens + ?1,
                 total_output_tokens = total_output_tokens + ?2,
                 total_cache_read_tokens = total_cache_read_tokens + ?3,
                 total_cache_write_tokens = total_cache_write_tokens + ?4,
                 spent_usd = spent_usd + ?5,
                 updated_at = ?6
             WHERE id = ?7",
            params![
                usage.input_tokens as i64,
                usage.output_tokens as i64,
                usage.cache_read_tokens as i64,
                usage.cache_write_tokens as i64,
                safe_cost,
                now,
                session_id
            ],
        )?;
        Ok(())
    }

    // ---- Transcript ----

    pub fn append_transcript_item(
        &self,
        input: NewTranscriptItem,
    ) -> Result<TranscriptItem, StoreError> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let tool_calls_json = serde_json::to_string(&input.tool_calls)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;

        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM transcript_items WHERE session_id = ?1",
            params![input.session_id],
            |row| row.get(0),
        )?;

        let item = TranscriptItem {
            id: format!("itm_{}", Uuid::new_v4().simple()),
            session_id: input.session_id,
            run_id: input.run_id,
            seq: next_seq,
            role: input.role,
            content: input.content,
            prompt_context: input.prompt_context,
            reasoning: input.reasoning,
            reasoning_signature: input.reasoning_signature,
            tool_calls: input.tool_calls,
            tool_call_id: input.tool_call_id,
            tool_name: input.tool_name,
            is_error: input.is_error,
            artifact_id: input.artifact_id,
            created_at: now,
        };

        tx.execute(
            "INSERT INTO transcript_items (
                id, session_id, run_id, seq, role, content, prompt_context, reasoning, reasoning_signature,
                tool_calls_json, tool_call_id, tool_name, is_error, artifact_id, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                item.id,
                item.session_id,
                item.run_id,
                item.seq,
                role_to_str(item.role),
                item.content,
                item.prompt_context,
                item.reasoning,
                item.reasoning_signature,
                tool_calls_json,
                item.tool_call_id,
                item.tool_name,
                if item.is_error { 1 } else { 0 },
                item.artifact_id,
                now_str,
            ],
        )?;

        tx.execute(
            "UPDATE sessions SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
            params![now_str, item.session_id],
        )?;

        tx.commit()?;
        Ok(item)
    }

    pub fn list_transcript(&self, session_id: &str) -> Result<Vec<TranscriptItem>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, run_id, seq, role, content, reasoning,
                    tool_calls_json, tool_call_id, tool_name, is_error, artifact_id, created_at,
                    reasoning_signature, prompt_context
             FROM transcript_items
             WHERE session_id = ?1
             ORDER BY seq ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id], row_to_transcript_item)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- Runs ----

    pub fn create_run(&self, session_id: &str) -> Result<RunRecord, StoreError> {
        let now = Utc::now();
        let record = RunRecord {
            id: format!("run_{}", Uuid::new_v4().simple()),
            session_id: session_id.to_string(),
            status: RunStatus::Queued,
            attempts: 0,
            usage: TokenUsage::default(),
            error_message: None,
            created_at: now,
            started_at: None,
            finished_at: None,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO runs (
                id, session_id, status, attempts,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                error_message, created_at, started_at, finished_at
             ) VALUES (?1, ?2, ?3, 0, 0, 0, 0, 0, NULL, ?4, NULL, NULL)",
            params![
                record.id,
                record.session_id,
                record.status.as_str(),
                record.created_at.to_rfc3339(),
            ],
        )?;
        Ok(record)
    }

    pub fn mark_run_running(&self, run_id: &str) -> Result<(), StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE runs
             SET status = 'running', attempts = attempts + 1, started_at = COALESCE(started_at, ?1)
             WHERE id = ?2",
            params![now, run_id],
        )?;
        Ok(())
    }

    pub fn finish_run(
        &self,
        run_id: &str,
        status: RunStatus,
        usage: &TokenUsage,
        error_message: Option<&str>,
    ) -> Result<(), StoreError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE runs
             SET status = ?1,
                 input_tokens = ?2,
                 output_tokens = ?3,
                 cache_read_tokens = ?4,
                 cache_write_tokens = ?5,
                 error_message = ?6,
                 finished_at = ?7
             WHERE id = ?8",
            params![
                status.as_str(),
                usage.input_tokens as i64,
                usage.output_tokens as i64,
                usage.cache_read_tokens as i64,
                usage.cache_write_tokens as i64,
                error_message,
                now,
                run_id,
            ],
        )?;
        Ok(())
    }

    pub fn list_runs(&self, session_id: &str, limit: usize) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, status, attempts,
                    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                    error_message, created_at, started_at, finished_at
             FROM runs
             WHERE session_id = ?1
             ORDER BY created_at DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![session_id, limit as i64], row_to_run)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- Approvals ----

    pub fn create_approval(
        &self,
        session_id: &str,
        run_id: &str,
        tool_name: &str,
        summary: &str,
        arguments: &Value,
    ) -> Result<ApprovalRequest, StoreError> {
        let now = Utc::now();
        let req = ApprovalRequest {
            id: format!("apr_{}", Uuid::new_v4().simple()),
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            tool_name: tool_name.to_string(),
            summary: summary.to_string(),
            arguments: arguments.clone(),
            status: ApprovalStatus::Pending,
            created_at: now,
            resolved_at: None,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO approvals (
                id, session_id, run_id, tool_name, summary, arguments_json, status, created_at, resolved_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
            params![
                req.id,
                req.session_id,
                req.run_id,
                req.tool_name,
                req.summary,
                serde_json::to_string(&req.arguments)?,
                req.status.as_str(),
                req.created_at.to_rfc3339(),
            ],
        )?;
        Ok(req)
    }

    pub fn resolve_approval(
        &self,
        approval_id: &str,
        status: ApprovalStatus,
    ) -> Result<ApprovalRequest, StoreError> {
        if status == ApprovalStatus::Pending {
            return Err(StoreError::InvalidState(
                "cannot transition approval back to pending".into(),
            ));
        }
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE approvals
             SET status = ?1, resolved_at = ?2
             WHERE id = ?3 AND status = 'pending'",
            params![status.as_str(), now, approval_id],
        )?;
        if changed == 0 {
            return Err(StoreError::InvalidState(format!(
                "approval {approval_id} is not pending or does not exist"
            )));
        }
        let updated = conn.query_row(
            "SELECT id, session_id, run_id, tool_name, summary, arguments_json, status, created_at, resolved_at
             FROM approvals WHERE id = ?1",
            params![approval_id],
            row_to_approval,
        )?;
        Ok(updated)
    }

    // ---- Artifacts ----

    pub fn save_artifact(
        &self,
        workspace_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<ArtifactMetadata, StoreError> {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let sha256 = hex::encode(hasher.finalize());
        let storage_path = self.artifacts_dir.join(&sha256);
        if !storage_path.exists() {
            let tmp_path = self
                .artifacts_dir
                .join(format!("{}.tmp-{}", sha256, Uuid::new_v4().simple()));
            fs::write(&tmp_path, bytes)?;
            if fs::rename(&tmp_path, &storage_path).is_err() {
                let _ = fs::remove_file(&tmp_path);
            }
        }

        let now = Utc::now();
        let meta = ArtifactMetadata {
            id: format!("art_{}", Uuid::new_v4().simple()),
            workspace_id: workspace_id.to_string(),
            filename: filename.to_string(),
            mime_type: mime_type.to_string(),
            sha256,
            size_bytes: bytes.len() as u64,
            created_at: now,
        };

        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO artifacts (id, workspace_id, filename, mime_type, sha256, size_bytes, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                meta.id,
                meta.workspace_id,
                meta.filename,
                meta.mime_type,
                meta.sha256,
                meta.size_bytes as i64,
                meta.created_at.to_rfc3339(),
            ],
        )?;
        Ok(meta)
    }

    pub fn commit_artifact_temp_file(
        &self,
        workspace_id: &str,
        filename: &str,
        mime_type: &str,
        tmp_path: &Path,
        sha256: String,
        size_bytes: u64,
    ) -> Result<ArtifactMetadata, StoreError> {
        let storage_path = self.artifacts_dir.join(&sha256);
        if storage_path.exists() {
            let _ = fs::remove_file(tmp_path);
        } else if let Err(err) = fs::rename(tmp_path, &storage_path) {
            // If another concurrent upload finished writing the same SHA-256 first, accept it.
            if storage_path.exists() {
                let _ = fs::remove_file(tmp_path);
            } else {
                let _ = fs::remove_file(tmp_path);
                return Err(StoreError::Io(err));
            }
        }

        let now = Utc::now();
        let meta = ArtifactMetadata {
            id: format!("art_{}", Uuid::new_v4().simple()),
            workspace_id: workspace_id.to_string(),
            filename: filename.to_string(),
            mime_type: mime_type.to_string(),
            sha256,
            size_bytes,
            created_at: now,
        };

        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO artifacts (id, workspace_id, filename, mime_type, sha256, size_bytes, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                meta.id,
                meta.workspace_id,
                meta.filename,
                meta.mime_type,
                meta.sha256,
                meta.size_bytes as i64,
                meta.created_at.to_rfc3339(),
            ],
        )?;
        Ok(meta)
    }

    pub fn get_artifact_meta(&self, id: &str) -> Result<ArtifactMetadata, StoreError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT id, workspace_id, filename, mime_type, sha256, size_bytes, created_at
             FROM artifacts WHERE id = ?1",
            params![id],
            |row| {
                Ok(ArtifactMetadata {
                    id: row.get(0)?,
                    workspace_id: row.get(1)?,
                    filename: row.get(2)?,
                    mime_type: row.get(3)?,
                    sha256: row.get(4)?,
                    size_bytes: row.get::<_, i64>(5)? as u64,
                    created_at: parse_dt(&row.get::<_, String>(6)?),
                })
            },
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("artifact {id}")))
    }

    pub fn read_artifact(&self, id: &str) -> Result<(ArtifactMetadata, Vec<u8>), StoreError> {
        let meta = self.get_artifact_meta(id)?;
        let bytes = fs::read(self.artifacts_dir.join(&meta.sha256))?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let actual = hex::encode(hasher.finalize());
        if actual != meta.sha256 {
            return Err(StoreError::InvalidState(format!(
                "artifact {id} failed SHA-256 integrity verification"
            )));
        }
        Ok((meta, bytes))
    }
}

fn init_schema(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS workspaces (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            root_path TEXT NOT NULL UNIQUE,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS models (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            provider TEXT NOT NULL,
            base_url TEXT NOT NULL,
            model_id TEXT NOT NULL,
            context_window INTEGER NOT NULL,
            max_output_tokens INTEGER NOT NULL,
            encrypted_api_key TEXT,
            is_default INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS sessions (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL REFERENCES workspaces(id),
            title TEXT NOT NULL,
            model_profile_id TEXT NOT NULL,
            sandbox_policy TEXT NOT NULL,
            approval_policy TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 0,
            archived INTEGER NOT NULL DEFAULT 0,
            total_input_tokens INTEGER NOT NULL DEFAULT 0,
            total_output_tokens INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS runs (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES sessions(id),
            status TEXT NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            input_tokens INTEGER NOT NULL DEFAULT 0,
            output_tokens INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens INTEGER NOT NULL DEFAULT 0,
            cache_write_tokens INTEGER NOT NULL DEFAULT 0,
            error_message TEXT,
            created_at TEXT NOT NULL,
            started_at TEXT,
            finished_at TEXT
        );

        CREATE TABLE IF NOT EXISTS transcript_items (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES sessions(id),
            run_id TEXT,
            seq INTEGER NOT NULL,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            reasoning TEXT,
            tool_calls_json TEXT NOT NULL DEFAULT '[]',
            tool_call_id TEXT,
            tool_name TEXT,
            is_error INTEGER NOT NULL DEFAULT 0,
            artifact_id TEXT,
            created_at TEXT NOT NULL,
            UNIQUE(session_id, seq)
        );

        CREATE TABLE IF NOT EXISTS approvals (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES sessions(id),
            run_id TEXT NOT NULL REFERENCES runs(id),
            tool_name TEXT NOT NULL,
            summary TEXT NOT NULL,
            arguments_json TEXT NOT NULL,
            status TEXT NOT NULL,
            created_at TEXT NOT NULL,
            resolved_at TEXT
        );

        CREATE TABLE IF NOT EXISTS artifacts (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL REFERENCES workspaces(id),
            filename TEXT NOT NULL,
            mime_type TEXT NOT NULL,
            sha256 TEXT NOT NULL,
            size_bytes INTEGER NOT NULL,
            created_at TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_sessions_workspace ON sessions(workspace_id, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_transcript_session ON transcript_items(session_id, seq ASC);
        CREATE INDEX IF NOT EXISTS idx_runs_session ON runs(session_id, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_approvals_pending ON approvals(status, session_id);
        ",
    )?;
    Ok(())
}

fn parse_dt(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn role_to_str(role: TranscriptRole) -> &'static str {
    match role {
        TranscriptRole::System => "system",
        TranscriptRole::User => "user",
        TranscriptRole::Assistant => "assistant",
        TranscriptRole::Tool => "tool",
    }
}

fn str_to_role(s: &str) -> TranscriptRole {
    match s {
        "system" => TranscriptRole::System,
        "user" => TranscriptRole::User,
        "assistant" => TranscriptRole::Assistant,
        _ => TranscriptRole::Tool,
    }
}

fn row_to_workspace(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceRecord> {
    Ok(WorkspaceRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        root_path: row.get(2)?,
        created_at: parse_dt(&row.get::<_, String>(3)?),
        updated_at: parse_dt(&row.get::<_, String>(4)?),
    })
}

fn row_to_model(row: &rusqlite::Row<'_>) -> rusqlite::Result<ModelProfile> {
    let provider_str: String = row.get(2)?;
    Ok(ModelProfile {
        id: row.get(0)?,
        name: row.get(1)?,
        provider: ProviderKind::parse(&provider_str).unwrap_or(ProviderKind::OpenAiCompatible),
        base_url: row.get(3)?,
        model_id: row.get(4)?,
        context_window: row.get(5)?,
        max_output_tokens: row.get(6)?,
        has_api_key: row.get::<_, i64>(7)? != 0,
        is_default: row.get::<_, i64>(8)? != 0,
        created_at: parse_dt(&row.get::<_, String>(9)?),
        updated_at: parse_dt(&row.get::<_, String>(10)?),
    })
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    let sandbox_str: String = row.get(4)?;
    let approval_str: String = row.get(5)?;
    let thinking_str: String = row.get(12)?;
    Ok(SessionRecord {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        title: row.get(2)?,
        model_profile_id: row.get(3)?,
        sandbox_policy: SandboxPolicy::parse(&sandbox_str).unwrap_or_default(),
        approval_policy: ApprovalPolicy::parse(&approval_str).unwrap_or_default(),
        thinking_level: ThinkingLevel::parse(&thinking_str).unwrap_or_default(),
        parent_session_id: row.get(13)?,
        source_tool_call_id: row.get(19).unwrap_or(None),
        depth: row.get::<_, i64>(14)? as u32,
        budget_usd: row.get(15)?,
        spent_usd: row.get(16)?,
        revision: row.get(6)?,
        archived: row.get::<_, i64>(7)? != 0,
        total_input_tokens: row.get::<_, i64>(8)? as u64,
        total_output_tokens: row.get::<_, i64>(9)? as u64,
        total_cache_read_tokens: row.get::<_, i64>(17).unwrap_or(0) as u64,
        total_cache_write_tokens: row.get::<_, i64>(18).unwrap_or(0) as u64,
        created_at: parse_dt(&row.get::<_, String>(10)?),
        updated_at: parse_dt(&row.get::<_, String>(11)?),
    })
}

fn row_to_transcript_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<TranscriptItem> {
    let role_str: String = row.get(4)?;
    let tool_calls_json: String = row.get(7)?;
    let tool_calls: Vec<ToolCallSpec> = serde_json::from_str(&tool_calls_json).unwrap_or_default();
    Ok(TranscriptItem {
        id: row.get(0)?,
        session_id: row.get(1)?,
        run_id: row.get(2)?,
        seq: row.get(3)?,
        role: str_to_role(&role_str),
        content: row.get(5)?,
        prompt_context: row.get(14)?,
        reasoning: row.get(6)?,
        reasoning_signature: row.get(13)?,
        tool_calls,
        tool_call_id: row.get(8)?,
        tool_name: row.get(9)?,
        is_error: row.get::<_, i64>(10)? != 0,
        artifact_id: row.get(11)?,
        created_at: parse_dt(&row.get::<_, String>(12)?),
    })
}

fn row_to_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRecord> {
    let status_str: String = row.get(2)?;
    let status = match status_str.as_str() {
        "queued" => RunStatus::Queued,
        "running" => RunStatus::Running,
        "completed" => RunStatus::Completed,
        "failed" => RunStatus::Failed,
        "cancelled" => RunStatus::Cancelled,
        _ => RunStatus::Interrupted,
    };
    Ok(RunRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        status,
        attempts: row.get(3)?,
        usage: TokenUsage {
            input_tokens: row.get::<_, i64>(4)? as u64,
            output_tokens: row.get::<_, i64>(5)? as u64,
            cache_read_tokens: row.get::<_, i64>(6)? as u64,
            cache_write_tokens: row.get::<_, i64>(7)? as u64,
        },
        error_message: row.get(8)?,
        created_at: parse_dt(&row.get::<_, String>(9)?),
        started_at: row.get::<_, Option<String>>(10)?.map(|s| parse_dt(&s)),
        finished_at: row.get::<_, Option<String>>(11)?.map(|s| parse_dt(&s)),
    })
}

fn row_to_approval(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalRequest> {
    let args_json: String = row.get(5)?;
    let status_str: String = row.get(6)?;
    let status = match status_str.as_str() {
        "pending" => ApprovalStatus::Pending,
        "approved" => ApprovalStatus::Approved,
        "denied" => ApprovalStatus::Denied,
        "expired" => ApprovalStatus::Expired,
        _ => ApprovalStatus::Cancelled,
    };
    Ok(ApprovalRequest {
        id: row.get(0)?,
        session_id: row.get(1)?,
        run_id: row.get(2)?,
        tool_name: row.get(3)?,
        summary: row.get(4)?,
        arguments: serde_json::from_str(&args_json).unwrap_or(Value::Null),
        status,
        created_at: parse_dt(&row.get::<_, String>(7)?),
        resolved_at: row.get::<_, Option<String>>(8)?.map(|s| parse_dt(&s)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn encrypted_model_secrets_and_restart_recovery() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();

        let (store, report) = Store::open(data_dir.path()).unwrap();
        assert_eq!(report.interrupted_runs, 0);

        let model = store
            .upsert_model(UpsertModelInput {
                name: "test-openai".into(),
                provider: ProviderKind::OpenAiCompatible,
                base_url: "https://api.example.com/v1".into(),
                model_id: "gpt-4.1".into(),
                api_key: Some("sk-super-secret-value".into()),
                context_window: 128_000,
                max_output_tokens: 4_096,
                set_default: true,
            })
            .unwrap();
        assert!(model.has_api_key);
        assert!(model.is_default);
        assert_eq!(
            store.get_model_api_key(&model.id).unwrap().as_deref(),
            Some("sk-super-secret-value")
        );

        let ws = store.ensure_workspace(ws_dir.path(), Some("demo-ws")).unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("测试会话"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::OnRisk,
            )
            .unwrap();

        let run = store.create_run(&session.id).unwrap();
        store.mark_run_running(&run.id).unwrap();
        let _approval = store
            .create_approval(
                &session.id,
                &run.id,
                "run_command",
                "Run cargo test",
                &serde_json::json!({"command": "cargo test"}),
            )
            .unwrap();

        let item = store
            .append_transcript_item(NewTranscriptItem {
                session_id: session.id.clone(),
                run_id: Some(run.id.clone()),
                role: TranscriptRole::User,
                content: "你好".into(),
                prompt_context: None,
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![],
                tool_call_id: None,
                tool_name: None,
                is_error: false,
                artifact_id: None,
            })
            .unwrap();
        assert_eq!(item.seq, 1);

        let art = store
            .save_artifact(&ws.id, "out.txt", "text/plain", b"hello artifact")
            .unwrap();
        let (meta, bytes) = store.read_artifact(&art.id).unwrap();
        assert_eq!(meta.filename, "out.txt");
        assert_eq!(bytes, b"hello artifact");

        drop(store);

        // Simulate process restart
        let (reopened, report2) = Store::open(data_dir.path()).unwrap();
        assert_eq!(report2.interrupted_runs, 1);
        assert_eq!(report2.cancelled_approvals, 1);
        let runs = reopened.list_runs(&session.id, 10).unwrap();
        assert_eq!(runs[0].status, RunStatus::Interrupted);
        assert_eq!(reopened.get_session(&session.id).unwrap().revision, 1);
    }

    #[test]
    fn restart_recovery_backfills_dangling_tool_calls_at_session_tail() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let model = store.get_default_model().unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();
        let session = store
            .create_session(
                &ws.id,
                Some("crash-tool"),
                &model.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        let run = store.create_run(&session.id).unwrap();
        store.mark_run_running(&run.id).unwrap();

        // Assistant issued 2 parallel tool calls, only the first finished before crash.
        store
            .append_transcript_item(NewTranscriptItem {
                session_id: session.id.clone(),
                run_id: Some(run.id.clone()),
                role: TranscriptRole::Assistant,
                content: "".into(),
                prompt_context: None,
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![
                    ToolCallSpec {
                        id: "call_done".into(),
                        name: "list_files".into(),
                        arguments: serde_json::json!({}),
                    },
                    ToolCallSpec {
                        id: "call_crashed".into(),
                        name: "run_command".into(),
                        arguments: serde_json::json!({"command": "sleep 60"}),
                    },
                ],
                tool_call_id: None,
                tool_name: None,
                is_error: false,
                artifact_id: None,
            })
            .unwrap();
        store
            .append_transcript_item(NewTranscriptItem {
                session_id: session.id.clone(),
                run_id: Some(run.id.clone()),
                role: TranscriptRole::Tool,
                content: "README.md".into(),
                prompt_context: None,
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![],
                tool_call_id: Some("call_done".into()),
                tool_name: Some("list_files".into()),
                is_error: false,
                artifact_id: None,
            })
            .unwrap();

        drop(store);

        let (reopened, report) = Store::open(data_dir.path()).unwrap();
        assert_eq!(report.interrupted_runs, 1);
        let items = reopened.list_transcript(&session.id).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[2].role, TranscriptRole::Tool);
        assert_eq!(items[2].tool_call_id.as_deref(), Some("call_crashed"));
        assert_eq!(items[2].tool_name.as_deref(), Some("run_command"));
        assert!(items[2].is_error);
    }

    #[test]
    fn delete_model_and_service_rebind_sessions_and_prefer_real_chat_default() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("ws")).unwrap();

        let model_a = store
            .upsert_model(UpsertModelInput {
                name: "relay/glm-5.3-free".into(),
                provider: ProviderKind::OpenAiCompatible,
                base_url: "https://example.invalid/v1".into(),
                model_id: "glm-5.3-free".into(),
                api_key: Some("sk-a".into()),
                context_window: 128_000,
                max_output_tokens: 4_096,
                set_default: true,
            })
            .unwrap();
        let model_b = store
            .upsert_model(UpsertModelInput {
                name: "relay/glm-5.3-flash-free".into(),
                provider: ProviderKind::OpenAiCompatible,
                base_url: "https://example.invalid/v1".into(),
                model_id: "glm-5.3-flash-free".into(),
                api_key: Some("sk-b".into()),
                context_window: 128_000,
                max_output_tokens: 4_096,
                set_default: false,
            })
            .unwrap();

        let sess = store
            .create_session(
                &ws.id,
                Some("old-chat"),
                &model_a.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        let orig_updated = sess.updated_at;

        // Deleting the default custom model must promote the other real chat model (not `demo`)
        // and silently rebind affected sessions without changing their updated_at.
        store.delete_model(&model_a.id).unwrap();
        let new_default = store.get_default_model().unwrap();
        assert_eq!(new_default.id, model_b.id);
        assert!(new_default.is_default);

        let rebound = store.get_session(&sess.id).unwrap();
        assert_eq!(rebound.model_profile_id, model_b.id);
        assert_eq!(rebound.updated_at, orig_updated);

        // Simulate a legacy orphaned session from an older version and verify Store::open heals it.
        store
            .update_session_model_silent(&sess.id, "mdl_legacy_deleted")
            .unwrap();
        drop(store);

        let (reopened, _) = Store::open(data_dir.path()).unwrap();
        let healed = reopened.get_session(&sess.id).unwrap();
        assert_eq!(healed.model_profile_id, model_b.id);
        assert_eq!(healed.updated_at, orig_updated);

        // Deleting the custom service must also rebind sessions onto the remaining default model.
        reopened.delete_custom_service("relay").unwrap();
        let after_svc_delete = reopened.get_session(&sess.id).unwrap();
        let demo = reopened.get_default_model().unwrap();
        assert_eq!(demo.provider, ProviderKind::Demo);
        assert_eq!(after_svc_delete.model_profile_id, demo.id);
    }

    #[test]
    fn auto_session_title_lock_and_legacy_backfill() {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();

        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("title-ws")).unwrap();
        let demo = store.get_default_model().unwrap();

        // 1. Creating with None or legacy placeholder normalizes to "新对话" with title_source='default'.
        let s1 = store
            .create_session(&ws.id, None, &demo.id, SandboxPolicy::WorkspaceWrite, ApprovalPolicy::OnRisk)
            .unwrap();
        assert_eq!(s1.title, DEFAULT_SESSION_TITLE);
        assert_eq!(store.get_session_title_source(&s1.id).unwrap(), "default");

        let s2 = store
            .create_session(&ws.id, Some("新会话"), &demo.id, SandboxPolicy::WorkspaceWrite, ApprovalPolicy::OnRisk)
            .unwrap();
        assert_eq!(s2.title, DEFAULT_SESSION_TITLE);
        assert_eq!(store.get_session_title_source(&s2.id).unwrap(), "default");

        // 2. Stage-1 fallback + Stage-2 AI upgrade with CAS check.
        let s1_fallback = store
            .apply_auto_session_title(&s1.id, "优化侧边栏显示逻辑", "fallback", None, false)
            .unwrap()
            .expect("fallback title should apply");
        assert_eq!(s1_fallback.title, "优化侧边栏显示逻辑");
        assert_eq!(store.get_session_title_source(&s1.id).unwrap(), "fallback");

        // Stale CAS expected title must NOT overwrite.
        assert!(store
            .apply_auto_session_title(&s1.id, "错误覆盖", "ai", Some("不匹配的旧标题"), false)
            .unwrap()
            .is_none());

        // Matching CAS updates to AI title.
        let s1_ai = store
            .apply_auto_session_title(&s1.id, "优化侧边栏标题", "ai", Some("优化侧边栏显示逻辑"), false)
            .unwrap()
            .expect("AI title should apply");
        assert_eq!(s1_ai.title, "优化侧边栏标题");
        assert_eq!(store.get_session_title_source(&s1.id).unwrap(), "ai");

        // Subsequent AI auto-updates must NOT overwrite an already AI-titled session.
        assert!(store
            .apply_auto_session_title(&s1.id, "再次覆盖", "ai", None, false)
            .unwrap()
            .is_none());

        // 3. Manual rename permanently locks the session title.
        let s2_fallback = store
            .apply_auto_session_title(&s2.id, "临时标题", "fallback", None, false)
            .unwrap()
            .unwrap();
        assert_eq!(s2_fallback.title, "临时标题");
        let s2_manual = store.rename_session(&s2.id, "我的自定义标题").unwrap();
        assert_eq!(s2_manual.title, "我的自定义标题");
        assert_eq!(store.get_session_title_source(&s2.id).unwrap(), "user");
        assert!(store
            .apply_auto_session_title(&s2.id, "AI想覆盖的标题", "ai", Some("临时标题"), false)
            .unwrap()
            .is_none());
        assert_eq!(store.get_session(&s2.id).unwrap().title, "我的自定义标题");

        // 4. Legacy backfill on Store::open repairs old "新会话" chats without touching updated_at,
        // and preserves custom titles from pre-migration rows (title_source='default' + custom title).
        let legacy_with_msg = store
            .create_session(&ws.id, None, &demo.id, SandboxPolicy::WorkspaceWrite, ApprovalPolicy::OnRisk)
            .unwrap();
        let legacy_empty = store
            .create_session(&ws.id, None, &demo.id, SandboxPolicy::WorkspaceWrite, ApprovalPolicy::OnRisk)
            .unwrap();
        let legacy_custom = store
            .create_session(&ws.id, Some("老版本手动改过的标题"), &demo.id, SandboxPolicy::WorkspaceWrite, ApprovalPolicy::OnRisk)
            .unwrap();

        let orig_msg_updated = legacy_with_msg.updated_at;
        let orig_empty_updated = legacy_empty.updated_at;
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE sessions SET title = '新会话', title_source = 'default' WHERE id IN (?1, ?2)",
                params![legacy_with_msg.id, legacy_empty.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE sessions SET title_source = 'default' WHERE id = ?1",
                params![legacy_custom.id],
            )
            .unwrap();
        }
        store
            .append_transcript_item(NewTranscriptItem {
                session_id: legacy_with_msg.id.clone(),
                run_id: None,
                role: TranscriptRole::User,
                content: "帮我排查 Windows 安装包更新失败的问题".into(),
                prompt_context: None,
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![],
                tool_call_id: None,
                tool_name: None,
                is_error: false,
                artifact_id: None,
            })
            .unwrap();
        // Reset updated_at to verify backfill does not alter timestamps.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![orig_msg_updated.to_rfc3339(), legacy_with_msg.id],
            )
            .unwrap();
        }
        drop(store);

        let (reopened, _) = Store::open(data_dir.path()).unwrap();
        let backfilled = reopened.get_session(&legacy_with_msg.id).unwrap();
        assert_eq!(backfilled.title, "帮我排查 Windows 安装包更新失败的问题");
        assert_eq!(backfilled.updated_at, orig_msg_updated);

        let normalized_empty = reopened.get_session(&legacy_empty.id).unwrap();
        assert_eq!(normalized_empty.title, DEFAULT_SESSION_TITLE);
        assert_eq!(normalized_empty.updated_at, orig_empty_updated);

        let preserved_custom = reopened.get_session(&legacy_custom.id).unwrap();
        assert_eq!(preserved_custom.title, "老版本手动改过的标题");
    }
}
