pub mod compat_http;
pub mod compat_ws;
pub mod model_context;
pub mod phone;
pub mod phone_tunnel;
pub mod pi_dive_http;
pub mod web_ui;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, Path, Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json},
    routing::{get, post},
    Router,
};
use chrono::{Duration, Utc};
use futures::{SinkExt, StreamExt};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path as FsPath;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use wuming_eval::GraderSpec;
use wuming_mcp::McpServerConfig;
use wuming_orchestrator::Orchestrator;
use wuming_protocol::{
    ApprovalPolicy, ClientMessage, GoalPlanStep, ProviderKind, SandboxPolicy, ServerMessage,
    ThinkingLevel, PROTOCOL_VERSION,
};
use wuming_sandbox::{git, WorkspaceGuard};
use wuming_store::UpsertModelInput;

use crate::phone::PhoneAccessManager;

/// Default limit for JSON / control / voice-clip API bodies (32 MB).
/// Binary file upload routes override this with streaming limits (512 MB artifacts / 1 GB project files).
const MAX_GATEWAY_BODY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub struct TurnDrainCoordinator {
    /// Sessions that currently have a single active turn/queue drain loop running.
    pub active_sessions: HashSet<String>,
    /// Sessions explicitly stopped via `turn.abort` so remaining queued follow-ups
    /// pause instead of auto-starting after cancellation.
    pub stop_requested: HashSet<String>,
}

#[derive(Clone)]
pub struct GatewayState {
    pub orchestrator: Orchestrator,
    pub auth_token: String,
    pub phone: PhoneAccessManager,
    pub bind_port: u16,
    /// Shared across WebSocket reconnects so `terminal.attach` rebinds to live PTY sessions.
    pub client_terminals: Arc<Mutex<HashMap<String, String>>>,
    /// Serializes per-session turn/follow-up queue draining and user-initiated aborts.
    pub turn_drains: Arc<Mutex<TurnDrainCoordinator>>,
}

impl GatewayState {
    pub fn new(orchestrator: Orchestrator, auth_token: String, bind_port: u16) -> Self {
        let phone_store_path = orchestrator
            .store()
            .data_dir()
            .join("phone-devices.json");
        Self {
            orchestrator,
            auth_token,
            phone: PhoneAccessManager::with_store_path(phone_store_path),
            bind_port,
            client_terminals: Arc::new(Mutex::new(HashMap::new())),
            turn_drains: Arc::new(Mutex::new(TurnDrainCoordinator::default())),
        }
    }

    pub fn is_turn_drain_active(&self, session_id: &str) -> bool {
        self.turn_drains
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_sessions
            .contains(session_id)
    }
}

fn loopback_cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin, _| {
            let Ok(s) = origin.to_str() else {
                return false;
            };
            let lower = s.to_ascii_lowercase();
            lower.starts_with("http://127.0.0.1:")
                || lower == "http://127.0.0.1"
                || lower.starts_with("http://localhost:")
                || lower == "http://localhost"
                || lower.starts_with("http://[::1]:")
                || lower == "http://[::1]"
                || lower.starts_with("https://127.0.0.1:")
                || lower.starts_with("https://localhost:")
        }))
        .allow_methods(Any)
        .allow_headers(Any)
}

