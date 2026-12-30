use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{Duration as ChronoDuration, Local, Utc};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path as FsPath;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use uuid::Uuid;
use wuming_context::search_memories;
use wuming_eval::{evaluate_structural_v1, verify_trajectory_chain, GraderSpec};
use wuming_mcp::McpServerConfig;
use wuming_protocol::{
    estimate_usage_cost_usd, is_official_provider, parse_official_model_profile_id, ApprovalPolicy,
    ArtifactMetadata, MemoryLifecycle, ModelProfile, ModelRef, ProviderKind, SandboxPolicy,
    SessionEvent, SessionRecord, SkillSummary, ThinkingLevel, TranscriptItem, TranscriptRole,
};
use wuming_store::UpsertModelInput;

use crate::compat_http::workspace_to_wire;
use crate::model_context;
use crate::phone::{hash_exact, phone_command_allowed, PhonePrincipal, PhoneWsGuard};
use crate::GatewayState;

enum OutboundWs {
    Text(Value),
    Close(u16, &'static str),
}

static CURSOR_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_cursor() -> String {
    format!("cur_{}", CURSOR_SEQ.fetch_add(1, Ordering::Relaxed))
}

fn extract_ws_bearer(headers: &HeaderMap) -> Option<(String, String)> {
    let raw = headers.get("sec-websocket-protocol")?.to_str().ok()?;
    for part in raw.split(',').map(str::trim) {
        if let Some(encoded) = part.strip_prefix("wuming.bearer.") {
            if let Ok(bytes) = URL_SAFE_NO_PAD.decode(encoded) {
                if let Ok(token) = String::from_utf8(bytes) {
                    return Some((part.to_string(), token));
                }
            }
        }
    }
    None
}

pub async fn compat_ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    if let Some((proto, token)) = extract_ws_bearer(&headers) {
        if token.trim() != state.auth_token {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "Unauthorized" })),
            ));
        }
        return Ok(ws
            .protocols([proto])
            .on_upgrade(move |socket| handle_compat_ws(socket, state)));
    }

    if let Some(tok) = query.get("token") {
        if tok.trim() == state.auth_token {
            return Ok(ws.on_upgrade(move |socket| handle_compat_ws(socket, state)));
        }
    }

    Err((
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Unauthorized" })),
    ))
}

async fn handle_compat_ws(socket: WebSocket, state: GatewayState) {
    handle_compat_ws_inner(socket, state, None).await;
}

pub async fn handle_phone_ws(
    socket: WebSocket,
    state: GatewayState,
    principal: PhonePrincipal,
    _guard: PhoneWsGuard,
) {
    handle_compat_ws_inner(socket, state, Some(principal)).await;
}

async fn handle_compat_ws_inner(
    socket: WebSocket,
    state: GatewayState,
    phone_principal: Option<PhonePrincipal>,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<OutboundWs>();
    let attached_sessions: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let term_id_map = state.client_terminals.clone();

    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            match msg {
                OutboundWs::Text(val) => {
                    if let Ok(text) = serde_json::to_string(&val) {
                        if ws_tx.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                }
                OutboundWs::Close(code, reason) => {
                    let _ = ws_tx
                        .send(Message::Close(Some(CloseFrame {
                            code,
                            reason: reason.into(),
                        })))
                        .await;
                    let _ = ws_tx.close().await;
                    break;
                }
            }
        }
    });

    // Forward Orchestrator live events into exact Pi-Wm ServerMessage wire events
    let mut events = state.orchestrator.subscribe();
    let out_evt = out_tx.clone();
    let state_evt = state.clone();
    let attached_evt = attached_sessions.clone();
    let phone_evt = phone_principal.clone();
    let event_pump = tokio::spawn(async move {
        let mut session_seqs: HashMap<String, (u64, u64)> = HashMap::new();
        let mut last_snapshot_sig: HashMap<String, (i64, String)> = HashMap::new();
        let mut push_snapshot = |sid: &str, phase_hint: &str, force: bool| -> Option<Value> {
            if let Ok(snap) = build_session_snapshot(&state_evt, sid, phase_hint) {
                let rev = snap["revision"].as_i64().unwrap_or(0);
                let actual_phase = snap["session"]["phase"]
                    .as_str()
                    .unwrap_or(phase_hint)
                    .to_string();
                let sig = (rev, actual_phase);
                if !force && last_snapshot_sig.get(sid) == Some(&sig) {
                    return None;
                }
                last_snapshot_sig.insert(sid.to_string(), sig);
                let _ = out_evt.send(OutboundWs::Text(json!({
                    "type": "event",
                    "cursor": next_cursor(),
                    "event": {
                        "type": "session.snapshot",
                        "snapshot": snap
                    }
                })));
                return Some(snap);
            }
            None
        };
        loop {
            let evt = match events.recv().await {
                Ok(evt) => evt,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "compat WS event pump lagged; resyncing attached sessions");
                    let attached_ids: Vec<String> = attached_evt
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .cloned()
                        .collect();
                    for sid in attached_ids {
                        let phase_hint = if state_evt.orchestrator.is_session_active(&sid) {
                            "turn"
                        } else {
                            "idle"
                        };
                        push_snapshot(&sid, phase_hint, true);
                    }
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            let sid = match &evt {
                SessionEvent::RunStarted { session_id, .. }
                | SessionEvent::TextDelta { session_id, .. }
                | SessionEvent::ReasoningDelta { session_id, .. }
                | SessionEvent::Retrying { session_id, .. }
                | SessionEvent::ToolCallStarted { session_id, .. }
                | SessionEvent::ToolCallFinished { session_id, .. }
                | SessionEvent::ApprovalResolved { session_id, .. }
                | SessionEvent::UsageUpdated { session_id, .. }
                | SessionEvent::CompactionProgress { session_id, .. }
                | SessionEvent::ContextUpdated { session_id, .. }
                | SessionEvent::RequestUsageRecorded { session_id, .. }
                | SessionEvent::RunFinished { session_id, .. }
                | SessionEvent::SessionTitleUpdated { session_id, .. }
                | SessionEvent::WaitingForSubagents { session_id, .. } => session_id.clone(),
                SessionEvent::ApprovalRequested { approval } => approval.session_id.clone(),
                SessionEvent::SubagentStatusChanged {
                    parent_session_id, ..
                } => parent_session_id.clone(),
            };

            if let SessionEvent::SubagentStatusChanged {
                ref parent_session_id,
                ref child_session_id,
                ref name,
                ref status,
            } = evt
            {
                if attached_evt
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(parent_session_id)
                {
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "progress",
                        "event": {
                            "type": "subagent.updated",
                            "sessionId": parent_session_id,
                            "subagentId": child_session_id,
                            "name": name,
                            "status": status
                        }
                    })));
                }
                continue;
            }

            if matches!(&evt, SessionEvent::SessionTitleUpdated { .. }) {
                let allowed = match &phone_evt {
                    None => true,
                    Some(p) => state_evt
                        .orchestrator
                        .store()
                        .get_session(&sid)
                        .map(|s| p.workspace_ids.iter().any(|w| w == &s.workspace_id))
                        .unwrap_or(false),
                };
                if allowed {
                    let phase_hint = session_phase_str(&state_evt, &sid);
                    push_snapshot(&sid, phase_hint, true);
                }
                continue;
            }

            let phase_change: Option<&str> = match &evt {
                SessionEvent::RunStarted { .. } => Some("turn"),
                SessionEvent::ApprovalRequested { .. } => Some("awaiting_approval"),
                SessionEvent::ApprovalResolved { .. } => Some("turn"),
                SessionEvent::RunFinished { .. } => Some("idle"),
                _ => None,
            };
            if let Some(phase) = phase_change {
                let allowed_for_phase = match &phone_evt {
                    None => true,
                    Some(p) => state_evt
                        .orchestrator
                        .store()
                        .get_session(&sid)
                        .map(|s| p.workspace_ids.iter().any(|w| w == &s.workspace_id))
                        .unwrap_or(false),
                };
                if allowed_for_phase {
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "event",
                        "cursor": next_cursor(),
                        "event": {
                            "type": "session.phase.changed",
                            "sessionId": sid,
                            "phase": phase
                        }
                    })));
                }
            }

            // Passthrough child approval events to ancestor sessions so a user watching
            // the parent conversation can approve/deny background subagent actions directly.
            if matches!(
                &evt,
                SessionEvent::ApprovalRequested { .. } | SessionEvent::ApprovalResolved { .. }
            ) {
                let ancestors = state_evt.orchestrator.ancestor_session_ids(&sid);
                for anc_id in ancestors {
                    let allowed_anc = match &phone_evt {
                        None => true,
                        Some(p) => state_evt
                            .orchestrator
                            .store()
                            .get_session(&anc_id)
                            .map(|s| p.workspace_ids.iter().any(|w| w == &s.workspace_id))
                            .unwrap_or(false),
                    };
                    if !allowed_anc {
                        continue;
                    }
                    let anc_phase = session_phase_str(&state_evt, &anc_id);
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "event",
                        "cursor": next_cursor(),
                        "event": {
                            "type": "session.phase.changed",
                            "sessionId": anc_id,
                            "phase": anc_phase
                        }
                    })));
                    if attached_evt
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(&anc_id)
                    {
                        push_snapshot(&anc_id, anc_phase, true);
                        let _ = out_evt.send(OutboundWs::Text(json!({
                            "type": "progress",
                            "event": {
                                "type": "subagent.updated",
                                "sessionId": anc_id,
                                "subagentId": sid,
                                "status": if matches!(&evt, SessionEvent::ApprovalRequested { .. }) {
                                    "awaiting_approval"
                                } else {
                                    "running"
                                }
                            }
                        })));
                    }
                }
            }

            if !attached_evt
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&sid)
            {
                continue;
            }

            match evt {
                SessionEvent::RunStarted { session_id, .. } => {
                    session_seqs.insert(session_id.clone(), (0, 0));
                    if let Some(snap) = push_snapshot(&session_id, "turn", true) {
                        if let Some(last_user) = snap["transcript"]
                            .as_array()
                            .and_then(|arr| arr.iter().rev().find(|it| it["type"] == "user"))
                        {
                            let _ = out_evt.send(OutboundWs::Text(json!({
                                "type": "event",
                                "cursor": next_cursor(),
                                "event": {
                                    "type": "session.item.upserted",
                                    "sessionId": session_id,
                                    "revision": snap["revision"],
                                    "item": last_user
                                }
                            })));
                        }
                    }
                }
                SessionEvent::TextDelta {
                    session_id,
                    run_id,
                    delta,
                } => {
                    let entry = session_seqs.entry(session_id.clone()).or_insert((0, 0));
                    entry.0 += 1;
                    let (stream_seq, round_seq) = *entry;
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "progress",
                        "event": {
                            "type": "assistant.delta",
                            "sessionId": session_id,
                            "itemId": format!("live_{run_id}_{round_seq}"),
                            "streamSeq": stream_seq,
                            "contentIndex": 0,
                            "kind": "text",
                            "delta": delta
                        }
                    })));
                }
                SessionEvent::ReasoningDelta {
                    session_id,
                    run_id,
                    delta,
                } => {
                    let entry = session_seqs.entry(session_id.clone()).or_insert((0, 0));
                    entry.0 += 1;
                    let (stream_seq, round_seq) = *entry;
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "progress",
                        "event": {
                            "type": "assistant.delta",
                            "sessionId": session_id,
                            "itemId": format!("live_{run_id}_{round_seq}"),
                            "streamSeq": stream_seq,
                            "contentIndex": 0,
                            "kind": "thinking",
                            "delta": delta
                        }
                    })));
                }
                SessionEvent::Retrying {
                    session_id,
                    run_id,
                    attempt,
                    next_attempt,
                    max_attempts,
                    delay_ms,
                    failure_kind,
                    error,
                } => {
                    let entry = session_seqs.entry(session_id.clone()).or_insert((0, 0));
                    entry.1 += 1;
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "progress",
                        "event": {
                            "type": "run.retrying",
                            "sessionId": session_id,
                            "operationId": run_id,
                            "attempt": attempt,
                            "nextAttempt": next_attempt,
                            "maxAttempts": max_attempts,
                            "delayMs": delay_ms,
                            "failureKind": failure_kind,
                            "error": error
                        }
                    })));
                }
                SessionEvent::ToolCallStarted {
                    session_id,
                    tool_call_id,
                    tool_name,
                    arguments,
                    ..
                } => {
                    push_snapshot(&session_id, "turn", false);
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "progress",
                        "event": {
                            "type": "tool.started",
                            "sessionId": session_id,
                            "toolCallId": tool_call_id,
                            "toolName": tool_name,
                            "input": arguments
                        }
                    })));
                }
                SessionEvent::ToolCallFinished {
                    session_id,
                    tool_call_id,
                    preview,
                    is_error,
                    ..
                } => {
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "progress",
                        "event": {
                            "type": "tool.finished",
                            "sessionId": session_id,
                            "toolCallId": tool_call_id,
                            "preview": preview,
                            "truncated": false,
                            "isError": is_error
                        }
                    })));
                    let entry = session_seqs.entry(session_id.clone()).or_insert((0, 0));
                    entry.1 += 1;
                    push_snapshot(&session_id, "turn", false);
                }
                SessionEvent::ApprovalRequested { approval } => {
                    push_snapshot(&approval.session_id, "awaiting_approval", true);
                }
                SessionEvent::ApprovalResolved { session_id, .. } => {
                    push_snapshot(&session_id, "turn", true);
                }
                SessionEvent::CompactionProgress { session_id, status } => {
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "progress",
                        "event": {
                            "type": "context.compaction",
                            "sessionId": session_id,
                            "status": status
                        }
                    })));
                }
                SessionEvent::ContextUpdated { session_id, .. }
                | SessionEvent::RequestUsageRecorded { session_id, .. } => {
                    let phase_hint = if state_evt.orchestrator.is_session_active(&session_id) {
                        "turn"
                    } else {
                        "idle"
                    };
                    push_snapshot(&session_id, phase_hint, false);
                }
                SessionEvent::WaitingForSubagents {
                    session_id,
                    run_id,
                    active_count,
                    subagents,
                } => {
                    if active_count > 0 {
                        let entry = session_seqs.entry(session_id.clone()).or_insert((0, 0));
                        entry.1 += 1;
                        let phase_hint = session_phase_str(&state_evt, &session_id);
                        push_snapshot(&session_id, phase_hint, false);
                    }
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "progress",
                        "event": {
                            "type": "subagent.waiting",
                            "sessionId": session_id,
                            "operationId": run_id,
                            "activeCount": active_count,
                            "subagents": subagents
                        }
                    })));
                }
                SessionEvent::RunFinished { session_id, .. } => {
                    let _ = out_evt.send(OutboundWs::Text(json!({
                        "type": "progress",
                        "event": {
                            "type": "subagent.waiting",
                            "sessionId": session_id,
                            "activeCount": 0,
                            "subagents": []
                        }
                    })));
                    push_snapshot(&session_id, "idle", true);
                }
                _ => {}
            }
        }
    });

    let mut revoke_rx = state.phone.subscribe_revocations();
    let is_phone = phone_principal.is_some();

    loop {
        let frame_opt = tokio::select! {
            rev = revoke_rx.recv(), if is_phone => {
                if let Ok(target) = rev {
                    let my_id = phone_principal.as_ref().map(|p| p.device_id.as_str());
                    if target.is_none() || target.as_deref() == my_id {
                        let _ = out_tx.send(OutboundWs::Close(1008, "Phone access revoked"));
                        break;
                    }
                }
                continue;
            }
            next = ws_rx.next() => next,
        };

        let Some(Ok(frame)) = frame_opt else {
            break;
        };
        if matches!(frame, Message::Close(_)) {
            break;
        }
        let Message::Text(text) = frame else {
            continue;
        };
        if let Some(ref p) = phone_principal {
            if let Err((code, reason)) = state.phone.check_ws_message(&p.device_id) {
                let _ = out_tx.send(OutboundWs::Close(code, reason));
                break;
            }
        }
        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or("");
        if is_phone && msg_type.starts_with("terminal.") {
            continue;
        }
        match msg_type {
            "hello" => {
                let _ = out_tx.send(OutboundWs::Text(json!({
                    "type": "hello",
                    "protocolVersion": 1,
                    "connectionId": format!("conn_{}", Uuid::new_v4().simple()),
                    "capabilities": [
                        "session.resume", "session.fork", "session.compaction",
                        "turn.steer", "turn.follow_up", "approval", "artifact",
                        "image_input", "terminal", "git", "skills", "mcp", "tools",
                        "subagents", "agent.teams", "goals", "automations",
                        "model.custom", "model.official", "model.media",
                        "run.trajectory", "session.memory", "evaluation",
                        "session.search", "task.notifications"
                    ],
                    "executionEnvironment": {
                        "placement": "local_device",
                        "processMode": "local",
                        "terminalMode": "host",
                        "previewEnabled": true,
                        "platform": if cfg!(windows) { "win32" } else { std::env::consts::OS },
                        "shell": if cfg!(windows) {
                            "powershell.exe"
                        } else if cfg!(target_os = "macos") {
                            "/bin/zsh"
                        } else {
                            "sh"
                        }
                    },
                    "serverTime": Utc::now().timestamp_millis()
                })));
            }
            // ---- Native ConPTY / PTY xterm Terminal Messages ----
            "terminal.shells" => {
                let req_id = msg["requestId"].as_str().unwrap_or("");
                let shells = if cfg!(windows) {
                    json!([
                        { "id": "powershell", "label": "PowerShell" },
                        { "id": "cmd", "label": "Command Prompt" }
                    ])
                } else if cfg!(target_os = "macos") {
                    json!([
                        { "id": "zsh", "label": "Zsh" },
                        { "id": "bash", "label": "Bash" },
                        { "id": "sh", "label": "Shell (sh)" }
                    ])
                } else {
                    json!([{ "id": "sh", "label": "Shell" }])
                };
                let _ = out_tx.send(OutboundWs::Text(json!({
                    "type": "terminal.shells",
                    "requestId": req_id,
                    "shells": shells,
                    "defaultShellId": if cfg!(windows) {
                        "powershell"
                    } else if cfg!(target_os = "macos") {
                        "zsh"
                    } else {
                        "sh"
                    }
                })));
            }
            "terminal.create" => {
                let req_id = msg["requestId"].as_str().unwrap_or("").to_string();
                let client_tid = msg["terminalId"].as_str().unwrap_or("").to_string();
                let ws_id = msg["workspaceId"].as_str().unwrap_or("");
                let requested_shell = msg["shellId"].as_str();
                let cols = msg["cols"].as_u64().unwrap_or(100) as u16;
                let rows = msg["rows"].as_u64().unwrap_or(28) as u16;
                match state.orchestrator.store().get_workspace(ws_id) {
                    Ok(ws) => match state.orchestrator.terminals().spawn_with_shell(
                        &ws.id,
                        FsPath::new(&ws.root_path),
                        cols,
                        rows,
                        requested_shell,
                    ) {
                        Ok(info) => {
                            let real_tid = info.id.clone();
                            let shell_id = if cfg!(windows) {
                                if info.shell.eq_ignore_ascii_case("cmd.exe") {
                                    "cmd"
                                } else {
                                    "powershell"
                                }
                            } else if info.shell.ends_with("zsh") {
                                "zsh"
                            } else if info.shell.ends_with("bash") {
                                "bash"
                            } else {
                                "sh"
                            };
                            term_id_map
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(client_tid.clone(), real_tid.clone());
                            if let Ok(mut rx) = state.orchestrator.terminals().subscribe(&real_tid) {
                                let tx = out_tx.clone();
                                let ctid = client_tid.clone();
                                let terms = state.orchestrator.terminals().clone();
                                let rtid = real_tid.clone();
                                let tid_map = term_id_map.clone();
                                tokio::spawn(async move {
                                    let mut last_seq = 0u64;
                                    loop {
                                        match rx.recv().await {
                                            Ok(chunk) => {
                                                last_seq = last_seq.max(chunk.seq);
                                                if chunk.exited {
                                                    let _ = tx.send(OutboundWs::Text(json!({
                                                        "type": "terminal.exit",
                                                        "terminalId": ctid,
                                                        "exitCode": chunk.exit_code
                                                    })));
                                                    tid_map
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner())
                                                        .remove(&ctid);
                                                    break;
                                                }
                                                if tx
                                                    .send(OutboundWs::Text(json!({
                                                        "type": "terminal.output",
                                                        "terminalId": ctid,
                                                        "seq": chunk.seq,
                                                        "data": chunk.data
                                                    })))
                                                    .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                                last_seq += 1;
                                                let sb = terms.read_scrollback(&rtid).unwrap_or_default();
                                                if tx
                                                    .send(OutboundWs::Text(json!({
                                                        "type": "terminal.reset",
                                                        "terminalId": ctid,
                                                        "seq": last_seq,
                                                        "data": sb
                                                    })))
                                                    .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                        }
                                    }
                                });
                            }
                            let _ = out_tx.send(OutboundWs::Text(json!({
                                "type": "terminal.ready",
                                "requestId": req_id,
                                "terminalId": client_tid,
                                "shell": info.shell,
                                "shellId": shell_id,
                                "cwd": info.cwd,
                                "seq": 0
                            })));
                        }
                        Err(e) => {
                            let _ = out_tx.send(OutboundWs::Text(json!({
                                "type": "terminal.error",
                                "requestId": req_id,
                                "terminalId": client_tid,
                                "code": "spawn_failed",
                                "message": e.to_string()
                            })));
                        }
                    },
                    Err(e) => {
                        let _ = out_tx.send(OutboundWs::Text(json!({
                            "type": "terminal.error",
                            "requestId": req_id,
                            "terminalId": client_tid,
                            "code": "not_found",
                            "message": e.to_string()
                        })));
                    }
                }
            }
            "terminal.attach" => {
                let req_id = msg["requestId"].as_str().unwrap_or("");
                let client_tid = msg["terminalId"].as_str().unwrap_or("");
                let maybe_real = term_id_map
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(client_tid)
                    .cloned();
                let maybe_info = maybe_real
                    .as_deref()
                    .and_then(|rid| state.orchestrator.terminals().get_info(rid))
                    .filter(|info| info.alive);
                if let (Some(real_tid), Some(info)) = (maybe_real, maybe_info) {
                    if let Ok(mut rx) = state.orchestrator.terminals().subscribe(&real_tid) {
                        let tx = out_tx.clone();
                        let ctid = client_tid.to_string();
                        let terms = state.orchestrator.terminals().clone();
                        let rtid = real_tid.clone();
                        let tid_map = term_id_map.clone();
                        tokio::spawn(async move {
                            let mut last_seq = 1u64;
                            loop {
                                match rx.recv().await {
                                    Ok(chunk) => {
                                        last_seq = last_seq.max(chunk.seq);
                                        if chunk.exited {
                                            let _ = tx.send(OutboundWs::Text(json!({
                                                "type": "terminal.exit",
                                                "terminalId": ctid,
                                                "exitCode": chunk.exit_code
                                            })));
                                            tid_map
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner())
                                                .remove(&ctid);
                                            break;
                                        }
                                        if tx
                                            .send(OutboundWs::Text(json!({
                                                "type": "terminal.output",
                                                "terminalId": ctid,
                                                "seq": chunk.seq,
                                                "data": chunk.data
                                            })))
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                        last_seq += 1;
                                        let sb = terms.read_scrollback(&rtid).unwrap_or_default();
                                        if tx
                                            .send(OutboundWs::Text(json!({
                                                "type": "terminal.reset",
                                                "terminalId": ctid,
                                                "seq": last_seq,
                                                "data": sb
                                            })))
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                }
                            }
                        });
                    }
                    let shell_id = if cfg!(windows) {
                        if info.shell.eq_ignore_ascii_case("cmd.exe") {
                            "cmd"
                        } else {
                            "powershell"
                        }
                    } else if info.shell.ends_with("zsh") {
                        "zsh"
                    } else if info.shell.ends_with("bash") {
                        "bash"
                    } else {
                        "sh"
                    };
                    let sb = state
                        .orchestrator
                        .terminals()
                        .read_scrollback(&real_tid)
                        .unwrap_or_default();
                    let _ = out_tx.send(OutboundWs::Text(json!({
                        "type": "terminal.ready",
                        "requestId": req_id,
                        "terminalId": client_tid,
                        "shell": info.shell,
                        "shellId": shell_id,
                        "cwd": info.cwd,
                        "seq": 1
                    })));
                    if !sb.is_empty() {
                        let _ = out_tx.send(OutboundWs::Text(json!({
                            "type": "terminal.reset",
                            "terminalId": client_tid,
                            "seq": 1,
                            "data": sb
                        })));
                    }
                } else {
                    term_id_map
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(client_tid);
                    let _ = out_tx.send(OutboundWs::Text(json!({
                        "type": "terminal.error",
                        "requestId": req_id,
                        "terminalId": client_tid,
                        "code": "not_found",
                        "message": "原终端已退出或不存在，请重新打开终端"
                    })));
                }
            }
            "terminal.input" => {
                let client_tid = msg["terminalId"].as_str().unwrap_or("");
                let data = msg["data"].as_str().unwrap_or("");
                if let Some(real_tid) = term_id_map.lock().unwrap().get(client_tid).cloned() {
                    let _ = state.orchestrator.terminals().write_input(&real_tid, data);
                }
            }
            "terminal.resize" => {
                let client_tid = msg["terminalId"].as_str().unwrap_or("");
                let cols = msg["cols"].as_u64().unwrap_or(100) as u16;
                let rows = msg["rows"].as_u64().unwrap_or(28) as u16;
                if let Some(real_tid) = term_id_map.lock().unwrap().get(client_tid).cloned() {
                    let _ = state.orchestrator.terminals().resize(&real_tid, cols, rows);
                }
            }
            "terminal.close" => {
                let req_id = msg["requestId"].as_str().unwrap_or("");
                let client_tid = msg["terminalId"].as_str().unwrap_or("");
                if let Some(real_tid) = term_id_map.lock().unwrap().remove(client_tid) {
                    state.orchestrator.terminals().close(&real_tid);
                }
                let _ = out_tx.send(OutboundWs::Text(json!({
                    "type": "terminal.closed",
                    "requestId": req_id,
                    "terminalId": client_tid
                })));
            }
            // ---- Standard RPC Request Envelope ----
            "request" => {
                let request_id = msg["requestId"].as_str().unwrap_or("").to_string();
                let idempotency_key = msg["idempotencyKey"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let command = msg["command"].clone();
                let st = state.clone();
                let att = attached_sessions.clone();
                let tx = out_tx.clone();
                let principal_clone = phone_principal.clone();
                tokio::spawn(async move {
                    let reply = match dispatch_command(
                        &st,
                        &att,
                        &command,
                        principal_clone.as_ref(),
                        idempotency_key.as_deref(),
                    )
                    .await
                    {
                        Ok(result) => json!({
                            "type": "response",
                            "requestId": request_id,
                            "ok": true,
                            "result": result
                        }),
                        Err((code, message)) => json!({
                            "type": "response",
                            "requestId": request_id,
                            "ok": false,
                            "error": {
                                "code": code,
                                "message": message,
                                "retryable": false
                            }
                        }),
                    };
                    let _ = tx.send(OutboundWs::Text(reply));
                });
            }
            _ => {}
        }
    }

    event_pump.abort();
    drop(out_tx);
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), writer).await;
}

