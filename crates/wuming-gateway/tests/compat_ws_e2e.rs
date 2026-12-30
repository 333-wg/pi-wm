use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};
use wuming_gateway::{build_router, GatewayState};
use wuming_orchestrator::Orchestrator;
use wuming_store::Store;

#[tokio::test]
async fn compat_ws_subprotocol_hello_chat_tools_terminal_and_teams() {
    let data = tempdir().unwrap();
    let ws_dir = tempdir().unwrap();
    std::fs::write(ws_dir.path().join("hello.rs"), "fn main() {}\n").unwrap();

    let (store, _) = Store::open(data.path()).unwrap();
    let ws_rec = store.ensure_workspace(ws_dir.path(), Some("demo-proj")).unwrap();
    let orch = Orchestrator::new(store);
    let token = "secret-desktop-token".to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = GatewayState::new(orch, token.clone(), addr.port());
    let server = tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });

    let encoded = URL_SAFE_NO_PAD.encode(token.as_bytes());
    let subproto = format!("wuming.bearer.{encoded}");

    let mut req = format!("ws://{addr}/api/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", subproto.parse().unwrap());

    let (mut ws, resp) = connect_async(req).await.unwrap();
    assert_eq!(
        resp.headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok()),
        Some(subproto.as_str())
    );

    // 1. Hello handshake
    ws.send(Message::Text(
        json!({
            "type": "hello",
            "protocolVersion": 1,
            "clientId": "test-client",
            "capabilities": ["session.resume", "terminal", "agent.teams"]
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let hello_msg: Value = match ws.next().await.unwrap().unwrap() {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        other => panic!("expected text hello, got {other:?}"),
    };
    assert_eq!(hello_msg["type"], "hello");
    assert_eq!(hello_msg["protocolVersion"], 1);
    assert_eq!(hello_msg["executionEnvironment"]["placement"], "local_device");

    // Helper to send an RPC request and wait for matching response
    async fn rpc<S>(ws: &mut S, req_id: &str, command: Value) -> Value
    where
        S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error>
            + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        ws.send(Message::Text(
            json!({
                "type": "request",
                "requestId": req_id,
                "idempotencyKey": req_id,
                "command": command
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        loop {
            if let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "response" && v["requestId"] == req_id {
                    assert_eq!(v["ok"], true, "RPC {req_id} failed: {v}");
                    return v["result"].clone();
                }
            }
        }
    }

    // 2. workspace.list + model.list + tool.list + agent.template.list
    let ws_list = rpc(&mut ws, "r1", json!({ "type": "workspace.list" })).await;
    assert_eq!(ws_list["workspaces"][0]["id"], ws_rec.id);

    let models = rpc(&mut ws, "r2", json!({ "type": "model.list" })).await;
    assert!(!models["models"].as_array().unwrap().is_empty());

    let tools = rpc(&mut ws, "r3", json!({ "type": "tool.list", "workspaceId": ws_rec.id })).await;
    assert!(tools["tools"].as_array().unwrap().len() >= 8);

    let templates = rpc(&mut ws, "r4", json!({ "type": "agent.template.list", "workspaceId": ws_rec.id })).await;
    assert!(templates["templates"].as_array().unwrap().len() >= 5);

    // 3. session.create + turn.prompt -> verify live progress & final session.snapshot
    let created = rpc(
        &mut ws,
        "r5",
        json!({
            "type": "session.create",
            "workspaceId": ws_rec.id,
            "name": "1比1协议测试",
            "model": { "provider": "demo", "id": "wuming-rust-demo-v1" },
            "thinkingLevel": "off",
            "sandboxMode": "workspace_write",
            "approvalPolicy": "never"
        }),
    )
    .await;
    let sid = created["snapshot"]["session"]["id"].as_str().unwrap().to_string();

    let accepted = rpc(
        &mut ws,
        "r6",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "查看项目文件" }]
        }),
    )
    .await;
    assert_eq!(accepted["type"], "turn.accepted");

    let mut saw_immediate_user = false;
    let mut saw_pre_tool_assistant_snapshot = false;
    let mut saw_tool_started = false;
    let mut saw_final_snapshot = false;
    for _ in 0..40 {
        if let Some(Ok(Message::Text(t))) = ws.next().await {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "progress" && v["event"]["type"] == "tool.started" {
                saw_tool_started = true;
            }
            if v["type"] == "event" && v["event"]["type"] == "session.snapshot" {
                let snap = &v["event"]["snapshot"];
                let phase = snap["session"]["phase"].as_str().unwrap_or("");
                let transcript = snap["transcript"].as_array().unwrap();
                if phase == "turn" && transcript.iter().any(|it| it["type"] == "user") {
                    saw_immediate_user = true;
                }
                if phase == "turn"
                    && !saw_tool_started
                    && transcript.iter().any(|it| it["type"] == "assistant")
                {
                    saw_pre_tool_assistant_snapshot = true;
                }
                if phase == "idle" {
                    assert!(transcript.len() >= 4);
                    saw_final_snapshot = true;
                    break;
                }
            }
        }
    }
    assert!(saw_immediate_user, "user message must push immediately on RunStarted with phase=turn");
    assert!(
        saw_pre_tool_assistant_snapshot,
        "expected persisted assistant snapshot before tool.started so live thinking reconciles cleanly"
    );
    assert!(saw_tool_started, "expected live tool.started progress event");
    assert!(saw_final_snapshot, "expected authoritative final idle session.snapshot");

    // 4. terminal.shells directly over /api/ws
    ws.send(Message::Text(
        json!({ "type": "terminal.shells", "requestId": "term1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    loop {
        if let Some(Ok(Message::Text(t))) = ws.next().await {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "terminal.shells" && v["requestId"] == "term1" {
                assert!(!v["shells"].as_array().unwrap().is_empty());
                break;
            }
        }
    }

    // 5. team.start
    let team_snap = rpc(
        &mut ws,
        "r7",
        json!({
            "type": "team.start",
            "sessionId": sid,
            "name": "图书系统研发组",
            "objective": "查看项目文件并整理架构"
        }),
    )
    .await;
    assert_eq!(team_snap["type"], "team.snapshot");
    assert_eq!(team_snap["team"]["name"], "图书系统研发组");

    server.abort();
}

#[tokio::test]
async fn custom_model_two_step_discover_set_preserves_api_key_and_replaces_demo() {
    use axum::{
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::{get, post},
        Json, Router,
    };

    let expected_auth = "Bearer sk-live-secret-999";
    let mock_ai = Router::new()
        .route(
            "/v1/models",
            get(move |headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth != expected_auth {
                    return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "bad key" })))
                        .into_response();
                }
                Json(json!({
                    "data": [
                        { "id": "gpt-6.3-astra", "name": "gpt-6.3-astra" }
                    ]
                }))
                .into_response()
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth != expected_auth {
                    return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
                }
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"真实大模型回复成功！\"}}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":8}}\n\n",
                    "data: [DONE]\n\n"
                );
                Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }),
        );

    let ai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ai_addr = ai_listener.local_addr().unwrap();
    let ai_server = tokio::spawn(async move {
        axum::serve(ai_listener, mock_ai).await.unwrap();
    });

    let data = tempdir().unwrap();
    let ws_dir = tempdir().unwrap();
    let (store, _) = Store::open(data.path()).unwrap();
    let ws_rec = store.ensure_workspace(ws_dir.path(), Some("real-model-proj")).unwrap();
    let orch = Orchestrator::new(store);
    let token = "desktop-test-token".to_string();

    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let state = GatewayState::new(orch, token.clone(), gw_addr.port());
    let gw_server = tokio::spawn(async move {
        axum::serve(gw_listener, build_router(state)).await.unwrap();
    });

    let encoded = URL_SAFE_NO_PAD.encode(token.as_bytes());
    let subproto = format!("wuming.bearer.{encoded}");
    let mut req = format!("ws://{gw_addr}/api/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", subproto.parse().unwrap());
    let (mut ws, _) = connect_async(req).await.unwrap();

    async fn rpc<S>(ws: &mut S, req_id: &str, command: Value) -> Value
    where
        S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error>
            + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        ws.send(Message::Text(
            json!({
                "type": "request",
                "requestId": req_id,
                "idempotencyKey": req_id,
                "command": command
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        loop {
            if let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "response" && v["requestId"] == req_id {
                    assert_eq!(v["ok"], true, "RPC {req_id} failed: {v}");
                    return v["result"].clone();
                }
            }
        }
    }

    // Create an initial session while only `demo` exists
    let initial = rpc(
        &mut ws,
        "s0",
        json!({
            "type": "session.create",
            "workspaceId": ws_rec.id,
            "name": "旧演示会话",
            "model": { "provider": "demo", "id": "wuming-rust-demo-v1" },
            "thinkingLevel": "off",
            "sandboxMode": "workspace_write",
            "approvalPolicy": "never"
        }),
    )
    .await;
    let sid = initial["snapshot"]["session"]["id"].as_str().unwrap().to_string();

    // Step 1: discover custom model (without /v1 suffix — should auto-resolve /v1/models and save API key)
    let disc = rpc(
        &mut ws,
        "m1",
        json!({
            "type": "model.custom.discover",
            "connection": {
                "baseUrl": format!("http://{ai_addr}"),
                "apiKey": "sk-live-secret-999"
            }
        }),
    )
    .await;
    assert_eq!(disc["type"], "model.custom.discovered");
    let provider = disc["provider"].as_str().unwrap().to_string();
    let discovered_base = disc["baseUrl"].as_str().unwrap().to_string();
    assert!(discovered_base.ends_with("/v1"));

    // Step 2: model.custom.set WITHOUT apiKey (exact Pi-Wm frontend payload!)
    let configured = rpc(
        &mut ws,
        "m2",
        json!({
            "type": "model.custom.set",
            "config": {
                "provider": provider,
                "id": "gpt-6.3-astra",
                "name": "gpt-6.3-astra",
                "api": "openai-completions",
                "baseUrl": discovered_base,
                "input": ["text", "image"],
                "contextWindow": 128000,
                "maxOutputTokens": 4096
            }
        }),
    )
    .await;
    assert_eq!(configured["type"], "model.custom.configured");
    assert_eq!(configured["model"]["authenticated"], true);

    // model.list must return real model (authenticated) and NOT demo
    let listed = rpc(&mut ws, "m3", json!({ "type": "model.list" })).await;
    let arr = listed["models"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["model"]["id"], "gpt-6.3-astra");
    assert_eq!(arr[0]["authenticated"], true);

    // model.custom.service.refresh must return model.custom.discovered using saved key
    let refreshed = rpc(
        &mut ws,
        "m4",
        json!({ "type": "model.custom.service.refresh", "provider": provider }),
    )
    .await;
    assert_eq!(refreshed["type"], "model.custom.discovered");

    // model.custom.test must pass using the saved key
    let tested = rpc(
        &mut ws,
        "m5",
        json!({
            "type": "model.custom.test",
            "model": { "provider": provider, "id": "gpt-6.3-astra" }
        }),
    )
    .await;
    assert_eq!(tested["type"], "model.custom.tested");

    // Sending a prompt on the previously-demo session must now hit the real mock server, NOT demo!
    let _acc = rpc(
        &mut ws,
        "m6",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "你好" }]
        }),
    )
    .await;

    let mut saw_immediate_user = false;
    let mut saw_real_reply = false;
    for _ in 0..40 {
        if let Some(Ok(Message::Text(t))) = ws.next().await {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "event" && v["event"]["type"] == "session.snapshot" {
                let snap = &v["event"]["snapshot"];
                let phase = snap["session"]["phase"].as_str().unwrap_or("");
                let text = snap.to_string();
                if phase == "turn" && text.contains("你好") {
                    saw_immediate_user = true;
                }
                if phase == "idle" {
                    assert!(
                        text.contains("真实大模型回复成功！"),
                        "expected real LLM reply, got: {text}"
                    );
                    assert!(
                        !text.contains("纯 Rust 演示模式"),
                        "must NOT fall back to demo mode: {text}"
                    );
                    saw_real_reply = true;
                    break;
                }
            }
        }
    }
    assert!(saw_immediate_user, "expected immediate user message snapshot before completion");
    assert!(saw_real_reply, "expected final snapshot with real model output");

    // Verify model.custom.service.save + mixed protocols (Anthropic + Responses + Chat) under one relay
    let saved_svc = rpc(
        &mut ws,
        "m7",
        json!({
            "type": "model.custom.service.save",
            "service": {
                "provider": provider,
                "baseUrl": discovered_base,
                "api": "openai-completions",
                "name": "主力混合中转站",
                "presetId": "relay-universal"
            }
        }),
    )
    .await;
    assert_eq!(saved_svc["type"], "model.custom.service.saved");
    assert_eq!(saved_svc["service"]["name"], "主力混合中转站");
    assert_eq!(saved_svc["service"]["presetId"], "relay-universal");

    let claude_cfg = rpc(
        &mut ws,
        "m8",
        json!({
            "type": "model.custom.set",
            "config": {
                "provider": provider,
                "id": "claude-sonnet-4-6",
                "name": "Claude Sonnet 4.6",
                "api": "anthropic-messages",
                "baseUrl": discovered_base,
                "input": ["text", "image"],
                "contextWindow": 1000000,
                "maxOutputTokens": 64000
            }
        }),
    )
    .await;
    assert_eq!(claude_cfg["model"]["api"], "anthropic-messages");
    assert_eq!(claude_cfg["model"]["name"], "Claude Sonnet 4.6");

    // Refreshing the service must NOT clobber claude-sonnet-4-6 back to openai-completions
    let _refreshed2 = rpc(
        &mut ws,
        "m9",
        json!({ "type": "model.custom.service.refresh", "provider": provider }),
    )
    .await;
    let claude_get = rpc(
        &mut ws,
        "m10",
        json!({
            "type": "model.custom.get",
            "model": { "provider": provider, "id": "claude-sonnet-4-6" }
        }),
    )
    .await;
    assert_eq!(claude_get["settings"]["api"], "anthropic-messages");
    assert_eq!(claude_get["settings"]["name"], "Claude Sonnet 4.6");

    // 4. Verify untitled session auto-titles on first turn and broadcasts via WS snapshot
    let untitled = rpc(
        &mut ws,
        "t1",
        json!({
            "type": "session.create",
            "workspaceId": ws_rec.id,
            "model": { "provider": "demo", "id": "wuming-rust-demo-v1" },
            "thinkingLevel": "off",
            "sandboxMode": "workspace_write",
            "approvalPolicy": "never"
        }),
    )
    .await;
    assert_eq!(untitled["snapshot"]["session"]["name"], "新对话");
    let untitled_sid = untitled["snapshot"]["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let _ = rpc(
        &mut ws,
        "t2",
        json!({
            "type": "turn.prompt",
            "sessionId": untitled_sid,
            "content": [{ "type": "text", "text": "优化侧边栏会话标题展示逻辑" }]
        }),
    )
    .await;

    let mut saw_auto_title = false;
    for _ in 0..40 {
        if let Some(Ok(Message::Text(t))) = ws.next().await {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "event" && v["event"]["type"] == "session.snapshot" {
                let snap = &v["event"]["snapshot"];
                if snap["session"]["id"] == untitled_sid
                    && snap["session"]["name"] == "优化侧边栏会话标题展示逻辑"
                {
                    saw_auto_title = true;
                }
                if snap["session"]["id"] == untitled_sid
                    && snap["session"]["phase"] == "idle"
                    && saw_auto_title
                {
                    break;
                }
            }
        }
    }
    assert!(saw_auto_title, "expected WS snapshot to broadcast automatic session title");

    gw_server.abort();
    ai_server.abort();
}