pub fn generate_auth_token() -> String {
    let mut bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub fn build_router(state: GatewayState) -> Router {
    Router::new()
        .merge(compat_http::compat_routes())
        .merge(pi_dive_http::pi_dive_routes())
        .route("/api/ws", get(compat_ws::compat_ws_upgrade))
        .route("/health", get(health_handler))
        // Workspaces, Files & Git
        .route(
            "/api/v1/workspaces",
            get(list_workspaces).post(create_workspace),
        )
        .route("/api/v1/workspaces/{id}/files", get(list_workspace_files))
        .route("/api/v1/workspaces/{id}/git/status", get(workspace_git_status))
        .route("/api/v1/workspaces/{id}/git/diff", get(workspace_git_diff))
        // Models
        .route("/api/v1/models", get(list_models).post(upsert_model))
        .route("/api/v1/models/{id}/test", post(test_model_connection))
        // Sessions & Memories & Subagents
        .route("/api/v1/sessions", get(list_sessions).post(create_session))
        .route("/api/v1/sessions/{id}/rename", post(rename_session))
        .route("/api/v1/sessions/{id}/archive", post(archive_session))
        .route("/api/v1/sessions/{id}/fork", post(fork_session))
        .route("/api/v1/sessions/{id}/thinking", post(update_thinking))
        .route("/api/v1/sessions/{id}/compact", post(compact_session))
        .route("/api/v1/sessions/{id}/memories", get(list_memories))
        .route("/api/v1/memories/{id}/manage", post(manage_memory))
        .route("/api/v1/sessions/{id}/transcript", get(get_transcript))
        .route("/api/v1/sessions/{id}/runs", get(list_runs))
        .route(
            "/api/v1/sessions/{id}/runs/{run_id}/trajectory",
            get(get_run_trajectory),
        )
        .route(
            "/api/v1/sessions/{id}/runs/{run_id}/evaluate",
            post(evaluate_run_handler),
        )
        .route("/api/v1/sessions/{id}/turns", post(send_turn))
        .route("/api/v1/sessions/{id}/cancel", post(cancel_run))
        .route(
            "/api/v1/sessions/{id}/subagents",
            get(list_subagents).post(spawn_subagent),
        )
        // Approvals
        .route("/api/v1/approvals/{id}", post(resolve_approval))
        // Terminals (native ConPTY / PTY)
        .route("/api/v1/terminals", get(list_terminals).post(spawn_terminal))
        .route("/api/v1/terminals/{id}/input", post(terminal_input))
        .route("/api/v1/terminals/{id}/resize", post(terminal_resize))
        .route("/api/v1/terminals/{id}/scrollback", get(terminal_scrollback))
        .route("/api/v1/terminals/{id}/close", post(terminal_close))
        // Skills & MCP
        .route("/api/v1/skills", get(list_skills))
        .route("/api/v1/skills/{id}/toggle", post(toggle_skill))
        .route("/api/v1/mcp/servers", get(list_mcp).post(configure_mcp))
        .route("/api/v1/mcp/servers/{id}/trust", post(trust_mcp))
        .route("/api/v1/mcp/servers/{id}/untrust", post(untrust_mcp))
        .route("/api/v1/mcp/servers/{id}/discover", post(discover_mcp))
        // Goals, Automations & Agent Teams
        .route("/api/v1/goals", get(list_goals).post(create_goal))
        .route("/api/v1/goals/{id}/start", post(start_goal))
        .route(
            "/api/v1/automations",
            get(list_automations).post(create_automation),
        )
        .route("/api/v1/automations/{id}/pause", post(pause_automation))
        .route("/api/v1/automations/{id}/trigger", post(trigger_automation))
        .route("/api/v1/teams", get(list_teams).post(create_team))
        .route("/api/v1/teams/{id}/members", get(list_team_members).post(add_team_member))
        .route("/api/v1/teams/{id}/tasks", get(list_team_tasks).post(add_team_task))
        .route("/api/v1/teams/{id}/tasks/{task_id}/run", post(run_team_task))
        .route("/api/v1/teams/{id}/messages", get(list_team_messages).post(post_team_message))
        // Phone Access Management (Desktop token only)
        .route("/api/v1/phone/status", get(phone_status).post(phone_toggle))
        .route("/api/v1/phone/pair/offer", post(phone_pair_offer))
        .route("/api/v1/phone/pair/confirm", post(phone_pair_confirm))
        .route("/api/v1/phone/devices/{id}/revoke", post(phone_revoke))
        // Phone Scoped Endpoints (Mobile token only; no secret/terminal access)
        .route("/api/v1/phone/sessions", get(phone_list_sessions))
        .route("/api/v1/phone/sessions/{id}/transcript", get(phone_get_transcript))
        .route("/api/v1/phone/sessions/{id}/turns", post(phone_send_turn))
        .route("/api/v1/phone/sessions/{id}/cancel", post(phone_cancel_run))
        .route("/api/v1/phone/approvals/{id}", post(phone_resolve_approval))
        // WebSocket
        .route("/ws", get(ws_upgrade))
        .layer(DefaultBodyLimit::max(MAX_GATEWAY_BODY_BYTES))
        .layer(loopback_cors())
        .with_state(state)
}

pub async fn serve(bind_addr: SocketAddr, state: GatewayState) -> std::io::Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    axum::serve(listener, build_router(state)).await
}

fn extract_bearer<'a>(
    headers: &'a HeaderMap,
    query: Option<&'a HashMap<String, String>>,
) -> Option<&'a str> {
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(token) = auth.strip_prefix("Bearer ") {
            return Some(token.trim());
        }
    }
    query.and_then(|q| q.get("token").map(String::as_str))
}

fn check_auth(
    headers: &HeaderMap,
    query: Option<&HashMap<String, String>>,
    expected: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    if extract_bearer(headers, query) == Some(expected) {
        return Ok(());
    }
    Err((
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized" })),
    ))
}

fn check_phone_auth(
    state: &GatewayState,
    headers: &HeaderMap,
) -> Result<wuming_protocol::PhoneDeviceRecord, (StatusCode, Json<Value>)> {
    let token = extract_bearer(headers, None).ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing phone token" })),
        )
    })?;
    state
        .phone
        .verify_phone_token(state.orchestrator.store(), token)
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid or disabled phone token" })),
            )
        })
}

