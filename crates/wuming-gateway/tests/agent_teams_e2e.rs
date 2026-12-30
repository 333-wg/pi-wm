use axum::{
    extract::State as AxumState,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};
use wuming_gateway::{build_router, GatewayState};
use wuming_orchestrator::Orchestrator;
use wuming_protocol::ProviderKind;
use wuming_store::{Store, UpsertModelInput};

fn sse_response(chunks: Vec<Value>) -> Response {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str("data: ");
        body.push_str(&chunk.to_string());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    (
        StatusCode::OK,
        [("content-type", "text/event-stream")],
        body,
    )
        .into_response()
}

fn sse_tool_call(call_id: &str, name: &str, args: &Value) -> Response {
    sse_response(vec![
        json!({
            "id": "cmpl_tc",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": call_id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args.to_string()
                        }
                    }]
                }
            }]
        }),
        json!({
            "id": "cmpl_tc",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
            "usage": { "prompt_tokens": 120, "completion_tokens": 45 }
        }),
    ])
}

fn sse_text(text: &str) -> Response {
    sse_response(vec![
        json!({
            "id": "cmpl_txt",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": text }
            }]
        }),
        json!({
            "id": "cmpl_txt",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 80, "completion_tokens": 30 }
        }),
    ])
}

async fn ws_rpc(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    req_id: &str,
    command: Value,
) -> Value {
    let frame = json!({
        "type": "request",
        "requestId": req_id,
        "idempotencyKey": format!("idem_{req_id}"),
        "command": command
    });
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
    loop {
        if let Some(Ok(Message::Text(txt))) = ws.next().await {
            let v: Value = serde_json::from_str(&txt).unwrap();
            if v["type"] == "response" && v["requestId"] == req_id {
                if v["ok"] == true {
                    return v["result"].clone();
                }
                panic!("RPC {req_id} failed: {v}");
            }
        }
    }
}

#[derive(Default)]
struct MockAiLog {
    calls: usize,
    lead_tools: Vec<String>,
    auditor_tools: Vec<String>,
    created_member_id: Option<String>,
    created_task_id: Option<String>,
    auditor_member_id: Option<String>,
    auditor_task_id: Option<String>,
    auditor_called: bool,
    natural_team_created: bool,
}

