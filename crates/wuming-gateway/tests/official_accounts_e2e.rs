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
use wuming_protocol::{OfficialCredential, OFFICIAL_PROVIDER_DEEPSEEK};
use wuming_store::Store;

async fn ws_rpc(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    req_id: &str,
    command: Value,
) -> Value {
    ws.send(Message::Text(
        json!({
            "type": "request",
            "requestId": req_id,
            "command": command
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        let raw = match ws.next().await.unwrap().unwrap() {
            Message::Text(t) => t,
            _ => continue,
        };
        let val: Value = serde_json::from_str(&raw).unwrap();
        if val["type"] == "response" && val["requestId"] == req_id {
            return val;
        }
    }
}

#[tokio::test]
async fn official_accounts_encrypted_storage_ws_lifecycle_and_model_selection() {
    let data = tempdir().unwrap();
    let ws_dir = tempdir().unwrap();

    // 1. Verify encrypted persistence across reopen and no plaintext secret on disk
    let secret_token = "dsh_super_secret_token_987654321";
    {
        let (store, _) = Store::open(data.path()).unwrap();
        store
            .save_official_credential(
                OFFICIAL_PROVIDER_DEEPSEEK,
                &OfficialCredential {
                    access: secret_token.into(),
                    refresh: "not-applicable".into(),
                    expires_at: 9_007_199_254_740_991,
                    account_id: None,
                },
            )
            .unwrap();
    }
    let db_bytes = std::fs::read(data.path().join("wuming-rust.db")).unwrap();
    assert!(
        !db_bytes
            .windows(secret_token.len())
            .any(|w| w == secret_token.as_bytes()),
        "plaintext official token must never appear in sqlite file"
    );

    // 2. Reopen store and start compat WS gateway
    let (store, _) = Store::open(data.path()).unwrap();
    let ws_rec = store.ensure_workspace(ws_dir.path(), Some("official-proj")).unwrap();
    let orch = Orchestrator::new(store);
    let token = "desktop-secret-token".to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = GatewayState::new(orch, token.clone(), addr.port());
    let server = tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });

    let encoded = URL_SAFE_NO_PAD.encode(token.as_bytes());
    let mut req = format!("ws://{addr}/api/ws").into_client_request().unwrap();
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        format!("wuming.bearer.{encoded}").parse().unwrap(),
    );
    let (mut ws, _) = connect_async(req).await.unwrap();
    ws.send(Message::Text(
        json!({
            "type": "hello",
            "protocolVersion": 1,
            "clientId": "test-client",
            "capabilities": ["model.official"]
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let _ = ws.next().await.unwrap().unwrap();

    // 3. model.official.list shows DeepSeek logged in with 2 models, others not logged in
    let res = ws_rpc(&mut ws, "r1", json!({ "type": "model.official.list" })).await;
    assert_eq!(res["ok"], true);
    let accounts = res["result"]["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 4);
    let ds = accounts
        .iter()
        .find(|a| a["provider"] == "official-deepseek")
        .unwrap();
    assert_eq!(ds["loggedIn"], true);
    assert_eq!(ds["modelCount"], 2);
    assert!(ds.get("expiresAt").is_none());

    // 4. model.list exposes DeepSeek official models (and hides demo)
    let res = ws_rpc(&mut ws, "r2", json!({ "type": "model.list" })).await;
    assert_eq!(res["ok"], true);
    let models = res["result"]["models"].as_array().unwrap();
    assert!(models.iter().any(|m| {
        m["model"]["provider"] == "official-deepseek" && m["model"]["id"] == "deepseek-flash"
    }));
    assert!(models.iter().any(|m| {
        m["model"]["provider"] == "official-deepseek" && m["model"]["id"] == "deepseek-v4-pro"
    }));
    assert!(!models.iter().any(|m| m["model"]["provider"] == "demo"));

    // 5. Session creation & model switching to official DeepSeek model
    let created = ws_rpc(
        &mut ws,
        "r3",
        json!({
            "type": "session.create",
            "workspaceId": ws_rec.id,
            "model": { "provider": "official-deepseek", "id": "deepseek-v4-pro" }
        }),
    )
    .await;
    assert_eq!(created["ok"], true);
    assert_eq!(
        created["result"]["snapshot"]["model"],
        json!({ "provider": "official-deepseek", "id": "deepseek-v4-pro" })
    );
    let sid = created["result"]["snapshot"]["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let switched = ws_rpc(
        &mut ws,
        "r4",
        json!({
            "type": "session.model.set",
            "sessionId": sid,
            "model": { "provider": "official-deepseek", "id": "deepseek-flash" }
        }),
    )
    .await;
    assert_eq!(switched["ok"], true);
    assert_eq!(
        switched["result"]["snapshot"]["model"],
        json!({ "provider": "official-deepseek", "id": "deepseek-flash" })
    );

    // 6. Start Claude browser OAuth -> immediately returns authorizeUrl + manualCode: true,
    // rejects mismatched state on submit, and cancels cleanly
    let started = ws_rpc(
        &mut ws,
        "r5",
        json!({
            "type": "model.official.start",
            "provider": "official-claude",
            "method": "browser"
        }),
    )
    .await;
    assert_eq!(started["ok"], true);
    let claude = started["result"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["provider"] == "official-claude")
        .unwrap();
    let login = &claude["login"];
    assert_eq!(login["status"], "pending");
    assert_eq!(login["manualCode"], true);
    let auth_url = login["authorizeUrl"].as_str().unwrap();
    assert!(auth_url.starts_with("https://claude.ai/oauth/authorize?"));
    let login_id = login["id"].as_str().unwrap().to_string();

    let bad_submit = ws_rpc(
        &mut ws,
        "r6",
        json!({
            "type": "model.official.submit",
            "provider": "official-claude",
            "loginId": login_id,
            "code": "http://localhost:53692/callback?code=abc&state=wrong"
        }),
    )
    .await;
    assert_eq!(bad_submit["ok"], false);

    let cancelled = ws_rpc(
        &mut ws,
        "r7",
        json!({
            "type": "model.official.cancel",
            "provider": "official-claude",
            "loginId": login_id
        }),
    )
    .await;
    assert_eq!(cancelled["ok"], true);
    let claude_after = cancelled["result"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["provider"] == "official-claude")
        .unwrap();
    assert_eq!(claude_after["login"]["status"], "cancelled");

    // 7. Logout DeepSeek removes credential & models
    let logged_out = ws_rpc(
        &mut ws,
        "r8",
        json!({
            "type": "model.official.logout",
            "provider": "official-deepseek"
        }),
    )
    .await;
    assert_eq!(logged_out["ok"], true);
    let ds_after = logged_out["result"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["provider"] == "official-deepseek")
        .unwrap();
    assert_eq!(ds_after["loggedIn"], false);
    assert_eq!(ds_after["modelCount"], 0);

    let list_after = ws_rpc(&mut ws, "r9", json!({ "type": "model.list" })).await;
    assert!(!list_after["result"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["model"]["provider"] == "official-deepseek"));

    server.abort();
}