async fn health_handler(State(state): State<GatewayState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "ok": true,
        "protocolVersion": PROTOCOL_VERSION,
        "executionEnvironment": state.orchestrator.execution_environment(),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateWorkspaceBody {
    root_path: String,
    name: Option<String>,
}

async fn list_workspaces(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let list = state
        .orchestrator
        .store()
        .list_workspaces()
        .map_err(internal_err)?;
    Ok(Json(json!({ "workspaces": list })))
}

async fn create_workspace(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<CreateWorkspaceBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .ensure_workspace(&body.root_path, body.name.as_deref())
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "workspace": ws })))
}

async fn list_workspace_files(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let guard = WorkspaceGuard::new(&ws.root_path, SandboxPolicy::ReadOnly).map_err(internal_err)?;
    let rel = query.get("path").map(String::as_str).unwrap_or(".");
    let entries = git::list_directory_entries(&guard, rel).map_err(bad_request_err)?;
    Ok(Json(json!({ "entries": entries })))
}

async fn workspace_git_status(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let status = git::git_status(FsPath::new(&ws.root_path))
        .await
        .map_err(internal_err)?;
    Ok(Json(json!({ "git": status })))
}

async fn workspace_git_diff(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let staged = query.get("staged").map(|v| v == "true").unwrap_or(false);
    let path_filter = query.get("path").map(String::as_str);
    let diff = git::git_diff(FsPath::new(&ws.root_path), staged, path_filter)
        .await
        .map_err(internal_err)?;
    Ok(Json(json!({ "diff": diff })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpsertModelBody {
    name: String,
    provider: ProviderKind,
    base_url: String,
    model_id: String,
    api_key: Option<String>,
    #[serde(default = "default_ctx")]
    context_window: u32,
    #[serde(default = "default_max_out")]
    max_output_tokens: u32,
    #[serde(default)]
    set_default: bool,
}

fn default_ctx() -> u32 {
    128_000
}
fn default_max_out() -> u32 {
    4_096
}

async fn list_models(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let models = state
        .orchestrator
        .store()
        .list_models()
        .map_err(internal_err)?;
    Ok(Json(json!({ "models": models })))
}

async fn upsert_model(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<UpsertModelBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let model = state
        .orchestrator
        .store()
        .upsert_model(UpsertModelInput {
            name: body.name,
            provider: body.provider,
            base_url: body.base_url,
            model_id: body.model_id,
            api_key: body.api_key,
            context_window: body.context_window,
            max_output_tokens: body.max_output_tokens,
            set_default: body.set_default,
        })
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "model": model })))
}

async fn test_model_connection(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let (latency_ms, preview) = state
        .orchestrator
        .test_model_connection(&id)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "ok": true, "latencyMs": latency_ms, "preview": preview })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSessionBody {
    workspace_id: String,
    title: Option<String>,
    model_profile_id: Option<String>,
    #[serde(default)]
    sandbox_policy: SandboxPolicy,
    #[serde(default)]
    approval_policy: ApprovalPolicy,
}

async fn list_sessions(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws_id = query.get("workspaceId").map(String::as_str);
    let q = query.get("q").map(String::as_str).unwrap_or("");
    let archived = query.get("archived").map(|v| v == "true").unwrap_or(false);
    let sessions = state
        .orchestrator
        .store()
        .search_sessions(ws_id, q, archived)
        .map_err(internal_err)?;
    Ok(Json(json!({ "sessions": sessions })))
}

async fn create_session(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<CreateSessionBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cmd_hash = crate::phone::hash_token(&format!(
        "session.create:{}:{:?}:{:?}",
        body.workspace_id, body.title, body.model_profile_id
    ));
    if let Some(key) = idem_key {
        if let Some(cached) = state
            .orchestrator
            .store()
            .lookup_idempotency(key, &cmd_hash)
            .map_err(bad_request_err)?
        {
            return Ok(Json(cached));
        }
    }
    let model_id = match body.model_profile_id {
        Some(id) => state
            .orchestrator
            .store()
            .get_model(&id)
            .map_err(bad_request_err)?
            .id,
        None => state
            .orchestrator
            .store()
            .get_default_model()
            .map_err(internal_err)?
            .id,
    };
    let session = state
        .orchestrator
        .store()
        .create_session(
            &body.workspace_id,
            body.title.as_deref(),
            &model_id,
            body.sandbox_policy,
            body.approval_policy,
        )
        .map_err(bad_request_err)?;
    let resp = json!({ "session": session });
    if let Some(key) = idem_key {
        let _ = state
            .orchestrator
            .store()
            .save_idempotency(key, &cmd_hash, &resp);
    }
    Ok(Json(resp))
}

#[derive(Deserialize)]
struct RenameBody {
    title: String,
}

