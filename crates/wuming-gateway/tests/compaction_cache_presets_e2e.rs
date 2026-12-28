use axum::{response::Response, routing::post, Json, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};
use wuming_gateway::{build_router, GatewayState};
use wuming_orchestrator::Orchestrator;
use wuming_store::Store;

async fn ws_rpc(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    req_id: &str,
    command: Value,
) -> (Value, Vec<Value>) {
    let payload = json!({
        "type": "request",
        "requestId": req_id,
        "command": command
    });
    ws.send(Message::Text(payload.to_string().into()))
        .await
        .unwrap();
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(frame))) =
            tokio::time::timeout(std::time::Duration::from_secs(2), ws.next()).await
        {
            if let Message::Text(txt) = frame {
                let v: Value = serde_json::from_str(&txt).unwrap();
                if v["type"] == "response" && v["requestId"] == req_id {
                    return (v, events);
                }
                events.push(v);
            }
        }
    }
    panic!("timed out waiting for {req_id}; events={:?}", events);
}

async fn wait_for_idle_snapshot(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> (Value, Vec<Value>) {
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Text(txt)))) =
            tokio::time::timeout(std::time::Duration::from_secs(2), ws.next()).await
        {
            let v: Value = serde_json::from_str(&txt).unwrap();
            collected.push(v.clone());
            if v["type"] == "event"
                && v["event"]["type"] == "session.snapshot"
                && v["event"]["snapshot"]["session"]["phase"] == "idle"
            {
                return (v["event"]["snapshot"].clone(), collected);
            }
        }
    }
    panic!("timed out waiting for idle snapshot; got {:?}", collected);
}