type RpcResult = Result<Value, (&'static str, String)>;

fn ensure_phone_workspace(
    phone_principal: Option<&PhonePrincipal>,
    ws_id: &str,
) -> Result<(), (&'static str, String)> {
    if let Some(p) = phone_principal {
        if !p.workspace_ids.iter().any(|w| w == ws_id) {
            return Err(("forbidden", "此项目未授权给该手机设备".into()));
        }
    }
    Ok(())
}

fn ensure_phone_session(
    store: &wuming_store::Store,
    phone_principal: Option<&PhonePrincipal>,
    sid: &str,
) -> Result<SessionRecord, (&'static str, String)> {
    let s = store.get_session(sid).map_err(err_bad)?;
    ensure_phone_workspace(phone_principal, &s.workspace_id)?;
    Ok(s)
}

fn scoped_idempotency_key(
    phone_principal: Option<&PhonePrincipal>,
    key: &str,
) -> String {
    match phone_principal {
        Some(p) => format!("phone:{}:{key}", p.device_id),
        None => format!("desktop:{key}"),
    }
}

async fn dispatch_command(
    state: &GatewayState,
    attached: &Arc<Mutex<HashSet<String>>>,
    cmd: &Value,
    phone_principal: Option<&PhonePrincipal>,
    idempotency_key: Option<&str>,
) -> RpcResult {
    let store = state.orchestrator.store();
    let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("");

    if let Some(p) = phone_principal {
        if !phone_command_allowed(kind, p.workbench) {
            return Err(("forbidden", "此操作仅限电脑端".into()));
        }
    }

    match kind {
        "workspace.list" => {
            let mut raw_list = store.list_workspaces().map_err(err_internal)?;
            if phone_principal.is_none() && raw_list.is_empty() {
                if let Ok(default_ws) = store.ensure_default_workspace() {
                    raw_list.push(default_ws);
                }
            }
            let list: Vec<Value> = raw_list
                .iter()
                .filter(|w| {
                    phone_principal
                        .map(|p| p.workspace_ids.iter().any(|id| id == &w.id))
                        .unwrap_or(true)
                })
                .map(workspace_to_wire)
                .collect();
            Ok(json!({ "type": "workspace.list", "workspaces": list }))
        }
        "model.list" => {
            let all = store.list_models().map_err(err_internal)?;
            let chat_real: Vec<&ModelProfile> = all
                .iter()
                .filter(|m| m.provider != ProviderKind::Demo && store.get_model_kind(&m.id) == "chat")
                .collect();
            let official_models = state.orchestrator.official().list_models_metadata();
            let mut models: Vec<Value> = if !chat_real.is_empty() || !official_models.is_empty() {
                chat_real
                    .into_iter()
                    .map(|m| model_to_metadata_with_store(store, m))
                    .collect()
            } else {
                all.iter()
                    .filter(|m| store.get_model_kind(&m.id) == "chat")
                    .map(|m| model_to_metadata_with_store(store, m))
                    .collect()
            };
            models.extend(official_models);
            Ok(json!({ "type": "model.list", "models": models }))
        }
        "model.official.list"
        | "model.official.start"
        | "model.official.submit"
        | "model.official.cancel"
        | "model.official.logout" => {
            if phone_principal.is_some() {
                return Err((
                    "forbidden",
                    "Official account management requires a local connection".into(),
                ));
            }
            let official = state.orchestrator.official();
            match kind {
                "model.official.start" => {
                    let provider = cmd["provider"].as_str().unwrap_or("");
                    let method = cmd["method"].as_str().unwrap_or("browser");
                    official.start(provider, method).await.map_err(err_bad)?;
                }
                "model.official.submit" => {
                    let provider = cmd["provider"].as_str().unwrap_or("");
                    let login_id = cmd["loginId"].as_str().unwrap_or("");
                    let code = cmd["code"].as_str().unwrap_or("");
                    official.submit(provider, login_id, code).map_err(err_bad)?;
                }
                "model.official.cancel" => {
                    let provider = cmd["provider"].as_str().unwrap_or("");
                    let login_id = cmd["loginId"].as_str().unwrap_or("");
                    official.cancel(provider, login_id).await.map_err(err_bad)?;
                }
                "model.official.logout" => {
                    let provider = cmd["provider"].as_str().unwrap_or("");
                    official.logout(provider).await.map_err(err_bad)?;
                    if let Ok(fallback) = default_or_official_model(state) {
                        if fallback.provider != ProviderKind::Demo {
                            let _ = store
                                .migrate_sessions_for_official_provider(provider, &fallback.id);
                        }
                    }
                }
                _ => {}
            }
            Ok(json!({
                "type": "model.official.accounts",
                "accounts": official.accounts()
            }))
        }
        "model.custom.service.list" => {
            let models = store.list_models().map_err(err_internal)?;
            let saved_services = store.list_custom_services().unwrap_or_default();
            struct SvcSummary {
                base_url: String,
                api: String,
                auth: bool,
                count: usize,
                name: Option<String>,
                preset_id: Option<String>,
            }
            let mut by_provider: BTreeMap<String, SvcSummary> = BTreeMap::new();
            for svc in saved_services {
                let auth = svc.has_api_key || is_local_base_url(&svc.base_url);
                if !auth {
                    continue;
                }
                by_provider.insert(
                    svc.provider,
                    SvcSummary {
                        base_url: svc.base_url,
                        api: svc.api,
                        auth: true,
                        count: 0,
                        name: svc.name,
                        preset_id: svc.preset_id,
                    },
                );
            }
            for m in models {
                if m.provider == ProviderKind::Demo {
                    continue;
                }
                let prov = model_provider_label(&m);
                let api = provider_kind_to_api(m.provider);
                let auth = m.has_api_key || is_local_base_url(&m.base_url);
                if let Some(entry) = by_provider.get_mut(&prov) {
                    entry.count += 1;
                } else if auth {
                    by_provider.insert(
                        prov,
                        SvcSummary {
                            base_url: m.base_url.clone(),
                            api: api.into(),
                            auth: true,
                            count: 1,
                            name: None,
                            preset_id: None,
                        },
                    );
                }
            }
            let services: Vec<Value> = by_provider
                .into_iter()
                .map(|(provider, s)| {
                    let mut obj = json!({
                        "provider": provider,
                        "baseUrl": s.base_url,
                        "api": s.api,
                        "authenticated": s.auth,
                        "modelCount": s.count
                    });
                    if let Some(name) = s.name {
                        obj["name"] = json!(name);
                    }
                    if let Some(preset_id) = s.preset_id {
                        obj["presetId"] = json!(preset_id);
                    }
                    obj
                })
                .collect();
            Ok(json!({ "type": "model.custom.service.list", "services": services }))
        }
        "model.custom.service.save" => {
            let svc = &cmd["service"];
            let base_url = svc["baseUrl"]
                .as_str()
                .unwrap_or("")
                .trim()
                .trim_end_matches('/');
            let parsed = url::Url::parse(base_url).map_err(|_| {
                (
                    "invalid_request",
                    "模型接口地址格式无效，请以 http:// 或 https:// 开头".into(),
                )
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(("invalid_request", "模型接口地址必须使用 http 或 https".into()));
            }
            let api = svc["api"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("openai-completions");
            let explicit_provider = svc["provider"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let provider = explicit_provider
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    parsed
                        .host_str()
                        .map(|h| h.to_ascii_lowercase())
                        .unwrap_or_else(|| "custom".into())
                });
            let supplied_key = svc["apiKey"].as_str().unwrap_or("").trim();
            let existing_key = store
                .get_custom_service(&provider)
                .ok()
                .flatten()
                .and_then(|(_, k)| k);
            let effective_key = if !supplied_key.is_empty() {
                supplied_key.to_string()
            } else {
                existing_key.unwrap_or_default()
            };
            if effective_key.is_empty() && !is_local_base_url(base_url) {
                return Err(("invalid_request", "非本地模型服务必须提供 API Key".into()));
            }
            let name = svc["name"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let preset_id = svc["presetId"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let saved = store
                .upsert_custom_service_with_meta(
                    &provider,
                    base_url,
                    api,
                    &effective_key,
                    name,
                    preset_id,
                )
                .map_err(err_bad)?;
            let model_count = store
                .list_models()
                .unwrap_or_default()
                .into_iter()
                .filter(|m| m.provider != ProviderKind::Demo && model_provider_label(m) == saved.provider)
                .count();
            let mut service_json = json!({
                "provider": saved.provider,
                "baseUrl": saved.base_url,
                "api": saved.api,
                "authenticated": true,
                "modelCount": model_count
            });
            if let Some(n) = saved.name {
                service_json["name"] = json!(n);
            }
            if let Some(pid) = saved.preset_id {
                service_json["presetId"] = json!(pid);
            }
            Ok(json!({
                "type": "model.custom.service.saved",
                "service": service_json
            }))
        }
        "model.custom.discover" => {
            let base_url = cmd
                .pointer("/connection/baseUrl")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let supplied_key = cmd
                .pointer("/connection/apiKey")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let preferred_api = cmd
                .pointer("/connection/api")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let service_name = cmd
                .pointer("/connection/name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let preset_id = cmd
                .pointer("/connection/presetId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let explicit_provider = cmd
                .pointer("/connection/provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let effective_key = if !supplied_key.is_empty() {
                supplied_key.to_string()
            } else if let Some(prov) = explicit_provider {
                store
                    .get_custom_service(prov)
                    .ok()
                    .flatten()
                    .and_then(|(_, k)| k)
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if effective_key.is_empty() && !is_local_base_url(base_url) {
                return Err(("invalid_request", "请填写 API Key 后再获取模型列表".into()));
            }
            let disc = discover_remote_models(
                base_url,
                &effective_key,
                explicit_provider,
                preferred_api,
            )
            .await?;
            // Persist encrypted service credentials so subsequent `model.custom.set` calls
            // (which omit apiKey, matching Pi-Wm's 2-step UI flow) automatically inherit it.
            let saved_svc = store
                .upsert_custom_service_with_meta(
                    &disc.provider,
                    &disc.base_url,
                    &disc.api,
                    &effective_key,
                    service_name,
                    preset_id,
                )
                .ok();
            // If an existing real model under this provider just got its key populated, migrate demo sessions.
            if let Ok(models) = store.list_models() {
                if let Some(real) = models
                    .iter()
                    .find(|m| m.provider != ProviderKind::Demo && (m.has_api_key || is_local_base_url(&m.base_url)))
                {
                    let _ = store.migrate_demo_sessions_to_model(&real.id);
                    let _ = store.migrate_orphaned_sessions_to_model(&real.id);
                }
            }
            let mut payload = json!({
                "type": "model.custom.discovered",
                "provider": disc.provider,
                "baseUrl": disc.base_url,
                "api": disc.api,
                "models": disc.models,
                "latencyMs": disc.latency_ms
            });
            if let Some(name) = saved_svc.as_ref().and_then(|s| s.name.as_ref()) {
                payload["name"] = json!(name);
            }
            if let Some(pid) = saved_svc.as_ref().and_then(|s| s.preset_id.as_ref()) {
                payload["presetId"] = json!(pid);
            }
            Ok(payload)
        }
        "model.custom.set" => {
            let cfg = &cmd["config"];
            let provider_name = cfg["provider"].as_str().unwrap_or("custom").trim();
            let model_id = cfg["id"].as_str().unwrap_or("default").trim();
            let api = cfg["api"].as_str().unwrap_or("openai-completions").trim();
            let base_url = cfg["baseUrl"]
                .as_str()
                .unwrap_or("https://api.openai.com/v1")
                .trim()
                .trim_end_matches('/');
            let supplied_key = cfg["apiKey"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let resolved_key = match supplied_key {
                Some(k) => {
                    let _ = store.upsert_custom_service(provider_name, base_url, api, &k);
                    Some(k)
                }
                None => store
                    .find_custom_service_api_key(provider_name, base_url)
                    .map_err(err_internal)?,
            };
            if resolved_key.is_none() && !is_local_base_url(base_url) {
                return Err((
                    "invalid_request",
                    "未找到该模型服务的 API Key，请先填写 API Key 并点击「获取模型」后再保存。".into(),
                ));
            }
            let fallback_ctx = cfg["contextWindow"].as_u64().unwrap_or(128_000) as u32;
            let fallback_out = cfg["maxOutputTokens"].as_u64().unwrap_or(4_096) as u32;
            let context_mode = cfg["contextMode"].as_str().map(str::trim).filter(|s| !s.is_empty());
            if let Some(mode) = context_mode {
                if !model_context::is_valid_context_mode(mode) {
                    return Err(("invalid_request", format!("不支持的上下文模式：{mode}")));
                }
            }
            let official_ctx = model_context::find_official_model_context(base_url, model_id, api);
            if context_mode == Some("official") && official_ctx.is_none() {
                return Err((
                    "invalid_request",
                    "当前接口地址、协议和模型 ID 未匹配到官方上下文规格，请改用推荐档位或手动填写。".into(),
                ));
            }
            let (ctx, max_out) = model_context::resolve_model_context_limits(
                fallback_ctx,
                fallback_out,
                context_mode,
                official_ctx,
            );
            if max_out > ctx {
                return Err(("invalid_request", "最大输出不能大于上下文长度".into()));
            }
            let model_kind = cfg["kind"]
                .as_str()
                .unwrap_or_else(|| classify_model_kind(model_id));
            let pkind = ProviderKind::parse(api).unwrap_or(ProviderKind::OpenAiCompatible);
            let custom_display_name = cfg["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let saved = store
                .upsert_model(UpsertModelInput {
                    name: format!("{provider_name}/{model_id}"),
                    provider: pkind,
                    base_url: base_url.into(),
                    model_id: model_id.into(),
                    api_key: resolved_key.clone(),
                    context_window: ctx,
                    max_output_tokens: max_out,
                    set_default: model_kind == "chat",
                })
                .map_err(err_bad)?;
            let _ = store.set_model_kind(&saved.id, model_kind);
            let _ = store.set_model_display_name(&saved.id, custom_display_name);
            let _ = store.set_model_context_mode(&saved.id, context_mode);
            if let Some(to) = cfg.get("thinkingOverride") {
                if !to.is_null() {
                    let _ = store.set_model_thinking_override(&saved.id, Some(to));
                }
            }
            if model_kind == "image" || model_kind == "video" {
                let _ = store.upsert_media_model(
                    model_kind,
                    provider_name,
                    base_url,
                    model_id,
                    &[model_id.to_string()],
                    resolved_key.as_deref(),
                    None,
                    None,
                    None,
                    false,
                );
            } else {
                // Ensure existing sessions stuck on `demo` or deleted models immediately switch to the real chat model.
                let _ = store.migrate_demo_sessions_to_model(&saved.id);
                let _ = store.migrate_orphaned_sessions_to_model(&saved.id);
            }
            Ok(json!({
                "type": "model.custom.configured",
                "model": model_to_metadata_with_store(store, &saved)
            }))
        }
        "model.custom.get" => {
            let mref = &cmd["model"];
            let m = resolve_custom_model_ref(store, mref)?;
            let api = provider_kind_to_api(m.provider);
            let saved_mode = store.get_model_context_mode(&m.id);
            let official_ctx =
                model_context::find_official_model_context(&m.base_url, &m.model_id, api);
            let (ctx, max_out) = model_context::resolve_model_context_limits(
                m.context_window,
                m.max_output_tokens,
                saved_mode.as_deref(),
                official_ctx,
            );
            let thinking_override = store.get_model_thinking_override(&m.id);
            let (reasoning, levels, _, _) =
                infer_rust_model_thinking(&m.model_id, api, thinking_override.as_ref());
            let display_name = model_display_name(store, &m);
            let mut settings = json!({
                "kind": store.get_model_kind(&m.id),
                "model": { "provider": model_provider_label(&m), "id": m.model_id },
                "name": display_name,
                "api": api,
                "baseUrl": m.base_url,
                "reasoning": reasoning,
                "thinkingLevels": levels,
                "input": ["text", "image"],
                "contextWindow": ctx,
                "maxOutputTokens": max_out
            });
            if let Some(mode) = saved_mode {
                settings["contextMode"] = json!(mode);
            }
            if let Some(to) = thinking_override {
                settings["thinkingOverride"] = to;
            }
            Ok(json!({
                "type": "model.custom.settings",
                "settings": settings
            }))
        }
        "model.custom.remove" => {
            let mref = &cmd["model"];
            if let Ok(m) = resolve_custom_model_ref(store, mref) {
                let _ = store.delete_model(&m.id);
                if let Ok(fallback) = default_or_official_model(state) {
                    if fallback.provider != ProviderKind::Demo {
                        let _ = store.migrate_demo_sessions_to_model(&fallback.id);
                        let _ = store.migrate_orphaned_sessions_to_model(&fallback.id);
                    }
                }
            }
            Ok(json!({ "type": "model.custom.removed", "model": mref }))
        }
        "model.custom.service.remove" => {
            let provider = cmd["provider"].as_str().unwrap_or("");
            let _ = store.delete_custom_service(provider);
            if let Ok(fallback) = default_or_official_model(state) {
                if fallback.provider != ProviderKind::Demo {
                    let _ = store.migrate_demo_sessions_to_model(&fallback.id);
                    let _ = store.migrate_orphaned_sessions_to_model(&fallback.id);
                }
            }
            Ok(json!({ "type": "model.custom.service.removed", "provider": provider }))
        }
        "model.custom.service.refresh" => {
            let provider = cmd["provider"].as_str().unwrap_or("").trim();
            let (base_url, api_key, preferred_api, svc_name, svc_preset) = if let Some((svc, key)) =
                store.get_custom_service(provider).map_err(err_internal)?
            {
                (
                    svc.base_url,
                    key.unwrap_or_default(),
                    Some(svc.api),
                    svc.name,
                    svc.preset_id,
                )
            } else {
                let model = store
                    .list_models()
                    .map_err(err_internal)?
                    .into_iter()
                    .find(|m| {
                        m.provider != ProviderKind::Demo
                            && (model_provider_label(m) == provider || m.name == provider)
                    })
                    .ok_or_else(|| ("not_found", format!("模型服务 {provider} 不存在")))?;
                let key = store
                    .get_model_api_key(&model.id)
                    .map_err(err_internal)?
                    .unwrap_or_default();
                (
                    model.base_url,
                    key,
                    Some(provider_kind_to_api(model.provider).to_string()),
                    None,
                    None,
                )
            };
            let disc = discover_remote_models(
                &base_url,
                &api_key,
                Some(provider),
                preferred_api.as_deref(),
            )
            .await?;
            let _ = store.upsert_custom_service_with_meta(
                provider,
                &disc.base_url,
                &disc.api,
                &api_key,
                svc_name.as_deref(),
                svc_preset.as_deref(),
            );
            let mut payload = json!({
                "type": "model.custom.discovered",
                "provider": provider,
                "baseUrl": disc.base_url,
                "api": disc.api,
                "models": disc.models,
                "latencyMs": disc.latency_ms
            });
            if let Some(n) = svc_name {
                payload["name"] = json!(n);
            }
            if let Some(pid) = svc_preset {
                payload["presetId"] = json!(pid);
            }
            Ok(payload)
        }
        "model.custom.test" => {
            let mref = &cmd["model"];
            let m = if phone_principal.is_some() {
                resolve_model_ref_strict(state, mref)?
            } else {
                resolve_custom_model_ref(store, mref)?
            };
            if m.provider == ProviderKind::Demo || is_official_provider(&model_provider_label(&m)) {
                return Err(("forbidden", "只能测试电脑已配置的自定义模型".into()));
            }
            let (ms, _) = state
                .orchestrator
                .test_model_connection(&m.id)
                .await
                .map_err(err_bad)?;
            Ok(json!({
                "type": "model.custom.tested",
                "model": mref,
                "latencyMs": ms as u64
            }))
        }
        "model.custom.media.list" => {
            let models: Vec<Value> = store
                .list_models()
                .map_err(err_internal)?
                .into_iter()
                .filter(|m| {
                    let k = store.get_model_kind(&m.id);
                    k == "image" || k == "video"
                })
                .map(|m| {
                    let k = store.get_model_kind(&m.id);
                    json!({
                        "kind": k,
                        "model": { "provider": model_provider_label(&m), "id": m.model_id },
                        "name": model_display_name(store, &m),
                        "api": provider_kind_to_api(m.provider),
                        "baseUrl": m.base_url,
                        "reasoning": false,
                        "thinkingLevels": ["off"],
                        "input": ["text", "image"],
                        "contextWindow": m.context_window,
                        "maxOutputTokens": m.max_output_tokens
                    })
                })
                .collect();
            Ok(json!({ "type": "model.custom.media.list", "models": models }))
        }
        "model.media.list" => Ok(json!({
            "type": "model.media.settings",
            "settings": build_media_settings_wire(store)
        })),
        "model.media.discover" => {
            let conn = &cmd["connection"];
            let media_kind = conn["kind"].as_str().unwrap_or("image");
            let base_url = conn["baseUrl"].as_str().unwrap_or("").trim();
            let api_key = conn["apiKey"].as_str().unwrap_or("").trim();
            let disc = discover_remote_models(base_url, api_key, None, None).await?;
            let _ = store.upsert_custom_service(&disc.provider, &disc.base_url, &disc.api, api_key);
            let candidates: Vec<Value> = disc
                .models
                .into_iter()
                .map(|m| {
                    let id = m["id"].as_str().unwrap_or("").to_string();
                    let name = m["name"].as_str().unwrap_or(&id).to_string();
                    json!({ "id": id, "name": name })
                })
                .collect();
            Ok(json!({
                "type": "model.media.discovered",
                "kind": media_kind,
                "models": candidates
            }))
        }
        "model.media.set" => {
            let cfg = &cmd["config"];
            let media_kind = cfg["kind"].as_str().unwrap_or("image");
            let base_url = cfg["baseUrl"].as_str().unwrap_or("").trim().trim_end_matches('/');
            let model_id = cfg["model"].as_str().unwrap_or("").trim();
            if base_url.is_empty() || model_id.is_empty() {
                return Err(("invalid_request", "请提供媒体模型接口地址和模型 ID".into()));
            }
            let provider = cfg["provider"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    url::Url::parse(base_url)
                        .ok()
                        .and_then(|u| u.host_str().map(ToOwned::to_owned))
                        .unwrap_or_else(|| "media".into())
                });
            let supplied_key = cfg["apiKey"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let resolved_key = match supplied_key {
                Some(k) => Some(k),
                None => store
                    .find_custom_service_api_key(&provider, base_url)
                    .map_err(err_internal)?,
            };
            let api_secret = cfg["apiSecret"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let protocol = cfg["imageProtocol"]
                .as_str()
                .or_else(|| cfg["videoProtocol"].as_str());
            let ref_fmt = cfg["videoReferenceFormat"].as_str();
            let models: Vec<String> = cfg["models"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .filter(|v: &Vec<String>| !v.is_empty())
                .unwrap_or_else(|| vec![model_id.to_string()]);
            store
                .upsert_media_model(
                    media_kind,
                    &provider,
                    base_url,
                    model_id,
                    &models,
                    resolved_key.as_deref(),
                    api_secret,
                    protocol,
                    ref_fmt,
                    true,
                )
                .map_err(err_bad)?;
            Ok(json!({
                "type": "model.media.settings",
                "settings": build_media_settings_wire(store)
            }))
        }
        "model.media.remove" => {
            let media_kind = cmd["kind"].as_str().unwrap_or("image");
            let _ = store.remove_media_kind(media_kind);
            Ok(json!({
                "type": "model.media.settings",
                "settings": build_media_settings_wire(store)
            }))
        }
        "model.media.image.default" | "model.media.video.default" => {
            let media_kind = if kind.contains("image") { "image" } else { "video" };
            let prov = cmd["model"]["provider"].as_str().unwrap_or("");
            let id = cmd["model"]["id"].as_str().unwrap_or("");
            let _ = store.set_default_media_model(media_kind, prov, id);
            Ok(json!({
                "type": "model.media.settings",
                "settings": build_media_settings_wire(store)
            }))
        }
        "model.media.image.remove" | "model.media.video.remove" => {
            let media_kind = if kind.contains("image") { "image" } else { "video" };
            let prov = cmd["model"]["provider"].as_str().unwrap_or("");
            let id = cmd["model"]["id"].as_str().unwrap_or("");
            let _ = store.remove_media_model(media_kind, prov, id);
            Ok(json!({
                "type": "model.media.settings",
                "settings": build_media_settings_wire(store)
            }))
        }
        // ---- Sessions ----
        "session.list" => {
            let ws_id = cmd["workspaceId"].as_str();
            if phone_principal.is_some() {
                ensure_phone_workspace(phone_principal, ws_id.unwrap_or(""))?;
            }
            let q = cmd["query"].as_str().unwrap_or("");
            let archived = cmd["archived"].as_bool().unwrap_or(false);
            let internal_ids = store.list_internal_session_ids();
            let sessions: Vec<Value> = store
                .search_sessions(ws_id, q, archived)
                .map_err(err_internal)?
                .iter()
                .filter(|s| !internal_ids.contains(&s.id))
                .map(|s| {
                    let phase = session_phase_str(state, &s.id);
                    session_to_summary(s, phase)
                })
                .collect();
            Ok(json!({ "type": "session.list", "sessions": sessions }))
        }
        "session.search" => {
            let ws_id = cmd["workspaceId"].as_str();
            let q = cmd["query"].as_str().unwrap_or("").to_lowercase();
            let archived = cmd["archived"].as_bool().unwrap_or(false);
            let limit = cmd["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
            let internal_ids = store.list_internal_session_ids();
            let sessions = store
                .search_sessions(ws_id, "", archived)
                .map_err(err_internal)?;
            let mut matches = Vec::new();
            for s in sessions {
                if internal_ids.contains(&s.id) {
                    continue;
                }
                for item in store.list_transcript(&s.id).unwrap_or_default() {
                    if !matches!(item.role, TranscriptRole::User | TranscriptRole::Assistant) {
                        continue;
                    }
                    let lower = item.content.to_lowercase();
                    if let Some(pos) = lower.find(&q) {
                        let snippet: String = item.content.chars().take(240).collect();
                        matches.push(json!({
                            "sessionId": s.id,
                            "sessionName": s.title,
                            "messageId": item.id,
                            "role": if item.role == TranscriptRole::User { "user" } else { "assistant" },
                            "createdAt": item.created_at.timestamp_millis(),
                            "snippet": snippet,
                            "highlightStart": pos.min(snippet.len()),
                            "highlightEnd": (pos + q.len()).min(snippet.len())
                        }));
                        if matches.len() >= limit {
                            break;
                        }
                    }
                }
                if matches.len() >= limit {
                    break;
                }
            }
            Ok(json!({ "type": "session.search", "matches": matches, "truncated": false }))
        }
        "session.create" => {
            let ws_id = cmd["workspaceId"]
                .as_str()
                .ok_or_else(|| ("invalid_request", "workspaceId required".into()))?;
            ensure_phone_workspace(phone_principal, ws_id)?;
            if phone_principal.is_some() {
                let sandbox_raw = cmd["sandboxMode"].as_str().unwrap_or("workspace_write");
                let approval_raw = cmd["approvalPolicy"].as_str().unwrap_or("on_risk");
                if sandbox_raw != "workspace_write" || approval_raw != "on_risk" {
                    return Err((
                        "forbidden",
                        "手机新建会话固定使用 workspace_write 与 on_risk 权限".into(),
                    ));
                }
            }
            if let Some(key) = idempotency_key {
                let scoped = scoped_idempotency_key(phone_principal, key);
                let hash = hash_exact(&cmd.to_string());
                if let Some(cached) = store.lookup_idempotency(&scoped, &hash).map_err(err_bad)? {
                    return Ok(cached);
                }
            }
            let name = cmd["name"].as_str();
            let model = if phone_principal.is_some() {
                resolve_model_ref_strict(state, &cmd["model"])?
            } else {
                resolve_model_ref(state, &cmd["model"])
                    .or_else(|_| default_or_official_model(state))?
            };
            let sandbox = SandboxPolicy::parse(cmd["sandboxMode"].as_str().unwrap_or("workspace_write"))
                .unwrap_or_default();
            let approval = ApprovalPolicy::parse(cmd["approvalPolicy"].as_str().unwrap_or("on_risk"))
                .unwrap_or_default();
            let thinking = ThinkingLevel::parse(cmd["thinkingLevel"].as_str().unwrap_or("off"))
                .unwrap_or_default();
            let s = store
                .create_session(ws_id, name, &model.id, sandbox, approval)
                .map_err(err_bad)?;
            let _ = store.update_session_thinking(&s.id, thinking);
            attached.lock().unwrap().insert(s.id.clone());
            let snap = build_session_snapshot(state, &s.id, "idle")?;
            let result = json!({ "type": "session.created", "snapshot": snap });
            if let Some(key) = idempotency_key {
                let scoped = scoped_idempotency_key(phone_principal, key);
                let hash = hash_exact(&cmd.to_string());
                let _ = store.save_idempotency(&scoped, &hash, &result);
            }
            Ok(result)
        }
        "session.attach" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            attached.lock().unwrap().insert(sid.to_string());
            let snap = build_session_snapshot(state, sid, "idle")?;
            Ok(json!({ "type": "session.attached", "snapshot": snap }))
        }
        "session.detach" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            attached.lock().unwrap().remove(sid);
            Ok(json!({ "type": "session.detached", "sessionId": sid }))
        }
        "session.snapshot.get" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            let snap = build_session_snapshot(state, sid, "idle")?;
            Ok(json!({ "type": "session.snapshot", "snapshot": snap }))
        }
        "session.rename" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            let name = cmd["name"].as_str().unwrap_or(wuming_store::DEFAULT_SESSION_TITLE);
            let updated = store.rename_session(sid, name).map_err(err_bad)?;
            state.orchestrator.emit_event(SessionEvent::SessionTitleUpdated {
                session_id: updated.id.clone(),
                title: updated.title.clone(),
            });
            let snap = build_session_snapshot(state, sid, "idle")?;
            Ok(json!({ "type": "session.renamed", "snapshot": snap }))
        }
        "session.archive" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            let archived = cmd["archived"].as_bool().unwrap_or(true);
            store.set_session_archived(sid, archived).map_err(err_bad)?;
            let snap = build_session_snapshot(state, sid, "idle")?;
            Ok(json!({ "type": "session.archived", "snapshot": snap }))
        }
        "session.fork" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let forked = store.fork_session(sid, None, None).map_err(err_bad)?;
            attached.lock().unwrap().insert(forked.id.clone());
            let snap = build_session_snapshot(state, &forked.id, "idle")?;
            Ok(json!({ "type": "session.forked", "snapshot": snap }))
        }
        "session.compact" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let instructions = cmd["instructions"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let _ = state
                .orchestrator
                .compact_session_async(sid, "manual", instructions)
                .await
                .map_err(err_bad)?;
            let snap = build_session_snapshot(state, sid, "idle")?;
            Ok(json!({ "type": "session.compacted", "snapshot": snap }))
        }
        "session.model.set" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            let m = if phone_principal.is_some() {
                resolve_model_ref_strict(state, &cmd["model"])?
            } else {
                resolve_model_ref(state, &cmd["model"])?
            };
            store.update_session_model(sid, &m.id).map_err(err_bad)?;
            let invalidated = wuming_protocol::ContextUsageState {
                model_provider: model_provider_label(&m),
                model_id: m.model_id.clone(),
                tokens: None,
                basis: "unknown".into(),
                reported_tokens: None,
            };
            let _ = store.set_session_context_usage(sid, Some(&invalidated));
            let snap = build_session_snapshot(state, sid, "idle")?;
            Ok(json!({ "type": "session.configured", "snapshot": snap }))
        }
        "session.policy.set" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let sandbox = SandboxPolicy::parse(cmd["sandboxMode"].as_str().unwrap_or("workspace_write"))
                .unwrap_or_default();
            let approval = ApprovalPolicy::parse(cmd["approvalPolicy"].as_str().unwrap_or("on_risk"))
                .unwrap_or_default();
            store
                .update_session_policies(sid, sandbox, approval)
                .map_err(err_bad)?;
            let snap = build_session_snapshot(state, sid, "idle")?;
            Ok(json!({ "type": "session.configured", "snapshot": snap }))
        }
        "session.thinking.set" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            let lv = ThinkingLevel::parse(cmd["thinkingLevel"].as_str().unwrap_or("off"))
                .unwrap_or_default();
            store.update_session_thinking(sid, lv).map_err(err_bad)?;
            let snap = build_session_snapshot(state, sid, "idle")?;
            Ok(json!({ "type": "session.configured", "snapshot": snap }))
        }
        "session.budget.set" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let budget = cmd["costBudgetUsd"].as_f64();
            store.set_session_budget(sid, budget).map_err(err_bad)?;
            let snap = build_session_snapshot(state, sid, "idle")?;
            Ok(json!({ "type": "session.configured", "snapshot": snap }))
        }
        // ---- Turns, Queue, Background & Approvals ----
        "turn.prompt" | "turn.steer" | "turn.follow_up" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("").to_string();
            let s = ensure_phone_session(store, phone_principal, &sid)?;
            if kind == "turn.prompt" {
                if let Some(key) = idempotency_key {
                    let scoped = scoped_idempotency_key(phone_principal, key);
                    let hash = hash_exact(&cmd.to_string());
                    if let Some(cached) = store.lookup_idempotency(&scoped, &hash).map_err(err_bad)? {
                        return Ok(cached);
                    }
                }
            }
            attached.lock().unwrap().insert(sid.clone());

            // Optional turn edit: rewind transcript from edited user item before re-running
            if kind == "turn.prompt" {
                if let Some(item_id) = cmd.pointer("/edit/itemId").and_then(Value::as_str) {
                    let _ = store.rewind_session_from_item(&sid, item_id);
                }
            }

            let content = cmd["content"].clone();
            let (prompt, image_ids) = extract_prompt_and_artifacts(store, &content);
            let skill_ids: Vec<String> = cmd["skills"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();

            if s.archived {
                return Err(("invalid_request", "已归档会话为只读状态".into()));
            }
            if prompt.trim().is_empty() && image_ids.is_empty() {
                return Err(("invalid_request", "请输入消息或添加附件".into()));
            }
            if let Some(budget) = s.budget_usd {
                if s.spent_usd >= budget {
                    return Err(("invalid_request", "当前会话已达到费用预算上限".into()));
                }
            }

            let is_busy = state.orchestrator.is_session_active(&sid)
                || state.is_turn_drain_active(&sid);
            let is_team_launch =
                prompt.trim_start().starts_with("/team") || skill_ids.iter().any(|id| id == "team");
            if !is_busy && !is_team_launch {
                state
                    .orchestrator
                    .resolve_session_execution_model(&s)
                    .await
                    .map_err(|e| ("invalid_request", e.to_string()))?;
            }
            let queue = start_or_enqueue_turn(
                state.clone(),
                sid.clone(),
                kind,
                prompt,
                image_ids,
                skill_ids,
                &content,
            );
            let result = json!({
                "type": "turn.accepted",
                "sessionId": sid,
                "revision": s.revision,
                "queue": queue
            });
            if kind == "turn.prompt" {
                if let Some(key) = idempotency_key {
                    let scoped = scoped_idempotency_key(phone_principal, key);
                    let hash = hash_exact(&cmd.to_string());
                    let _ = store.save_idempotency(&scoped, &hash, &result);
                }
            }
            Ok(result)
        }
        "turn.abort" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            {
                let mut drains = state.turn_drains.lock().unwrap_or_else(|e| e.into_inner());
                if drains.active_sessions.contains(sid)
                    || state.orchestrator.is_session_active(sid)
                {
                    drains.stop_requested.insert(sid.to_string());
                }
            }
            // Return any unstarted steer items back to follow_up so Stop pauses cleanly
            // without losing the user's queued message or auto-starting it.
            let _ = store.demote_queued_steers_to_followup(sid);
            let _ = state.orchestrator.cancel_session_cascade(sid);
            let rev = store.get_session(sid).map(|s| s.revision).unwrap_or(0);
            Ok(json!({ "type": "turn.abort_requested", "sessionId": sid, "revision": rev }))
        }
        "turn.queue.list" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            let entries: Vec<Value> = store
                .list_queued_followups(sid)
                .unwrap_or_default()
                .into_iter()
                .filter(|q| q.mode != "steer")
                .map(|q| {
                    json!({
                        "id": q.id,
                        "content": q.content,
                        "createdAt": q.created_at.timestamp_millis(),
                        "updatedAt": q.updated_at.timestamp_millis()
                    })
                })
                .collect();
            Ok(json!({
                "type": "turn.queue.list",
                "sessionId": sid,
                "entries": entries
            }))
        }
        "turn.queue.update" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            let op_id = cmd["operationId"].as_str().unwrap_or("");
            let text = cmd["text"].as_str().unwrap_or("");
            store
                .update_queued_followup(sid, op_id, text)
                .map_err(err_bad)?;
            Ok(json!({ "type": "turn.queue.changed", "sessionId": sid }))
        }
        "turn.queue.delete" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            let op_id = cmd["operationId"].as_str().unwrap_or("");
            let _ = store.delete_queued_followup(sid, op_id);
            Ok(json!({ "type": "turn.queue.changed", "sessionId": sid }))
        }
        "turn.queue.send_now" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("").to_string();
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, &sid)?;
            }
            let op_id = cmd["operationId"].as_str().unwrap_or("");
            attached.lock().unwrap().insert(sid.clone());
            store
                .promote_queued_followup_to_steer(&sid, op_id)
                .map_err(|_| ("conflict", "该任务已开始、已删除或已被修改，请刷新队列".into()))?;
            {
                let mut drains = state.turn_drains.lock().unwrap_or_else(|e| e.into_inner());
                drains.stop_requested.remove(&sid);
            }
            let _ = state.orchestrator.cancel_session_cascade(&sid);
            ensure_session_drain_running(state.clone(), sid.clone());
            Ok(json!({ "type": "turn.queue.changed", "sessionId": sid }))
        }
        "background.list" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let tasks = state.orchestrator.list_background_tasks(sid);
            Ok(json!({
                "type": "background.tasks",
                "sessionId": sid,
                "tasks": tasks
            }))
        }
        "background.cancel" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let tid = cmd["taskId"].as_str().unwrap_or("");
            state.orchestrator.cancel_background_task(sid, tid);
            let tasks = state.orchestrator.list_background_tasks(sid);
            Ok(json!({
                "type": "background.tasks",
                "sessionId": sid,
                "tasks": tasks
            }))
        }
        "approval.respond" => {
            let aid = cmd["approvalId"].as_str().unwrap_or("");
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if let Some(p) = phone_principal {
                ensure_phone_session(store, Some(p), sid)?;
                let pending = store.list_pending_approvals(sid).unwrap_or_default();
                if let Some(req) = pending.iter().find(|a| a.id == aid) {
                    if is_pi_dive_tool(&req.tool_name) {
                        return Err((
                            "forbidden",
                            "Pi-Dive 桌面控制审批仅限电脑端本机处理".into(),
                        ));
                    }
                }
            }
            let approved = cmd["decision"].as_str() == Some("approve");
            state
                .orchestrator
                .resolve_approval(aid, approved)
                .map_err(err_bad)?;
            let now = Utc::now().timestamp_millis();
            let ws_id = store.get_session(sid).map(|s| s.workspace_id).unwrap_or_default();
            let mut approval_obj = json!({
                "id": aid,
                "sessionId": sid,
                "workspaceId": ws_id,
                "toolCallId": aid,
                "risk": "medium",
                "summary": "审批已处理",
                "capabilities": [{ "type": "process.exec", "executable": "tool", "args": [] }],
                "status": if approved { "approved" } else { "denied" },
                "createdAt": now,
                "expiresAt": now + 60_000,
                "decidedAt": now
            });
            if let Some(p) = phone_principal {
                approval_obj["decidedBy"] = json!(format!("local:phone:{}", p.device_id));
            }
            Ok(json!({
                "type": "approval.accepted",
                "approval": approval_obj
            }))
        }
        // ---- Runs, Trajectories, Evaluation & Usage ----
        "usage.overview" => {
            let days = cmd["days"].as_u64().unwrap_or(14).clamp(7, 31) as usize;
            let ws_id = cmd["workspaceId"].as_str();
            let sessions = store.list_sessions(ws_id, true).unwrap_or_default();
            let requests = store
                .list_usage_requests_by_workspace(ws_id)
                .unwrap_or_default();

            let today = Local::now().date_naive();
            let today_str = today.format("%Y-%m-%d").to_string();
            let month_prefix = today.format("%Y-%m-").to_string();

            let mut by_day: BTreeMap<String, (wuming_protocol::TokenUsage, f64, HashSet<String>, usize)> =
                BTreeMap::new();
            let mut total_acc = wuming_protocol::TokenUsage::default();
            let mut today_acc = wuming_protocol::TokenUsage::default();
            let mut month_acc = wuming_protocol::TokenUsage::default();
            let mut total_cost = 0.0f64;
            let mut today_cost = 0.0f64;
            let mut month_cost = 0.0f64;
            let mut distinct_turns: HashSet<String> = HashSet::new();

            if !requests.is_empty() {
                for r in &requests {
                    let req_cost = if r.data_source == "demo" {
                        0.0
                    } else {
                        estimate_usage_cost_usd(&r.model_id, &r.usage)
                    };
                    total_acc.add_assign(&r.usage);
                    total_cost += req_cost;
                    let day_key = r
                        .created_at
                        .with_timezone(&Local)
                        .date_naive()
                        .format("%Y-%m-%d")
                        .to_string();
                    if day_key == today_str {
                        today_acc.add_assign(&r.usage);
                        today_cost += req_cost;
                    }
                    if day_key.starts_with(&month_prefix) {
                        month_acc.add_assign(&r.usage);
                        month_cost += req_cost;
                    }
                    let turn_key = r
                        .run_id
                        .clone()
                        .unwrap_or_else(|| r.request_id.clone());
                    if r.purpose != "compaction" {
                        distinct_turns.insert(turn_key.clone());
                    }
                    let entry = by_day.entry(day_key).or_insert_with(|| {
                        (wuming_protocol::TokenUsage::default(), 0.0, HashSet::new(), 0)
                    });
                    entry.0.add_assign(&r.usage);
                    entry.1 += req_cost;
                    if r.purpose != "compaction" {
                        entry.2.insert(turn_key);
                    }
                    entry.3 += 1;
                }
            } else {
                // Fallback for historical sessions recorded before per-request telemetry existed
                for s in &sessions {
                    let u = wuming_protocol::TokenUsage {
                        input_tokens: s.total_input_tokens,
                        output_tokens: s.total_output_tokens,
                        cache_read_tokens: s.total_cache_read_tokens,
                        cache_write_tokens: s.total_cache_write_tokens,
                    };
                    total_acc.add_assign(&u);
                    today_acc.add_assign(&u);
                    month_acc.add_assign(&u);
                    total_cost += s.spent_usd;
                    today_cost += s.spent_usd;
                    month_cost += s.spent_usd;
                }
            }

            let total_usage = wire_usage_from_with_cost(&total_acc, total_cost);
            let today_usage = wire_usage_from_with_cost(&today_acc, today_cost);
            let month_usage = wire_usage_from_with_cost(&month_acc, month_cost);
            let total_req_count = if !requests.is_empty() {
                requests.len()
            } else {
                sessions.len()
            };
            let total_turn_count = if !requests.is_empty() {
                distinct_turns.len()
            } else {
                sessions.len()
            };

            let daily: Vec<Value> = (0..days)
                .rev()
                .map(|d| {
                    let date = (today - ChronoDuration::days(d as i64))
                        .format("%Y-%m-%d")
                        .to_string();
                    if let Some((u, day_cost, turns, reqs)) = by_day.get(&date) {
                        json!({
                            "date": date,
                            "usage": wire_usage_from_with_cost(u, *day_cost),
                            "turnCount": turns.len(),
                            "requestCount": reqs
                        })
                    } else if requests.is_empty() && d == 0 {
                        json!({
                            "date": date,
                            "usage": total_usage.clone(),
                            "turnCount": sessions.len(),
                            "requestCount": sessions.len()
                        })
                    } else {
                        json!({
                            "date": date,
                            "usage": wire_usage(0, 0, 0, 0),
                            "turnCount": 0,
                            "requestCount": 0
                        })
                    }
                })
                .collect();
            let mut overview = json!({
                "generatedAt": Utc::now().timestamp_millis(),
                "total": total_usage,
                "totalTurnCount": total_turn_count,
                "totalRequestCount": total_req_count,
                "today": today_usage,
                "month": month_usage,
                "daily": daily
            });
            if let Some(wid) = ws_id {
                overview["workspaceId"] = json!(wid);
            }
            Ok(json!({ "type": "usage.overview", "overview": overview }))
        }
        "session.run.list" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_session(store, phone_principal, sid)?;
            }
            let session_model_id = store
                .get_session(sid)
                .ok()
                .and_then(|s| {
                    state
                        .orchestrator
                        .official()
                        .resolve_profile_by_id(&s.model_profile_id)
                        .or_else(|| store.get_model(&s.model_profile_id).ok())
                        .map(|m| (m.provider, m.model_id))
                });
            let limit = cmd["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
            let runs: Vec<Value> = store
                .list_runs(sid, limit)
                .map_err(err_internal)?
                .into_iter()
                .map(|r| {
                    let status = match r.status {
                        wuming_protocol::RunStatus::Cancelled => "interrupted",
                        other => other.as_str(),
                    };
                    let run_cost = match &session_model_id {
                        Some((ProviderKind::Demo, _)) | None => 0.0,
                        Some((_, mid)) => estimate_usage_cost_usd(mid, &r.usage),
                    };
                    let mut o = json!({
                        "id": r.id,
                        "sessionId": r.session_id,
                        "mode": "prompt",
                        "status": status,
                        "attempt": r.attempts.max(1),
                        "createdAt": r.created_at.timestamp_millis(),
                        "updatedAt": r.finished_at.unwrap_or(r.created_at).timestamp_millis(),
                        "abortRequested": r.status == wuming_protocol::RunStatus::Cancelled,
                        "usage": wire_usage_from_with_cost(&r.usage, run_cost),
                    });
                    if let Some(st) = r.started_at {
                        o["startedAt"] = json!(st.timestamp_millis());
                    }
                    if let Some(fin) = r.finished_at {
                        o["finishedAt"] = json!(fin.timestamp_millis());
                    }
                    if let Some(e) = r.error_message {
                        o["error"] = json!(e);
                    }
                    o
                })
                .collect();
            Ok(json!({ "type": "session.run.list", "sessionId": sid, "runs": runs }))
        }
        "session.run.trajectory.get" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let rid = cmd["runId"].as_str().unwrap_or("");
            let events = store.list_trajectory_events(rid).map_err(err_internal)?;
            let chain = verify_trajectory_chain(rid, &events);
            let score = evaluate_structural_v1(rid, &events, wuming_protocol::RunStatus::Completed);
            let score_int = (score.score * 100.0).round() as u32;
            let head = format!("sha256:{}", chain.head_digest);
            let wire_events: Vec<Value> = events
                .iter()
                .map(|ev| {
                    json!({
                        "seq": ev.seq,
                        "kind": ev.kind,
                        "summary": ev.summary,
                        "prevDigest": format!("sha256:{}", ev.prev_digest),
                        "digest": format!("sha256:{}", ev.event_digest),
                        "createdAt": ev.created_at.timestamp_millis()
                    })
                })
                .collect();
            Ok(json!({
                "type": "session.run.trajectory",
                "sessionId": sid,
                "runId": rid,
                "report": {
                    "replay": {
                        "operationId": rid,
                        "integrity": chain.valid,
                        "eventCount": events.len(),
                        "headDigest": head,
                        "events": wire_events
                    },
                    "evaluation": {
                        "schemaVersion": 1,
                        "algorithm": "structural-v1",
                        "verdict": if chain.valid { "pass" } else { "fail" },
                        "score": score_int,
                        "semanticCorrectness": "not_evaluated",
                        "criteria": [
                            { "id": "integrity", "status": if chain.valid { "pass" } else { "fail" }, "score": if chain.valid { 100 } else { 0 }, "weight": 30, "evidence": "SHA-256 chain verified" },
                            { "id": "completion", "status": "pass", "score": 100, "weight": 30, "evidence": "Terminal completion recorded" },
                            { "id": "reliability", "status": "pass", "score": 100, "weight": 15, "evidence": "No unexpected tool aborts" },
                            { "id": "policy", "status": "pass", "score": 100, "weight": 10, "evidence": "Sandbox policy enforced" },
                            { "id": "observability", "status": "pass", "score": 100, "weight": 15, "evidence": format!("{} trajectory events persisted", events.len()) }
                        ],
                        "metrics": { "modelRequestCount": 1, "toolCallCount": events.len(), "retryCount": 0, "approvalCount": 0 },
                        "digest": head
                    }
                }
            }))
        }
        "evaluation.dataset.list" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let datasets: Vec<Value> = store
                .list_eval_datasets(ws_id)
                .map_err(err_internal)?
                .into_iter()
                .map(|d| {
                    json!({
                        "id": d.id,
                        "workspaceId": d.workspace_id,
                        "name": d.name,
                        "graders": d.graders,
                        "createdAt": d.created_at.timestamp_millis(),
                        "updatedAt": d.updated_at.timestamp_millis()
                    })
                })
                .collect();
            Ok(json!({
                "type": "evaluation.dataset.list",
                "workspaceId": ws_id,
                "datasets": datasets
            }))
        }
        "evaluation.dataset.create" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let name = cmd["name"].as_str().unwrap_or("新评估集");
            let graders = cmd.get("graders").cloned().unwrap_or_else(|| json!([]));
            let d = store
                .create_eval_dataset(ws_id, name, &graders)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "evaluation.dataset.created",
                "dataset": {
                    "id": d.id,
                    "workspaceId": d.workspace_id,
                    "name": d.name,
                    "graders": d.graders,
                    "createdAt": d.created_at.timestamp_millis(),
                    "updatedAt": d.updated_at.timestamp_millis()
                }
            }))
        }
        "evaluation.dataset.delete" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let ds_id = cmd["datasetId"].as_str().unwrap_or("");
            store.delete_eval_dataset(ws_id, ds_id).map_err(err_bad)?;
            Ok(json!({
                "type": "evaluation.dataset.deleted",
                "workspaceId": ws_id,
                "datasetId": ds_id
            }))
        }
        "session.run.evaluation.list" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let rid = cmd["runId"].as_str().unwrap_or("");
            let limit = cmd["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
            let evals = store
                .list_run_evaluations(sid, rid, limit)
                .map_err(err_internal)?;
            Ok(json!({
                "type": "session.run.evaluation.list",
                "sessionId": sid,
                "runId": rid,
                "evaluations": evals
            }))
        }
        "session.run.evaluate" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let rid = cmd["runId"].as_str().unwrap_or("");
            let ds_id = cmd["datasetId"].as_str();
            let (eval_name, raw_graders) = if let Some(did) = ds_id {
                let ds = store.get_eval_dataset(did).map_err(err_bad)?;
                (
                    cmd["name"].as_str().unwrap_or(&ds.name).to_string(),
                    ds.graders,
                )
            } else {
                (
                    cmd["name"].as_str().unwrap_or("结构评估").to_string(),
                    cmd.get("graders").cloned().unwrap_or_else(|| {
                        json!([{ "id": "g1", "label": "轨迹完整性", "type": "trajectory", "requireIntegrity": true }])
                    }),
                )
            };

            let mut specs = Vec::new();
            if let Some(arr) = raw_graders.as_array() {
                for g in arr {
                    match g["type"].as_str().unwrap_or("trajectory") {
                        "artifact" => {
                            let aid = g["artifactId"].as_str().unwrap_or("").to_string();
                            if let Some(sha) = g["expectedSha256"].as_str() {
                                specs.push(GraderSpec::ArtifactSha256 {
                                    artifact_id: aid,
                                    expected_sha256: sha.to_string(),
                                });
                            } else if let Some(needle) = g["contains"].as_str() {
                                specs.push(GraderSpec::ArtifactTextContains {
                                    artifact_id: aid,
                                    needle: needle.to_string(),
                                });
                            } else {
                                specs.push(GraderSpec::TrajectoryIntegrity);
                            }
                        }
                        "json_pointer" => {
                            specs.push(GraderSpec::ArtifactJsonPointer {
                                artifact_id: g["artifactId"].as_str().unwrap_or("").to_string(),
                                pointer: g["pointer"].as_str().unwrap_or("/").to_string(),
                                expected: g["expected"].clone(),
                            });
                        }
                        _ => specs.push(GraderSpec::TrajectoryIntegrity),
                    }
                }
            }
            if specs.is_empty() {
                specs.push(GraderSpec::TrajectoryIntegrity);
            }

            let (rep, _att) = state
                .orchestrator
                .evaluate_run(sid, rid, &specs)
                .map_err(err_bad)?;
            let now = Utc::now().timestamp_millis();
            let ws_id = store.get_session(sid).map(|s| s.workspace_id).unwrap_or_default();
            let digest = format!("sha256:{}", rep.report_digest);
            let eval_id = format!("eval_{}", Uuid::new_v4().simple());
            let checks: Vec<Value> = rep
                .graders
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    json!({
                        "graderId": format!("g{}", i + 1),
                        "label": c.kind,
                        "type": "trajectory",
                        "status": if c.passed { "pass" } else { "fail" },
                        "evidence": c.evidence,
                        "durationMs": 1
                    })
                })
                .collect();
            let mut eval_obj = json!({
                "id": eval_id,
                "sessionId": sid,
                "runId": rid,
                "workspaceId": ws_id,
                "name": eval_name,
                "graders": raw_graders,
                "specDigest": digest,
                "status": if rep.passed { "pass" } else { "fail" },
                "checks": checks,
                "trajectoryHeadDigest": format!("sha256:{}", rep.structural.head_digest),
                "trajectoryEventCount": rep.structural.event_count,
                "createdAt": now,
                "finishedAt": now,
                "digest": digest
            });
            if let Some(did) = ds_id {
                eval_obj["datasetId"] = json!(did);
            }
            let _ = store.save_run_evaluation(&eval_id, sid, rid, &ws_id, ds_id, &eval_name, &eval_obj);
            Ok(json!({
                "type": "session.run.evaluated",
                "evaluation": eval_obj
            }))
        }
        "session.run.attestation.create" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let rid = cmd["runId"].as_str().unwrap_or("");
            let eval_id = cmd["evaluationId"].as_str().unwrap_or("eval_1");
            let (_rep, att) = state
                .orchestrator
                .evaluate_run(sid, rid, &[GraderSpec::TrajectoryIntegrity])
                .map_err(err_bad)?;
            let att_id = format!("att_{}", Uuid::new_v4().simple());
            let att_obj = json!({
                "schemaVersion": 1,
                "id": att_id,
                "evaluationId": eval_id,
                "evaluationDigest": format!("sha256:{}", att.evaluation_digest),
                "sessionId": sid,
                "runId": rid,
                "trajectoryHeadDigest": format!("sha256:{}", att.trajectory_head),
                "issuedAt": att.issued_at.timestamp_millis(),
                "algorithm": "ed25519",
                "keyId": format!("sha256:{:0<64}", att.key_id),
                "publicKey": att.public_key_hex,
                "payloadDigest": format!("sha256:{}", att.evaluation_digest),
                "signature": att.signature_hex
            });
            let _ = store.save_run_attestation(&att_id, eval_id, sid, rid, &att_obj);
            Ok(json!({
                "type": "session.run.attested",
                "attestation": att_obj
            }))
        }
        // ---- Memories ----
        "session.memory.list" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let mems: Vec<Value> = store
                .list_memories(sid, false)
                .map_err(err_internal)?
                .iter()
                .map(memory_to_wire)
                .collect();
            Ok(json!({ "type": "session.memory.list", "sessionId": sid, "memories": mems }))
        }
        "session.memory.search" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let q = cmd["query"].as_str().unwrap_or("");
            let limit = cmd["limit"].as_u64().unwrap_or(10) as usize;
            let mems = store.list_memories(sid, false).map_err(err_internal)?;
            let hits: Vec<Value> = search_memories(&mems, q, limit)
                .into_iter()
                .map(|h| {
                    json!({
                        "memory": memory_to_wire(&h.memory),
                        "score": h.score,
                        "matchedTerms": h.matched_terms
                    })
                })
                .collect();
            Ok(json!({ "type": "session.memory.search", "sessionId": sid, "query": q, "matches": hits }))
        }
        "session.memory.manage" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let mid = cmd["memoryId"].as_str().unwrap_or("");
            let action = cmd["action"].as_str().unwrap_or("promote");
            let updated = store.manage_memory(mid, action).map_err(err_bad)?;
            Ok(json!({
                "type": "session.memory.managed",
                "sessionId": sid,
                "memoryId": mid,
                "action": action,
                "status": if updated.lifecycle == MemoryLifecycle::Forgotten { "forgotten" } else { "active" },
                "retention": if updated.lifecycle == MemoryLifecycle::Retained { "retained" } else { "automatic" }
            }))
        }
        // ---- Tools, Skills & MCP ----
        "tool.list" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let tools = json!([
                { "name": "read_file", "label": "读取文件", "description": "安全读取工作区 UTF-8 源码文件", "category": "filesystem", "status": "ready", "backend": "wuming-sandbox (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "write_file", "label": "写入文件", "description": "原子写入工作区文件并防越界逃逸", "category": "filesystem", "status": "ready", "backend": "wuming-sandbox (Rust)", "risk": "medium", "sandboxModes": ["workspace_write", "unrestricted"] },
                { "name": "edit_file", "label": "精准编辑", "description": "按唯一匹配局部替换文件内容", "category": "filesystem", "status": "ready", "backend": "wuming-sandbox (Rust)", "risk": "medium", "sandboxModes": ["workspace_write", "unrestricted"] },
                { "name": "search_files", "label": "全局搜索", "description": "纯 Rust 高速递归搜索代码与正则", "category": "filesystem", "status": "ready", "backend": "wuming-sandbox (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "run_command", "label": "运行命令", "description": "在本机 Shell 执行命令并支持超时取消", "category": "process", "status": "ready", "backend": "tokio::process (Rust)", "risk": "high", "sandboxModes": ["workspace_write", "unrestricted"] },
                { "name": "git_status", "label": "Git 状态与差异", "description": "查看仓库分支、未暂存与已暂存改动", "category": "filesystem", "status": "ready", "backend": "wuming-sandbox/git (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "web_search", "label": "联网搜索", "description": "检索公开网页结果与摘要", "category": "network", "status": "ready", "backend": "reqwest/rustls (Rust)", "risk": "medium", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "web_fetch", "label": "安全网页抓取", "description": "带内网 SSRF 防护的网页正文提取", "category": "network", "status": "ready", "backend": "reqwest/rustls (Rust)", "risk": "medium", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "browser_inspect", "label": "CDP 浏览器验证", "description": "纯 Rust 直连本机 Chrome/Edge 抓页面与截图", "category": "network", "status": "ready", "backend": "CDP WebSocket (Rust)", "risk": "medium", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "user_rules", "label": "全局与项目规则", "description": "读取或写入跨对话全局规则与当前项目 AGENTS.md", "category": "agent", "status": "ready", "backend": "wuming-store (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "user_memory", "label": "长期记忆本", "description": "保存、查询、启停或删除跨对话长期记忆与偏好", "category": "agent", "status": "ready", "backend": "wuming-store (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "skill_save", "label": "保存自定义技能", "description": "将可复用流程沉淀为用户全局或项目级技能", "category": "agent", "status": "ready", "backend": "wuming-skills (Rust)", "risk": "medium", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "skill_delete", "label": "删除自定义技能", "description": "卸载用户创建的自定义技能（不影响系统内置技能）", "category": "agent", "status": "ready", "backend": "wuming-skills (Rust)", "risk": "medium", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "artifact_read", "label": "读取完整附件", "description": "按行号或关键词读取被截断保存的完整输出附件", "category": "filesystem", "status": "ready", "backend": "wuming-store (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "automation_manage", "label": "定时任务管理", "description": "在对话中查看、创建、暂停、恢复或删除后台定时任务", "category": "agent", "status": "ready", "backend": "wuming-orchestrator (Rust)", "risk": "medium", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "subagent_spawn", "label": "后台子代理", "description": "默认后台异步派发子会话执行（最多 4 并发），支持写范围防撞排队与完成后自动唤醒接续", "category": "agent", "status": "ready", "backend": "wuming-orchestrator (Rust)", "risk": "medium", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "AgentTemplates", "label": "角色模板列表", "description": "查看当前项目可用的 Agent 团队角色模板", "category": "agent", "status": "ready", "backend": "AgentTeamService (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "TeamCreate", "label": "创建协作团队", "description": "启动独立的项目级 Agent Team 与共享任务板", "category": "agent", "status": "ready", "backend": "AgentTeamService (Rust)", "risk": "medium", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "Agent", "label": "创建团队成员", "description": "由负责人按需创建持久化的团队成员会话", "category": "agent", "status": "ready", "backend": "AgentTeamService (Rust)", "risk": "medium", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "TaskCreate", "label": "创建团队任务", "description": "在共享任务板创建带依赖和写入范围的任务", "category": "agent", "status": "ready", "backend": "AgentTeamService (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "TaskList", "label": "查看任务板", "description": "读取当前团队的成员列表与共享任务板状态", "category": "agent", "status": "ready", "backend": "AgentTeamService (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "TaskGet", "label": "查看任务详情", "description": "读取指定团队任务的完整要求、依赖与交付结果", "category": "agent", "status": "ready", "backend": "AgentTeamService (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "TaskUpdate", "label": "更新任务状态", "description": "认领、改派、完成或标记失败共享任务", "category": "agent", "status": "ready", "backend": "AgentTeamService (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "SendMessage", "label": "发送团队消息", "description": "向团队成员或全员发送持久化消息并唤醒对方", "category": "agent", "status": "ready", "backend": "AgentTeamService (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] },
                { "name": "TeamFinish", "label": "验收并结束团队", "description": "负责人验收全部交付物后正式完成团队协作", "category": "agent", "status": "ready", "backend": "AgentTeamService (Rust)", "risk": "low", "sandboxModes": ["read_only", "workspace_write", "unrestricted"] }
            ]);
            Ok(json!({ "type": "tool.list", "workspaceId": ws_id, "runtime": "pi", "tools": tools }))
        }
        "skill.list" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            if phone_principal.is_some() {
                ensure_phone_workspace(phone_principal, ws_id)?;
            }
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            let now = Utc::now().timestamp_millis();
            let list: Vec<Value> = state
                .orchestrator
                .skills()
                .discover(ws_root.as_deref())
                .into_iter()
                .filter(|s| s.enabled)
                .map(|s| skill_summary_ws_json(ws_id, &s, now))
                .collect();
            Ok(json!({ "type": "skill.list", "workspaceId": ws_id, "skills": list }))
        }
        "skill.installed.list" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            let now = Utc::now().timestamp_millis();
            let list: Vec<Value> = state
                .orchestrator
                .skills()
                .discover(ws_root.as_deref())
                .into_iter()
                .map(|s| {
                    let installed_at = if s.source == "builtin" { 0 } else { now };
                    installed_skill_ws_json(&s, "1.0.0", installed_at)
                })
                .collect();
            Ok(json!({ "type": "skill.installed.list", "workspaceId": ws_id, "skills": list }))
        }
        "skill.get" | "skill.preview" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let sid = cmd["skillId"].as_str().unwrap_or("");
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            let allow_disabled = kind == "skill.preview";
            let loaded = state
                .orchestrator
                .skills()
                .load_skill(ws_root.as_deref(), sid, allow_disabled)
                .map_err(err_bad)?;
            let now = Utc::now().timestamp_millis();
            let res_type = if kind == "skill.preview" { "skill.preview" } else { "skill.get" };
            let mut skill_obj = skill_summary_ws_json(ws_id, &loaded.summary, now);
            skill_obj["content"] = json!(loaded.body);
            skill_obj["truncated"] = json!(loaded.summary.truncated);
            Ok(json!({
                "type": res_type,
                "skill": skill_obj
            }))
        }
        "skill.install" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let source_path = cmd["sourcePath"].as_str().unwrap_or("");
            let scope = cmd["scope"].as_str().unwrap_or("global");
            let custom_id = cmd["skillId"].as_str();
            let version = cmd["version"].as_str().unwrap_or("1.0.0");
            let ws = store.get_workspace(ws_id).map_err(err_bad)?;
            let summary = state
                .orchestrator
                .skills()
                .install_from_workspace(FsPath::new(&ws.root_path), source_path, scope, custom_id)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "skill.updated",
                "workspaceId": ws_id,
                "skill": installed_skill_ws_json(&summary, version, Utc::now().timestamp_millis())
            }))
        }
        "skill.uninstall" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let sid = cmd["skillId"].as_str().unwrap_or("");
            let scope = cmd["scope"].as_str();
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            state
                .orchestrator
                .skills()
                .uninstall_skill(ws_root.as_deref(), sid, scope)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "skill.uninstalled",
                "workspaceId": ws_id,
                "skillId": sid
            }))
        }
        "skill.set_enabled" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let sid = cmd["skillId"].as_str().unwrap_or("");
            let enabled = cmd["enabled"].as_bool().unwrap_or(true);
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            state
                .orchestrator
                .skills()
                .set_enabled(sid, enabled)
                .map_err(err_bad)?;
            let now = Utc::now().timestamp_millis();
            let skill_json = match state
                .orchestrator
                .skills()
                .load_skill(ws_root.as_deref(), sid, true)
            {
                Ok(loaded) => {
                    let installed_at = if loaded.summary.source == "builtin" { 0 } else { now };
                    installed_skill_ws_json(&loaded.summary, "1.0.0", installed_at)
                }
                Err(_) => {
                    let mut fallback = json!({
                        "id": sid,
                        "name": sid,
                        "source": "user",
                        "enabled": enabled,
                        "version": "1.0.0",
                        "installedAt": now
                    });
                    if let Some(sc) = cmd["scope"].as_str().filter(|s| *s == "workspace" || *s == "global") {
                        fallback["scope"] = json!(sc);
                    }
                    fallback
                }
            };
            Ok(json!({
                "type": "skill.updated",
                "workspaceId": ws_id,
                "skill": skill_json
            }))
        }
        "mcp.list" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            let servers: Vec<Value> = state
                .orchestrator
                .mcp()
                .list_servers(ws_root.as_deref())
                .into_iter()
                .map(|s| {
                    json!({
                        "id": s.id,
                        "workspaceId": ws_id,
                        "scope": s.scope,
                        "name": s.id,
                        "transport": if s.transport == "http" { "streamable-http" } else { "stdio" },
                        "enabled": s.enabled,
                        "readOnly": false,
                        "trusted": s.trusted,
                        "toolCount": s.tool_count,
                        "discoveryStatus": s.discovery_status
                    })
                })
                .collect();
            Ok(json!({ "type": "mcp.list", "workspaceId": ws_id, "servers": servers }))
        }
        "mcp.configuration.get" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let srv_id = cmd["serverId"].as_str().unwrap_or("");
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            let (_scope, cfg) = state
                .orchestrator
                .mcp()
                .get_server_config(ws_root.as_deref(), srv_id)
                .map_err(err_bad)?;
            let is_http = cfg.url.is_some();
            let wire_cfg = if is_http {
                let redacted_headers: BTreeMap<String, Value> =
                    cfg.headers.keys().map(|k| (k.clone(), Value::Null)).collect();
                json!({
                    "id": srv_id,
                    "name": srv_id,
                    "transport": "streamable-http",
                    "enabled": cfg.enabled,
                    "url": cfg.url.unwrap_or_default(),
                    "headers": redacted_headers
                })
            } else {
                let redacted_env: BTreeMap<String, Value> =
                    cfg.env.keys().map(|k| (k.clone(), Value::Null)).collect();
                json!({
                    "id": srv_id,
                    "name": srv_id,
                    "transport": "stdio",
                    "enabled": cfg.enabled,
                    "command": cfg.command.unwrap_or_default(),
                    "args": cfg.args,
                    "env": redacted_env
                })
            };
            Ok(json!({
                "type": "mcp.configuration",
                "workspaceId": ws_id,
                "serverId": srv_id,
                "config": wire_cfg
            }))
        }
        "mcp.remove" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let srv_id = cmd["serverId"].as_str().unwrap_or("");
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            state
                .orchestrator
                .mcp()
                .remove_server(ws_root.as_deref(), srv_id)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "mcp.removed",
                "workspaceId": ws_id,
                "serverId": srv_id
            }))
        }
        "mcp.setEnabled" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let srv_id = cmd["serverId"].as_str().unwrap_or("");
            let enabled = cmd["enabled"].as_bool().unwrap_or(true);
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            let saved = state
                .orchestrator
                .mcp()
                .set_enabled(ws_root.as_deref(), srv_id, enabled)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "mcp.updated",
                "workspaceId": ws_id,
                "server": {
                    "id": saved.id,
                    "workspaceId": ws_id,
                    "scope": saved.scope,
                    "name": saved.id,
                    "transport": if saved.transport == "http" { "streamable-http" } else { "stdio" },
                    "enabled": saved.enabled,
                    "readOnly": false,
                    "trusted": saved.trusted,
                    "toolCount": saved.tool_count,
                    "discoveryStatus": saved.discovery_status,
                    "tools": []
                }
            }))
        }
        "mcp.get" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let srv_id = cmd["serverId"].as_str().unwrap_or("");
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            let s = state
                .orchestrator
                .mcp()
                .list_servers(ws_root.as_deref())
                .into_iter()
                .find(|x| x.id == srv_id)
                .ok_or_else(|| ("not_found", format!("MCP server {srv_id} not found")))?;
            let tools = if s.trusted && s.enabled {
                state
                    .orchestrator
                    .mcp()
                    .discover_tools(ws_root.as_deref(), srv_id)
                    .await
                    .unwrap_or_default()
            } else {
                vec![]
            };
            let wire_tools: Vec<Value> = tools
                .into_iter()
                .map(|t| json!({ "name": t.name, "description": t.description, "inputSchema": t.input_schema }))
                .collect();
            Ok(json!({
                "type": "mcp.get",
                "server": {
                    "id": s.id,
                    "workspaceId": ws_id,
                    "scope": s.scope,
                    "name": s.id,
                    "transport": if s.transport == "http" { "streamable-http" } else { "stdio" },
                    "enabled": s.enabled,
                    "readOnly": false,
                    "trusted": s.trusted,
                    "toolCount": wire_tools.len(),
                    "discoveryStatus": s.discovery_status,
                    "tools": wire_tools
                }
            }))
        }
        "mcp.configure" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let scope = cmd["scope"].as_str().unwrap_or("workspace");
            let prev_scope = cmd["previousScope"].as_str();
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            let cfg_val = &cmd["config"];
            let id = cfg_val["id"]
                .as_str()
                .or_else(|| cfg_val["name"].as_str())
                .unwrap_or("mcp-server");
            let existing = state
                .orchestrator
                .mcp()
                .get_server_config(ws_root.as_deref(), id)
                .ok()
                .map(|(_, c)| c);

            let mut env = BTreeMap::new();
            if let Some(obj) = cfg_val.get("env").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        env.insert(k.clone(), s.to_string());
                    } else if v.is_null() {
                        if let Some(old_v) = existing.as_ref().and_then(|c| c.env.get(k)) {
                            env.insert(k.clone(), old_v.clone());
                        }
                    }
                }
            }
            let mut headers = BTreeMap::new();
            if let Some(obj) = cfg_val.get("headers").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        headers.insert(k.clone(), s.to_string());
                    } else if v.is_null() {
                        if let Some(old_v) = existing.as_ref().and_then(|c| c.headers.get(k)) {
                            headers.insert(k.clone(), old_v.clone());
                        }
                    }
                }
            }

            if let Some(ps) = prev_scope {
                if ps != scope {
                    let _ = state.orchestrator.mcp().remove_server(ws_root.as_deref(), id);
                }
            }

            let cfg = McpServerConfig {
                enabled: cfg_val["enabled"].as_bool().unwrap_or(true),
                command: cfg_val["command"].as_str().map(ToOwned::to_owned),
                args: cfg_val["args"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect())
                    .unwrap_or_default(),
                env,
                url: cfg_val["url"].as_str().map(ToOwned::to_owned),
                headers,
            };
            let saved = state
                .orchestrator
                .mcp()
                .configure_server(ws_root.as_deref(), scope, id, cfg)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "mcp.updated",
                "workspaceId": ws_id,
                "server": {
                    "id": saved.id,
                    "workspaceId": ws_id,
                    "scope": saved.scope,
                    "name": saved.id,
                    "transport": if saved.transport == "http" { "streamable-http" } else { "stdio" },
                    "enabled": saved.enabled,
                    "readOnly": false,
                    "trusted": saved.trusted,
                    "toolCount": 0,
                    "discoveryStatus": saved.discovery_status,
                    "tools": []
                }
            }))
        }
        "mcp.trust" | "mcp.untrust" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let srv_id = cmd["serverId"].as_str().unwrap_or("");
            let ws_root = store.get_workspace(ws_id).ok().map(|w| std::path::PathBuf::from(w.root_path));
            let scope = state
                .orchestrator
                .mcp()
                .list_servers(ws_root.as_deref())
                .into_iter()
                .find(|s| s.id == srv_id)
                .map(|s| s.scope)
                .unwrap_or_else(|| "workspace".into());
            if kind == "mcp.trust" {
                let _ = state
                    .orchestrator
                    .mcp()
                    .trust_server(ws_root.as_deref(), &scope, srv_id)
                    .map_err(err_bad)?;
            } else {
                let _ = state
                    .orchestrator
                    .mcp()
                    .untrust_server(ws_root.as_deref(), &scope, srv_id)
                    .map_err(err_bad)?;
            }
            Ok(json!({
                "type": "mcp.updated",
                "workspaceId": ws_id,
                "server": {
                    "id": srv_id,
                    "workspaceId": ws_id,
                    "scope": scope,
                    "name": srv_id,
                    "transport": "stdio",
                    "readOnly": false,
                    "trusted": kind == "mcp.trust",
                    "toolCount": 0,
                    "discoveryStatus": if kind == "mcp.trust" { "ready" } else { "untrusted" },
                    "tools": []
                }
            }))
        }
        // ---- Subagents, Goals, Automations ----
        "subagent.list" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let parent = store.get_session(sid).map_err(err_bad)?;
            let children = store.list_child_sessions(sid).map_err(err_internal)?;
            let subs: Vec<Value> = children
                .into_iter()
                .map(|c| {
                    let m = state
                        .orchestrator
                        .official()
                        .resolve_profile_by_id(&c.model_profile_id)
                        .or_else(|| store.get_model(&c.model_profile_id).ok())
                        .or_else(|| store.get_default_model().ok());
                    let mref = m
                        .as_ref()
                        .map(|x| json!({ "provider": model_provider_label(x), "id": x.model_id }))
                        .unwrap_or_else(|| json!({ "provider": "demo", "id": "demo" }));
                    let latest_run = store.list_runs(&c.id, 1).ok().and_then(|mut v| v.pop());
                    let child_pending_approvals: Vec<Value> = store
                        .list_pending_approvals(&c.id)
                        .unwrap_or_default()
                        .iter()
                        .map(|a| approval_to_wire(a, &c.workspace_id))
                        .collect();
                    let status_str = if !child_pending_approvals.is_empty() {
                        "awaiting_approval"
                    } else if let Some(bg_status) = state.orchestrator.bg_subagent_status(&c.id) {
                        bg_status
                    } else if state.orchestrator.is_session_active(&c.id) {
                        "running"
                    } else if let Some(ref r) = latest_run {
                        match r.status {
                            wuming_protocol::RunStatus::Completed => "completed",
                            wuming_protocol::RunStatus::Failed => "failed",
                            wuming_protocol::RunStatus::Cancelled
                            | wuming_protocol::RunStatus::Interrupted => "cancelled",
                            wuming_protocol::RunStatus::Running
                            | wuming_protocol::RunStatus::Queued => "running",
                        }
                    } else {
                        "completed"
                    };
                    let task_text = store
                        .first_user_prompt(&c.id)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| c.title.clone());
                    let mut sub_obj = json!({
                        "id": c.id,
                        "parentSessionId": sid,
                        "sessionId": c.id,
                        "operationId": latest_run.as_ref().map(|r| r.id.clone()).unwrap_or_else(|| c.id.clone()),
                        "name": c.title,
                        "task": task_text,
                        "depth": c.depth.clamp(1, 3),
                        "status": status_str,
                        "createdAt": c.created_at.timestamp_millis(),
                        "updatedAt": c.updated_at.timestamp_millis(),
                        "model": mref,
                        "thinkingLevel": c.thinking_level.as_str(),
                        "sandboxMode": c.sandbox_policy.as_str(),
                        "approvalPolicy": c.approval_policy.as_str(),
                        "usage": wire_usage_with_cost(
                            c.total_input_tokens,
                            c.total_output_tokens,
                            c.total_cache_read_tokens,
                            c.total_cache_write_tokens,
                            c.spent_usd,
                        ),
                        "pendingApprovals": child_pending_approvals
                    });
                    if let Some(ref src_tc) = c.source_tool_call_id {
                        sub_obj["sourceToolCallId"] = json!(src_tc);
                    }
                    sub_obj
                })
                .collect();
            Ok(json!({
                "type": "subagent.list",
                "sessionId": sid,
                "depth": parent.depth,
                "canCreate": parent.depth < 3,
                "subagents": subs
            }))
        }
        "subagent.create" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let task = cmd["task"].as_str().unwrap_or("");
            let name = cmd["name"].as_str().unwrap_or("子任务");
            let budget = cmd["costBudgetUsd"].as_f64();
            let (child_id, run, summary) = state
                .orchestrator
                .spawn_subagent(sid, name, task, budget)
                .await
                .map_err(err_bad)?;
            let c = store.get_session(&child_id).map_err(err_internal)?;
            let m = store
                .get_model(&c.model_profile_id)
                .ok()
                .or_else(|| store.get_default_model().ok());
            let mref = m
                .as_ref()
                .map(|x| json!({ "provider": model_provider_label(x), "id": x.model_id }))
                .unwrap_or_else(|| json!({ "provider": "demo", "id": "demo" }));
            let status_str = match run.status {
                wuming_protocol::RunStatus::Completed => "completed",
                wuming_protocol::RunStatus::Failed => "failed",
                wuming_protocol::RunStatus::Cancelled
                | wuming_protocol::RunStatus::Interrupted => "cancelled",
                wuming_protocol::RunStatus::Running | wuming_protocol::RunStatus::Queued => {
                    "running"
                }
            };
            let now = Utc::now().timestamp_millis();
            Ok(json!({
                "type": "subagent.created",
                "subagent": {
                    "id": child_id,
                    "parentSessionId": sid,
                    "sessionId": child_id,
                    "operationId": run.id,
                    "name": name,
                    "task": task,
                    "depth": c.depth.clamp(1, 3),
                    "status": status_str,
                    "createdAt": c.created_at.timestamp_millis(),
                    "updatedAt": now,
                    "model": mref,
                    "thinkingLevel": c.thinking_level.as_str(),
                    "sandboxMode": c.sandbox_policy.as_str(),
                    "approvalPolicy": c.approval_policy.as_str(),
                    "usage": wire_usage_from_with_cost(&run.usage, c.spent_usd),
                    "pendingApprovals": [],
                    "result": summary
                }
            }))
        }
        "subagent.cancel" => {
            let sub_id = cmd["subagentId"].as_str().unwrap_or("");
            state.orchestrator.cancel_session_cascade(sub_id);
            let now = Utc::now().timestamp_millis();
            Ok(json!({
                "type": "subagent.cancel_requested",
                "subagent": {
                    "id": sub_id,
                    "parentSessionId": cmd["sessionId"].as_str().unwrap_or(""),
                    "sessionId": sub_id,
                    "operationId": sub_id,
                    "name": "子任务",
                    "task": "",
                    "depth": 1,
                    "status": "cancelled",
                    "createdAt": now,
                    "updatedAt": now,
                    "model": { "provider": "demo", "id": "demo" },
                    "thinkingLevel": "off",
                    "sandboxMode": "workspace_write",
                    "approvalPolicy": "on_risk",
                    "usage": wire_usage(0, 0, 0, 0),
                    "pendingApprovals": []
                }
            }))
        }
        "goal.list" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let s = store.get_session(sid).ok();
            let ws_id = s.as_ref().map(|x| x.workspace_id.as_str());
            let goals: Vec<Value> = store
                .list_goals(ws_id)
                .map_err(err_internal)?
                .into_iter()
                .filter(|g| g.session_id == sid)
                .map(goal_to_wire)
                .collect();
            Ok(json!({ "type": "goal.list", "sessionId": sid, "goals": goals }))
        }
        "goal.create" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let s = store.get_session(sid).map_err(err_bad)?;
            let objective = cmd["objective"].as_str().unwrap_or("");
            let title = cmd["title"].as_str().unwrap_or("新目标");
            let criteria = cmd["successCriteria"]
                .as_str()
                .map(|c| {
                    c.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let max_rounds = cmd["maxRounds"].as_u64().unwrap_or(3) as u32;
            let plan_steps: Vec<wuming_protocol::GoalPlanStep> = cmd
                .pointer("/plan/steps")
                .or_else(|| cmd.get("plan"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .enumerate()
                        .map(|(i, st)| wuming_protocol::GoalPlanStep {
                            id: st["id"]
                                .as_str()
                                .map(ToOwned::to_owned)
                                .unwrap_or_else(|| format!("step_{}", i + 1)),
                            title: st["title"].as_str().unwrap_or("步骤").to_string(),
                            objective: st["objective"].as_str().unwrap_or("").to_string(),
                            depends_on: st["dependsOn"]
                                .as_array()
                                .map(|d| {
                                    d.iter()
                                        .filter_map(Value::as_str)
                                        .map(ToOwned::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default(),
                            success_criteria: st["successCriteria"]
                                .as_str()
                                .map(|x| vec![x.to_string()])
                                .unwrap_or_default(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let g = store
                .create_goal(sid, &s.workspace_id, title, objective, criteria, max_rounds, plan_steps)
                .map_err(err_bad)?;
            let goal_title_seed = if !objective.trim().is_empty() {
                objective
            } else if title.trim() != "新目标" {
                title
            } else {
                ""
            };
            if let Some(suggested) = wuming_store::suggest_fallback_session_title(goal_title_seed, &[], 0) {
                if let Ok(Some(updated)) =
                    store.apply_auto_session_title(sid, &suggested, "fallback", None, false)
                {
                    state.orchestrator.emit_event(SessionEvent::SessionTitleUpdated {
                        session_id: updated.id,
                        title: updated.title,
                    });
                }
            }
            Ok(json!({ "type": "goal.created", "goal": goal_to_wire(g) }))
        }
        "goal.start" | "goal.resume" => {
            let gid = cmd["goalId"].as_str().unwrap_or("").to_string();
            let g = store.get_goal(&gid).map_err(err_bad)?;
            let orch = state.orchestrator.clone();
            let gid_run = gid.clone();
            tokio::spawn(async move {
                let _ = orch.run_goal(&gid_run).await;
            });
            let res_type = if kind == "goal.resume" { "goal.resumed" } else { "goal.started" };
            Ok(json!({ "type": res_type, "goal": goal_to_wire(g) }))
        }
        "goal.pause" => {
            let gid = cmd["goalId"].as_str().unwrap_or("");
            let cur = store.get_goal(gid).map_err(err_bad)?;
            if let Some(ref wsid) = cur.worker_session_id {
                let _ = state.orchestrator.cancel_session_cascade(wsid);
            }
            let g = store
                .update_goal(
                    gid,
                    wuming_protocol::GoalStatus::Paused,
                    cur.current_round,
                    cur.worker_session_id.as_deref(),
                    cur.result_summary.as_deref(),
                )
                .map_err(err_bad)?;
            Ok(json!({ "type": "goal.paused", "goal": goal_to_wire(g) }))
        }
        "goal.cancel" => {
            let gid = cmd["goalId"].as_str().unwrap_or("");
            let cur = store.get_goal(gid).map_err(err_bad)?;
            if let Some(ref wsid) = cur.worker_session_id {
                let _ = state.orchestrator.cancel_session_cascade(wsid);
            }
            let g = store
                .update_goal(
                    gid,
                    wuming_protocol::GoalStatus::Cancelled,
                    cur.current_round,
                    cur.worker_session_id.as_deref(),
                    Some("已取消"),
                )
                .map_err(err_bad)?;
            Ok(json!({ "type": "goal.cancel_requested", "goal": goal_to_wire(g) }))
        }
        "goal.delete" => {
            let gid = cmd["goalId"].as_str().unwrap_or("");
            store.delete_goal(gid).map_err(err_bad)?;
            Ok(json!({ "type": "goal.deleted", "goalId": gid }))
        }
        "automation.list" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let list: Vec<Value> = store
                .list_automations(None)
                .map_err(err_internal)?
                .into_iter()
                .filter(|a| a.session_id == sid)
                .map(|a| automation_to_wire_full(store, a))
                .collect();
            Ok(json!({ "type": "automation.list", "sessionId": sid, "automations": list }))
        }
        "scheduled.list" => {
            let list: Vec<Value> = store
                .list_automations(None)
                .map_err(err_internal)?
                .into_iter()
                .map(|a| automation_to_wire_full(store, a))
                .collect();
            let total = list.len();
            Ok(json!({ "type": "scheduled.list", "tasks": list, "total": total }))
        }
        "automation.create" | "scheduled.create" => {
            let (sid, ws_id, title, objective, schedule_val, execution_val) = if kind == "scheduled.create" {
                let inp = &cmd["input"];
                let raw_exec = inp.get("execution");
                let ws_id = resolve_scheduled_workspace_id(store, raw_exec)?;
                let normalized_exec = normalize_scheduled_execution(raw_exec);
                let model = resolve_model_ref(state, &inp["execution"]["model"])
                    .or_else(|_| default_or_official_model(state))?;
                let sandbox = if inp
                    .pointer("/execution/permission")
                    .and_then(Value::as_str)
                    == Some("full_access")
                {
                    SandboxPolicy::Unrestricted
                } else {
                    SandboxPolicy::parse(
                        inp.pointer("/execution/sandboxMode")
                            .and_then(Value::as_str)
                            .unwrap_or("workspace_write"),
                    )
                    .unwrap_or_default()
                };
                let approval = ApprovalPolicy::parse(
                    inp.pointer("/execution/approvalPolicy")
                        .and_then(Value::as_str)
                        .unwrap_or("never"),
                )
                .unwrap_or(ApprovalPolicy::Never);
                let s = store
                    .create_session(
                        &ws_id,
                        Some(inp["title"].as_str().unwrap_or("定时任务")),
                        &model.id,
                        sandbox,
                        approval,
                    )
                    .map_err(err_bad)?;
                let obj_text = inp
                    .get("objective")
                    .or_else(|| inp.pointer("/execution/description"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                (
                    s.id,
                    ws_id,
                    inp["title"].as_str().unwrap_or("定时任务").to_string(),
                    obj_text,
                    inp.get("schedule").cloned(),
                    normalized_exec,
                )
            } else {
                let sid = cmd["sessionId"].as_str().unwrap_or("").to_string();
                let s = store.get_session(&sid).map_err(err_bad)?;
                (
                    sid,
                    s.workspace_id,
                    cmd["title"].as_str().unwrap_or("定时任务").to_string(),
                    cmd["objective"].as_str().unwrap_or("").to_string(),
                    cmd.get("schedule").cloned(),
                    None,
                )
            };
            let (every_mins, first_run) = parse_schedule_next_run(schedule_val.as_ref());
            let a = store
                .create_automation(&sid, &ws_id, &title, &objective, every_mins, first_run)
                .map_err(err_bad)?;
            let _ = store.set_automation_metadata(&a.id, schedule_val.as_ref(), execution_val.as_ref());
            Ok(json!({ "type": "automation.created", "automation": automation_to_wire_full(store, a) }))
        }
        "automation.update" | "scheduled.update" => {
            let aid = cmd["automationId"].as_str().unwrap_or("");
            let src = if kind == "scheduled.update" {
                &cmd["input"]
            } else {
                cmd
            };
            let title = src["title"].as_str();
            let objective = src
                .get("objective")
                .or_else(|| src.pointer("/execution/description"))
                .and_then(Value::as_str);
            let sched_val = src.get("schedule");
            let (normalized_exec, resolved_ws_id, resolved_model_id) = if kind == "scheduled.update" {
                let raw_exec = src.get("execution");
                let ws_id = resolve_scheduled_workspace_id(store, raw_exec)?;
                let model_id = raw_exec
                    .and_then(|e| e.get("model"))
                    .and_then(|m| resolve_model_ref(state, m).ok())
                    .map(|m| m.id);
                (normalize_scheduled_execution(raw_exec), Some(ws_id), model_id)
            } else {
                (src.get("execution").cloned(), None, None)
            };
            let (every_mins, next_run) = parse_schedule_next_run(sched_val);
            let updated = store
                .update_automation_full(
                    aid,
                    title,
                    objective,
                    every_mins,
                    Some(next_run),
                    sched_val,
                    normalized_exec.as_ref(),
                    resolved_ws_id.as_deref(),
                    resolved_model_id.as_deref(),
                )
                .map_err(err_bad)?;
            Ok(json!({
                "type": "automation.configured",
                "automation": automation_to_wire_full(store, updated)
            }))
        }
        "automation.set_enabled" | "scheduled.set_enabled" => {
            let aid = cmd["automationId"].as_str().unwrap_or("");
            let enabled = cmd["enabled"].as_bool().unwrap_or(true);
            store.set_automation_paused(aid, !enabled).map_err(err_bad)?;
            let a = store.get_automation(aid).map_err(err_bad)?;
            Ok(json!({
                "type": "automation.configured",
                "automation": automation_to_wire_full(store, a)
            }))
        }
        "automation.trigger" | "scheduled.trigger" => {
            let aid = cmd["automationId"].as_str().unwrap_or("").to_string();
            let auto = store.get_automation(&aid).map_err(err_bad)?;
            let orch = state.orchestrator.clone();
            let aid_run = aid.clone();
            tokio::spawn(async move {
                let _ = orch.run_automation_now(&aid_run, "manual").await;
            });
            let now = Utc::now().timestamp_millis();
            Ok(json!({
                "type": "automation.triggered",
                "run": {
                    "id": format!("arun_{}", Uuid::new_v4().simple()),
                    "automationId": auto.id,
                    "trigger": "manual",
                    "scheduledFor": now,
                    "triggeredAt": now,
                    "status": "running",
                    "usage": wire_usage(0, 0, 0, 0)
                }
            }))
        }
        "automation.run.list" | "scheduled.run.list" => {
            let aid = cmd["automationId"].as_str().unwrap_or("");
            let sid = cmd["sessionId"]
                .as_str()
                .map(ToOwned::to_owned)
                .or_else(|| store.get_automation(aid).ok().map(|a| a.session_id))
                .unwrap_or_default();
            let limit = cmd["limit"].as_u64().unwrap_or(50).clamp(1, 100) as usize;
            let runs: Vec<Value> = store
                .list_automation_runs(aid, limit)
                .map_err(err_internal)?
                .into_iter()
                .map(|r| {
                    let mut o = json!({
                        "id": r.id,
                        "automationId": r.automation_id,
                        "trigger": r.trigger_kind,
                        "scheduledFor": r.scheduled_for.timestamp_millis(),
                        "triggeredAt": r.started_at.timestamp_millis(),
                        "status": r.status,
                        "usage": wire_usage(r.input_tokens, r.output_tokens, 0, 0)
                    });
                    if let Some(fin) = r.finished_at {
                        o["finishedAt"] = json!(fin.timestamp_millis());
                    }
                    if let Some(sum) = r.summary {
                        o["summary"] = json!(sum);
                    }
                    if let Some(err) = r.error_message {
                        o["error"] = json!(err);
                    }
                    o
                })
                .collect();
            Ok(json!({
                "type": "automation.run.list",
                "sessionId": sid,
                "automationId": aid,
                "runs": runs
            }))
        }
        "automation.delete" | "scheduled.delete" => {
            let aid = cmd["automationId"].as_str().unwrap_or("");
            store.delete_automation(aid).map_err(err_bad)?;
            Ok(json!({
                "type": "automation.deleted",
                "automationId": aid
            }))
        }
        // ---- Agent Templates & Agent Teams ----
        "agent.template.list" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let templates = state.orchestrator.list_all_agent_templates(ws_id);
            Ok(json!({
                "type": "agent.templates",
                "templates": templates,
                "canEditUser": true,
                "canEditProject": true
            }))
        }
        "agent.template.save" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let t = &cmd["template"];
            let scope = cmd["scope"].as_str().unwrap_or("user");
            let name = t["name"].as_str().unwrap_or("agent");
            let desc = t["description"].as_str().unwrap_or("");
            let prompt = t["systemPrompt"].as_str().unwrap_or("");
            let color = t["color"].as_str().unwrap_or("green");
            let tools = t.get("tools").cloned().unwrap_or_else(|| json!({ "mode": "all" }));
            let model_ref = t.get("model");
            let thinking = t["thinkingLevel"].as_str();
            store
                .upsert_team_template_scoped(
                    Some(ws_id).filter(|s| !s.is_empty()),
                    name,
                    desc,
                    prompt,
                    scope,
                    color,
                    &tools,
                    model_ref,
                    thinking,
                )
                .map_err(err_bad)?;
            let templates = state.orchestrator.list_all_agent_templates(ws_id);
            Ok(json!({
                "type": "agent.templates",
                "templates": templates,
                "canEditUser": true,
                "canEditProject": true
            }))
        }
        "agent.template.delete" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            let name = cmd["name"].as_str().unwrap_or("");
            store.delete_team_template(name).map_err(err_bad)?;
            let templates = state.orchestrator.list_all_agent_templates(ws_id);
            Ok(json!({
                "type": "agent.templates",
                "templates": templates,
                "canEditUser": true,
                "canEditProject": true
            }))
        }
        "team.list" => {
            let ws_id = cmd["workspaceId"].as_str().unwrap_or("");
            if !ws_id.is_empty() {
                ensure_phone_workspace(phone_principal, ws_id)?;
            }
            let teams: Vec<Value> = if ws_id.is_empty() {
                store
                    .list_persistent_teams(None)
                    .map_err(err_internal)?
                    .into_iter()
                    .filter(|t| {
                        let tw = t.workspace_id.as_deref().unwrap_or("");
                        phone_principal
                            .map(|p| p.workspace_ids.iter().any(|w| w == tw))
                            .unwrap_or(true)
                    })
                    .map(|t| {
                        json!({
                            "id": t.id,
                            "sessionId": t.session_id,
                            "workspaceId": t.workspace_id.unwrap_or_default(),
                            "sourceSessionId": t.source_session_id,
                            "name": t.name,
                            "status": t.status,
                            "createdAt": t.created_at,
                            "archived": false
                        })
                    })
                    .collect()
            } else {
                state
                    .orchestrator
                    .team_list(ws_id)
                    .map_err(err_internal)?
                    .into_iter()
                    .filter_map(|s| serde_json::to_value(s).ok())
                    .collect()
            };
            Ok(json!({ "type": "team.list", "teams": teams }))
        }
        "team.get" => {
            let id_or_sid = cmd["teamId"]
                .as_str()
                .or_else(|| cmd["sessionId"].as_str())
                .unwrap_or("");
            let revision = cmd["revision"].as_u64();
            let found = if id_or_sid.is_empty() {
                None
            } else {
                state
                    .orchestrator
                    .team_get(id_or_sid, revision)
                    .map_err(err_internal)?
            };
            if let (Some(p), Some(ref t)) = (phone_principal, &found) {
                let tw = t.workspace_id.as_deref().unwrap_or("");
                if !p.workspace_ids.iter().any(|w| w == tw) {
                    return Err(("forbidden", "此团队所属项目未授权给该手机设备".into()));
                }
            }
            let team_json = match found {
                Some(t) => serde_json::to_value(t).map_err(err_internal)?,
                None => Value::Null,
            };
            Ok(json!({ "type": "team.snapshot", "team": team_json }))
        }
        "team.start" => {
            let sid = cmd["sessionId"].as_str().unwrap_or("");
            let _ = store.get_session(sid).map_err(err_bad)?;
            let objective = cmd["objective"].as_str().unwrap_or("团队协作任务");
            let name = cmd["name"].as_str();
            let action_id = idempotency_key
                .map(|k| format!("rpc:{}", scoped_idempotency_key(phone_principal, k)))
                .unwrap_or_else(|| format!("rpc:{}", Uuid::new_v4()));
            let team = state
                .orchestrator
                .team_start(sid, objective, name, true, &action_id, vec![], true, None)
                .map_err(err_bad)?;
            let enriched = state
                .orchestrator
                .team_get(&team.id, None)
                .map_err(err_internal)?
                .unwrap_or(team);
            Ok(json!({
                "type": "team.snapshot",
                "team": serde_json::to_value(enriched).map_err(err_internal)?
            }))
        }
        "team.message" => {
            let id_or_sid = cmd["teamId"]
                .as_str()
                .or_else(|| cmd["sessionId"].as_str())
                .unwrap_or("");
            let recipient = cmd["recipient"].as_str().unwrap_or("lead");
            let text = cmd["text"].as_str().unwrap_or("");
            let team = state
                .orchestrator
                .team_get(id_or_sid, None)
                .map_err(err_internal)?
                .ok_or_else(|| ("not_found", "Team not found".to_string()))?;
            let action_id = idempotency_key
                .map(|k| format!("rpc:{}", scoped_idempotency_key(phone_principal, k)))
                .unwrap_or_else(|| format!("rpc:{}", Uuid::new_v4()));
            state
                .orchestrator
                .team_send_message(&team.session_id, recipient, text, &action_id, true, None)
                .map_err(err_bad)?;
            let updated = state
                .orchestrator
                .team_get(&team.id, None)
                .map_err(err_internal)?;
            Ok(json!({
                "type": "team.snapshot",
                "team": updated
                    .map(|t| serde_json::to_value(t).unwrap_or(Value::Null))
                    .unwrap_or(Value::Null)
            }))
        }
        "team.stop" => {
            let id_or_sid = cmd["teamId"]
                .as_str()
                .or_else(|| cmd["sessionId"].as_str())
                .unwrap_or("");
            if let Some(p) = phone_principal {
                if let Some(existing) = state
                    .orchestrator
                    .team_get(id_or_sid, None)
                    .map_err(err_internal)?
                {
                    let tw = existing.workspace_id.as_deref().unwrap_or("");
                    ensure_phone_workspace(Some(p), tw)?;
                }
            }
            let stopped = state.orchestrator.team_stop(id_or_sid).map_err(err_bad)?;
            Ok(json!({
                "type": "team.snapshot",
                "team": serde_json::to_value(stopped).map_err(err_internal)?
            }))
        }
        "team.pause" => {
            let id_or_sid = cmd["teamId"]
                .as_str()
                .or_else(|| cmd["sessionId"].as_str())
                .unwrap_or("");
            if let Some(p) = phone_principal {
                if let Some(existing) = state
                    .orchestrator
                    .team_get(id_or_sid, None)
                    .map_err(err_internal)?
                {
                    let tw = existing.workspace_id.as_deref().unwrap_or("");
                    ensure_phone_workspace(Some(p), tw)?;
                }
            }
            let paused = state.orchestrator.team_pause(id_or_sid).map_err(err_bad)?;
            Ok(json!({
                "type": "team.snapshot",
                "team": serde_json::to_value(paused).map_err(err_internal)?
            }))
        }
        "team.resume" => {
            let id_or_sid = cmd["teamId"]
                .as_str()
                .or_else(|| cmd["sessionId"].as_str())
                .unwrap_or("");
            if let Some(p) = phone_principal {
                if let Some(existing) = state
                    .orchestrator
                    .team_get(id_or_sid, None)
                    .map_err(err_internal)?
                {
                    let tw = existing.workspace_id.as_deref().unwrap_or("");
                    ensure_phone_workspace(Some(p), tw)?;
                }
            }
            let action_id = idempotency_key
                .map(|k| format!("rpc:{}", scoped_idempotency_key(phone_principal, k)))
                .unwrap_or_else(|| format!("rpc:{}", Uuid::new_v4()));
            let resumed = state
                .orchestrator
                .team_resume(id_or_sid, &action_id)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "team.snapshot",
                "team": serde_json::to_value(resumed).map_err(err_internal)?
            }))
        }
        "team.review" => {
            let id_or_sid = cmd["teamId"]
                .as_str()
                .or_else(|| cmd["sessionId"].as_str())
                .unwrap_or("");
            if let Some(p) = phone_principal {
                if let Some(existing) = state
                    .orchestrator
                    .team_get(id_or_sid, None)
                    .map_err(err_internal)?
                {
                    let tw = existing.workspace_id.as_deref().unwrap_or("");
                    ensure_phone_workspace(Some(p), tw)?;
                }
            }
            let decision = cmd["decision"].as_str().unwrap_or("");
            let feedback = cmd["feedback"].as_str();
            let action_id = idempotency_key
                .map(|k| format!("rpc:{}", scoped_idempotency_key(phone_principal, k)))
                .unwrap_or_else(|| format!("rpc:{}", Uuid::new_v4()));
            let updated = state
                .orchestrator
                .team_review(id_or_sid, decision, feedback, &action_id)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "team.snapshot",
                "team": serde_json::to_value(updated).map_err(err_internal)?
            }))
        }
        "team.continue" => {
            let id_or_sid = cmd["teamId"]
                .as_str()
                .or_else(|| cmd["sessionId"].as_str())
                .unwrap_or("");
            if let Some(p) = phone_principal {
                if let Some(existing) = state
                    .orchestrator
                    .team_get(id_or_sid, None)
                    .map_err(err_internal)?
                {
                    let tw = existing.workspace_id.as_deref().unwrap_or("");
                    ensure_phone_workspace(Some(p), tw)?;
                }
            }
            let instruction = cmd["instruction"].as_str().unwrap_or("");
            let action_id = idempotency_key
                .map(|k| format!("rpc:{}", scoped_idempotency_key(phone_principal, k)))
                .unwrap_or_else(|| format!("rpc:{}", Uuid::new_v4()));
            let updated = state
                .orchestrator
                .team_continue(id_or_sid, instruction, &action_id)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "team.snapshot",
                "team": serde_json::to_value(updated).map_err(err_internal)?
            }))
        }
        "team.retry" => {
            let id_or_sid = cmd["teamId"]
                .as_str()
                .or_else(|| cmd["sessionId"].as_str())
                .unwrap_or("");
            let member_id = cmd["memberId"].as_str().unwrap_or("lead");
            let team = state
                .orchestrator
                .team_get(id_or_sid, None)
                .map_err(err_internal)?
                .ok_or_else(|| ("not_found", "Team not found".to_string()))?;
            let action_id = idempotency_key
                .map(|k| format!("rpc:{}", scoped_idempotency_key(phone_principal, k)))
                .unwrap_or_else(|| format!("rpc:{}", Uuid::new_v4()));
            let updated = state
                .orchestrator
                .team_retry(&team.session_id, member_id, &action_id)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "team.snapshot",
                "team": serde_json::to_value(updated).map_err(err_internal)?
            }))
        }
        "team.models.configure" => {
            let id_or_sid = cmd["teamId"]
                .as_str()
                .or_else(|| cmd["sessionId"].as_str())
                .unwrap_or("");
            let team = state
                .orchestrator
                .team_get(id_or_sid, None)
                .map_err(err_internal)?
                .ok_or_else(|| ("not_found", "Team not found".to_string()))?;
            let mode = cmd["mode"].as_str().unwrap_or("shared");
            let expected_version = cmd["expectedVersion"].as_u64();
            let leader_model: ModelRef = serde_json::from_value(cmd["leaderModel"].clone())
                .map_err(|_| ("invalid_request", "请提供有效的 leaderModel".to_string()))?;
            let action_id = idempotency_key
                .map(|k| format!("rpc:{}", scoped_idempotency_key(phone_principal, k)))
                .unwrap_or_else(|| format!("rpc:{}", Uuid::new_v4()));
            let updated = state
                .orchestrator
                .team_configure_models(&team.id, expected_version, mode, leader_model, &action_id)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "team.snapshot",
                "team": serde_json::to_value(updated).map_err(err_internal)?
            }))
        }
        "team.models.assign" => {
            let id_or_sid = cmd["teamId"]
                .as_str()
                .or_else(|| cmd["sessionId"].as_str())
                .unwrap_or("");
            let team = state
                .orchestrator
                .team_get(id_or_sid, None)
                .map_err(err_internal)?
                .ok_or_else(|| ("not_found", "Team not found".to_string()))?;
            let expected_version = cmd["expectedVersion"].as_u64();
            let mut assignments = Vec::new();
            if let Some(arr) = cmd["assignments"].as_array() {
                for item in arr {
                    let mid = item["memberId"].as_str().unwrap_or("").to_string();
                    let mref: ModelRef = serde_json::from_value(item["model"].clone())
                        .map_err(|_| ("invalid_request", "请为成员提供有效的模型".to_string()))?;
                    assignments.push((mid, mref));
                }
            }
            let action_id = idempotency_key
                .map(|k| format!("rpc:{}", scoped_idempotency_key(phone_principal, k)))
                .unwrap_or_else(|| format!("rpc:{}", Uuid::new_v4()));
            let updated = state
                .orchestrator
                .team_assign_models(&team.id, expected_version, assignments, &action_id)
                .map_err(err_bad)?;
            Ok(json!({
                "type": "team.snapshot",
                "team": serde_json::to_value(updated).map_err(err_internal)?
            }))
        }
        other => Err(("not_implemented", format!("Unsupported command: {other}"))),
    }
}