async fn rename_session(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let s = state
        .orchestrator
        .store()
        .rename_session(&id, &body.title)
        .map_err(bad_request_err)?;
    state
        .orchestrator
        .emit_event(wuming_protocol::SessionEvent::SessionTitleUpdated {
            session_id: s.id.clone(),
            title: s.title.clone(),
        });
    Ok(Json(json!({ "session": s })))
}

#[derive(Deserialize)]
struct ArchiveBody {
    archived: bool,
}

async fn archive_session(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ArchiveBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let s = state
        .orchestrator
        .store()
        .set_session_archived(&id, body.archived)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "session": s })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForkBody {
    title: Option<String>,
    up_to_seq: Option<i64>,
}

async fn fork_session(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ForkBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let s = state
        .orchestrator
        .store()
        .fork_session(&id, body.title.as_deref(), body.up_to_seq)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "session": s })))
}

#[derive(Deserialize)]
struct ThinkingBody {
    level: ThinkingLevel,
}

async fn update_thinking(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ThinkingBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let s = state
        .orchestrator
        .store()
        .update_session_thinking(&id, body.level)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "session": s })))
}

async fn compact_session(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let outcome = state
        .orchestrator
        .compact_session_async(&id, "manual", None)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({
        "memory": outcome.memory,
        "firstKeptSeq": outcome.first_kept_seq,
        "tokensBefore": outcome.tokens_before,
        "estimatedTokensAfter": outcome.estimated_tokens_after
    })))
}

async fn list_memories(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let list = state
        .orchestrator
        .store()
        .list_memories(&id, false)
        .map_err(internal_err)?;
    Ok(Json(json!({ "memories": list })))
}

#[derive(Deserialize)]
struct ManageMemoryBody {
    action: String,
}

async fn manage_memory(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ManageMemoryBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let mem = state
        .orchestrator
        .store()
        .manage_memory(&id, &body.action)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "memory": mem })))
}

async fn get_transcript(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let items = state
        .orchestrator
        .store()
        .list_transcript(&id)
        .map_err(internal_err)?;
    Ok(Json(json!({ "items": items })))
}

async fn list_runs(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let runs = state
        .orchestrator
        .store()
        .list_runs(&id, 50)
        .map_err(internal_err)?;
    Ok(Json(json!({ "runs": runs })))
}

async fn get_run_trajectory(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path((_sid, run_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let events = state
        .orchestrator
        .store()
        .list_trajectory_events(&run_id)
        .map_err(internal_err)?;
    let chain = wuming_eval::verify_trajectory_chain(&run_id, &events);
    Ok(Json(json!({ "events": events, "verification": chain })))
}

#[derive(Deserialize)]
struct EvaluateBody {
    #[serde(default)]
    graders: Vec<GraderSpec>,
}

async fn evaluate_run_handler(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path((sid, run_id)): Path<(String, String)>,
    Json(body): Json<EvaluateBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let specs = if body.graders.is_empty() {
        vec![GraderSpec::TrajectoryIntegrity]
    } else {
        body.graders
    };
    let (report, attestation) = state
        .orchestrator
        .evaluate_run(&sid, &run_id, &specs)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "report": report, "attestation": attestation })))
}

#[derive(Deserialize)]
struct SendTurnBody {
    prompt: String,
    #[serde(default)]
    async_mode: bool,
}

async fn send_turn(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<SendTurnBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    if body.async_mode {
        let orch = state.orchestrator.clone();
        let sid = session_id.clone();
        let prompt = body.prompt.clone();
        tokio::spawn(async move {
            if let Err(err) = orch.run_turn(&sid, &prompt).await {
                tracing::error!(session_id = %sid, error = %err, "async HTTP turn execution failed");
                orch.record_pre_run_failure(&sid, &err.to_string());
            }
        });
        return Ok(Json(json!({ "accepted": true, "sessionId": session_id })));
    }
    let run = state
        .orchestrator
        .run_turn(&session_id, &body.prompt)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "run": run })))
}

async fn cancel_run(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let cancelled = state.orchestrator.cancel_session_cascade(&session_id);
    Ok(Json(json!({ "cancelledCount": cancelled })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpawnSubagentBody {
    name: String,
    task: String,
    budget_usd: Option<f64>,
}

async fn list_subagents(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let children = state
        .orchestrator
        .store()
        .list_child_sessions(&id)
        .map_err(internal_err)?;
    Ok(Json(json!({ "subagents": children })))
}

async fn spawn_subagent(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SpawnSubagentBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let (child_id, run, summary) = state
        .orchestrator
        .spawn_subagent(&id, &body.name, &body.task, body.budget_usd)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "childSessionId": child_id, "run": run, "summary": summary })))
}

#[derive(Deserialize, Serialize)]
struct ApprovalDecisionBody {
    approved: bool,
}