#[tokio::test]
async fn compaction_cache_hit_rate_and_model_presets_end_to_end() {
    let recorded_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_for_mock = recorded_bodies.clone();
    let call_num = Arc::new(AtomicUsize::new(0));
    let call_num_for_mock = call_num.clone();

    let mock_ai = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let bodies = recorded_for_mock.clone();
            let counter = call_num_for_mock.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                bodies.lock().unwrap().push(body.clone());

                let is_compaction = body["messages"]
                    .as_array()
                    .map(|arr| {
                        arr.first()
                            .and_then(|m| m["content"].as_str())
                            .map(|s| s.contains("上下文压缩专家"))
                            .unwrap_or(false)
                            || arr
                                .last()
                                .and_then(|m| m["content"].as_str())
                                .map(|s| s.contains("系统上下文压缩指令"))
                                .unwrap_or(false)
                    })
                    .unwrap_or(false);

                let sse = if is_compaction {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"1. 目标：验证压缩与缓存\\n2. 关键约束：保留 SQLite 迁移细节\\n3. 已完成：前两轮对话\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":600,\"completion_tokens\":80}}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else if n == 1 {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"第一轮完成。\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":50,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else if n == 2 {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"第二轮完成，命中缓存。\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1500,\"completion_tokens\":60,\"prompt_tokens_details\":{\"cached_tokens\":950}}}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else if n == 4 {
                    // Simulate context overflow on turn 3 first attempt -> triggers automatic overflow compaction + retry!
                    return Response::builder()
                        .status(400)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            "{\"error\":{\"message\":\"This model's maximum context length is 16000 tokens. However, you requested 20000 tokens.\"}}",
                        ))
                        .unwrap();
                } else {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"压缩后继续回答成功。\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":520,\"completion_tokens\":40,\"prompt_tokens_details\":{\"cached_tokens\":200}}}\n\n",
                        "data: [DONE]\n\n"
                    )
                };

                Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );

    let ai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ai_addr = ai_listener.local_addr().unwrap();
    let ai_server = tokio::spawn(async move {
        axum::serve(ai_listener, mock_ai).await.unwrap();
    });

    let data_dir = tempdir().unwrap();
    let ws_dir = tempdir().unwrap();
    let (store, _) = Store::open(data_dir.path()).unwrap();
    let ws_rec = store.ensure_workspace(ws_dir.path(), Some("e2e-ws")).unwrap();
    let orch = Orchestrator::new(store.clone());

    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let token = "test-secret-token".to_string();
    let state = GatewayState::new(orch, token.clone(), gw_addr.port());
    let router = build_router(state);
    let gw_server = tokio::spawn(async move {
        axum::serve(gw_listener, router).await.unwrap();
    });

    // 1. Verify /api/model-presets returns official catalog & quick presets
    let http = reqwest::Client::new();
    let presets_resp: Value = http
        .get(format!("http://{gw_addr}/api/model-presets"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(presets_resp["presets"].as_array().unwrap().len() >= 15);
    assert!(presets_resp["official"].as_array().unwrap().len() >= 100);

    // Connect compat WS
    let bearer_subproto = format!("wuming.bearer.{}", URL_SAFE_NO_PAD.encode(token.as_bytes()));
    let mut req = format!("ws://{gw_addr}/api/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", bearer_subproto.parse().unwrap());
    let (mut ws, _) = connect_async(req).await.unwrap();

    // Hello
    ws.send(Message::Text(json!({ "type": "hello", "protocolVersion": 1 }).to_string().into()))
        .await
        .unwrap();
    let _ = ws.next().await;

    // 2. Configure custom model with contextMode = "recommended-475k"
    let (cfg_res, _) = ws_rpc(
        &mut ws,
        "r_model_set",
        json!({
            "type": "model.custom.set",
            "config": {
                "provider": "mock-openai",
                "id": "gpt-test",
                "name": "mock-openai/gpt-test",
                "api": "openai-completions",
                "baseUrl": format!("http://{ai_addr}/v1"),
                "apiKey": "sk-mock",
                "contextMode": "recommended-475k",
                "contextWindow": 32768,
                "maxOutputTokens": 4096
            }
        }),
    )
    .await;
    assert_eq!(cfg_res["ok"], true);
    assert_eq!(cfg_res["result"]["model"]["contextWindow"], 475_000);
    assert_eq!(cfg_res["result"]["model"]["maxOutputTokens"], 16_384);

    // Verify model.custom.get returns saved contextMode & resolved limits
    let (get_res, _) = ws_rpc(
        &mut ws,
        "r_model_get",
        json!({
            "type": "model.custom.get",
            "model": { "provider": "mock-openai", "id": "gpt-test" }
        }),
    )
    .await;
    assert_eq!(get_res["ok"], true);
    assert_eq!(get_res["result"]["settings"]["contextMode"], "recommended-475k");
    assert_eq!(get_res["result"]["settings"]["contextWindow"], 475_000);
    assert_eq!(get_res["result"]["settings"]["maxOutputTokens"], 16_384);

    // Verify official mode clamps recommended-1m to Claude Haiku 4.5's 200K ceiling
    let (clamped_res, _) = ws_rpc(
        &mut ws,
        "r_model_clamp",
        json!({
            "type": "model.custom.set",
            "config": {
                "provider": "api.anthropic.com",
                "id": "claude-haiku-4-5",
                "name": "api.anthropic.com/claude-haiku-4-5",
                "api": "anthropic-messages",
                "baseUrl": "https://api.anthropic.com/v1",
                "apiKey": "sk-ant-mock",
                "contextMode": "recommended-1m",
                "contextWindow": 32768,
                "maxOutputTokens": 4096
            }
        }),
    )
    .await;
    assert_eq!(clamped_res["ok"], true);
    assert_eq!(clamped_res["result"]["model"]["contextWindow"], 200_000);
    assert_eq!(clamped_res["result"]["model"]["maxOutputTokens"], 16_384);

    // 3. Create session on mock-openai/gpt-test and run 2 turns to test Cache Hit Rate & Prefix Stability
    let (sess_res, _) = ws_rpc(
        &mut ws,
        "r_sess",
        json!({
            "type": "session.create",
            "workspaceId": ws_rec.id,
            "name": "缓存与压缩端到端测试",
            "model": { "provider": "mock-openai", "id": "gpt-test" },
            "thinkingLevel": "off",
            "sandboxMode": "workspace_write",
            "approvalPolicy": "on_risk"
        }),
    )
    .await;
    let sid = sess_res["result"]["snapshot"]["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    // Brand-new idle session should NOT fabricate fake contextUsage before first turn
    assert!(sess_res["result"]["snapshot"].get("contextUsage").is_none());

    // Turn 1
    let (t1_res, _) = ws_rpc(
        &mut ws,
        "r_turn1",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "第一轮问题：请记住代号 ALPHA-001" }]
        }),
    )
    .await;
    assert_eq!(t1_res["ok"], true);
    let (snap1, _) = wait_for_idle_snapshot(&mut ws).await;
    assert_eq!(snap1["contextUsage"]["basis"], "request");
    assert_eq!(snap1["contextUsage"]["tokens"], 1050); // 1000 input + 50 output
    let reqs1 = snap1["usageRequests"].as_array().unwrap();
    assert_eq!(reqs1.len(), 1);
    assert_eq!(reqs1[0]["cacheDiagnostic"]["change"], "first_observation");
    assert_eq!(reqs1[0]["cacheUsageEvidence"]["read"], "reported");

    // Turn 2 (cache hit!)
    let (t2_res, _) = ws_rpc(
        &mut ws,
        "r_turn2",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "第二轮问题：继续验证缓存命中率" }]
        }),
    )
    .await;
    assert_eq!(t2_res["ok"], true);
    let (snap2, _) = wait_for_idle_snapshot(&mut ws).await;
    // Occupancy MUST reflect single latest request (1500 + 60 = 1560), NOT cumulative session total (2610)!
    assert_eq!(snap2["contextUsage"]["basis"], "request");
    assert_eq!(snap2["contextUsage"]["tokens"], 1560);
    // Session usage must properly normalize uncached input (1000 + 550 = 1550) and cacheRead (950)
    assert_eq!(snap2["usage"]["inputTokens"], 1550);
    assert_eq!(snap2["usage"]["cacheReadTokens"], 950);
    assert_eq!(snap2["usage"]["outputTokens"], 110);
    assert_eq!(snap2["usage"]["totalTokens"], 2610);
    let reqs2 = snap2["usageRequests"].as_array().unwrap();
    assert_eq!(reqs2.len(), 2);
    // System prompt remained byte-identical across turns -> append_only!
    assert_eq!(reqs2[1]["cacheDiagnostic"]["change"], "append_only");
    assert_eq!(reqs2[1]["usage"]["inputTokens"], 550);
    assert_eq!(reqs2[1]["usage"]["cacheReadTokens"], 950);

    // Verify usage.overview includes cacheReadTokens
    let (ov_res, _) = ws_rpc(
        &mut ws,
        "r_overview",
        json!({ "type": "usage.overview", "workspaceId": ws_rec.id, "days": 14 }),
    )
    .await;
    assert_eq!(ov_res["ok"], true);
    assert_eq!(ov_res["result"]["overview"]["total"]["cacheReadTokens"], 950);
    assert_eq!(ov_res["result"]["overview"]["today"]["cacheReadTokens"], 950);

    // 4. Manual compaction with instructions
    let (cmp_res, cmp_evts) = ws_rpc(
        &mut ws,
        "r_compact",
        json!({
            "type": "session.compact",
            "sessionId": sid,
            "instructions": "保留 SQLite 迁移细节"
        }),
    )
    .await;
    assert_eq!(cmp_res["ok"], true);
    assert_eq!(cmp_res["result"]["type"], "session.compacted");
    assert_eq!(cmp_res["result"]["snapshot"]["contextUsage"]["basis"], "compaction");
    let reqs_after_cmp = cmp_res["result"]["snapshot"]["usageRequests"]
        .as_array()
        .unwrap();
    assert!(reqs_after_cmp.iter().any(|r| r["purpose"] == "compaction"));
    // Verify compaction progress events were emitted
    assert!(cmp_evts.iter().any(|e| {
        e["type"] == "progress"
            && e["event"]["type"] == "context.compaction"
            && e["event"]["status"] == "running"
    }));
    // Verify the compaction LLM request reused the conversation prefix (cache-sharing)
    // and appended the user's custom instructions in the compaction prompt message
    {
        let bodies = recorded_bodies.lock().unwrap();
        let cmp_body = bodies.last().unwrap();
        let msgs = cmp_body["messages"].as_array().unwrap();
        assert_eq!(
            msgs[0], bodies[1]["messages"][0],
            "Phase 1 prefix-reuse compaction should keep the system prompt byte-identical"
        );
        let compaction_prompt = msgs.last().and_then(|m| m["content"].as_str()).unwrap();
        assert!(compaction_prompt.contains("保留 SQLite 迁移细节"));
        assert!(cmp_body["messages"].to_string().contains("ALPHA-001"));
    }

    // 5. Turn 3 triggers mock 400 overflow on first attempt -> automatic overflow compaction + retry succeeds!
    // AND verify the request sent to the model includes the compacted summary and does NOT resend raw ALPHA-001!
    let (t3_res, _) = ws_rpc(
        &mut ws,
        "r_turn3",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "第三轮：压缩后继续工作" }]
        }),
    )
    .await;
    assert_eq!(t3_res["ok"], true);
    let (snap3, _) = wait_for_idle_snapshot(&mut ws).await;
    let transcript3 = snap3["transcript"].as_array().unwrap();
    assert!(transcript3.iter().any(|item| {
        item["type"] == "assistant"
            && item["content"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .any(|b| b["text"].as_str().unwrap_or("").contains("压缩后继续回答成功"))
                })
                .unwrap_or(false)
    }));
    {
        let bodies = recorded_bodies.lock().unwrap();
        // The 4th call (first attempt of Turn 3 after manual compaction) MUST already carry
        // the compacted summary and NOT the raw compacted Turn 1 message!
        let turn3_first = &bodies[3];
        let joined = turn3_first["messages"].to_string();
        assert!(joined.contains("上下文压缩摘要"));
        assert!(joined.contains("保留 SQLite 迁移细节"));
        assert!(!joined.contains("第一轮问题：请记住代号 ALPHA-001"));
    }

    gw_server.abort();
    ai_server.abort();
}