async fn mock_openai_handler(
    AxumState(log): AxumState<Arc<Mutex<MockAiLog>>>,
    _headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let system_text = messages
        .iter()
        .filter(|m| m["role"] == "system")
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let tool_names: Vec<String> = body["tools"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let last_msg = messages.last().cloned().unwrap_or(Value::Null);
    let last_role = last_msg["role"].as_str().unwrap_or("");
    let last_content = last_msg["content"].as_str().unwrap_or("");

    let mut st = log.lock().unwrap();
    st.calls += 1;

    // 1. Ordinary chat session: natural-language TeamCreate test
    if !system_text.contains("in persistent Agent Team") {
        if last_role == "user" && last_content.contains("自然语言团队") && !st.natural_team_created {
            st.natural_team_created = true;
            return sse_tool_call(
                "call_nl_tc",
                "TeamCreate",
                &json!({
                    "name": "代码审查团队",
                    "objective": "审查工作区代码质量"
                }),
            );
        }
        if last_role == "tool" {
            return sse_text("已通过 TeamCreate 创建独立团队，请前往「团队」页面确认模型分配。");
        }
        return sse_text("普通对话回复");
    }

    // 2. Read-only `auditor` teammate (explore template)
    if system_text.contains("You are auditor ") {
        st.auditor_called = true;
        st.auditor_tools = tool_names;
        if last_role == "user" {
            if let Some(tid) = st.auditor_task_id.clone() {
                return sse_tool_call(
                    "call_aud_done",
                    "TaskUpdate",
                    &json!({
                        "taskId": tid,
                        "status": "completed",
                        "result": "已完成只读代码检查，无高危问题。"
                    }),
                );
            }
        }
        return sse_text("只读审查已完成并回传给负责人。");
    }

    // 3. `scene-builder` teammate (writes city.html & completes task)
    if system_text.contains("You are scene-builder ") {
        if last_role == "user" {
            return sse_tool_call(
                "call_sb_write",
                "write_file",
                &json!({
                    "path": "city.html",
                    "content": "<html><body><h1>3D City</h1></body></html>"
                }),
            );
        }
        if last_role == "tool" && last_msg["tool_call_id"] == "call_sb_write" {
            let tid = st.created_task_id.clone().unwrap_or_default();
            return sse_tool_call(
                "call_sb_done",
                "TaskUpdate",
                &json!({
                    "taskId": tid,
                    "status": "completed",
                    "result": "已创建 city.html 并验证内容完整。"
                }),
            );
        }
        return sse_text("3D 城市场景文件已完成交付。");
    }

    // 4. Team Lead for "审查工作区代码质量" (manual model policy scenario)
    if system_text.contains("User objective: 审查工作区代码质量") {
        if last_role == "user" && last_content.contains("审查工作区代码质量") {
            return sse_tool_call(
                "call_lead_aud_agent",
                "Agent",
                &json!({
                    "name": "auditor",
                    "role": "只读审查项目代码",
                    "templateName": "explore"
                }),
            );
        }
        if last_role == "tool" && last_msg["tool_call_id"] == "call_lead_aud_agent" {
            if let Ok(parsed) = serde_json::from_str::<Value>(last_content) {
                st.auditor_member_id = parsed["id"].as_str().map(ToOwned::to_owned);
            }
            let owner = st.auditor_member_id.clone().unwrap_or_default();
            return sse_tool_call(
                "call_lead_aud_task",
                "TaskCreate",
                &json!({
                    "title": "只读审查代码",
                    "description": "使用只读工具检查项目结构并输出报告",
                    "owner": owner
                }),
            );
        }
        if last_role == "tool" && last_msg["tool_call_id"] == "call_lead_aud_task" {
            if let Ok(parsed) = serde_json::from_str::<Value>(last_content) {
                st.auditor_task_id = parsed["id"].as_str().map(ToOwned::to_owned);
            }
            return sse_text("已创建只读审查员并安排待执行任务，等待用户确认模型。");
        }
        return sse_text("收到消息，已同步最新方向。");
    }

    // 5. Team Lead for "帮我生成一个3d城市" (full shared lifecycle scenario)
    if st.lead_tools.is_empty() {
        st.lead_tools = tool_names;
    }
    if last_role == "user" && last_content.contains("帮我生成一个3d城市") {
        return sse_tool_call("call_l_tpl", "AgentTemplates", &json!({}));
    }
    if last_role == "tool" && last_msg["tool_call_id"] == "call_l_tpl" {
        return sse_tool_call(
            "call_l_agent",
            "Agent",
            &json!({
                "name": "scene-builder",
                "role": "构建 3D 城市网页并验证输出",
                "templateName": "general-purpose"
            }),
        );
    }
    if last_role == "tool" && last_msg["tool_call_id"] == "call_l_agent" {
        if let Ok(parsed) = serde_json::from_str::<Value>(last_content) {
            st.created_member_id = parsed["id"].as_str().map(ToOwned::to_owned);
        }
        let owner = st.created_member_id.clone().unwrap_or_default();
        return sse_tool_call(
            "call_l_task",
            "TaskCreate",
            &json!({
                "title": "生成 3D 城市页面",
                "description": "创建 city.html 展示 3D 城市并回报改动路径",
                "owner": owner,
                "writePaths": ["city.html"]
            }),
        );
    }
    if last_role == "tool" && last_msg["tool_call_id"] == "call_l_task" {
        if let Ok(parsed) = serde_json::from_str::<Value>(last_content) {
            st.created_task_id = parsed["id"].as_str().map(ToOwned::to_owned);
        }
        return sse_text("已创建成员 scene-builder 并分配 3D 城市任务，等待交付结果。");
    }
    if last_role == "user" && last_content.contains("生成 3D 城市页面: completed") {
        return sse_tool_call(
            "call_l_finish",
            "TeamFinish",
            &json!({
                "result": "3D 城市页面 city.html 已交付并通过验收。"
            }),
        );
    }
    if last_role == "tool" && last_msg["tool_call_id"] == "call_l_finish" {
        return sse_text("团队任务已全部验收完成。");
    }

    sse_text("负责人已收到状态更新。")
}

#[tokio::test]
async fn agent_teams_full_lifecycle_slash_launch_tools_manual_models_and_replay() {
    let ai_log = Arc::new(Mutex::new(MockAiLog::default()));
    let mock_ai = Router::new()
        .route("/v1/chat/completions", post(mock_openai_handler))
        .with_state(ai_log.clone());
    let ai_listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let ai_addr = ai_listener.local_addr().unwrap();
    let ai_server = tokio::spawn(async move {
        let _ = axum::serve(ai_listener, mock_ai).await;
    });

    let data_dir = tempdir().unwrap();
    let ws_dir = tempdir().unwrap();
    let (store, _) = Store::open(data_dir.path()).unwrap();
    let ws_rec = store
        .ensure_workspace(ws_dir.path(), Some("team-e2e"))
        .unwrap();
    let model = store
        .upsert_model(UpsertModelInput {
            name: "mock-ai/gpt-team".into(),
            provider: ProviderKind::OpenAiCompatible,
            base_url: format!("http://{ai_addr}/v1"),
            model_id: "gpt-team".into(),
            api_key: Some("sk-team-test".into()),
            context_window: 128_000,
            max_output_tokens: 4_096,
            set_default: true,
        })
        .unwrap();

    let orch = Orchestrator::new(store.clone());
    let shutdown = tokio_util::sync::CancellationToken::new();
    let _team_sched = orch.spawn_team_scheduler(shutdown.clone());

    let token = "team-e2e-token";
    let gw_listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let state = GatewayState::new(orch.clone(), token.into(), gw_addr.port());
    let router = build_router(state);
    let gw_server = tokio::spawn(async move {
        let _ = axum::serve(gw_listener, router).await;
    });

    let mut req = format!("ws://{gw_addr}/api/ws").into_client_request().unwrap();
    let bearer_proto = format!("wuming.bearer.{}", URL_SAFE_NO_PAD.encode(token));
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        format!("wuming.v1, {bearer_proto}").parse().unwrap(),
    );
    let (mut ws, _) = connect_async(req).await.unwrap();
    ws.send(Message::Text(json!({ "type": "hello", "protocolVersion": 1 }).to_string().into()))
        .await
        .unwrap();
    let _ = ws.next().await;

    // Create a normal chat session
    let created_sess = ws_rpc(
        &mut ws,
        "s1",
        json!({
            "type": "session.create",
            "workspaceId": ws_rec.id,
            "name": "主对话",
            "model": { "provider": "mock-ai", "id": model.model_id },
            "sandboxMode": "workspace_write",
            "approvalPolicy": "never"
        }),
    )
    .await;
    let sid = created_sess["snapshot"]["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Deterministic `/team 帮我生成一个3d城市` launch from chat composer
    let _ = ws_rpc(
        &mut ws,
        "p1",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "/team 帮我生成一个3d城市" }]
        }),
    )
    .await;

    // Wait for deterministic team_start tool item in chat transcript
    let mut team_id = String::new();
    for _ in 0..40 {
        let snap = ws_rpc(&mut ws, "snap1", json!({ "type": "session.snapshot.get", "sessionId": sid })).await;
        if let Some(items) = snap["snapshot"]["transcript"].as_array() {
            if let Some(launch_item) = items
                .iter()
                .find(|it| it["type"] == "tool" && it["toolName"] == "team_start")
            {
                assert_eq!(launch_item["isError"], false);
                let text = launch_item["content"][0]["text"].as_str().unwrap();
                let receipt: Value = serde_json::from_str(text).unwrap();
                team_id = receipt["teamId"].as_str().unwrap().to_string();
                assert_eq!(receipt["name"], "帮我生成一个3d城市");
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(!team_id.is_empty(), "/team launch must emit team_start receipt");
    assert_eq!(
        ai_log.lock().unwrap().calls,
        0,
        "deterministic /team launch must NOT call chat LLM or run lead before model confirmation"
    );

    // Check initial team snapshot: awaiting model setup, lead ID == "lead", message from "user" -> "lead"
    let initial_team = ws_rpc(&mut ws, "tg1", json!({ "type": "team.get", "teamId": team_id })).await;
    let t0 = &initial_team["team"];
    assert_eq!(t0["status"], "running");
    assert_eq!(t0["revision"], 1);
    assert_eq!(t0["modelPolicy"]["awaitingConfiguration"], true);
    assert_eq!(t0["members"][0]["id"], "lead");
    assert_eq!(t0["members"][0]["lead"], true);
    assert_eq!(t0["members"][0]["model"]["id"], "gpt-team");
    assert_eq!(t0["messages"][0]["from"], "user");
    assert_eq!(t0["messages"][0]["to"], "lead");

    // 2. Confirm shared model policy -> Lead runs -> creates teammate -> teammate writes city.html -> Lead finishes team!
    let _ = ws_rpc(
        &mut ws,
        "cfg1",
        json!({
            "type": "team.models.configure",
            "teamId": team_id,
            "expectedVersion": 0,
            "mode": "shared",
            "leaderModel": { "provider": "mock-ai", "id": "gpt-team" }
        }),
    )
    .await;

    let mut review_team = Value::Null;
    let mut last_team_state = Value::Null;
    for i in 0..80 {
        let res = ws_rpc(&mut ws, &format!("poll_t1_{i}"), json!({ "type": "team.get", "teamId": team_id })).await;
        last_team_state = res["team"].clone();
        if res["team"]["status"] == "awaiting_review" {
            review_team = res["team"].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        review_team["status"],
        "awaiting_review",
        "team must enter awaiting_review after TeamFinish; last state: {}",
        serde_json::to_string_pretty(&last_team_state).unwrap()
    );
    assert_eq!(
        review_team["result"],
        "3D 城市页面 city.html 已交付并通过验收。"
    );

    // User approves deliverables -> completed
    let approved_res = ws_rpc(
        &mut ws,
        "approve_t1",
        json!({
            "type": "team.review",
            "teamId": team_id,
            "decision": "approve"
        }),
    )
    .await;
    let completed_team = approved_res["team"].clone();
    assert_eq!(
        completed_team["status"],
        "completed",
        "team must complete after user review approval"
    );
    assert_eq!(
        completed_team["result"],
        "3D 城市页面 city.html 已交付并通过验收。"
    );
    assert_eq!(completed_team["members"].as_array().unwrap().len(), 2);
    assert_eq!(completed_team["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(completed_team["tasks"][0]["status"], "completed");
    assert!(
        completed_team["members"][0]["totalTokens"].as_u64().unwrap() > 0,
        "lead token usage must be reflected in snapshot"
    );
    assert!(
        ws_dir.path().join("city.html").exists(),
        "teammate must actually write city.html to the shared workspace"
    );

    // Verify ALL 9 Agent Team tools were actually exposed to the Lead LLM
    let lead_tools: HashSet<String> = ai_log.lock().unwrap().lead_tools.iter().cloned().collect();
    for expected in [
        "AgentTemplates",
        "TeamCreate",
        "Agent",
        "TaskCreate",
        "TaskList",
        "TaskGet",
        "TaskUpdate",
        "SendMessage",
        "TeamFinish",
    ] {
        assert!(
            lead_tools.contains(expected),
            "Lead must receive Agent Team tool {expected}, got: {lead_tools:?}"
        );
    }

    // Verify History Replay (`revision: 1` vs latest)
    let rev1 = ws_rpc(
        &mut ws,
        "hist1",
        json!({ "type": "team.get", "teamId": team_id, "revision": 1 }),
    )
    .await;
    assert_eq!(rev1["team"]["revision"], 1);
    assert_eq!(rev1["team"]["members"].as_array().unwrap().len(), 1);
    assert_eq!(rev1["team"]["tasks"].as_array().unwrap().len(), 0);
    assert!(completed_team["revision"].as_u64().unwrap() > 1);

    // 3. Natural-language TeamCreate + Manual Model Policy + Restricted Read-Only Template (`explore`) + User Message + Stop
    let _ = ws_rpc(
        &mut ws,
        "p2",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "请用自然语言团队模式帮我审查代码" }]
        }),
    )
    .await;

    let mut team2_id = String::new();
    for _ in 0..50 {
        let listed = ws_rpc(&mut ws, "tl2", json!({ "type": "team.list", "workspaceId": ws_rec.id })).await;
        if let Some(found) = listed["teams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "代码审查团队")
        {
            team2_id = found["id"].as_str().unwrap().to_string();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    }
    assert!(!team2_id.is_empty(), "LLM TeamCreate tool must create a persistent team");

    // Configure manual model mode -> Lead creates read-only `auditor` member which must stay awaiting_model
    let _ = ws_rpc(
        &mut ws,
        "cfg2",
        json!({
            "type": "team.models.configure",
            "teamId": team2_id,
            "expectedVersion": 0,
            "mode": "manual",
            "leaderModel": { "provider": "mock-ai", "id": "gpt-team" }
        }),
    )
    .await;

    let mut auditor_id = String::new();
    for _ in 0..50 {
        let res = ws_rpc(&mut ws, "poll_t2", json!({ "type": "team.get", "teamId": team2_id })).await;
        if let Some(aud) = res["team"]["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == "auditor")
        {
            if res["team"]["tasks"].as_array().unwrap().len() == 1 {
                assert_eq!(aud["state"], "awaiting_model");
                assert_eq!(res["team"]["tasks"][0]["status"], "pending");
                auditor_id = aud["id"].as_str().unwrap().to_string();
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    }
    assert!(!auditor_id.is_empty(), "Lead must create awaiting_model auditor in manual mode");
    assert!(
        !ai_log.lock().unwrap().auditor_called,
        "awaiting_model member must NOT run before user confirms model assignment"
    );

    // Confirm auditor model -> auditor runs with restricted read-only tools only!
    let _ = ws_rpc(
        &mut ws,
        "assign2",
        json!({
            "type": "team.models.assign",
            "teamId": team2_id,
            "expectedVersion": 1,
            "assignments": [{
                "memberId": auditor_id,
                "model": { "provider": "mock-ai", "id": "gpt-team" }
            }]
        }),
    )
    .await;

    for _ in 0..60 {
        let res = ws_rpc(&mut ws, "poll_t2_done", json!({ "type": "team.get", "teamId": team2_id })).await;
        if res["team"]["tasks"][0]["status"] == "completed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    }
    assert!(ai_log.lock().unwrap().auditor_called);
    let auditor_tools: HashSet<String> = ai_log.lock().unwrap().auditor_tools.iter().cloned().collect();
    assert!(auditor_tools.contains("read_file"));
    assert!(auditor_tools.contains("search_files"));
    assert!(auditor_tools.contains("list_files"));
    assert!(auditor_tools.contains("TaskList"));
    assert!(auditor_tools.contains("TaskUpdate"));
    assert!(auditor_tools.contains("SendMessage"));
    assert!(!auditor_tools.contains("write_file"), "explore template must block write_file");
    assert!(!auditor_tools.contains("edit_file"), "explore template must block edit_file");
    assert!(!auditor_tools.contains("run_command"), "explore template must block run_command");
    assert!(!auditor_tools.contains("Agent"), "explore template must block Agent");
    assert!(!auditor_tools.contains("TeamFinish"), "explore template must block TeamFinish");

    // User sends direct team.message to lead, then stops team2
    let msg_snap = ws_rpc(
        &mut ws,
        "msg2",
        json!({
            "type": "team.message",
            "teamId": team2_id,
            "recipient": "lead",
            "text": "补充一条检查建议"
        }),
    )
    .await;
    assert!(msg_snap["team"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["from"] == "user" && m["to"] == "lead" && m["text"] == "补充一条检查建议"));

    let stopped = ws_rpc(&mut ws, "stop2", json!({ "type": "team.stop", "teamId": team2_id })).await;
    assert_eq!(stopped["team"]["status"], "stopped");

    // 4. Composer selected `team` skill (without `/team` prefix) also triggers deterministic launch
    let _ = ws_rpc(
        &mut ws,
        "p3",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "skills": ["team"],
            "content": [{ "type": "text", "text": "用技能选中的方式搭建博客系统" }]
        }),
    )
    .await;
    let mut team3_found = false;
    for _ in 0..40 {
        let listed = ws_rpc(&mut ws, "tl3", json!({ "type": "team.list", "workspaceId": ws_rec.id })).await;
        if listed["teams"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "用技能选中的方式搭建博客系统")
        {
            team3_found = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(team3_found, "selecting team skill in composer must deterministically launch a team");

    // Regular session.list must ONLY show the 1 ordinary chat session (all team member sessions hidden!)
    let sessions = ws_rpc(&mut ws, "sl_final", json!({ "type": "session.list", "workspaceId": ws_rec.id })).await;
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);

    shutdown.cancel();
    gw_server.abort();
    ai_server.abort();
}