async fn resolve_approval(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(approval_id): Path<String>,
    Json(body): Json<ApprovalDecisionBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state
        .orchestrator
        .resolve_approval(&approval_id, body.approved)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "ok": true })))
}

// ---- Terminals ----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpawnTermBody {
    workspace_id: String,
    #[serde(default = "default_cols")]
    cols: u16,
    #[serde(default = "default_rows")]
    rows: u16,
}
fn default_cols() -> u16 {
    100
}
fn default_rows() -> u16 {
    28
}

async fn list_terminals(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws = query.get("workspaceId").map(String::as_str);
    Ok(Json(json!({ "terminals": state.orchestrator.terminals().list(ws) })))
}

async fn spawn_terminal(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<SpawnTermBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&body.workspace_id)
        .map_err(bad_request_err)?;
    let info = state
        .orchestrator
        .terminals()
        .spawn(&ws.id, FsPath::new(&ws.root_path), body.cols, body.rows)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "terminal": info })))
}

#[derive(Deserialize)]
struct TermInputBody {
    data: String,
}

async fn terminal_input(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<TermInputBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state
        .orchestrator
        .terminals()
        .write_input(&id, &body.data)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct TermResizeBody {
    cols: u16,
    rows: u16,
}

async fn terminal_resize(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<TermResizeBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state
        .orchestrator
        .terminals()
        .resize(&id, body.cols, body.rows)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "ok": true })))
}

async fn terminal_scrollback(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let output = state
        .orchestrator
        .terminals()
        .read_scrollback(&id)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "output": output })))
}

async fn terminal_close(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    Ok(Json(json!({ "closed": state.orchestrator.terminals().close(&id) })))
}

// ---- Skills & MCP ----

async fn list_skills(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws_root = query
        .get("workspaceId")
        .and_then(|id| state.orchestrator.store().get_workspace(id).ok())
        .map(|w| std::path::PathBuf::from(w.root_path));
    let skills = state.orchestrator.skills().discover(ws_root.as_deref());
    Ok(Json(json!({ "skills": skills })))
}

#[derive(Deserialize)]
struct ToggleBody {
    enabled: bool,
}

async fn toggle_skill(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ToggleBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state
        .orchestrator
        .skills()
        .set_enabled(&id, body.enabled)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "ok": true })))
}

async fn list_mcp(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws_root = query
        .get("workspaceId")
        .and_then(|id| state.orchestrator.store().get_workspace(id).ok())
        .map(|w| std::path::PathBuf::from(w.root_path));
    let servers = state.orchestrator.mcp().list_servers(ws_root.as_deref());
    Ok(Json(json!({ "servers": servers })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigureMcpBody {
    id: String,
    scope: Option<String>,
    workspace_id: Option<String>,
    config: McpServerConfig,
}

async fn configure_mcp(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<ConfigureMcpBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws_root = body
        .workspace_id
        .as_deref()
        .and_then(|id| state.orchestrator.store().get_workspace(id).ok())
        .map(|w| std::path::PathBuf::from(w.root_path));
    let scope = body.scope.as_deref().unwrap_or("global");
    let summary = state
        .orchestrator
        .mcp()
        .configure_server(ws_root.as_deref(), scope, &body.id, body.config)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "server": summary })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpScopeBody {
    scope: Option<String>,
    workspace_id: Option<String>,
}

async fn trust_mcp(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<McpScopeBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws_root = body
        .workspace_id
        .as_deref()
        .and_then(|wid| state.orchestrator.store().get_workspace(wid).ok())
        .map(|w| std::path::PathBuf::from(w.root_path));
    let summary = state
        .orchestrator
        .mcp()
        .trust_server(ws_root.as_deref(), body.scope.as_deref().unwrap_or("global"), &id)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "server": summary })))
}

async fn untrust_mcp(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<McpScopeBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws_root = body
        .workspace_id
        .as_deref()
        .and_then(|wid| state.orchestrator.store().get_workspace(wid).ok())
        .map(|w| std::path::PathBuf::from(w.root_path));
    state
        .orchestrator
        .mcp()
        .untrust_server(ws_root.as_deref(), body.scope.as_deref().unwrap_or("global"), &id)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "ok": true })))
}

async fn discover_mcp(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<McpScopeBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws_root = body
        .workspace_id
        .as_deref()
        .and_then(|wid| state.orchestrator.store().get_workspace(wid).ok())
        .map(|w| std::path::PathBuf::from(w.root_path));
    let tools = state
        .orchestrator
        .mcp()
        .discover_tools(ws_root.as_deref(), &id)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "tools": tools })))
}

// ---- Goals, Automations, Teams ----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateGoalBody {
    session_id: String,
    workspace_id: String,
    title: String,
    objective: String,
    #[serde(default)]
    success_criteria: Vec<String>,
    #[serde(default = "default_rounds")]
    max_rounds: u32,
    #[serde(default)]
    plan_steps: Vec<GoalPlanStep>,
}
fn default_rounds() -> u32 {
    3
}

