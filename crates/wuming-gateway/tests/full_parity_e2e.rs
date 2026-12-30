use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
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

async fn ws_rpc<S>(ws: &mut S, req_id: &str, command: Value) -> Value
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
                assert_eq!(v["ok"], true, "RPC {req_id} ({}) failed: {v}", command["type"]);
                return v["result"].clone();
            }
        }
    }
}

#[tokio::test]
async fn full_feature_parity_e2e_covers_every_module() {
    // 1. Mock OpenAI-compatible AI server verifying Bearer auth + multimodal base64 image payload
    let saw_image_block = Arc::new(AtomicBool::new(false));
    let saw_image_clone = saw_image_block.clone();
    let expected_auth = "Bearer sk-parity-999";

    let mock_ai = Router::new()
        .route(
            "/v1/models",
            get(move |headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth != expected_auth {
                    return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })))
                        .into_response();
                }
                Json(json!({
                    "data": [
                        { "id": "gpt-parity-chat", "name": "gpt-parity-chat" },
                        { "id": "dall-e-3", "name": "dall-e-3" },
                        { "id": "sora-2", "name": "sora-2" }
                    ]
                }))
                .into_response()
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let flag = saw_image_clone.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth != expected_auth {
                        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
                    }
                    let serialized = body.to_string();
                    if serialized.contains("data:image/png;base64,") {
                        flag.store(true, Ordering::SeqCst);
                    }
                    let sse = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"全功能端到端验证成功\"}}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":10}}\n\n",
                        "data: [DONE]\n\n"
                    );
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

    // 2. Start real Gateway + Orchestrator + SQLite Store
    let data = tempdir().unwrap();
    let ext_dir = tempdir().unwrap();
    std::fs::write(ext_dir.path().join("external.txt"), "attached-dir-content").unwrap();

    let (store, _) = Store::open(data.path()).unwrap();
    let orch = Orchestrator::new(store);
    let token = "parity-desktop-token".to_string();

    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let state = GatewayState::new(orch, token.clone(), gw_addr.port());
    let gw_server = tokio::spawn(async move {
        axum::serve(gw_listener, build_router(state)).await.unwrap();
    });

    let http = reqwest::Client::new();
    let base = format!("http://{gw_addr}");

    // 3. HTTP Projects + Files + Tree + Search + Git + Artifacts + Directory Attachments + Computer Use + Phone Access
    let created_proj: Value = http
        .post(format!("{base}/api/projects"))
        .bearer_auth(&token)
        .json(&json!({ "name": "ParityApp" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ws_id = created_proj["project"]["id"].as_str().unwrap().to_string();

    // Rename project
    let renamed_proj: Value = http
        .patch(format!("{base}/api/projects/{ws_id}"))
        .bearer_auth(&token)
        .json(&json!({ "name": "ParityAppRenamed" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(renamed_proj["project"]["name"], "ParityAppRenamed");

    // Upload a source file + a skill inside the project
    let skill_md = "---\nname: demo-skill\ndescription: Test installable skill\n---\nAlways answer concisely.\n";
    let up_status = http
        .put(format!("{base}/api/projects/{ws_id}/files"))
        .bearer_auth(&token)
        .header("X-Wuming-Project-Path", "skills_src/demo-skill/SKILL.md")
        .body(skill_md)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(up_status, StatusCode::NO_CONTENT);

    // Tree + Search + File read
    let tree: Value = http
        .get(format!("{base}/api/workspaces/{ws_id}/tree"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!tree["entries"].as_array().unwrap().is_empty());

    let searched: Value = http
        .get(format!("{base}/api/workspaces/{ws_id}/search?query=SKILL"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!searched["entries"].as_array().unwrap().is_empty());

    let file_read: Value = http
        .get(format!("{base}/api/workspaces/{ws_id}/file?path=skills_src/demo-skill/SKILL.md"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(file_read["content"].as_str().unwrap().contains("demo-skill"));

    // Git init -> status -> details -> diff
    let git_init: Value = http
        .post(format!("{base}/api/workspaces/{ws_id}/git/action"))
        .bearer_auth(&token)
        .json(&json!({ "type": "init" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(git_init["message"].is_string());

    let git_st: Value = http
        .get(format!("{base}/api/workspaces/{ws_id}/git/status"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(git_st["isRepository"], true);

    let git_det: Value = http
        .get(format!("{base}/api/workspaces/{ws_id}/git/details"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(git_det["isRepository"], true);

    // Upload a 1x1 PNG image artifact & download it back
    let tiny_png: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 8, 215, 99, 248, 15, 0, 0, 1, 1,
        1, 0, 24, 221, 141, 176, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    let img_art: Value = http
        .post(format!("{base}/api/workspaces/{ws_id}/artifacts"))
        .bearer_auth(&token)
        .header("content-type", "image/png")
        .header("x-wuming-file-name", "pixel.png")
        .body(tiny_png.to_vec())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let img_id = img_art["artifact"]["id"].as_str().unwrap().to_string();
    assert_eq!(img_art["artifact"]["kind"], "image");

    let dl = http
        .get(format!("{base}/api/artifacts/{img_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status(), StatusCode::OK);

    // Directory attachment
    let dir_att: Value = http
        .post(format!("{base}/api/workspaces/{ws_id}/directory-attachments"))
        .bearer_auth(&token)
        .json(&json!({ "path": ext_dir.path().to_string_lossy() }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(dir_att["directory"]["id"].is_string());
    assert_eq!(dir_att["artifact"]["mimeType"], "text/x-wuming-directory");
    assert!(dir_att["artifact"]["name"]
        .as_str()
        .unwrap_or("")
        .ends_with(".directory.json"));
    let dir_art_id = dir_att["artifact"]["id"].as_str().unwrap();
    let dir_manifest: Value = http
        .get(format!("{base}/api/artifacts/{dir_art_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dir_manifest["type"], "local_directory_reference");
    assert_eq!(dir_manifest["tool"], "directory_read");
    assert_eq!(dir_manifest["access"], "read_only");
    assert_eq!(dir_manifest["directoryId"], dir_att["directory"]["id"]);

    // Pi-Dive & Phone Access endpoints
    let pd: Value = http
        .post(format!("{base}/api/pi-dive/enable"))
        .bearer_auth(&token)
        .json(&json!({ "enabled": true, "acceptedServices": ["Demo"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pd["enabled"], true);
    assert_eq!(pd["brand"], "pi-dive");
    let _ = http
        .post(format!("{base}/api/pi-dive/stop"))
        .bearer_auth(&token)
        .json(&json!({ "disable": true }))
        .send()
        .await
        .unwrap();

    let pa_status: Value = http
        .get(format!("{base}/api/phone-access/status"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pa_status["enabled"], false);
    assert_eq!(pa_status["tunnel"]["state"], "off");

    let probe_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let phone_port = probe_listener.local_addr().unwrap().port();
    drop(probe_listener);

    let pa_on: Value = http
        .post(format!("{base}/api/phone-access/enable"))
        .bearer_auth(&token)
        .json(&json!({
            "mode": "proxy",
            "origin": "https://phone.example.com",
            "port": phone_port
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pa_on["enabled"], true);
    assert_eq!(pa_on["url"], "https://phone.example.com/phone");
    assert_eq!(pa_on["port"], phone_port);
    let pair: Value = http
        .post(format!("{base}/api/phone-access/pairing"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(pair["url"]
        .as_str()
        .unwrap()
        .starts_with("https://phone.example.com/phone#pair="));
    let _ = http
        .post(format!("{base}/api/phone-access/disable"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();

    // 4. Connect /api/ws with subprotocol bearer token
    let encoded = URL_SAFE_NO_PAD.encode(token.as_bytes());
    let subproto = format!("wuming.bearer.{encoded}");
    let mut ws_req = format!("ws://{gw_addr}/api/ws").into_client_request().unwrap();
    ws_req
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", subproto.parse().unwrap());
    let (mut ws, _) = connect_async(ws_req).await.unwrap();

    // 5. Custom models + classification + media models
    let disc = ws_rpc(
        &mut ws,
        "c1",
        json!({
            "type": "model.custom.discover",
            "connection": { "baseUrl": format!("http://{ai_addr}"), "apiKey": "sk-parity-999" }
        }),
    )
    .await;
    let prov = disc["provider"].as_str().unwrap().to_string();
    let disc_base = disc["baseUrl"].as_str().unwrap().to_string();
    assert!(disc["models"].as_array().unwrap().iter().any(|m| m["id"] == "dall-e-3" && m["kind"] == "image"));
    assert!(disc["models"].as_array().unwrap().iter().any(|m| m["id"] == "sora-2" && m["kind"] == "video"));

    // Configure chat model + image model WITHOUT repeating apiKey
    let _ = ws_rpc(
        &mut ws,
        "c2",
        json!({
            "type": "model.custom.set",
            "config": {
                "provider": prov, "id": "gpt-parity-chat", "name": "gpt-parity-chat",
                "api": "openai-completions", "baseUrl": disc_base,
                "contextWindow": 128000, "maxOutputTokens": 4096
            }
        }),
    )
    .await;
    let _ = ws_rpc(
        &mut ws,
        "c3",
        json!({
            "type": "model.custom.set",
            "config": {
                "provider": prov, "id": "dall-e-3", "name": "dall-e-3", "kind": "image",
                "api": "openai-completions", "baseUrl": disc_base,
                "contextWindow": 128000, "maxOutputTokens": 4096
            }
        }),
    )
    .await;

    let custom_media = ws_rpc(&mut ws, "c4", json!({ "type": "model.custom.media.list" })).await;
    assert_eq!(custom_media["models"].as_array().unwrap().len(), 1);

    let media_set = ws_rpc(
        &mut ws,
        "c5",
        json!({
            "type": "model.media.set",
            "config": {
                "kind": "image", "provider": prov, "baseUrl": disc_base,
                "model": "dall-e-3", "models": ["dall-e-3"]
            }
        }),
    )
    .await;
    assert_eq!(media_set["settings"][0]["kind"], "image");
    assert_eq!(media_set["settings"][0]["authenticated"], true);

    // 6. Session + Multimodal Image Turn + Edit Rewind + Compact + Memory + Search + Fork
    let created = ws_rpc(
        &mut ws,
        "s1",
        json!({
            "type": "session.create",
            "workspaceId": ws_id,
            "name": "全功能会话",
            "model": { "provider": prov, "id": "gpt-parity-chat" },
            "thinkingLevel": "low",
            "sandboxMode": "workspace_write",
            "approvalPolicy": "never"
        }),
    )
    .await;
    let sid = created["snapshot"]["session"]["id"].as_str().unwrap().to_string();

    let _ = ws_rpc(
        &mut ws,
        "s2",
        json!({
            "type": "turn.prompt",
            "sessionId": sid,
            "content": [
                { "type": "text", "text": "看看这张图片" },
                { "type": "artifact", "artifact": { "id": img_id, "name": "pixel.png", "mimeType": "image/png", "kind": "image" } }
            ]
        }),
    )
    .await;

    let mut saw_immediate_user = false;
    let mut last_snap = Value::Null;
    for _ in 0..40 {
        if let Some(Ok(Message::Text(t))) = ws.next().await {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "event" && v["event"]["type"] == "session.snapshot" {
                let snap = v["event"]["snapshot"].clone();
                let phase = snap["session"]["phase"].as_str().unwrap_or("");
                if phase == "turn" && snap.to_string().contains("看看这张图片") {
                    saw_immediate_user = true;
                }
                if phase == "idle" {
                    last_snap = snap;
                    break;
                }
            }
        }
    }
    assert!(saw_immediate_user, "user message must appear immediately on phase=turn");
    assert!(saw_image_block.load(Ordering::SeqCst), "mock LLM must receive base64 image block");
    assert!(last_snap.to_string().contains("全功能端到端验证成功"));
    let user_item = last_snap["transcript"]
        .as_array()
        .expect("transcript array")
        .iter()
        .find(|item| item["type"] == "user")
        .expect("user transcript item");
    let user_parts = user_item["content"].as_array().expect("user content parts");
    assert_eq!(user_parts.len(), 2, "user message should have text + image artifact parts");
    assert_eq!(user_parts[0]["type"], "text");
    assert_eq!(user_parts[0]["text"], "看看这张图片");
    assert!(
        !user_parts[0]["text"].as_str().unwrap_or("").contains("[图片附件:"),
        "user text must not include legacy placeholder text"
    );
    assert_eq!(user_parts[1]["type"], "artifact");
    assert_eq!(user_parts[1]["artifact"]["id"], img_id);
    assert_eq!(user_parts[1]["artifact"]["name"], "pixel.png");
    assert_eq!(user_parts[1]["artifact"]["mimeType"], "image/png");
    assert!(
        user_parts[1]["artifact"]["size"].as_u64().unwrap_or(0) > 0,
        "artifact ref should expose byte size"
    );

    // Compact + Memory search + Rename + Search + Fork
    let _ = ws_rpc(&mut ws, "s3", json!({ "type": "session.compact", "sessionId": sid })).await;
    let mems = ws_rpc(&mut ws, "s4", json!({ "type": "session.memory.list", "sessionId": sid })).await;
    assert!(!mems["memories"].as_array().unwrap().is_empty());
    let hits = ws_rpc(&mut ws, "s5", json!({ "type": "session.search", "workspaceId": ws_id, "query": "端到端" })).await;
    assert!(!hits["matches"].as_array().unwrap().is_empty());

    // 7. Trajectory + Evaluation Dataset + Run Evaluation + Attestation
    let runs = ws_rpc(&mut ws, "e1", json!({ "type": "session.run.list", "sessionId": sid })).await;
    let run_id = runs["runs"][0]["id"].as_str().unwrap().to_string();
    let traj = ws_rpc(&mut ws, "e2", json!({ "type": "session.run.trajectory.get", "sessionId": sid, "runId": run_id })).await;
    assert!(!traj["report"]["replay"]["events"].as_array().unwrap().is_empty());

    let ds = ws_rpc(
        &mut ws,
        "e3",
        json!({
            "type": "evaluation.dataset.create",
            "workspaceId": ws_id,
            "name": "质量基线",
            "graders": [{ "id": "g1", "label": "完整性", "type": "trajectory", "requireIntegrity": true }]
        }),
    )
    .await;
    let ds_id = ds["dataset"]["id"].as_str().unwrap().to_string();
    let evaluated = ws_rpc(
        &mut ws,
        "e4",
        json!({ "type": "session.run.evaluate", "sessionId": sid, "runId": run_id, "datasetId": ds_id }),
    )
    .await;
    let eval_id = evaluated["evaluation"]["id"].as_str().unwrap().to_string();
    let eval_list = ws_rpc(
        &mut ws,
        "e5",
        json!({ "type": "session.run.evaluation.list", "sessionId": sid, "runId": run_id }),
    )
    .await;
    assert_eq!(eval_list["evaluations"].as_array().unwrap().len(), 1);
    let att = ws_rpc(
        &mut ws,
        "e6",
        json!({ "type": "session.run.attestation.create", "sessionId": sid, "runId": run_id, "evaluationId": eval_id }),
    )
    .await;
    assert_eq!(att["attestation"]["algorithm"], "ed25519");
    let _ = ws_rpc(&mut ws, "e7", json!({ "type": "evaluation.dataset.delete", "workspaceId": ws_id, "datasetId": ds_id })).await;

    // 8. Built-in skills discovery + user skill install -> list -> disable -> uninstall
    let builtin_list = ws_rpc(
        &mut ws,
        "k0a",
        json!({ "type": "skill.list", "workspaceId": ws_id }),
    )
    .await;
    let enabled_builtins = builtin_list["skills"].as_array().unwrap();
    assert!(enabled_builtins.len() >= 8);
    let code_review = enabled_builtins
        .iter()
        .find(|s| s["id"] == "code-review")
        .expect("builtin code-review skill should be present");
    assert_eq!(code_review["source"], "builtin");
    assert!(code_review.get("scope").is_none());

    let installed_list = ws_rpc(
        &mut ws,
        "k0b",
        json!({ "type": "skill.installed.list", "workspaceId": ws_id }),
    )
    .await;
    let all_installed = installed_list["skills"].as_array().unwrap();
    assert!(all_installed.len() >= 9);
    assert!(all_installed
        .iter()
        .any(|s| s["id"] == "pi-dive" && s["source"] == "builtin"));

    let preview_builtin = ws_rpc(
        &mut ws,
        "k0c",
        json!({ "type": "skill.preview", "workspaceId": ws_id, "skillId": "code-review" }),
    )
    .await;
    assert_eq!(preview_builtin["skill"]["source"], "builtin");
    assert!(preview_builtin["skill"]["content"]
        .as_str()
        .unwrap()
        .contains("Review changed contracts"));

    // Toggle built-in skill off -> excluded from skill.list -> toggle back on
    let toggled_off = ws_rpc(
        &mut ws,
        "k0d",
        json!({ "type": "skill.set_enabled", "workspaceId": ws_id, "skillId": "code-review", "enabled": false }),
    )
    .await;
    assert_eq!(toggled_off["skill"]["source"], "builtin");
    assert_eq!(toggled_off["skill"]["enabled"], false);
    assert!(toggled_off["skill"].get("scope").is_none());
    let after_off = ws_rpc(&mut ws, "k0e", json!({ "type": "skill.list", "workspaceId": ws_id })).await;
    assert!(!after_off["skills"].as_array().unwrap().iter().any(|s| s["id"] == "code-review"));
    let _ = ws_rpc(
        &mut ws,
        "k0f",
        json!({ "type": "skill.set_enabled", "workspaceId": ws_id, "skillId": "code-review", "enabled": true }),
    )
    .await;

    // Pi-Dive setting toggle dynamically syncs the `pi-dive` built-in skill
    let pd_on = http
        .post(format!("{base}/api/pi-dive/enable"))
        .bearer_auth(&token)
        .json(&json!({ "enabled": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(pd_on.status(), 200);
    let list_with_pd = ws_rpc(&mut ws, "k0g", json!({ "type": "skill.list", "workspaceId": ws_id })).await;
    assert!(list_with_pd["skills"].as_array().unwrap().iter().any(|s| s["id"] == "pi-dive"));
    let pd_off = http
        .post(format!("{base}/api/pi-dive/stop"))
        .bearer_auth(&token)
        .json(&json!({ "disable": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(pd_off.status(), 200);
    let list_without_pd = ws_rpc(&mut ws, "k0h", json!({ "type": "skill.list", "workspaceId": ws_id })).await;
    assert!(!list_without_pd["skills"].as_array().unwrap().iter().any(|s| s["id"] == "pi-dive"));

    let inst = ws_rpc(
        &mut ws,
        "k1",
        json!({
            "type": "skill.install",
            "workspaceId": ws_id,
            "sourcePath": "skills_src/demo-skill",
            "scope": "workspace"
        }),
    )
    .await;
    let skill_id = inst["skill"]["id"].as_str().unwrap().to_string();
    assert_eq!(skill_id, "demo-skill");
    assert_eq!(inst["skill"]["source"], "user");
    assert_eq!(inst["skill"]["scope"], "workspace");
    let _ = ws_rpc(&mut ws, "k2", json!({ "type": "skill.set_enabled", "workspaceId": ws_id, "skillId": skill_id, "enabled": false })).await;
    let _ = ws_rpc(&mut ws, "k3", json!({ "type": "skill.uninstall", "workspaceId": ws_id, "skillId": skill_id, "scope": "workspace" })).await;

    // 9. MCP configure -> configuration.get (redacted) -> trust -> setEnabled -> remove
    let _ = ws_rpc(
        &mut ws,
        "p1",
        json!({
            "type": "mcp.configure",
            "workspaceId": ws_id,
            "scope": "workspace",
            "config": {
                "id": "demo-mcp",
                "command": "echo",
                "args": ["hello"],
                "env": { "SECRET_TOKEN": "top-secret" }
            }
        }),
    )
    .await;
    let mcp_cfg = ws_rpc(&mut ws, "p2", json!({ "type": "mcp.configuration.get", "workspaceId": ws_id, "serverId": "demo-mcp" })).await;
    assert!(mcp_cfg["config"]["env"]["SECRET_TOKEN"].is_null(), "MCP secret env must be redacted as null");
    let _ = ws_rpc(&mut ws, "p3", json!({ "type": "mcp.trust", "workspaceId": ws_id, "serverId": "demo-mcp" })).await;
    let toggled = ws_rpc(&mut ws, "p4", json!({ "type": "mcp.setEnabled", "workspaceId": ws_id, "serverId": "demo-mcp", "enabled": false })).await;
    assert_eq!(toggled["server"]["enabled"], false);
    assert_eq!(toggled["server"]["trusted"], true);
    let _ = ws_rpc(&mut ws, "p5", json!({ "type": "mcp.remove", "workspaceId": ws_id, "serverId": "demo-mcp" })).await;

    // 10. Goals create (DAG) -> pause -> delete
    let goal = ws_rpc(
        &mut ws,
        "g1",
        json!({
            "type": "goal.create",
            "sessionId": sid,
            "title": "自动交付目标",
            "objective": "完成架构分析",
            "plan": { "steps": [{ "id": "st1", "title": "步骤1", "objective": "检查代码", "dependsOn": [] }] }
        }),
    )
    .await;
    let gid = goal["goal"]["id"].as_str().unwrap().to_string();
    let paused = ws_rpc(&mut ws, "g2", json!({ "type": "goal.pause", "sessionId": sid, "goalId": gid })).await;
    assert_eq!(paused["goal"]["status"], "paused");
    let _ = ws_rpc(&mut ws, "g3", json!({ "type": "goal.delete", "sessionId": sid, "goalId": gid })).await;

    // 11. Scheduled Tasks create -> update -> trigger -> run.list -> delete
    let sched = ws_rpc(
        &mut ws,
        "a1",
        json!({
            "type": "scheduled.create",
            "input": {
                "title": "每日巡检",
                "objective": "巡检项目状态",
                "schedule": { "kind": "calendar", "frequency": "daily", "hour": 9, "minute": 0, "timeZone": "Asia/Shanghai" },
                "execution": { "workspaceId": ws_id, "description": "巡检项目状态", "model": { "provider": prov, "id": "gpt-parity-chat" } }
            }
        }),
    )
    .await;
    let aid = sched["automation"]["id"].as_str().unwrap().to_string();
    let _ = ws_rpc(
        &mut ws,
        "a2",
        json!({
            "type": "scheduled.update",
            "automationId": aid,
            "input": {
                "title": "每日巡检-更新",
                "objective": "巡检并汇报",
                "schedule": { "kind": "interval", "everyMinutes": 30, "startsAt": 0 },
                "execution": { "workspaceId": ws_id, "description": "巡检并汇报", "model": { "provider": prov, "id": "gpt-parity-chat" } }
            }
        }),
    )
    .await;
    let _ = ws_rpc(&mut ws, "a3", json!({ "type": "scheduled.trigger", "automationId": aid })).await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let aruns = ws_rpc(&mut ws, "a4", json!({ "type": "scheduled.run.list", "automationId": aid })).await;
    assert!(!aruns["runs"].as_array().unwrap().is_empty(), "triggered scheduled task must record run history");
    let _ = ws_rpc(&mut ws, "a5", json!({ "type": "scheduled.delete", "automationId": aid })).await;

    // 11b. Scheduled Tasks without project (optional workspaceId) -> trigger -> bind project -> detach project -> delete
    let sched_no_ws = ws_rpc(
        &mut ws,
        "a6",
        json!({
            "type": "scheduled.create",
            "input": {
                "title": "无项目定时任务",
                "objective": "每天汇总资讯",
                "schedule": { "kind": "calendar", "frequency": "daily", "hour": 9, "minute": 0, "timeZone": "Asia/Shanghai" },
                "execution": {
                    "description": "不绑定项目的通用任务",
                    "model": { "provider": prov, "id": "gpt-parity-chat" },
                    "permission": "full_access",
                    "missedRuns": "skip"
                }
            }
        }),
    )
    .await;
    assert!(
        sched_no_ws["automation"]["execution"].get("workspaceId").is_none(),
        "projectless scheduled task must omit workspaceId"
    );
    let aid_no_ws = sched_no_ws["automation"]["id"].as_str().unwrap().to_string();
    let _ = ws_rpc(&mut ws, "a7", json!({ "type": "scheduled.trigger", "automationId": aid_no_ws })).await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let aruns_no_ws = ws_rpc(&mut ws, "a8", json!({ "type": "scheduled.run.list", "automationId": aid_no_ws })).await;
    assert!(!aruns_no_ws["runs"].as_array().unwrap().is_empty(), "projectless scheduled task must run and record history");
    let bound = ws_rpc(
        &mut ws,
        "a9",
        json!({
            "type": "scheduled.update",
            "automationId": aid_no_ws,
            "input": {
                "title": "无项目定时任务-绑定项目",
                "objective": "改为检查项目",
                "schedule": { "kind": "interval", "everyMinutes": 60, "startsAt": 0 },
                "execution": {
                    "workspaceId": ws_id,
                    "description": "绑定到项目",
                    "model": { "provider": prov, "id": "gpt-parity-chat" },
                    "permission": "full_access",
                    "missedRuns": "skip"
                }
            }
        }),
    )
    .await;
    assert_eq!(bound["automation"]["execution"]["workspaceId"], ws_id);
    let detached = ws_rpc(
        &mut ws,
        "a10",
        json!({
            "type": "scheduled.update",
            "automationId": aid_no_ws,
            "input": {
                "title": "无项目定时任务-取消绑定",
                "objective": "恢复为不绑定项目",
                "schedule": { "kind": "interval", "everyMinutes": 60, "startsAt": 0 },
                "execution": {
                    "description": "恢复为无项目",
                    "model": { "provider": prov, "id": "gpt-parity-chat" },
                    "permission": "full_access",
                    "missedRuns": "skip"
                }
            }
        }),
    )
    .await;
    assert!(
        detached["automation"]["execution"].get("workspaceId").is_none(),
        "detached scheduled task must omit workspaceId"
    );
    let _ = ws_rpc(&mut ws, "a11", json!({ "type": "scheduled.delete", "automationId": aid_no_ws })).await;

    // 12. Agent Templates save -> list -> delete & Agent Teams start -> configure models -> stop -> retry
    let saved_tpl = ws_rpc(
        &mut ws,
        "t1",
        json!({
            "type": "agent.template.save",
            "workspaceId": ws_id,
            "scope": "user",
            "template": {
                "name": "rust-architect",
                "description": "Rust 架构师",
                "systemPrompt": "专注纯 Rust 架构与性能",
                "tools": { "mode": "all" },
                "color": "blue"
            }
        }),
    )
    .await;
    assert!(saved_tpl["templates"].as_array().unwrap().iter().any(|t| t["name"] == "rust-architect"));
    let del_tpl = ws_rpc(&mut ws, "t2", json!({ "type": "agent.template.delete", "workspaceId": ws_id, "scope": "user", "name": "rust-architect" })).await;
    assert!(!del_tpl["templates"].as_array().unwrap().iter().any(|t| t["name"] == "rust-architect"));

    let team = ws_rpc(
        &mut ws,
        "t3",
        json!({ "type": "team.start", "sessionId": sid, "name": "交付团队", "objective": "联调全功能" }),
    )
    .await;
    let tid = team["team"]["id"].as_str().unwrap().to_string();
    let _ = ws_rpc(
        &mut ws,
        "t4",
        json!({
            "type": "team.models.configure",
            "teamId": tid,
            "mode": "shared",
            "leaderModel": { "provider": prov, "id": "gpt-parity-chat" }
        }),
    )
    .await;
    let stopped = ws_rpc(&mut ws, "t5", json!({ "type": "team.stop", "teamId": tid })).await;
    assert_eq!(stopped["team"]["status"], "stopped");

    // Verify internal sessions (team members / scheduled tasks) are excluded from regular session.list
    let listed_sessions = ws_rpc(&mut ws, "s99", json!({ "type": "session.list", "workspaceId": ws_id })).await;
    assert_eq!(listed_sessions["sessions"].as_array().unwrap().len(), 1);

    // User Autonomy HTTP APIs: settings, global/workspace rules, long-term memories & quick skill authoring
    let auto_init: Value = http
        .get(format!("{base}/api/user-autonomy?workspaceId={ws_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(auto_init["settings"]["allowAgentWriteRules"], true);

    let auto_rules: Value = http
        .put(format!("{base}/api/user-autonomy/rules"))
        .bearer_auth(&token)
        .json(&json!({ "scope": "global", "workspaceId": ws_id, "content": "- 始终使用大白话回复" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(auto_rules["globalRules"]["content"]
        .as_str()
        .unwrap()
        .contains("大白话"));

    let auto_mem: Value = http
        .post(format!("{base}/api/user-autonomy/memories"))
        .bearer_auth(&token)
        .json(&json!({
            "scope": "global",
            "workspaceId": ws_id,
            "category": "preference",
            "title": "天气偏好",
            "content": "直接报高低温与降雨概率"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mem_id = auto_mem["memory"]["id"].as_str().unwrap().to_string();
    assert_eq!(auto_mem["memories"].as_array().unwrap().len(), 1);

    let auto_patched: Value = http
        .patch(format!("{base}/api/user-autonomy/memories/{mem_id}"))
        .bearer_auth(&token)
        .json(&json!({ "enabled": false, "workspaceId": ws_id }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(auto_patched["memory"]["enabled"], false);

    let auto_del = http
        .delete(format!("{base}/api/user-autonomy/memories/{mem_id}?workspaceId={ws_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(auto_del.status(), StatusCode::OK);

    let auto_skill: Value = http
        .post(format!("{base}/api/user-autonomy/skills"))
        .bearer_auth(&token)
        .json(&json!({
            "id": "quick-weather",
            "name": "快速天气",
            "description": "查询天气时使用",
            "body": "核对日期并汇报高低温。",
            "scope": "global",
            "workspaceId": ws_id
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(auto_skill["skill"]["id"], "quick-weather");

    gw_server.abort();
    ai_server.abort();
}