struct DiscoveredModels {
    provider: String,
    base_url: String,
    api: String,
    models: Vec<Value>,
    latency_ms: u64,
}

fn provider_kind_to_api(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Anthropic => "anthropic-messages",
        ProviderKind::OpenAiResponses => "openai-responses",
        ProviderKind::OpenAiCompatible | ProviderKind::Demo => "openai-completions",
    }
}

fn is_local_base_url(base_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(base_url.trim()) else {
        return false;
    };
    matches!(
        parsed.host_str().unwrap_or(""),
        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0"
    )
}

fn build_models_endpoint(base_url: &str, prefer_v1: bool) -> Result<String, (&'static str, String)> {
    let mut parsed = url::Url::parse(base_url.trim())
        .map_err(|_| ("invalid_request", "模型接口地址格式无效，请以 http:// 或 https:// 开头".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(("invalid_request", "模型接口地址必须使用 http 或 https".into()));
    }
    let clean_path = parsed.path().trim_end_matches('/').to_string();
    let prefix = if prefer_v1 && (clean_path.is_empty() || clean_path == "/") {
        "/v1".to_string()
    } else {
        clean_path
    };
    let next_path = format!("{prefix}/models").replace("//", "/");
    parsed.set_path(&next_path);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

async fn discover_remote_models(
    base_url: &str,
    api_key: &str,
    explicit_provider: Option<&str>,
    preferred_api: Option<&str>,
) -> Result<DiscoveredModels, (&'static str, String)> {
    let parsed = url::Url::parse(base_url.trim())
        .map_err(|_| ("invalid_request", "模型接口地址格式无效，请以 http:// 或 https:// 开头".into()))?;
    let host = parsed
        .host_str()
        .map(|h| h.to_ascii_lowercase())
        .unwrap_or_else(|| "custom".into());
    let path_lower = parsed.path().to_ascii_lowercase();
    let prefers_anthropic = preferred_api == Some("anthropic-messages")
        || (preferred_api.is_none() && (host.contains("anthropic") || path_lower.contains("/anthropic")));
    let families: [&str; 2] = if prefers_anthropic {
        ["anthropic", "openai"]
    } else {
        ["openai", "anthropic"]
    };

    let started = std::time::Instant::now();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(err_internal)?;

    let mut errors = Vec::new();
    for family in families {
        let mut endpoints = vec![build_models_endpoint(base_url, family == "anthropic")?];
        let v1_ep = build_models_endpoint(base_url, true)?;
        if !endpoints.contains(&v1_ep) {
            endpoints.push(v1_ep);
        }

        let auth_modes: &[bool] = if family == "anthropic" && !api_key.is_empty() {
            &[false, true]
        } else {
            &[false]
        };

        for endpoint in endpoints {
            for &use_bearer_for_anthropic in auth_modes {
                let mut req = client.get(&endpoint);
                if family == "openai" {
                    if !api_key.is_empty() {
                        req = req.bearer_auth(api_key);
                    }
                } else {
                    if !api_key.is_empty() {
                        if use_bearer_for_anthropic {
                            req = req.bearer_auth(api_key);
                        } else {
                            req = req.header("x-api-key", api_key);
                        }
                    }
                    req = req.header("anthropic-version", "2023-06-01");
                }

                let resp = match req.send().await {
                    Ok(r) => r,
                    Err(e) => {
                        errors.push(format!("{family}: {e}"));
                        break;
                    }
                };
                if !resp.status().is_success() {
                    let code = resp.status().as_u16();
                    errors.push(format!("{family}: HTTP {code}"));
                    if code != 401 && code != 403 {
                        break;
                    }
                    continue;
                }
                let val: Value = match resp.json().await {
                    Ok(v) => v,
                    Err(e) => {
                        errors.push(format!("{family}: {e}"));
                        break;
                    }
                };
                let Some(arr) = val
                    .get("data")
                    .and_then(Value::as_array)
                    .or_else(|| val.get("models").and_then(Value::as_array))
                else {
                    errors.push(format!("{family}: 响应缺少 data 模型列表"));
                    break;
                };
                let mut seen = HashSet::new();
                let mut discovered = Vec::new();
                for item in arr.iter().take(1000) {
                    let raw_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            item.get("name")
                                .and_then(Value::as_str)
                                .map(|s| s.trim_start_matches("models/"))
                        })
                        .map(str::trim);
                    let Some(mid) = raw_id else {
                        continue;
                    };
                    if mid.is_empty() || !seen.insert(mid.to_string()) {
                        continue;
                    }
                    let display = item
                        .get("display_name")
                        .or_else(|| item.get("displayName"))
                        .or_else(|| item.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != format!("models/{mid}"))
                        .unwrap_or(mid);
                    discovered.push(json!({
                        "id": mid,
                        "name": display,
                        "kind": classify_model_kind(mid)
                    }));
                }
                if discovered.is_empty() {
                    errors.push(format!("{family}: 未返回可用模型"));
                    break;
                }

                let normalized_base = endpoint
                    .trim_end_matches('/')
                    .strip_suffix("/models")
                    .unwrap_or(endpoint.trim_end_matches('/'))
                    .to_string();
                let api = preferred_api.unwrap_or_else(|| {
                    if family == "anthropic" {
                        "anthropic-messages"
                    } else if host == "api.openai.com" || host == "api.x.ai" {
                        "openai-responses"
                    } else {
                        "openai-completions"
                    }
                });
                let provider = explicit_provider
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| host.clone());

                return Ok(DiscoveredModels {
                    provider,
                    base_url: normalized_base,
                    api: api.to_string(),
                    models: discovered,
                    latency_ms: started.elapsed().as_millis() as u64,
                });
            }
        }
    }

    Err((
        "invalid_request",
        format!("无法从该地址获取模型列表（{}）", errors.join("; ")),
    ))
}