async fn list_goals(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let goals = state
        .orchestrator
        .store()
        .list_goals(query.get("workspaceId").map(String::as_str))
        .map_err(internal_err)?;
    Ok(Json(json!({ "goals": goals })))
}

async fn create_goal(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<CreateGoalBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let g = state
        .orchestrator
        .store()
        .create_goal(
            &body.session_id,
            &body.workspace_id,
            &body.title,
            &body.objective,
            body.success_criteria,
            body.max_rounds,
            body.plan_steps,
        )
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "goal": g })))
}

async fn start_goal(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let g = state.orchestrator.run_goal(&id).await.map_err(bad_request_err)?;
    Ok(Json(json!({ "goal": g })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateAutomationBody {
    session_id: String,
    workspace_id: String,
    name: String,
    objective: String,
    interval_minutes: Option<u32>,
    #[serde(default)]
    delay_minutes: i64,
}

async fn list_automations(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let list = state
        .orchestrator
        .store()
        .list_automations(query.get("workspaceId").map(String::as_str))
        .map_err(internal_err)?;
    Ok(Json(json!({ "automations": list })))
}

async fn create_automation(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<CreateAutomationBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let first_run = Utc::now() + Duration::minutes(body.delay_minutes.max(0));
    let auto = state
        .orchestrator
        .store()
        .create_automation(
            &body.session_id,
            &body.workspace_id,
            &body.name,
            &body.objective,
            body.interval_minutes,
            first_run,
        )
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "automation": auto })))
}

#[derive(Deserialize)]
struct PauseBody {
    paused: bool,
}

async fn pause_automation(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<PauseBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state
        .orchestrator
        .store()
        .set_automation_paused(&id, body.paused)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "ok": true })))
}

async fn trigger_automation(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let list = state
        .orchestrator
        .store()
        .list_automations(None)
        .map_err(internal_err)?;
    let auto = list
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| bad_request_err("automation not found"))?;
    let goal = state
        .orchestrator
        .store()
        .create_goal(
            &auto.session_id,
            &auto.workspace_id,
            &format!("[手动触发] {}", auto.name),
            &auto.objective,
            vec![],
            1,
            vec![],
        )
        .map_err(bad_request_err)?;
    let finished = state
        .orchestrator
        .run_goal(&goal.id)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "goal": finished })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateTeamBody {
    workspace_id: String,
    name: String,
    goal: String,
}

async fn list_teams(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let teams = state
        .orchestrator
        .store()
        .list_agent_teams(query.get("workspaceId").map(String::as_str))
        .map_err(internal_err)?;
    Ok(Json(json!({ "teams": teams })))
}

async fn create_team(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<CreateTeamBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let t = state
        .orchestrator
        .store()
        .create_agent_team(&body.workspace_id, &body.name, &body.goal)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "team": t })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddMemberBody {
    name: String,
    role: String,
    workspace_id: String,
}

async fn list_team_members(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let members = state
        .orchestrator
        .store()
        .list_team_members(&id)
        .map_err(internal_err)?;
    Ok(Json(json!({ "members": members })))
}

async fn add_team_member(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<AddMemberBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let model = state
        .orchestrator
        .store()
        .get_default_model()
        .map_err(internal_err)?;
    let session = state
        .orchestrator
        .store()
        .create_session(
            &body.workspace_id,
            Some(&format!("团队成员: {}", body.name)),
            &model.id,
            SandboxPolicy::WorkspaceWrite,
            ApprovalPolicy::OnRisk,
        )
        .map_err(bad_request_err)?;
    let member = state
        .orchestrator
        .store()
        .add_team_member(&id, &body.name, &body.role, &session.id)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "member": member })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddTaskBody {
    title: String,
    description: String,
    assignee_member_id: Option<String>,
    #[serde(default)]
    depends_on: Vec<String>,
}

async fn list_team_tasks(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let tasks = state
        .orchestrator
        .store()
        .list_team_tasks(&id)
        .map_err(internal_err)?;
    Ok(Json(json!({ "tasks": tasks })))
}

async fn add_team_task(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<AddTaskBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let task = state
        .orchestrator
        .store()
        .add_team_task(
            &id,
            &body.title,
            &body.description,
            body.assignee_member_id.as_deref(),
            body.depends_on,
        )
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "task": task })))
}

async fn run_team_task(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path((team_id, task_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let summary = state
        .orchestrator
        .run_team_task(&team_id, &task_id)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "summary": summary })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PostTeamMessageBody {
    from_member: String,
    to_member: Option<String>,
    body: String,
}

async fn list_team_messages(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let msgs = state
        .orchestrator
        .store()
        .list_team_messages(&id)
        .map_err(internal_err)?;
    Ok(Json(json!({ "messages": msgs })))
}

async fn post_team_message(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<PostTeamMessageBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let msg = state
        .orchestrator
        .store()
        .post_team_message(&id, &body.from_member, body.to_member.as_deref(), &body.body)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "message": msg })))
}