#[tokio::test]
async fn multi_round_tool_turn_with_skill_context_preserves_append_only_cache_prefix() {
    let call_num = Arc::new(AtomicUsize::new(0));
    let call_num_for_mock = call_num.clone();
    let seen_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_for_mock = seen_bodies.clone();

    let mock_ai = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let counter = call_num_for_mock.clone();
            let bodies = seen_for_mock.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                bodies.lock().unwrap().push(body);
                let sse = if n == 1 {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_sk_1\",\"function\":{\"name\":\"skill_list\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":20,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else if n == 2 {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"代码审查技能已确认。\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1400,\"completion_tokens\":30,\"prompt_tokens_details\":{\"cached_tokens\":1000}}}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"第二轮继续命中缓存。\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1700,\"completion_tokens\":25,\"prompt_tokens_details\":{\"cached_tokens\":1400}}}\n\n",
                        "data: [DONE]\n\n"
                    )
                };
                Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );

    let ai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ai_addr = ai_listener.local_addr().unwrap();
    let ai_server = tokio::spawn(async move {
        axum::serve(ai_listener, mock_ai).await.unwrap();
    });

    let data_dir = tempdir().unwrap();
    let ws_dir = tempdir().unwrap();
    let (store, _) = Store::open(data_dir.path()).unwrap();
    let ws_rec = store.ensure_workspace(ws_dir.path(), Some("prefix-ws")).unwrap();
    let orch = Orchestrator::new(store.clone());

    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let token = "prefix-secret".to_string();
    let state = GatewayState::new(orch, token.clone(), gw_addr.port());
    let router = build_router(state);
    let gw_server = tokio::spawn(async move {
        axum::serve(gw_listener, router).await.unwrap();
    });

    let bearer_subproto = format!("wuming.bearer.{}", URL_SAFE_NO_PAD.encode(token.as_bytes()));
    let mut req = format!("ws://{gw_addr}/api/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", bearer_subproto.parse().unwrap());
    let (mut ws, _) = connect_async(req).await.unwrap();
    ws.send(Message::Text(json!({ "type": "hello", "protocolVersion": 1 }).to_string().into()))
        .await
        .unwrap();
    let _ = ws.next().await;

    let (cfg_res, _) = ws_rpc(
        &mut ws,
        "r_m",
        json!({
            "type": "model.custom.set",
            "config": {
                "provider": "mock-relay",
                "id": "gpt-prefix",
                "name": "mock-relay/gpt-prefix",
                "api": "openai-completions",
                "baseUrl": format!("http://{ai_addr}/v1"),
                "apiKey": "sk-mock",
                "contextWindow": 128000,
                "maxOutputTokens": 4096
            }
        }),
    )
    .await;
    assert_eq!(cfg_res["ok"], true);

    let (sess_res, _) = ws_rpc(
        &mut ws,
        "r_s",
        json!({
            "type": "session.create",
            "workspaceId": ws_rec.id,
            "name": "前缀稳定测试",
            "model": { "provider": "mock-relay", "id": "gpt-prefix" },
            "thinkingLevel": "off",
            "sandboxMode": "workspace_write",
            "approvalPolicy": "never"
        }),
    )
    .await;
    let sid = sess_res["result"]["snapshot"]["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Turn 1 with explicit skill attached + tool call round -> 2 model requests in same turn
    let (t1, _) = ws_rpc(
        &mut ws,
        "r_t1",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "skills": ["code-review"],
            "content": [{ "type": "text", "text": "请帮我做代码审查" }]
        }),
    )
    .await;
    assert_eq!(t1["ok"], true);
    let (snap1, _) = wait_for_idle_snapshot(&mut ws).await;

    // UI user bubble must stay clean without leaking hidden skill instructions
    let user_bubble = snap1["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["type"] == "user")
        .unwrap();
    assert_eq!(user_bubble["content"][0]["text"], "请帮我做代码审查");

    // Round 0 -> Round 1 MUST be append_only (NOT history_changed!)
    let reqs1 = snap1["usageRequests"].as_array().unwrap();
    assert_eq!(reqs1.len(), 2);
    assert_eq!(reqs1[0]["cacheDiagnostic"]["change"], "first_observation");
    assert_eq!(reqs1[1]["cacheDiagnostic"]["change"], "append_only");
    assert_eq!(reqs1[1]["cacheDiagnostic"]["sharedPrefixMessages"], 1);

    // Turn 2 MUST ALSO remain append_only against Turn 1's user message!
    let (t2, _) = ws_rpc(
        &mut ws,
        "r_t2",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [{ "type": "text", "text": "继续总结审查结论" }]
        }),
    )
    .await;
    assert_eq!(t2["ok"], true);
    let (snap2, _) = wait_for_idle_snapshot(&mut ws).await;
    let reqs2 = snap2["usageRequests"].as_array().unwrap();
    assert_eq!(reqs2.len(), 3);
    assert_eq!(reqs2[2]["cacheDiagnostic"]["change"], "append_only");
    assert_eq!(reqs2[2]["cacheDiagnostic"]["previousMessageCount"], 3);
    assert_eq!(reqs2[2]["cacheDiagnostic"]["sharedPrefixMessages"], 3);
    assert_eq!(reqs2[2]["cacheDiagnostic"]["messageCount"], 5);

    // Verify all 3 requests carried the same sticky prompt_cache_key
    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    for b in bodies.iter() {
        assert_eq!(b["prompt_cache_key"].as_str(), Some(sid.as_str()));
    }

    gw_server.abort();
    ai_server.abort();
}