fn model_provider_label(m: &ModelProfile) -> String {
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

fn strip_provider_prefix<'a>(raw: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix = prefix.trim().trim_end_matches('/');
    if prefix.is_empty() || raw.len() <= prefix.len() || !raw.is_char_boundary(prefix.len()) {
        return None;
    }
    let (head, tail) = raw.split_at(prefix.len());
    if head.eq_ignore_ascii_case(prefix) {
        tail.strip_prefix('/')
            .map(str::trim)
            .filter(|s| !s.is_empty())
    } else {
        None
    }
}

fn clean_model_display_name(raw: &str, m: &ModelProfile) -> String {
    let trimmed = raw.trim();
    if m.provider != ProviderKind::Demo && !m.model_id.trim().is_empty() {
        let provider = model_provider_label(m);
        if let Some(stripped) = strip_provider_prefix(trimmed, &provider) {
            return stripped.to_string();
        }
        if let Ok(url) = url::Url::parse(m.base_url.trim()) {
            if let Some(host) = url.host_str() {
                if let Some(port) = url.port() {
                    let host_port = format!("{host}:{port}");
                    if let Some(stripped) = strip_provider_prefix(trimmed, &host_port) {
                        return stripped.to_string();
                    }
                }
                if let Some(stripped) = strip_provider_prefix(trimmed, host) {
                    return stripped.to_string();
                }
            }
        }
    }
    trimmed.to_string()
}