// ---- Phone Remote Access ----

async fn phone_status(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let devices = state
        .orchestrator
        .store()
        .list_phone_devices()
        .map_err(internal_err)?;
    Ok(Json(json!({
        "enabled": state.phone.is_enabled(),
        "publicUrl": state.phone.public_base_url(),
        "devices": devices
    })))
}

async fn phone_toggle(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<ToggleBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state.phone.set_enabled(body.enabled);
    Ok(Json(json!({ "enabled": state.phone.is_enabled() })))
}

async fn phone_pair_offer(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let local_base = format!("http://127.0.0.1:{}", state.bind_port);
    let offer = state
        .phone
        .create_pairing_offer(&local_base)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "offer": offer })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfirmPairBody {
    code: String,
    device_name: String,
    #[serde(default)]
    full_chat_enabled: bool,
}

async fn phone_pair_confirm(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<ConfirmPairBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let (device, token) = state
        .phone
        .confirm_pairing(
            state.orchestrator.store(),
            &body.code,
            &body.device_name,
            body.full_chat_enabled,
        )
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "device": device, "phoneToken": token })))
}

async fn phone_revoke(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state
        .orchestrator
        .store()
        .revoke_phone_device(&id)
        .map_err(internal_err)?;
    Ok(Json(json!({ "ok": true })))
}

async fn phone_list_sessions(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _dev = check_phone_auth(&state, &headers)?;
    let sessions = state
        .orchestrator
        .store()
        .search_sessions(None, "", false)
        .map_err(internal_err)?;
    Ok(Json(json!({ "sessions": sessions })))
}

async fn phone_get_transcript(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _dev = check_phone_auth(&state, &headers)?;
    let items = state
        .orchestrator
        .store()
        .list_transcript(&id)
        .map_err(internal_err)?;
    Ok(Json(json!({ "items": items })))
}

async fn phone_send_turn(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SendTurnBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _dev = check_phone_auth(&state, &headers)?;
    let run = state
        .orchestrator
        .run_turn(&id, &body.prompt)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "run": run })))
}

async fn phone_cancel_run(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _dev = check_phone_auth(&state, &headers)?;
    let count = state.orchestrator.cancel_session_cascade(&id);
    Ok(Json(json!({ "cancelledCount": count })))
}

async fn phone_resolve_approval(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ApprovalDecisionBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let _dev = check_phone_auth(&state, &headers)?;
    state
        .orchestrator
        .resolve_approval(&id, body.approved)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "ok": true })))
}

// ---- WebSocket ----

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    Ok(ws.on_upgrade(move |socket| handle_ws(socket, state)))
}

async fn handle_ws(socket: WebSocket, state: GatewayState) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut events = state.orchestrator.subscribe();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<ServerMessage>();

    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if let Ok(text) = serde_json::to_string(&msg) {
                if ws_tx.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        }
    });

    let out_tx_events = out_tx.clone();
    let event_forwarder = tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(evt) => {
                    if out_tx_events.send(ServerMessage::Event { event: evt }).is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "/ws event stream lagged; continuing");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    while let Some(Ok(frame)) = ws_rx.next().await {
        let Message::Text(text) = frame else {
            continue;
        };
        let Ok(cmd) = serde_json::from_str::<ClientMessage>(&text) else {
            continue;
        };
        match cmd {
            ClientMessage::Hello { .. } => {
                let _ = out_tx.send(ServerMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    execution_environment: state.orchestrator.execution_environment(),
                });
            }
            ClientMessage::SubscribeSession { .. } => {}
            ClientMessage::SendTurn {
                request_id,
                session_id,
                prompt,
            } => {
                let orch = state.orchestrator.clone();
                tokio::spawn(async move {
                    let _ = orch.run_turn(&session_id, &prompt).await;
                });
                let _ = out_tx.send(ServerMessage::Ack {
                    request_id,
                    ok: true,
                    data: Some(json!({ "accepted": true })),
                    error: None,
                });
            }
            ClientMessage::CancelRun {
                request_id,
                session_id,
            } => {
                let cancelled = state.orchestrator.cancel_session_cascade(&session_id);
                let _ = out_tx.send(ServerMessage::Ack {
                    request_id,
                    ok: true,
                    data: Some(json!({ "cancelledCount": cancelled })),
                    error: None,
                });
            }
            ClientMessage::ResolveApproval {
                request_id,
                approval_id,
                approved,
            } => match state.orchestrator.resolve_approval(&approval_id, approved) {
                Ok(()) => {
                    let _ = out_tx.send(ServerMessage::Ack {
                        request_id,
                        ok: true,
                        data: None,
                        error: None,
                    });
                }
                Err(err) => {
                    let _ = out_tx.send(ServerMessage::Ack {
                        request_id,
                        ok: false,
                        data: None,
                        error: Some(err.to_string()),
                    });
                }
            },
        }
    }

    event_forwarder.abort();
    writer.abort();
}