#[tokio::test]
async fn compat_ws_send_now_interrupts_active_command_and_abort_pauses_queue() {
    use axum::{
        http::HeaderMap,
        response::{IntoResponse, Response},
        routing::post,
        Json, Router,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use std::time::Duration;

    let observed_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_prompts_srv = observed_prompts.clone();
    let call_counter = Arc::new(AtomicUsize::new(0));
    let call_counter_srv = call_counter.clone();

    #[cfg(windows)]
    let slow_cmd = "Start-Sleep -Seconds 20";
    #[cfg(not(windows))]
    let slow_cmd = "sleep 20";

    let mock_ai = Router::new().route(
        "/v1/chat/completions",
        post(move |_headers: HeaderMap, Json(body): Json<Value>| {
            let observed = observed_prompts_srv.clone();
            let counter = call_counter_srv.clone();
            async move {
                let last_user = body["messages"]
                    .as_array()
                    .and_then(|arr| {
                        arr.iter()
                            .rev()
                            .find(|m| m["role"] == "user")
                            .and_then(|m| m["content"].as_str())
                    })
                    .unwrap_or("")
                    .to_string();
                let seq = counter.fetch_add(1, Ordering::SeqCst);
                observed.lock().unwrap().push(last_user.clone());

                let sse = if last_user.contains("启动服务") {
                    let args_str = serde_json::to_string(&json!({
                        "command": slow_cmd,
                        "timeout_secs": 30
                    }))
                    .unwrap();
                    let chunk = json!({
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": format!("call_slow_{seq}"),
                                    "type": "function",
                                    "function": {
                                        "name": "run_command",
                                        "arguments": args_str
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }]
                    });
                    format!("data: {chunk}\n\ndata: [DONE]\n\n")
                } else {
                    let reply = format!("已收到：{last_user}");
                    let chunk = json!({
                        "choices": [{
                            "delta": { "content": reply },
                            "finish_reason": "stop"
                        }]
                    });
                    format!("data: {chunk}\n\ndata: [DONE]\n\n")
                };

                Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
                    .into_response()
            }
        }),
    );

    let ai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ai_addr = ai_listener.local_addr().unwrap();
    let ai_server = tokio::spawn(async move {
        axum::serve(ai_listener, mock_ai).await.unwrap();
    });

    let data = tempdir().unwrap();
    let ws_dir = tempdir().unwrap();
    let (store, _) = Store::open(data.path()).unwrap();
    let ws_rec = store.ensure_workspace(ws_dir.path(), Some("queue-proj")).unwrap();
    let orch = Orchestrator::new(store);
    let token = "queue-test-token".to_string();

    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let state = GatewayState::new(orch, token.clone(), gw_addr.port());
    let gw_server = tokio::spawn(async move {
        axum::serve(gw_listener, build_router(state)).await.unwrap();
    });

    let encoded = URL_SAFE_NO_PAD.encode(token.as_bytes());
    let subproto = format!("wuming.bearer.{encoded}");
    let mut req = format!("ws://{gw_addr}/api/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", subproto.parse().unwrap());
    let (mut ws, _) = connect_async(req).await.unwrap();

    async fn rpc_and_collect<S>(ws: &mut S, req_id: &str, command: Value, events: &mut Vec<Value>) -> Value
    where
        S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error>
            + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        ws.send(Message::Text(
            json!({
                "type": "request",
                "requestId": req_id,
                "idempotencyKey": req_id,
                "command": command
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        loop {
            let next = tokio::time::timeout(Duration::from_secs(10), ws.next())
                .await
                .expect("RPC response timed out");
            if let Some(Ok(Message::Text(t))) = next {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "response" && v["requestId"] == req_id {
                    assert_eq!(v["ok"], true, "RPC {req_id} failed: {v}");
                    return v["result"].clone();
                } else {
                    events.push(v);
                }
            }
        }
    }

    let mut events = Vec::new();
    let _ = rpc_and_collect(
        &mut ws,
        "m1",
        json!({
            "type": "model.custom.set",
            "config": {
                "provider": "mock-openai",
                "id": "mock-model",
                "name": "mock-model",
                "api": "openai-completions",
                "baseUrl": format!("http://{ai_addr}/v1"),
                "apiKey": "sk-mock",
                "input": ["text"],
                "contextWindow": 128000,
                "maxOutputTokens": 4096
            }
        }),
        &mut events,
    )
    .await;

    let created = rpc_and_collect(
        &mut ws,
        "s1",
        json!({
            "type": "session.create",
            "workspaceId": ws_rec.id,
            "name": "队列打断测试",
            "model": { "provider": "mock-openai", "id": "mock-model" },
            "thinkingLevel": "off",
            "sandboxMode": "workspace_write",
            "approvalPolicy": "never"
        }),
        &mut events,
    )
    .await;
    let sid = created["snapshot"]["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // --- Part 1: send_now interrupts running slow command, displays message, runs ahead of earlier follow-up ---
    let _ = rpc_and_collect(
        &mut ws,
        "p1",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "启动服务1" }]
        }),
        &mut events,
    )
    .await;

    // Wait until tool.started arrives for run_command
    let wait_tool_started = async |ws: &mut tokio_tungstenite::WebSocketStream<_>, events: &mut Vec<Value>| {
        if events.iter().any(|e| e["type"] == "progress" && e["event"]["type"] == "tool.started") {
            return;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_secs(2), ws.next()).await
            {
                let v: Value = serde_json::from_str(&t).unwrap();
                let hit = v["type"] == "progress" && v["event"]["type"] == "tool.started";
                events.push(v);
                if hit {
                    return;
                }
            }
        }
        panic!("timed out waiting for tool.started");
    };
    wait_tool_started(&mut ws, &mut events).await;

    // Queue two follow-ups while the slow command is running
    let _ = rpc_and_collect(
        &mut ws,
        "q1",
        json!({
            "type": "turn.follow_up",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "稍后再看" }]
        }),
        &mut events,
    )
    .await;
    let _ = rpc_and_collect(
        &mut ws,
        "q2",
        json!({
            "type": "turn.follow_up",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "咋回事" }]
        }),
        &mut events,
    )
    .await;

    let qlist = rpc_and_collect(
        &mut ws,
        "ql1",
        json!({ "type": "turn.queue.list", "sessionId": sid }),
        &mut events,
    )
    .await;
    let entries = qlist["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let urgent_id = entries[1]["id"].as_str().unwrap().to_string();

    // Click "立即发送（打断）" on "咋回事" (the second queued item)
    let send_now_started = std::time::Instant::now();
    let changed = rpc_and_collect(
        &mut ws,
        "sn1",
        json!({
            "type": "turn.queue.send_now",
            "sessionId": sid,
            "operationId": urgent_id
        }),
        &mut events,
    )
    .await;
    assert_eq!(changed["type"], "turn.queue.changed");

    // Immediately after send_now, turn.queue.list should hide the promoted steer entry
    let qlist_after = rpc_and_collect(
        &mut ws,
        "ql2",
        json!({ "type": "turn.queue.list", "sessionId": sid }),
        &mut events,
    )
    .await;
    assert_eq!(qlist_after["entries"].as_array().unwrap().len(), 1);
    assert_eq!(qlist_after["entries"][0]["content"][0]["text"], "稍后再看");

    // Wait until both "咋回事" and "稍后再看" finish and appear in the WS snapshot
    let mut final_snap: Option<Value> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Text(t)))) =
            tokio::time::timeout(Duration::from_secs(2), ws.next()).await
        {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "event" && v["event"]["type"] == "session.snapshot" {
                let snap = v["event"]["snapshot"].clone();
                let transcript = snap["transcript"].as_array().cloned().unwrap_or_default();
                let has_later_reply = transcript.iter().any(|it| {
                    it["type"] == "assistant"
                        && it["content"]
                            .as_array()
                            .map(|c| {
                                c.iter().any(|p| {
                                    p["text"]
                                        .as_str()
                                        .unwrap_or("")
                                        .contains("已收到：稍后再看")
                                })
                            })
                            .unwrap_or(false)
                });
                if snap["session"]["phase"] == "idle" && has_later_reply {
                    final_snap = Some(snap);
                    break;
                }
            }
        }
    }
    let elapsed_send_now = send_now_started.elapsed();
    let snap = final_snap.expect("send_now did not interrupt and display promoted message in time");
    assert!(
        elapsed_send_now < Duration::from_secs(8),
        "send_now took too long ({:?}); active command was not interrupted promptly",
        elapsed_send_now
    );

    // Verify order: "咋回事" must appear & run BEFORE "稍后再看"
    let user_texts: Vec<String> = snap["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|it| it["type"] == "user")
        .map(|it| it["content"][0]["text"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(user_texts, vec!["启动服务1", "咋回事", "稍后再看"]);
    let prompts_seen = observed_prompts.lock().unwrap().clone();
    assert_eq!(prompts_seen, vec!["启动服务1", "咋回事", "稍后再看"]);

    // --- Part 2: turn.abort stops running slow command promptly and does NOT auto-run queued follow-up ---
    events.clear();
    let _ = rpc_and_collect(
        &mut ws,
        "p2",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "启动服务2" }]
        }),
        &mut events,
    )
    .await;
    wait_tool_started(&mut ws, &mut events).await;

    let _ = rpc_and_collect(
        &mut ws,
        "q3",
        json!({
            "type": "turn.follow_up",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "停止后不要自动发" }]
        }),
        &mut events,
    )
    .await;

    let abort_started = std::time::Instant::now();
    let aborted = rpc_and_collect(
        &mut ws,
        "ab1",
        json!({ "type": "turn.abort", "sessionId": sid }),
        &mut events,
    )
    .await;
    assert_eq!(aborted["type"], "turn.abort_requested");

    // Wait for session.snapshot with phase == idle
    let mut saw_idle = false;
    let abort_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < abort_deadline {
        if let Ok(Some(Ok(Message::Text(t)))) =
            tokio::time::timeout(Duration::from_secs(2), ws.next()).await
        {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "event"
                && v["event"]["type"] == "session.snapshot"
                && v["event"]["snapshot"]["session"]["phase"] == "idle"
            {
                saw_idle = true;
                break;
            }
        }
    }
    assert!(saw_idle, "turn.abort did not return session to idle promptly");
    assert!(
        abort_started.elapsed() < Duration::from_secs(6),
        "turn.abort took too long: {:?}",
        abort_started.elapsed()
    );

    // Give a brief settle window and confirm queued follow-up stayed paused in queue
    tokio::time::sleep(Duration::from_millis(250)).await;
    let qlist_paused = rpc_and_collect(
        &mut ws,
        "ql3",
        json!({ "type": "turn.queue.list", "sessionId": sid }),
        &mut events,
    )
    .await;
    let paused_entries = qlist_paused["entries"].as_array().unwrap();
    assert_eq!(paused_entries.len(), 1);
    assert_eq!(paused_entries[0]["content"][0]["text"], "停止后不要自动发");

    // Clicking send_now while idle still dispatches the paused entry cleanly
    let paused_id = paused_entries[0]["id"].as_str().unwrap().to_string();
    let _ = rpc_and_collect(
        &mut ws,
        "sn2",
        json!({
            "type": "turn.queue.send_now",
            "sessionId": sid,
            "operationId": paused_id
        }),
        &mut events,
    )
    .await;
    let mut saw_resumed = false;
    let resume_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < resume_deadline {
        if let Ok(Some(Ok(Message::Text(t)))) =
            tokio::time::timeout(Duration::from_secs(2), ws.next()).await
        {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "event" && v["event"]["type"] == "session.snapshot" {
                let snap = &v["event"]["snapshot"];
                let has_reply = snap["transcript"]
                    .as_array()
                    .map(|arr| {
                        arr.iter().any(|it| {
                            it["type"] == "assistant"
                                && it["content"]
                                    .as_array()
                                    .map(|c| {
                                        c.iter().any(|p| {
                                            p["text"]
                                                .as_str()
                                                .unwrap_or("")
                                                .contains("已收到：停止后不要自动发")
                                        })
                                    })
                                    .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
                if snap["session"]["phase"] == "idle" && has_reply {
                    saw_resumed = true;
                    break;
                }
            }
        }
    }
    assert!(saw_resumed, "send_now while idle failed to execute queued item");

    gw_server.abort();
    ai_server.abort();
}