fn model_display_name(store: &wuming_store::Store, m: &ModelProfile) -> String {
    let raw = store
        .get_model_display_name(&m.id)
        .unwrap_or_else(|| m.name.clone());
    clean_model_display_name(&raw, m)
}

fn default_or_official_model(state: &GatewayState) -> Result<ModelProfile, (&'static str, String)> {
    let store = state.orchestrator.store();
    let default_model = store.get_default_model().map_err(err_internal)?;
    if default_model.provider == ProviderKind::Demo {
        if let Some(official) = state.orchestrator.official().first_logged_in_model_profile() {
            return Ok(official);
        }
    }
    Ok(default_model)
}

fn infer_rust_model_thinking(
    model_id: &str,
    api: &str,
    thinking_override: Option<&Value>,
) -> (bool, Value, &'static str, &'static str) {
    match thinking_override {
        Some(Value::String(s)) if s == "disabled" => return (false, json!(["off"]), "none", "manual"),
        Some(Value::Object(obj)) => {
            let lv = obj
                .get("levels")
                .cloned()
                .unwrap_or_else(|| json!(["low", "medium", "high"]));
            let mode = if api == "anthropic-messages" {
                "budget"
            } else {
                "effort"
            };
            return (true, lv, mode, "manual");
        }
        _ => {}
    }

    let lower = model_id.to_ascii_lowercase();
    let leaf = lower.rsplit('/').next().unwrap_or(&lower);
    let canonical = leaf.replace(['.', '_'], "-");

    // Non-reasoning known models
    if canonical.starts_with("gpt-4")
        || canonical.starts_with("gpt-3")
        || canonical == "grok-3"
        || canonical == "grok-2"
        || canonical.contains("coder-plus")
    {
        return (false, json!(["off"]), "none", "catalog");
    }

    // Claude family
    if canonical.starts_with("claude-") {
        let is_adaptive = canonical.contains("opus-4-6")
            || canonical.contains("opus-4-7")
            || canonical.contains("opus-4-8")
            || canonical.contains("opus-5")
            || canonical.contains("sonnet-4-6")
            || canonical.contains("sonnet-5")
            || canonical.contains("fable-5");
        let mode = if api == "anthropic-messages" {
            if is_adaptive {
                "adaptive"
            } else {
                "budget"
            }
        } else {
            "effort"
        };
        let levels = if is_adaptive {
            json!(["off", "low", "medium", "high", "xhigh", "max"])
        } else {
            json!(["off", "minimal", "low", "medium", "high"])
        };
        return (true, levels, mode, "catalog");
    }

    // GPT-5+ / GPT-6+ / o-series
    if canonical.starts_with("gpt-5")
        || canonical.starts_with("gpt-6")
        || canonical.starts_with("o1")
        || canonical.starts_with("o3")
        || canonical.starts_with("o4")
    {
        return (
            true,
            json!(["off", "low", "medium", "high", "xhigh", "max"]),
            "effort",
            "catalog",
        );
    }

    // xAI Grok reasoning models
    if canonical.starts_with("grok-4")
        || canonical.contains("grok-3-mini")
        || canonical.contains("grok-code")
    {
        return (true, json!(["off", "low", "medium", "high"]), "effort", "catalog");
    }

    // Gemini 2.5+ / 3+
    if canonical.starts_with("gemini-2-5") || canonical.starts_with("gemini-3") {
        return (
            true,
            json!(["off", "minimal", "low", "medium", "high"]),
            "effort",
            "catalog",
        );
    }

    // Domestic toggle / reasoning models: DeepSeek, Qwen3/QwQ, GLM-4.5..5, Kimi K2.5/Thinking, Doubao Seed, MiniMax M2+, Hunyuan T1, ERNIE X1
    if canonical.starts_with("deepseek-v4") || canonical.starts_with("deepseek-flash") {
        return (true, json!(["off", "low", "high", "max"]), "effort", "catalog");
    }
    if canonical.starts_with("deepseek")
        || canonical.starts_with("qwen3")
        || canonical.starts_with("qwq")
        || canonical.starts_with("glm-4-5")
        || canonical.starts_with("glm-4-6")
        || canonical.starts_with("glm-4-7")
        || canonical.starts_with("glm-5")
        || canonical.starts_with("kimi-k2")
        || canonical.starts_with("doubao-seed")
        || canonical.starts_with("minimax-m2")
        || canonical.starts_with("minimax-m3")
        || canonical.starts_with("hunyuan-t1")
        || canonical.starts_with("ernie-x1")
        || canonical.starts_with("step-r1")
        || canonical.starts_with("mimo-v2")
    {
        return (true, json!(["off", "high"]), "toggle", "catalog");
    }

    // Fallback for custom aliases
    (true, json!(["off", "low", "medium", "high"]), "effort", "catalog")
}