fn bad_request_err(err: impl ToString) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": err.to_string() })),
    )
}

fn internal_err(err: impl ToString) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": err.to_string() })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use wuming_store::Store;

    #[tokio::test]
    async fn gateway_auth_phone_pairing_and_end_to_end_turn() {
        let data = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        std::fs::write(ws_dir.path().join("README.md"), "# hello rust gateway").unwrap();

        let (store, _) = Store::open(data.path()).unwrap();
        let orch = Orchestrator::new(store);
        let token = "test-token-123".to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = GatewayState::new(orch, token.clone(), addr.port());
        let server = tokio::spawn(async move {
            axum::serve(listener, build_router(state)).await.unwrap();
        });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        let health: Value = client
            .get(format!("{base}/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["ok"], true);

        let unauth = client
            .get(format!("{base}/api/v1/workspaces"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Create workspace -> session -> run turn -> evaluate with Ed25519 attestation
        let ws_res: Value = client
            .post(format!("{base}/api/v1/workspaces"))
            .bearer_auth(&token)
            .json(&json!({ "rootPath": ws_dir.path().to_string_lossy() }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ws_id = ws_res["workspace"]["id"].as_str().unwrap().to_string();

        let ses_res: Value = client
            .post(format!("{base}/api/v1/sessions"))
            .bearer_auth(&token)
            .json(&json!({
                "workspaceId": ws_id,
                "title": "网关测试",
                "approvalPolicy": "never"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ses_id = ses_res["session"]["id"].as_str().unwrap().to_string();

        let turn_res: Value = client
            .post(format!("{base}/api/v1/sessions/{ses_id}/turns"))
            .bearer_auth(&token)
            .json(&json!({ "prompt": "查看项目文件" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(turn_res["run"]["status"], "completed");
        let run_id = turn_res["run"]["id"].as_str().unwrap();

        let eval_res: Value = client
            .post(format!("{base}/api/v1/sessions/{ses_id}/runs/{run_id}/evaluate"))
            .bearer_auth(&token)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(eval_res["report"]["passed"], true);
        assert!(eval_res["attestation"]["signatureHex"].as_str().is_some());

        // Phone pairing flow: disabled by default -> enable -> offer QR -> confirm -> scoped access works, admin API blocked
        let offer_disabled = client
            .post(format!("{base}/api/v1/phone/pair/offer"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(offer_disabled.status(), StatusCode::BAD_REQUEST);

        client
            .post(format!("{base}/api/v1/phone/status"))
            .bearer_auth(&token)
            .json(&json!({ "enabled": true }))
            .send()
            .await
            .unwrap();
        let offer: Value = client
            .post(format!("{base}/api/v1/phone/pair/offer"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let code = offer["offer"]["code"].as_str().unwrap();
        assert!(offer["offer"]["qrSvg"].as_str().unwrap().contains("<svg"));

        let paired: Value = client
            .post(format!("{base}/api/v1/phone/pair/confirm"))
            .bearer_auth(&token)
            .json(&json!({ "code": code, "deviceName": "我的手机", "fullChatEnabled": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let phone_token = paired["phoneToken"].as_str().unwrap();

        // Phone token works on scoped phone endpoint
        let phone_sessions = client
            .get(format!("{base}/api/v1/phone/sessions"))
            .bearer_auth(phone_token)
            .send()
            .await
            .unwrap();
        assert_eq!(phone_sessions.status(), StatusCode::OK);

        // Phone token is strictly rejected on desktop/model/terminal admin endpoints!
        let phone_admin = client
            .get(format!("{base}/api/v1/models"))
            .bearer_auth(phone_token)
            .send()
            .await
            .unwrap();
        assert_eq!(phone_admin.status(), StatusCode::UNAUTHORIZED);

        // Verify 1:1 embedded Pi-Wm UI & compat HTTP routes
        let index_resp = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(index_resp.status(), StatusCode::OK);
        let index_html = index_resp.text().await.unwrap();
        assert!(index_html.contains("<title>Pi-Wm</title>"));

        let tree_res: Value = client
            .get(format!("{base}/api/workspaces/{ws_id}/tree?path=."))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(tree_res["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "README.md"));

        let pd_res: Value = client
            .get(format!("{base}/api/pi-dive"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(pd_res["brand"], "pi-dive");
        assert_eq!(pd_res["supported"], cfg!(any(windows, target_os = "macos")));

        server.abort();
    }
}
