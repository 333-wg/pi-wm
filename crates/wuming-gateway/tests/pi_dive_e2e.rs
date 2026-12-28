use serde_json::{json, Value};
use std::net::SocketAddr;
use tempfile::TempDir;
use tokio::net::TcpListener;
use wuming_gateway::{build_router, generate_auth_token, GatewayState};
use wuming_orchestrator::Orchestrator;
use wuming_store::Store;

#[tokio::test]
async fn pi_dive_full_http_mcp_safety_and_lifecycle_e2e() {
    let dir = TempDir::new().unwrap();
    let (store, _) = Store::open(dir.path()).unwrap();
    let orch = Orchestrator::new(store);
    let token = generate_auth_token();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let state = GatewayState::new(orch, token.clone(), addr.port());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, build_router(state)).await;
    });

    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // 1. Status & Doctor
    let st: Value = http
        .get(format!("{base}/api/pi-dive"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["brand"], "pi-dive");
    assert_eq!(st["enabled"], false);
    assert_eq!(st["supported"], true);

    let doc: Value = http
        .get(format!("{base}/api/pi-dive/doctor"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(doc["nativeSupported"], true);

    // 2. Drive mode must be refused without explicit allowDriveMode opt-in
    let deny_drive = http
        .patch(format!("{base}/api/pi-dive/settings"))
        .bearer_auth(&token)
        .json(&json!({ "mode": "drive" }))
        .send()
        .await
        .unwrap();
    assert_eq!(deny_drive.status(), 400);

    // 3. Enable with consent + allow drive + switch modes
    let enabled: Value = http
        .post(format!("{base}/api/pi-dive/enable"))
        .bearer_auth(&token)
        .json(&json!({ "enabled": true, "acceptedServices": ["Demo"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(enabled["enabled"], true);

    let with_drive: Value = http
        .patch(format!("{base}/api/pi-dive/settings"))
        .bearer_auth(&token)
        .json(&json!({ "allowDriveMode": true, "mode": "guide" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(with_drive["settings"]["mode"], "guide");

    // 4. Guide mode draws on overlay and strictly refuses acting commands
    let act_guide: Value = http
        .post(format!("{base}/api/pi-dive/act"))
        .bearer_auth(&token)
        .json(&json!({ "mode": "guide", "lines": ["click 120 120"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(act_guide["results"][0].as_str().unwrap().starts_with("denied:"));

    let draw_guide: Value = http
        .post(format!("{base}/api/pi-dive/act"))
        .bearer_auth(&token)
        .json(&json!({ "mode": "guide", "lines": ["circle 180 180 30 color=orange"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(draw_guide["results"][0].as_str().unwrap().starts_with("overlay:"));

    // Clear overlay drawings
    let cleared: Value = http
        .post(format!("{base}/api/pi-dive/overlay/clear"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cleared["cleared"], true);

    // 5. Demo dry-run task executes cleanly without API key
    let started: Value = http
        .post(format!("{base}/api/pi-dive/tasks"))
        .bearer_auth(&token)
        .json(&json!({ "text": "scroll down", "mode": "dry-run", "provider": "fake:demo" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tid = started["task"]["id"].as_u64().unwrap();
    assert!(tid >= 1);
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    let tasks: Value = http
        .get(format!("{base}/api/pi-dive/tasks"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(tasks["tasks"].as_array().unwrap().iter().any(|t| t["id"] == tid));

    // 6. Per-app Notes & Saved Routines CRUD
    let notes: Value = http
        .post(format!("{base}/api/pi-dive/notes"))
        .bearer_auth(&token)
        .json(&json!({ "app": "Mail", "note": "Sign with Best" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(notes["appNotes"]["apps"]["Mail"][0], "Sign with Best");

    let routines: Value = http
        .post(format!("{base}/api/pi-dive/routines"))
        .bearer_auth(&token)
        .json(&json!({
            "name": "open-inbox",
            "request": "Open inbox",
            "target": "Mail",
            "steps": [{ "action": "press", "role": "button", "label": "Inbox" }],
            "createdAt": 1
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(routines["routines"].as_array().unwrap().len(), 1);

    // 7. Built-in MCP Streamable HTTP endpoint lists all 9 pi_dive_* tools
    let mcp_list: Value = http
        .post(format!("{base}/api/pi-dive/mcp"))
        .bearer_auth(&token)
        .json(&json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mcp_list["result"]["tools"].as_array().unwrap().len(), 9);

    // 8. Legacy /api/computer-use endpoint is completely gone (404)
    let legacy = http
        .get(format!("{base}/api/computer-use"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(legacy.status(), 404);

    // 9. Emergency stop & disable must immediately wipe overlay state & shapes
    let _ = http
        .post(format!("{base}/api/pi-dive/act"))
        .bearer_auth(&token)
        .json(&json!({ "mode": "guide", "lines": ["circle 180 180 30 color=orange"] }))
        .send()
        .await
        .unwrap();

    let stopped: Value = http
        .post(format!("{base}/api/pi-dive/stop"))
        .bearer_auth(&token)
        .json(&json!({ "disable": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stopped["enabled"], false);
    assert_eq!(stopped["visualState"], "idle");
    assert_eq!(stopped["overlay"]["shapes"].as_array().unwrap().len(), 0);
    assert!(stopped["overlay"]["answerCard"].is_null());
    assert!(stopped["imageModel"].is_object());

    // 10. Design-image endpoint validates empty prompt cleanly
    let bad_design = http
        .post(format!("{base}/api/pi-dive/design-image"))
        .bearer_auth(&token)
        .json(&json!({ "prompt": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_design.status(), 400);

    server.abort();
}