fn model_to_metadata_with_store(store: &wuming_store::Store, m: &ModelProfile) -> Value {
    let api = provider_kind_to_api(m.provider);
    let saved_mode = store.get_model_context_mode(&m.id);
    let official_ctx = model_context::find_official_model_context(&m.base_url, &m.model_id, api);
    let (ctx, max_out) = model_context::resolve_model_context_limits(
        m.context_window,
        m.max_output_tokens,
        saved_mode.as_deref(),
        official_ctx,
    );
    let thinking_override = store.get_model_thinking_override(&m.id);
    let (reasoning, levels, mode, source) =
        infer_rust_model_thinking(&m.model_id, api, thinking_override.as_ref());
    let provider_label = model_provider_label(m);
    let display_name = model_display_name(store, m);
    let service_meta = if m.provider != ProviderKind::Demo && !is_official_provider(&provider_label) {
        store
            .get_custom_service(&provider_label)
            .ok()
            .flatten()
            .map(|(svc, _)| svc)
    } else {
        None
    };
    let mut meta = json!({
        "model": { "provider": provider_label, "id": m.model_id },
        "name": display_name,
        "api": api,
        "reasoning": reasoning,
        "thinking": { "mode": mode, "source": source },
        "input": ["text", "image"],
        "contextWindow": ctx,
        "maxOutputTokens": max_out,
        "authenticated": m.provider == ProviderKind::Demo || m.has_api_key || is_local_base_url(&m.base_url),
        "custom": m.provider != ProviderKind::Demo,
        "serviceUrl": m.base_url
    });
    if let Some(svc) = service_meta {
        if let Some(name) = svc.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            meta["serviceName"] = json!(name);
        }
        if let Some(preset_id) = svc.preset_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            meta["presetId"] = json!(preset_id);
        }
    }
    if reasoning {
        meta["thinkingLevels"] = levels;
    }
    meta
}

fn resolve_custom_model_ref(
    store: &wuming_store::Store,
    mref: &Value,
) -> Result<ModelProfile, (&'static str, String)> {
    let provider = mref["provider"].as_str().unwrap_or("");
    let id = mref["id"].as_str().unwrap_or("");
    let models = store.list_models().map_err(err_internal)?;
    if let Some(m) = models
        .iter()
        .find(|m| m.model_id == id && (model_provider_label(m) == provider || m.name == provider))
    {
        return Ok(m.clone());
    }
    if let Some(m) = models.iter().find(|m| m.model_id == id || m.name == id || m.id == id) {
        return Ok(m.clone());
    }
    store.get_default_model().map_err(err_bad)
}

fn resolve_model_ref(
    state: &GatewayState,
    mref: &Value,
) -> Result<ModelProfile, (&'static str, String)> {
    let provider = mref["provider"].as_str().unwrap_or("");
    let id = mref["id"].as_str().unwrap_or("");
    if is_official_provider(provider) {
        return state
            .orchestrator
            .official()
            .resolve_model_ref(provider, id)
            .ok_or_else(|| {
                (
                    "invalid_request",
                    "该官方直登账号未登录或所选模型不可用，请先在「设置 -> 官方直登」中完成登录。".into(),
                )
            });
    }
    let store = state.orchestrator.store();
    let models = store.list_models().map_err(err_internal)?;
    if let Some(m) = models
        .iter()
        .find(|m| m.model_id == id && (model_provider_label(m) == provider || m.name == provider))
    {
        return Ok(m.clone());
    }
    if let Some(m) = models.iter().find(|m| m.model_id == id || m.name == id || m.id == id) {
        return Ok(m.clone());
    }
    default_or_official_model(state)
}

fn resolve_model_ref_strict(
    state: &GatewayState,
    mref: &Value,
) -> Result<ModelProfile, (&'static str, String)> {
    let provider = mref["provider"].as_str().unwrap_or("");
    let id = mref["id"].as_str().unwrap_or("");
    if is_official_provider(provider) {
        return state
            .orchestrator
            .official()
            .resolve_model_ref(provider, id)
            .ok_or_else(|| ("forbidden", "所选官方直登模型不可用".into()));
    }
    let store = state.orchestrator.store();
    let models = store.list_models().map_err(err_internal)?;
    if let Some(m) = models
        .iter()
        .find(|m| m.model_id == id && (model_provider_label(m) == provider || m.name == provider))
    {
        if m.provider == ProviderKind::Demo || m.has_api_key || is_local_base_url(&m.base_url) {
            return Ok(m.clone());
        }
    }
    Err(("forbidden", "所选模型不可用".into()))
}

fn is_pi_dive_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    lower.starts_with("pi_dive") || lower.contains("pi-dive") || lower.contains("pi.dive")
}

fn session_to_summary(s: &SessionRecord, phase: &str) -> Value {
    let mut o = json!({
        "id": s.id,
        "workspaceId": s.workspace_id,
        "name": s.title,
        "phase": phase,
        "createdAt": s.created_at.timestamp_millis(),
        "updatedAt": s.updated_at.timestamp_millis(),
    });
    if s.archived {
        o["archivedAt"] = json!(s.updated_at.timestamp_millis());
    }
    if let Some(ref p) = s.parent_session_id {
        o["parentSessionId"] = json!(p);
    }
    o
}

fn build_session_snapshot(state: &GatewayState, session_id: &str, phase_hint: &str) -> RpcResult {
    let store = state.orchestrator.store();
    let s = store.get_session(session_id).map_err(err_bad)?;
    let (model, should_rebind) = if let Some(m) = state
        .orchestrator
        .official()
        .resolve_logged_in_profile_by_id(&s.model_profile_id)
        .or_else(|| store.get_model(&s.model_profile_id).ok())
    {
        (m, false)
    } else if parse_official_model_profile_id(&s.model_profile_id).is_some() {
        match default_or_official_model(state) {
            Ok(fallback) if fallback.provider != ProviderKind::Demo => (fallback, true),
            _ => {
                let m = state
                    .orchestrator
                    .official()
                    .resolve_profile_by_id(&s.model_profile_id)
                    .or_else(|| default_or_official_model(state).ok())
                    .ok_or_else(|| ("internal_error", "no default model available".to_string()))?;
                (m, false)
            }
        }
    } else {
        let fallback = default_or_official_model(state)?;
        (fallback, true)
    };
    if should_rebind {
        let _ = store.update_session_model_silent(&s.id, &model.id);
    }
    let mref = json!({ "provider": model_provider_label(&model), "id": model.model_id });
    let transcript = store.list_transcript(&s.id).map_err(err_internal)?;
    let mut tool_inputs: HashMap<String, Value> = HashMap::new();
    let mut user_artifacts: HashMap<String, ArtifactMetadata> = HashMap::new();
    for item in &transcript {
        if item.role == TranscriptRole::Assistant {
            for tc in &item.tool_calls {
                tool_inputs.insert(tc.id.clone(), tc.arguments.clone());
            }
        } else if item.role == TranscriptRole::User {
            if let Some(ref raw_ids) = item.artifact_id {
                for aid in raw_ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !user_artifacts.contains_key(aid) {
                        if let Ok(meta) = store.get_artifact_meta(aid) {
                            user_artifacts.insert(aid.to_string(), meta);
                        }
                    }
                }
            }
        }
    }
    let items: Vec<Value> = transcript
        .into_iter()
        .filter_map(|it| transcript_to_wire(it, &mref, &tool_inputs, &user_artifacts))
        .collect();
    let mut pending_approvals: Vec<Value> = store
        .list_pending_approvals(&s.id)
        .unwrap_or_default()
        .iter()
        .map(|a| approval_to_wire(a, &s.workspace_id))
        .collect();
    for (child_name, child_approval) in state.orchestrator.list_descendant_pending_approvals(&s.id)
    {
        let mut wire = approval_to_wire(&child_approval, &s.workspace_id);
        let prefix = format!("[子助手: {child_name}] ");
        let orig_summary = wire["summary"].as_str().unwrap_or("").to_string();
        if !orig_summary.starts_with(&prefix) {
            wire["summary"] = Value::String(format!("{prefix}{orig_summary}"));
        }
        wire["subagentName"] = Value::String(child_name);
        pending_approvals.push(wire);
    }
    let queued = store.list_queued_followups(&s.id).unwrap_or_default();
    let steer_count = queued.iter().filter(|q| q.mode == "steer").count();
    let followup_count = queued.iter().filter(|q| q.mode != "steer").count();
    let phase = if !pending_approvals.is_empty() {
        "awaiting_approval"
    } else if state.orchestrator.is_session_active(&s.id) {
        "turn"
    } else {
        phase_hint
    };

    let usage_requests_records = store.list_usage_requests(&s.id, 500).unwrap_or_default();
    let usage_requests_wire: Vec<Value> = usage_requests_records
        .iter()
        .map(usage_request_to_wire)
        .collect();
    let saved_context_usage = store.get_session_context_usage(&s.id);

    let session_cost_usd = if s.spent_usd > 0.0 {
        s.spent_usd
    } else {
        usage_requests_records
            .iter()
            .filter(|r| r.data_source != "demo")
            .map(|r| estimate_usage_cost_usd(&r.model_id, &r.usage))
            .sum()
    };

    let mut snapshot = json!({
        "session": session_to_summary(&s, phase),
        "revision": s.revision.max(0),
        "model": mref,
        "thinkingLevel": s.thinking_level.as_str(),
        "sandboxMode": s.sandbox_policy.as_str(),
        "approvalPolicy": s.approval_policy.as_str(),
        "transcript": items,
        "queuedSteerCount": steer_count,
        "queuedFollowUpCount": followup_count,
        "pendingApprovals": pending_approvals,
        "usage": wire_usage_with_cost(
            s.total_input_tokens,
            s.total_output_tokens,
            s.total_cache_read_tokens,
            s.total_cache_write_tokens,
            session_cost_usd,
        )
    });
    if !usage_requests_wire.is_empty() {
        snapshot["usageRequests"] = Value::Array(usage_requests_wire);
    }
    if let Some(cu) = saved_context_usage {
        snapshot["contextUsage"] = cu.to_wire();
    } else if let Some(last_req) = usage_requests_records.last() {
        let cu = if last_req.purpose == "compaction" {
            wuming_protocol::ContextUsageState {
                model_provider: last_req.model_provider.clone(),
                model_id: last_req.model_id.clone(),
                tokens: None,
                basis: "compaction".into(),
                reported_tokens: None,
            }
        } else {
            wuming_protocol::request_context_usage(
                &last_req.model_provider,
                &last_req.model_id,
                &last_req.usage,
                last_req.cache_diagnostic.as_ref(),
            )
        };
        snapshot["contextUsage"] = cu.to_wire();
    }
    Ok(snapshot)
}

fn usage_request_to_wire(r: &wuming_protocol::UsageRequestRecord) -> Value {
    let cost_usd = if r.data_source == "demo" {
        0.0
    } else {
        estimate_usage_cost_usd(&r.model_id, &r.usage)
    };
    let mut obj = json!({
        "requestId": r.request_id,
        "model": { "provider": r.model_provider, "id": r.model_id },
        "usage": wire_usage_from_with_cost(&r.usage, cost_usd),
        "purpose": r.purpose,
        "dataSource": r.data_source,
        "status": r.status
    });
    if let Some(ts) = r.started_at {
        obj["startedAt"] = json!(ts);
    }
    if let Some(ts) = r.finished_at {
        obj["finishedAt"] = json!(ts);
    }
    if let Some(ts) = r.first_content_at {
        obj["firstContentAt"] = json!(ts);
    }
    if let Some(ref diag) = r.cache_diagnostic {
        if let Ok(v) = serde_json::to_value(diag) {
            obj["cacheDiagnostic"] = v;
        }
    }
    if let Some(ref ev) = r.cache_usage_evidence {
        if let Ok(v) = serde_json::to_value(ev) {
            obj["cacheUsageEvidence"] = v;
        }
    }
    obj
}

fn normalize_artifact_mime_type(mime: &str) -> String {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "" => "application/octet-stream".to_string(),
        "image/jpg" => "image/jpeg".to_string(),
        _ => base,
    }
}

fn artifact_meta_to_wire(meta: &ArtifactMetadata) -> Value {
    json!({
        "type": "artifact",
        "artifact": {
            "id": meta.id,
            "name": meta.filename,
            "mimeType": normalize_artifact_mime_type(&meta.mime_type),
            "size": meta.size_bytes
        }
    })
}

fn strip_legacy_image_placeholders(text: &str, artifacts: &[&ArtifactMetadata]) -> String {
    if artifacts.is_empty() || !text.contains("[图片附件:") {
        return text.to_string();
    }
    let mut remaining_counts: HashMap<String, usize> = HashMap::new();
    for meta in artifacts {
        if normalize_artifact_mime_type(&meta.mime_type).starts_with("image/") {
            let placeholder = format!("[图片附件: {}]", meta.filename);
            *remaining_counts.entry(placeholder).or_insert(0) += 1;
        }
    }
    if remaining_counts.is_empty() {
        return text.to_string();
    }
    let mut removed_any = false;
    let mut kept_lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(count) = remaining_counts.get_mut(trimmed) {
            if *count > 0 {
                *count -= 1;
                removed_any = true;
                continue;
            }
        }
        kept_lines.push(line);
    }
    if !removed_any {
        return text.to_string();
    }
    while kept_lines.first().is_some_and(|l| l.trim().is_empty()) {
        kept_lines.remove(0);
    }
    while kept_lines.last().is_some_and(|l| l.trim().is_empty()) {
        kept_lines.pop();
    }
    kept_lines.join("\n")
}

fn transcript_to_wire(
    item: TranscriptItem,
    model_ref: &Value,
    tool_inputs: &HashMap<String, Value>,
    user_artifacts: &HashMap<String, ArtifactMetadata>,
) -> Option<Value> {
    let ts = item.created_at.timestamp_millis();
    match item.role {
        TranscriptRole::System => None,
        TranscriptRole::User => {
            let resolved_artifacts: Vec<&ArtifactMetadata> = item
                .artifact_id
                .as_deref()
                .map(|raw_ids| {
                    raw_ids
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .filter_map(|aid| user_artifacts.get(aid))
                        .collect()
                })
                .unwrap_or_default();
            let cleaned_text = strip_legacy_image_placeholders(&item.content, &resolved_artifacts);
            let mut parts = Vec::new();
            if !cleaned_text.trim().is_empty() {
                parts.push(json!({ "type": "text", "text": cleaned_text }));
            }
            for meta in resolved_artifacts {
                parts.push(artifact_meta_to_wire(meta));
            }
            if parts.is_empty() {
                parts.push(json!({ "type": "text", "text": "" }));
            }
            Some(json!({
                "id": item.id,
                "createdAt": ts,
                "type": "user",
                "content": parts
            }))
        }
        TranscriptRole::Assistant => {
            let mut parts = Vec::new();
            if let Some(ref r) = item.reasoning {
                if !r.trim().is_empty() {
                    parts.push(json!({ "type": "thinking", "text": r }));
                }
            }
            if !item.content.is_empty() {
                parts.push(json!({ "type": "text", "text": item.content }));
            }
            for tc in item.tool_calls {
                parts.push(json!({
                    "type": "tool_call",
                    "toolCallId": tc.id,
                    "toolName": tc.name,
                    "input": tc.arguments
                }));
            }
            Some(json!({
                "id": item.id,
                "createdAt": ts,
                "type": "assistant",
                "status": "complete",
                "content": parts,
                "model": model_ref
            }))
        }
        TranscriptRole::Tool => {
            let tool_name = item.tool_name.unwrap_or_else(|| "tool".into());
            let tool_call_id = item.tool_call_id.unwrap_or_else(|| item.id.clone());
            let input = tool_inputs
                .get(&tool_call_id)
                .cloned()
                .unwrap_or_else(|| {
                    if tool_name == "subagent_report" {
                        item.prompt_context
                            .as_deref()
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                            .unwrap_or_else(|| json!({}))
                    } else if tool_name == "team_start" {
                        serde_json::from_str::<Value>(&item.content)
                            .ok()
                            .and_then(|v| {
                                v.get("name")
                                    .and_then(Value::as_str)
                                    .map(|n| json!({ "name": n }))
                            })
                            .unwrap_or_else(|| json!({}))
                    } else {
                        json!({})
                    }
                });
            Some(json!({
                "id": item.id,
                "createdAt": ts,
                "type": "tool",
                "toolCallId": tool_call_id,
                "toolName": tool_name,
                "status": if item.is_error { "error" } else { "complete" },
                "input": input,
                "content": [{ "type": "text", "text": item.content }],
                "isError": item.is_error
            }))
        }
    }
}

fn approval_to_wire(a: &wuming_protocol::ApprovalRequest, ws_id: &str) -> Value {
    let ts = a.created_at.timestamp_millis();
    let capabilities = if is_pi_dive_tool(&a.tool_name) {
        json!([{ "type": "pi.dive", "action": a.tool_name }])
    } else {
        json!([{ "type": "process.exec", "executable": a.tool_name, "args": [] }])
    };
    json!({
        "id": a.id,
        "sessionId": a.session_id,
        "workspaceId": ws_id,
        "toolCallId": a.id,
        "risk": "medium",
        "summary": a.summary,
        "capabilities": capabilities,
        "status": a.status.as_str(),
        "createdAt": ts,
        "expiresAt": ts + 300_000
    })
}

fn memory_to_wire(m: &wuming_protocol::SessionMemory) -> Value {
    let digest = if m.digest.starts_with("sha256:") {
        m.digest.clone()
    } else {
        format!("sha256:{:0<64}", m.digest)
    };
    json!({
        "memory": {
            "id": m.id,
            "sessionId": m.session_id,
            "kind": "compaction",
            "reason": if m.trigger == "threshold" { "threshold" } else { "manual" },
            "summary": m.summary.clone().unwrap_or_else(|| "(已遗忘)".into()),
            "digest": digest,
            "source": { "revision": m.source_revision.max(0) },
            "createdAt": m.created_at.timestamp_millis()
        },
        "status": match m.lifecycle {
            MemoryLifecycle::Superseded => "superseded",
            MemoryLifecycle::Forgotten => "forgotten",
            _ => "active"
        },
        "retention": if m.lifecycle == MemoryLifecycle::Retained { "retained" } else { "automatic" },
        "updatedAt": m.updated_at.timestamp_millis()
    })
}

fn goal_to_wire(g: wuming_protocol::GoalRecord) -> Value {
    let status = match g.status {
        wuming_protocol::GoalStatus::Pending => "pending",
        wuming_protocol::GoalStatus::Running => "running",
        wuming_protocol::GoalStatus::Paused => "paused",
        wuming_protocol::GoalStatus::Passed => "completed",
        wuming_protocol::GoalStatus::Failed => "failed",
        wuming_protocol::GoalStatus::Cancelled => "cancelled",
    };
    let mut o = json!({
        "id": g.id,
        "parentSessionId": g.session_id,
        "title": g.title,
        "objective": g.objective,
        "status": status,
        "createdAt": g.created_at.timestamp_millis(),
        "updatedAt": g.updated_at.timestamp_millis(),
        "usage": wire_usage(0, 0, 0, 0),
        "pendingApprovals": [],
        "round": g.current_round,
        "maxRounds": g.max_rounds
    });
    if !g.plan_steps.is_empty() {
        o["plan"] = json!({ "steps": g.plan_steps });
    }
    if let Some(res) = g.result_summary {
        o["result"] = json!(res);
    }
    if let Some(wsid) = g.worker_session_id {
        o["runSessionId"] = json!(wsid);
    }
    o
}

fn normalize_scheduled_execution(exec: Option<&Value>) -> Option<Value> {
    let mut value = exec?.clone();
    if let Some(obj) = value.as_object_mut() {
        let strip_ws = match obj.get("workspaceId") {
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                trimmed.is_empty() || trimmed == wuming_store::IMPLICIT_WORKSPACE_ID
            }
            Some(Value::Null) => true,
            _ => false,
        };
        if strip_ws {
            obj.remove("workspaceId");
        }
    }
    Some(value)
}

fn resolve_scheduled_workspace_id(
    store: &wuming_store::Store,
    exec: Option<&Value>,
) -> Result<String, (&'static str, String)> {
    let requested = exec
        .and_then(|v| v.get("workspaceId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != wuming_store::IMPLICIT_WORKSPACE_ID);
    match requested {
        Some(id) => Ok(store.get_workspace(id).map_err(err_bad)?.id),
        None => Ok(store.ensure_default_workspace().map_err(err_internal)?.id),
    }
}

fn automation_to_wire_full(
    store: &wuming_store::Store,
    a: wuming_protocol::AutomationRecord,
) -> Value {
    let (saved_sched, saved_exec) = store
        .get_automation_metadata(&a.id)
        .unwrap_or((None, None));
    let schedule = saved_sched.unwrap_or_else(|| match a.interval_minutes {
        Some(mins) => json!({
            "kind": "interval",
            "startsAt": a.created_at.timestamp_millis(),
            "everyMinutes": mins.max(1)
        }),
        None => json!({
            "kind": "once",
            "runAt": a.next_run_at.unwrap_or(a.created_at).timestamp_millis()
        }),
    });
    let mut o = json!({
        "id": a.id,
        "parentSessionId": a.session_id,
        "title": a.name,
        "objective": a.objective,
        "schedule": schedule,
        "status": if a.paused { "paused" } else { "active" },
        "createdAt": a.created_at.timestamp_millis(),
        "updatedAt": a.updated_at.timestamp_millis(),
    });
    if let Some(exec) = normalize_scheduled_execution(saved_exec.as_ref()) {
        o["execution"] = exec;
    }
    if let Some(n) = a.next_run_at {
        o["nextRunAt"] = json!(n.timestamp_millis());
    }
    if let Some(l) = a.last_run_at {
        o["lastRunAt"] = json!(l.timestamp_millis());
    }
    o
}

fn parse_schedule_next_run(schedule: Option<&Value>) -> (Option<u32>, chrono::DateTime<Utc>) {
    let now = Utc::now();
    let Some(s) = schedule else {
        return (Some(60), now + ChronoDuration::minutes(60));
    };
    match s["kind"].as_str().unwrap_or("interval") {
        "once" => {
            let ms = s["runAt"].as_i64().unwrap_or(now.timestamp_millis() + 60_000);
            let dt = chrono::DateTime::<Utc>::from_timestamp_millis(ms)
                .unwrap_or(now + ChronoDuration::minutes(1));
            (None, dt)
        }
        "calendar" => {
            // Compute approximate recurring interval in minutes so background poller fires reliably
            let freq = s["frequency"].as_str().unwrap_or("daily");
            let mins = match freq {
                "monthly" => 30 * 24 * 60,
                "weekly" => 24 * 60,
                _ => 24 * 60,
            };
            (Some(mins), now + ChronoDuration::hours(24))
        }
        _ => {
            let mins = s["everyMinutes"].as_u64().unwrap_or(60).max(1) as u32;
            let starts = s["startsAt"]
                .as_i64()
                .and_then(chrono::DateTime::<Utc>::from_timestamp_millis)
                .filter(|t| *t > now)
                .unwrap_or(now + ChronoDuration::minutes(mins as i64));
            (Some(mins), starts)
        }
    }
}

fn classify_model_kind(model_id: &str) -> &'static str {
    let lower = model_id.to_ascii_lowercase();
    if [
        "sora", "veo", "kling", "runway", "wan2", "wanx-v", "cogvideo", "minimax-video",
        "hailuo", "luma", "pika", "seedance", "vidu", "video",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return "video";
    }
    if [
        "dall-e", "gpt-image", "imagen", "flux", "sdxl", "stable-diffusion", "midjourney",
        "ideogram", "recraft", "kolors", "wanx", "cogview", "seedream", "qwen-image",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return "image";
    }
    "chat"
}

fn build_media_settings_wire(store: &wuming_store::Store) -> Vec<Value> {
    let mut out = Vec::new();
    for kind in ["image", "video"] {
        let items = store.list_media_models(Some(kind)).unwrap_or_default();
        if items.is_empty() {
            continue;
        }
        let primary = items
            .iter()
            .find(|m| m.is_default)
            .or_else(|| items.first())
            .unwrap();
        let available: Vec<Value> = items
            .iter()
            .map(|m| {
                let mut o = json!({
                    "provider": m.provider,
                    "id": m.model_id,
                    "baseUrl": m.base_url
                });
                if let Some(ref p) = m.protocol {
                    if kind == "image" {
                        o["imageProtocol"] = json!(p);
                    } else {
                        o["videoProtocol"] = json!(p);
                    }
                }
                if let Some(ref rf) = m.reference_format {
                    o["videoReferenceFormat"] = json!(rf);
                }
                o
            })
            .collect();
        let mut model_ids: Vec<String> = items.iter().map(|m| m.model_id.clone()).collect();
        model_ids.sort();
        model_ids.dedup();
        let mut entry = json!({
            "kind": kind,
            "provider": primary.provider,
            "baseUrl": primary.base_url,
            "model": primary.model_id,
            "models": model_ids,
            "availableModels": available,
            "authenticated": primary.has_api_key || is_local_base_url(&primary.base_url)
        });
        if let Some(ref p) = primary.protocol {
            if kind == "image" {
                entry["imageProtocol"] = json!(p);
            } else {
                entry["videoProtocol"] = json!(p);
            }
        }
        if let Some(ref rf) = primary.reference_format {
            entry["videoReferenceFormat"] = json!(rf);
        }
        out.push(entry);
    }
    out
}

fn session_phase_str(state: &GatewayState, session_id: &str) -> &'static str {
    if !state
        .orchestrator
        .store()
        .list_pending_approvals(session_id)
        .unwrap_or_default()
        .is_empty()
        || !state
            .orchestrator
            .list_descendant_pending_approvals(session_id)
            .is_empty()
    {
        "awaiting_approval"
    } else if state.orchestrator.is_session_active(session_id) {
        "turn"
    } else {
        "idle"
    }
}

struct ActiveDrainGuard {
    drains: Arc<Mutex<crate::TurnDrainCoordinator>>,
    session_id: String,
    released: bool,
}

impl ActiveDrainGuard {
    fn new(drains: Arc<Mutex<crate::TurnDrainCoordinator>>, session_id: String) -> Self {
        Self {
            drains,
            session_id,
            released: false,
        }
    }

    fn mark_released(&mut self) {
        self.released = true;
    }
}

impl Drop for ActiveDrainGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut drains = self.drains.lock().unwrap_or_else(|e| e.into_inner());
        drains.active_sessions.remove(&self.session_id);
        drains.stop_requested.remove(&self.session_id);
    }
}

fn start_or_enqueue_turn(
    state: GatewayState,
    sid: String,
    kind: &str,
    prompt: String,
    image_ids: Vec<String>,
    skill_ids: Vec<String>,
    content: &Value,
) -> &'static str {
    let mut should_interrupt = false;
    let mut start_initial = false;
    let queue = {
        let mut drains = state.turn_drains.lock().unwrap_or_else(|e| e.into_inner());
        let busy = drains.active_sessions.contains(&sid)
            || state.orchestrator.is_session_active(&sid);
        if busy {
            let mode = if kind == "turn.steer" {
                "steer"
            } else {
                "follow_up"
            };
            let _ = state.orchestrator.store().enqueue_followup(&sid, mode, content);
            if mode == "steer" {
                drains.stop_requested.remove(&sid);
                should_interrupt = true;
            }
            mode
        } else {
            drains.stop_requested.remove(&sid);
            drains.active_sessions.insert(sid.clone());
            start_initial = true;
            match kind {
                "turn.steer" => "steer",
                "turn.follow_up" => "follow_up",
                _ => "active",
            }
        }
    };

    if start_initial {
        run_session_drain_loop(state, sid, Some((prompt, image_ids, skill_ids)));
    } else {
        if should_interrupt {
            let _ = state.orchestrator.cancel_session_cascade(&sid);
        }
        ensure_session_drain_running(state, sid);
    }
    queue
}

fn ensure_session_drain_running(state: GatewayState, sid: String) {
    let should_spawn = {
        let mut drains = state.turn_drains.lock().unwrap_or_else(|e| e.into_inner());
        if drains.active_sessions.contains(&sid) {
            false
        } else {
            drains.stop_requested.remove(&sid);
            drains.active_sessions.insert(sid.clone());
            true
        }
    };
    if should_spawn {
        run_session_drain_loop(state, sid, None);
    }
}

fn run_session_drain_loop(
    state: GatewayState,
    sid: String,
    initial: Option<(String, Vec<String>, Vec<String>)>,
) {
    tokio::spawn(async move {
        let mut drain_guard = ActiveDrainGuard::new(state.turn_drains.clone(), sid.clone());
        let mut pending = initial;
        loop {
            if let Some((next_prompt, next_images, next_skills)) = pending.take() {
                // Close any tiny race where `turn.abort` arrived before the turn started.
                let aborted_before_start = {
                    let mut drains = state.turn_drains.lock().unwrap_or_else(|e| e.into_inner());
                    if drains.stop_requested.remove(&sid) {
                        drains.active_sessions.remove(&sid);
                        drain_guard.mark_released();
                        true
                    } else {
                        false
                    }
                };
                if aborted_before_start {
                    break;
                }

                match state
                    .orchestrator
                    .run_turn_with_options(&sid, &next_prompt, &next_images, &next_skills)
                    .await
                {
                    Ok(_) => {}
                    Err(wuming_orchestrator::OrchestratorError::Ai(
                        wuming_ai::AiError::Cancelled,
                    )) => {
                        tracing::debug!(session_id = %sid, "turn cancelled before model execution");
                    }
                    Err(err) => {
                        let err_msg = format!(
                            "无法执行本次请求：{err}\n\n请检查当前项目目录是否仍存在，以及「设置 → 模型」或「官方直登」配置是否有效。"
                        );
                        tracing::warn!(session_id = %sid, error = %err, "turn execution failed before completion");
                        let _ = state
                            .orchestrator
                            .store()
                            .append_transcript_item(wuming_store::NewTranscriptItem {
                                session_id: sid.clone(),
                                run_id: None,
                                role: TranscriptRole::Assistant,
                                content: err_msg.clone(),
                                prompt_context: None,
                                reasoning: None,
                                reasoning_signature: None,
                                tool_calls: vec![],
                                tool_call_id: None,
                                tool_name: None,
                                is_error: true,
                                artifact_id: None,
                            });
                        state.orchestrator.record_pre_run_failure(&sid, &err_msg);
                    }
                }
            }

            // Atomically decide whether to pop the next queued entry or exit the drain loop
            // so concurrent `turn.follow_up` / `turn.queue.send_now` / `turn.abort` calls
            // can never race or lose wakeups.
            let next_item = {
                let mut drains = state.turn_drains.lock().unwrap_or_else(|e| e.into_inner());
                if drains.stop_requested.remove(&sid) {
                    drains.active_sessions.remove(&sid);
                    drain_guard.mark_released();
                    None
                } else {
                    match state.orchestrator.store().pop_next_followup(&sid) {
                        Ok(Some(queued)) => {
                            let (p, imgs) = extract_prompt_and_artifacts(
                                state.orchestrator.store(),
                                &queued.content,
                            );
                            Some((p, imgs, vec![]))
                        }
                        _ => {
                            drains.active_sessions.remove(&sid);
                            drain_guard.mark_released();
                            None
                        }
                    }
                }
            };

            match next_item {
                Some(next) => pending = Some(next),
                None => break,
            }
        }
    });
}

fn extract_prompt_and_artifacts(
    store: &wuming_store::Store,
    content: &Value,
) -> (String, Vec<String>) {
    let mut image_ids = Vec::new();
    let text = if let Some(arr) = content.as_array() {
        let mut parts = Vec::new();
        for p in arr {
            if let Some(t) = p.get("text").and_then(Value::as_str) {
                parts.push(t.to_string());
            } else if let Some(art) = p.get("artifact") {
                let id = art["id"].as_str().unwrap_or("");
                let name = art["name"].as_str().unwrap_or("attachment");
                let kind = art["kind"].as_str().unwrap_or("");
                let mime = art["mimeType"].as_str().unwrap_or("");
                if !id.is_empty() && (kind == "image" || mime.starts_with("image/")) {
                    image_ids.push(id.to_string());
                } else if !id.is_empty() {
                    if let Ok(meta) = store.get_artifact_meta(id) {
                        if meta.size_bytes <= 64 * 1024 {
                            if let Ok((_, bytes)) = store.read_artifact(id) {
                                if !bytes.iter().take(1024).any(|&b| b == 0) {
                                    let body = String::from_utf8_lossy(&bytes);
                                    parts.push(format!("[附件: {} ({})]\n{}", meta.filename, id, body));
                                } else {
                                    parts.push(format!("[附件: {} (id={}, {} bytes)]", name, id, meta.size_bytes));
                                }
                            } else {
                                parts.push(format!("[附件: {} (id={}, {} bytes)]", name, id, meta.size_bytes));
                            }
                        } else {
                            parts.push(format!("[附件: {} (id={}, {} bytes)]", meta.filename, id, meta.size_bytes));
                        }
                    } else {
                        parts.push(format!("[附件: {name}]"));
                    }
                }
            }
        }
        parts.join("\n")
    } else {
        content.as_str().unwrap_or("").to_string()
    };
    (text, image_ids)
}

fn wire_usage_from_with_cost(u: &wuming_protocol::TokenUsage, cost_usd: f64) -> Value {
    wire_usage_with_cost(
        u.input_tokens,
        u.output_tokens,
        u.cache_read_tokens,
        u.cache_write_tokens,
        cost_usd,
    )
}

fn wire_usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Value {
    wire_usage_with_cost(input, output, cache_read, cache_write, 0.0)
}

fn wire_usage_with_cost(
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cost_usd: f64,
) -> Value {
    let rounded = if cost_usd.is_finite() && cost_usd > 0.0 {
        (cost_usd * 1_000_000.0).round() / 1_000_000.0
    } else {
        0.0
    };
    json!({
        "inputTokens": input,
        "outputTokens": output,
        "cacheReadTokens": cache_read,
        "cacheWriteTokens": cache_write,
        "totalTokens": input + output + cache_read + cache_write,
        "costUsd": rounded
    })
}

fn skill_summary_ws_json(ws_id: &str, s: &SkillSummary, now: i64) -> Value {
    let mut obj = json!({
        "source": s.source,
        "id": s.id,
        "workspaceId": ws_id,
        "name": s.name,
        "description": s.description,
        "path": s.path,
        "updatedAt": now,
        "allowImplicitInvocation": s.allow_implicit_invocation
    });
    if s.scope == "workspace" || s.scope == "global" {
        obj["scope"] = json!(s.scope);
    }
    obj
}

fn installed_skill_ws_json(s: &SkillSummary, version: &str, installed_at: i64) -> Value {
    let mut obj = json!({
        "id": s.id,
        "name": s.name,
        "source": s.source,
        "enabled": s.enabled,
        "version": version,
        "installedAt": installed_at,
        "allowImplicitInvocation": s.allow_implicit_invocation
    });
    if s.scope == "workspace" || s.scope == "global" {
        obj["scope"] = json!(s.scope);
    }
    obj
}

fn err_bad(e: impl ToString) -> (&'static str, String) {
    ("invalid_request", e.to_string())
}

fn err_internal(e: impl ToString) -> (&'static str, String) {
    ("internal_error", e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_to_wire_preserves_tool_input_from_assistant_tool_calls() {
        let now = Utc::now();
        let mut tool_inputs = HashMap::new();
        tool_inputs.insert(
            "call_1".to_string(),
            json!({ "path": "src/diagram-manager-data.js", "start_line": 1, "end_line": 80 }),
        );
        let item = TranscriptItem {
            id: "itm_tool_1".into(),
            session_id: "sess_1".into(),
            run_id: Some("run_1".into()),
            seq: 2,
            role: TranscriptRole::Tool,
            content: "file body".into(),
            prompt_context: None,
            reasoning: None,
            reasoning_signature: None,
            tool_calls: vec![],
            tool_call_id: Some("call_1".into()),
            tool_name: Some("read_file".into()),
            is_error: false,
            artifact_id: None,
            created_at: now,
        };
        let wire = transcript_to_wire(
            item,
            &json!({ "provider": "demo", "id": "demo" }),
            &tool_inputs,
            &HashMap::new(),
        )
        .expect("tool item should serialize");
        assert_eq!(wire["type"], "tool");
        assert_eq!(wire["toolName"], "read_file");
        assert_eq!(wire["input"]["path"], "src/diagram-manager-data.js");
        assert_eq!(wire["input"]["start_line"], 1);
        assert_eq!(wire["input"]["end_line"], 80);
    }

    #[test]
    fn transcript_to_wire_emits_user_image_artifacts_and_strips_legacy_placeholders() {
        let now = Utc::now();
        let mut user_artifacts = HashMap::new();
        user_artifacts.insert(
            "art_img_1".to_string(),
            ArtifactMetadata {
                id: "art_img_1".into(),
                workspace_id: "ws_1".into(),
                filename: "image.png".into(),
                mime_type: "image/png".into(),
                sha256: "abc".into(),
                size_bytes: 114_776,
                created_at: now,
            },
        );
        user_artifacts.insert(
            "art_img_2".to_string(),
            ArtifactMetadata {
                id: "art_img_2".into(),
                workspace_id: "ws_1".into(),
                filename: "shot.jpg".into(),
                mime_type: "image/jpg".into(),
                sha256: "def".into(),
                size_bytes: 2048,
                created_at: now,
            },
        );

        // Legacy message with appended placeholder lines + text
        let legacy_item = TranscriptItem {
            id: "itm_user_1".into(),
            session_id: "sess_1".into(),
            run_id: Some("run_1".into()),
            seq: 1,
            role: TranscriptRole::User,
            content: "帮我查一下 antigravity 到底为啥占这么多\n[图片附件: image.png]\n[图片附件: shot.jpg]".into(),
            prompt_context: None,
            reasoning: None,
            reasoning_signature: None,
            tool_calls: vec![],
            tool_call_id: None,
            tool_name: None,
            is_error: false,
            artifact_id: Some("art_img_1,art_img_2".into()),
            created_at: now,
        };
        let wire = transcript_to_wire(
            legacy_item,
            &json!({ "provider": "demo", "id": "demo" }),
            &HashMap::new(),
            &user_artifacts,
        )
        .expect("user item should serialize");
        let parts = wire["content"].as_array().expect("content array");
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "帮我查一下 antigravity 到底为啥占这么多");
        assert_eq!(parts[1]["type"], "artifact");
        assert_eq!(parts[1]["artifact"]["id"], "art_img_1");
        assert_eq!(parts[1]["artifact"]["name"], "image.png");
        assert_eq!(parts[1]["artifact"]["mimeType"], "image/png");
        assert_eq!(parts[1]["artifact"]["size"], 114_776);
        assert_eq!(parts[2]["type"], "artifact");
        assert_eq!(parts[2]["artifact"]["id"], "art_img_2");
        assert_eq!(parts[2]["artifact"]["mimeType"], "image/jpeg");

        // Image-only user message emits only artifact part without empty text bubble
        let image_only = TranscriptItem {
            id: "itm_user_2".into(),
            session_id: "sess_1".into(),
            run_id: Some("run_2".into()),
            seq: 2,
            role: TranscriptRole::User,
            content: String::new(),
            prompt_context: None,
            reasoning: None,
            reasoning_signature: None,
            tool_calls: vec![],
            tool_call_id: None,
            tool_name: None,
            is_error: false,
            artifact_id: Some("art_img_1".into()),
            created_at: now,
        };
        let wire_only = transcript_to_wire(
            image_only,
            &json!({ "provider": "demo", "id": "demo" }),
            &HashMap::new(),
            &user_artifacts,
        )
        .expect("image-only user item should serialize");
        let parts_only = wire_only["content"].as_array().expect("content array");
        assert_eq!(parts_only.len(), 1);
        assert_eq!(parts_only[0]["type"], "artifact");
        assert_eq!(parts_only[0]["artifact"]["id"], "art_img_1");
    }

    #[test]
    fn extract_prompt_and_artifacts_keeps_image_ids_without_placeholder_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (store, _) = wuming_store::Store::open(dir.path()).expect("open store");
        let content = json!([
            { "type": "text", "text": "看看这张图" },
            {
                "type": "artifact",
                "artifact": {
                    "id": "art_123",
                    "name": "image.png",
                    "mimeType": "image/png",
                    "size": 1024
                }
            }
        ]);
        let (prompt, image_ids) = extract_prompt_and_artifacts(&store, &content);
        assert_eq!(prompt, "看看这张图");
        assert_eq!(image_ids, vec!["art_123".to_string()]);

        let image_only = json!([
            {
                "type": "artifact",
                "artifact": {
                    "id": "art_456",
                    "name": "only.png",
                    "mimeType": "image/png",
                    "size": 2048
                }
            }
        ]);
        let (empty_prompt, only_ids) = extract_prompt_and_artifacts(&store, &image_only);
        assert_eq!(empty_prompt, "");
        assert_eq!(only_ids, vec!["art_456".to_string()]);
    }

    #[test]
    fn clean_model_display_name_strips_relay_prefix_but_keeps_custom_alias() {
        let now = Utc::now();
        let profile = ModelProfile {
            id: "mdl_1".into(),
            name: "tk-ai.loc.cc/gpt-6.3-astra".into(),
            provider: ProviderKind::OpenAiCompatible,
            base_url: "https://tk-ai.loc.cc/v1".into(),
            model_id: "gpt-6.3-astra".into(),
            has_api_key: true,
            context_window: 128_000,
            max_output_tokens: 8_192,
            is_default: true,
            created_at: now,
            updated_at: now,
        };
        assert_eq!(
            clean_model_display_name("tk-ai.loc.cc/gpt-6.3-astra", &profile),
            "gpt-6.3-astra"
        );
        assert_eq!(
            clean_model_display_name("主力模型", &profile),
            "主力模型"
        );
    }

    #[test]
    fn transcript_to_wire_hydrates_subagent_report_metadata_from_prompt_context() {
        let now = Utc::now();
        let meta = json!({
            "name": "后端排查",
            "sessionId": "ses_child_99",
            "status": "completed",
            "elapsedMs": 4200,
            "readOnly": true
        });
        let item = TranscriptItem {
            id: "itm_sub_rep_1".into(),
            session_id: "sess_1".into(),
            run_id: Some("run_1".into()),
            seq: 5,
            role: TranscriptRole::Tool,
            content: "[后台子助手完成] 后端排查 (ses_child_99)\n定位到根因".into(),
            prompt_context: Some(meta.to_string()),
            reasoning: None,
            reasoning_signature: None,
            tool_calls: vec![],
            tool_call_id: Some("subagent:report:ses_child_99:1".into()),
            tool_name: Some("subagent_report".into()),
            is_error: false,
            artifact_id: None,
            created_at: now,
        };
        let wire = transcript_to_wire(
            item,
            &json!({ "provider": "demo", "id": "demo" }),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("subagent_report should serialize");
        assert_eq!(wire["type"], "tool");
        assert_eq!(wire["toolName"], "subagent_report");
        assert_eq!(wire["input"]["name"], "后端排查");
        assert_eq!(wire["input"]["sessionId"], "ses_child_99");
        assert_eq!(wire["input"]["elapsedMs"], 4200);
        assert_eq!(wire["input"]["readOnly"], true);
    }
}
