use axum::http::StatusCode;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};
use wuming_gateway::{build_router, phone::phone_command_allowed, GatewayState};
use wuming_orchestrator::Orchestrator;
use wuming_store::Store;

async fn unused_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap().port()
}

async fn start_gateway() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    GatewayState,
    String,
    String,
    String,
    tokio::task::JoinHandle<()>,
) {
    let data = tempdir().unwrap();
    let ws_dir = tempdir().unwrap();
    std::fs::write(ws_dir.path().join("README.md"), "# phone test\n").unwrap();
    std::fs::create_dir_all(ws_dir.path().join(".wuming/skills/phone-check")).unwrap();
    std::fs::write(
        ws_dir.path().join(".wuming/skills/phone-check/SKILL.md"),
        "---\nname: phone-check\ndescription: Phone skill\n---\nCheck project.\n",
    )
    .unwrap();

    let (store, _) = Store::open(data.path()).unwrap();
    let ws = store
        .ensure_workspace(ws_dir.path(), Some("PhoneProj"))
        .unwrap();
    let orch = Orchestrator::new(store);
    let token = "desktop-admin-token".to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = GatewayState::new(orch, token.clone(), addr.port());
    let state_clone = state.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, build_router(state_clone))
            .await
            .unwrap();
    });

    (
        data,
        ws_dir,
        state,
        format!("http://{addr}"),
        token,
        ws.id,
        server,
    )
}

#[tokio::test]
async fn phone_access_settings_contract_pairing_security_and_persistence() {
    let (data, _ws_dir, state, base, token, ws_id, server) = start_gateway().await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Initial status matches PhoneAccessSettings.tsx contract (includes `tunnel`)
    let st: Value = http
        .get(format!("{base}/api/phone-access/status"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["enabled"], false);
    assert!(st["port"].is_null());
    assert!(st["url"].is_null());
    assert_eq!(st["tunnel"]["state"], "off");
    assert_eq!(st["tunnel"]["stage"], "未启动");
    assert_eq!(st["tunnel"]["attempt"], 0);
    assert_eq!(st["pending"].as_array().unwrap().len(), 0);
    assert_eq!(st["devices"].as_array().unwrap().len(), 0);

    // 2. Reject invalid configurations
    let bad_http = http
        .post(format!("{base}/api/phone-access/enable"))
        .bearer_auth(&token)
        .json(&json!({ "mode": "proxy", "origin": "http://phone.example.com", "port": 5188 }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_http.status(), StatusCode::BAD_REQUEST);

    let bad_exe = http
        .post(format!("{base}/api/phone-access/enable"))
        .bearer_auth(&token)
        .json(&json!({ "mode": "cloudflare", "executable": "cmd.exe", "port": 0 }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_exe.status(), StatusCode::BAD_REQUEST);

    // 3. Enable in proxy mode on dedicated loopback port
    let phone_port = unused_port().await;
    let enabled: Value = http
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
    assert_eq!(enabled["enabled"], true);
    assert_eq!(enabled["port"], phone_port);
    assert_eq!(enabled["url"], "https://phone.example.com/phone");
    assert_eq!(enabled["configuration"]["mode"], "proxy");

    // Duplicate enable returns 409
    let dup = http
        .post(format!("{base}/api/phone-access/enable"))
        .bearer_auth(&token)
        .json(&json!({
            "mode": "proxy",
            "origin": "https://phone.example.com",
            "port": phone_port
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), StatusCode::CONFLICT);

    let phone_base = format!("http://127.0.0.1:{phone_port}");

    // 4. Static shell, CSP inline script hashes, cross-site navigation vs API protection
    let root_resp = http
        .get(format!("{phone_base}/"))
        .header("Host", "phone.example.com")
        .header("Sec-Fetch-Site", "cross-site")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Dest", "document")
        .send()
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::FOUND);
    assert_eq!(root_resp.headers().get("location").unwrap(), "/phone");

    let shell_resp = http
        .get(format!("{phone_base}/phone"))
        .header("Host", "phone.example.com")
        .header("Sec-Fetch-Site", "cross-site")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Dest", "document")
        .send()
        .await
        .unwrap();
    assert_eq!(shell_resp.status(), StatusCode::OK);
    assert_eq!(shell_resp.headers().get("cache-control").unwrap(), "no-store");
    let csp = shell_resp
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.contains("'sha256-"), "expected inline script hash in CSP: {csp}");

    // Iframe & cross-site API & spoofed host must be rejected
    let iframe_resp = http
        .get(format!("{phone_base}/phone"))
        .header("Host", "phone.example.com")
        .header("Sec-Fetch-Site", "cross-site")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Dest", "iframe")
        .send()
        .await
        .unwrap();
    assert_eq!(iframe_resp.status(), StatusCode::FORBIDDEN);

    let cross_api = http
        .get(format!("{phone_base}/api/phone/session"))
        .header("Host", "phone.example.com")
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(cross_api.status(), StatusCode::FORBIDDEN);

    let bad_host = http
        .get(format!("{phone_base}/phone"))
        .header("Host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

    // 5. Issue one-time pairing offer -> phone pairs -> desktop approves -> phone claims cookie
    let issued: Value = http
        .post(format!("{base}/api/phone-access/pairing"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pair_url = issued["url"].as_str().unwrap();
    let secret = pair_url
        .strip_prefix("https://phone.example.com/phone#pair=")
        .expect("pairing url must contain #pair=");

    let pair_res: Value = http
        .post(format!("{phone_base}/api/phone/pair"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .json(&json!({ "secret": secret, "name": "测试手机" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let dev_id = pair_res["id"].as_str().unwrap().to_string();
    let claim = pair_res["claim"].as_str().unwrap().to_string();

    // Reusing one-time pairing secret fails with 401
    let reuse = http
        .post(format!("{phone_base}/api/phone/pair"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .json(&json!({ "secret": secret, "name": "重放" }))
        .send()
        .await
        .unwrap();
    assert_eq!(reuse.status(), StatusCode::UNAUTHORIZED);

    // Claim before approval returns { approved: false }
    let pre_claim: Value = http
        .post(format!("{phone_base}/api/phone/claim"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .json(&json!({ "id": dev_id, "claim": claim }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pre_claim["approved"], false);

    // Desktop sees pending device and approves basic (workbench = false)
    let st_pending: Value = http
        .get(format!("{base}/api/phone-access/status"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st_pending["pending"].as_array().unwrap().len(), 1);
    assert_eq!(st_pending["pending"][0]["id"], dev_id);

    let approved_st: Value = http
        .post(format!("{base}/api/phone-access/approve"))
        .bearer_auth(&token)
        .json(&json!({ "id": dev_id, "workbench": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(approved_st["pending"].as_array().unwrap().len(), 0);

    // Phone claims -> receives HttpOnly Secure SameSite=Strict __Host- cookie
    let claim_resp = http
        .post(format!("{phone_base}/api/phone/claim"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .json(&json!({ "id": dev_id, "claim": claim }))
        .send()
        .await
        .unwrap();
    assert_eq!(claim_resp.status(), StatusCode::OK);
    let set_cookie = claim_resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.starts_with("__Host-wuming-phone="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("Secure"));
    assert!(set_cookie.contains("SameSite=Strict"));
    let cookie_kv = set_cookie.split(';').next().unwrap().to_string();
    let raw_token = cookie_kv.split('=').nth(1).unwrap();
    let claim_body: Value = claim_resp.json().await.unwrap();
    assert_eq!(claim_body["approved"], true);
    assert_eq!(claim_body["workbench"], false);

    // Disk store must never contain raw token or pairing secret
    let disk_json =
        std::fs::read_to_string(data.path().join("phone-devices.json")).unwrap();
    assert!(!disk_json.contains(raw_token));
    assert!(!disk_json.contains(secret));

    // Session check succeeds
    let sess: Value = http
        .get(format!("{phone_base}/api/phone/session"))
        .header("Host", "phone.example.com")
        .header("Cookie", &cookie_kv)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sess["authenticated"], true);
    assert_eq!(sess["workbench"], false);

    // Basic device cannot upload artifacts or call admin endpoints
    let upload_denied = http
        .post(format!("{phone_base}/api/workspaces/{ws_id}/artifacts"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .header("Cookie", &cookie_kv)
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(upload_denied.status(), StatusCode::FORBIDDEN);

    for blocked_path in [
        "/api/projects/pick",
        "/api/phone-access/pairing",
        "/api/pi-dive",
        &format!("/api/workspaces/{ws_id}/file?path=README.md"),
    ] {
        let r = http
            .get(format!("{phone_base}{blocked_path}"))
            .header("Host", "phone.example.com")
            .header("Cookie", &cookie_kv)
            .header("X-Forwarded-For", "127.0.0.1")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "path {blocked_path} must be forbidden");
    }

    // Command allowlist sanity
    assert!(phone_command_allowed("turn.prompt", false));
    assert!(!phone_command_allowed("session.create", false));
    assert!(phone_command_allowed("session.create", true));
    assert!(!phone_command_allowed("session.policy.set", true));
    assert!(!phone_command_allowed("model.custom.set", true));

    // 6. Expiry: advance clock past 30 days -> cookie becomes unauthenticated
    state
        .phone
        .advance_clock_ms_for_test(30 * 24 * 3600 * 1000 + 1000);
    let expired_sess: Value = http
        .get(format!("{phone_base}/api/phone/session"))
        .header("Host", "phone.example.com")
        .header("Cookie", &cookie_kv)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(expired_sess["authenticated"], false);

    state.phone.close().await;
    server.abort();
}

#[tokio::test]
async fn phone_reject_logout_and_restart_persistence_without_auto_enable() {
    let (data, _ws_dir, state, base, token, _ws_id, server) = start_gateway().await;
    let http = reqwest::Client::new();
    let phone_port = unused_port().await;

    http.post(format!("{base}/api/phone-access/enable"))
        .bearer_auth(&token)
        .json(&json!({
            "mode": "proxy",
            "origin": "https://phone.example.com",
            "port": phone_port
        }))
        .send()
        .await
        .unwrap();

    let phone_base = format!("http://127.0.0.1:{phone_port}");

    // 1. Reject flow
    let issued1: Value = http
        .post(format!("{base}/api/phone-access/pairing"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sec1 = issued1["url"]
        .as_str()
        .unwrap()
        .strip_prefix("https://phone.example.com/phone#pair=")
        .unwrap();
    let p1: Value = http
        .post(format!("{phone_base}/api/phone/pair"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .json(&json!({ "secret": sec1, "name": "陌生设备" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    http.post(format!("{base}/api/phone-access/reject"))
        .bearer_auth(&token)
        .json(&json!({ "id": p1["id"] }))
        .send()
        .await
        .unwrap();
    let rejected_claim = http
        .post(format!("{phone_base}/api/phone/claim"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .json(&p1)
        .send()
        .await
        .unwrap();
    assert_eq!(rejected_claim.status(), StatusCode::UNAUTHORIZED);

    // 2. Pair a real device, shut down, simulate restart on same data_dir
    let issued2: Value = http
        .post(format!("{base}/api/phone-access/pairing"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sec2 = issued2["url"]
        .as_str()
        .unwrap()
        .strip_prefix("https://phone.example.com/phone#pair=")
        .unwrap();
    let p2: Value = http
        .post(format!("{phone_base}/api/phone/pair"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .json(&json!({ "secret": sec2, "name": "持久设备" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    http.post(format!("{base}/api/phone-access/approve"))
        .bearer_auth(&token)
        .json(&json!({ "id": p2["id"], "workbench": true }))
        .send()
        .await
        .unwrap();
    let claim2 = http
        .post(format!("{phone_base}/api/phone/claim"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .json(&p2)
        .send()
        .await
        .unwrap();
    let cookie_kv = claim2
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    state.phone.close().await;
    server.abort();

    // Restart gateway on the exact same data directory
    let (store2, _) = Store::open(data.path()).unwrap();
    let orch2 = Orchestrator::new(store2);
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let state2 = GatewayState::new(orch2, token.clone(), addr2.port());
    let state2_clone = state2.clone();
    let server2 = tokio::spawn(async move {
        axum::serve(listener2, build_router(state2_clone))
            .await
            .unwrap();
    });
    let base2 = format!("http://{addr2}");

    // Must start disabled, yet preserve configuration and paired device
    let st2: Value = http
        .get(format!("{base2}/api/phone-access/status"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st2["enabled"], false);
    assert_eq!(st2["configuration"]["mode"], "proxy");
    assert_eq!(st2["configuration"]["origin"], "https://phone.example.com");
    assert_eq!(st2["devices"].as_array().unwrap().len(), 1);
    assert_eq!(st2["devices"][0]["workbench"], true);

    // Manually re-enable on same origin -> saved cookie works again
    let phone_port2 = unused_port().await;
    http.post(format!("{base2}/api/phone-access/enable"))
        .bearer_auth(&token)
        .json(&json!({
            "mode": "proxy",
            "origin": "https://phone.example.com",
            "port": phone_port2
        }))
        .send()
        .await
        .unwrap();
    let phone_base2 = format!("http://127.0.0.1:{phone_port2}");
    let sess2: Value = http
        .get(format!("{phone_base2}/api/phone/session"))
        .header("Host", "phone.example.com")
        .header("Cookie", &cookie_kv)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sess2["authenticated"], true);
    assert_eq!(sess2["workbench"], true);

    // 3. Logout clears cookie and removes device
    let logout = http
        .post(format!("{phone_base2}/api/phone/logout"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .header("Cookie", &cookie_kv)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::OK);
    assert!(logout
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));

    let sess_after: Value = http
        .get(format!("{phone_base2}/api/phone/session"))
        .header("Host", "phone.example.com")
        .header("Cookie", &cookie_kv)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sess_after["authenticated"], false);

    state2.phone.close().await;
    server2.abort();
}

#[tokio::test]
async fn phone_ws_workbench_scope_idempotency_and_live_revocation() {
    let (_data, _ws_dir, state, base, token, ws_id, server) = start_gateway().await;
    let http = reqwest::Client::new();

    // Enable phone listener in proxy mode
    let phone_port = unused_port().await;
    let enabled: Value = http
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
    assert_eq!(enabled["enabled"], true);

    let phone_base = format!("http://127.0.0.1:{phone_port}");

    // Pair and approve WITH workbench capability
    let issued: Value = http
        .post(format!("{base}/api/phone-access/pairing"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let secret = issued["url"]
        .as_str()
        .unwrap()
        .strip_prefix("https://phone.example.com/phone#pair=")
        .unwrap();

    let pair_res: Value = http
        .post(format!("{phone_base}/api/phone/pair"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .json(&json!({ "secret": secret, "name": "完整能力手机" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let dev_id = pair_res["id"].as_str().unwrap().to_string();
    let claim = pair_res["claim"].as_str().unwrap().to_string();

    http.post(format!("{base}/api/phone-access/approve"))
        .bearer_auth(&token)
        .json(&json!({ "id": dev_id, "workbench": true }))
        .send()
        .await
        .unwrap();

    let claim_resp = http
        .post(format!("{phone_base}/api/phone/claim"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .json(&json!({ "id": dev_id, "claim": claim }))
        .send()
        .await
        .unwrap();
    let cookie_kv = claim_resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    // Create a second workspace AFTER pairing -> must NOT be visible to already-paired phone
    let extra_dir = tempdir().unwrap();
    let extra_ws = state
        .orchestrator
        .store()
        .ensure_workspace(extra_dir.path(), Some("LaterProj"))
        .unwrap();

    // Workbench device CAN upload artifact to granted workspace, NOT to ungranted workspace
    let up_ok = http
        .post(format!("{phone_base}/api/workspaces/{ws_id}/artifacts"))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .header("Cookie", &cookie_kv)
        .header("Content-Type", "text/plain")
        .header("X-Wuming-File-Name", "note.txt")
        .body("hello from phone")
        .send()
        .await
        .unwrap();
    assert_eq!(up_ok.status(), StatusCode::CREATED);
    let art_json: Value = up_ok.json().await.unwrap();
    let art_id = art_json["artifact"]["id"].as_str().unwrap();

    let dl_ok = http
        .get(format!("{phone_base}/api/artifacts/{art_id}"))
        .header("Host", "phone.example.com")
        .header("Cookie", &cookie_kv)
        .send()
        .await
        .unwrap();
    assert_eq!(dl_ok.status(), StatusCode::OK);
    assert_eq!(dl_ok.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(dl_ok.text().await.unwrap(), "hello from phone");

    let up_denied = http
        .post(format!("{phone_base}/api/workspaces/{}/artifacts", extra_ws.id))
        .header("Host", "phone.example.com")
        .header("Origin", "https://phone.example.com")
        .header("Cookie", &cookie_kv)
        .body("nope")
        .send()
        .await
        .unwrap();
    assert_eq!(up_denied.status(), StatusCode::FORBIDDEN);

    // Connect phone WebSocket using `wuming.v1` subprotocol + Cookie
    let mut ws_req = format!("ws://127.0.0.1:{phone_port}/api/ws")
        .into_client_request()
        .unwrap();
    ws_req
        .headers_mut()
        .insert("Host", "phone.example.com".parse().unwrap());
    ws_req
        .headers_mut()
        .insert("Origin", "https://phone.example.com".parse().unwrap());
    ws_req
        .headers_mut()
        .insert("Cookie", cookie_kv.parse().unwrap());
    ws_req
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "wuming.v1".parse().unwrap());

    let (mut ws, resp) = connect_async(ws_req).await.unwrap();
    assert_eq!(
        resp.headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok()),
        Some("wuming.v1")
    );

    ws.send(Message::Text(
        json!({ "type": "hello", "protocolVersion": 1, "clientId": "phone-browser", "capabilities": ["session.resume"] })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let hello: Value = match ws.next().await.unwrap().unwrap() {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        other => panic!("expected hello text, got {other:?}"),
    };
    assert_eq!(hello["type"], "hello");

    async fn rpc<S>(ws: &mut S, req_id: &str, idem_key: &str, command: Value) -> Value
    where
        S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error>
            + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        ws.send(Message::Text(
            json!({
                "type": "request",
                "requestId": req_id,
                "idempotencyKey": idem_key,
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
                    return v;
                }
            }
        }
    }

    // workspace.list only contains frozen original workspace
    let ws_list = rpc(&mut ws, "w1", "k1", json!({ "type": "workspace.list" })).await;
    assert_eq!(ws_list["ok"], true);
    let workspaces = ws_list["result"]["workspaces"].as_array().unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["id"], ws_id);

    // Denied commands & ungranted workspace
    let ungranted = rpc(
        &mut ws,
        "w2",
        "k2",
        json!({ "type": "session.list", "workspaceId": extra_ws.id }),
    )
    .await;
    assert_eq!(ungranted["ok"], false);
    assert_eq!(ungranted["error"]["code"], "forbidden");

    let denied_cmd = rpc(
        &mut ws,
        "w3",
        "k3",
        json!({ "type": "model.custom.service.list" }),
    )
    .await;
    assert_eq!(denied_cmd["ok"], false);
    assert_eq!(denied_cmd["error"]["code"], "forbidden");

    // session.create enforces workspace_write + on_risk + known model + idempotency
    let bad_policy = rpc(
        &mut ws,
        "w4",
        "k4",
        json!({
            "type": "session.create",
            "workspaceId": ws_id,
            "name": "非法权限",
            "model": { "provider": "demo", "id": "wuming-rust-demo-v1" },
            "thinkingLevel": "off",
            "sandboxMode": "workspace_write",
            "approvalPolicy": "never"
        }),
    )
    .await;
    assert_eq!(bad_policy["ok"], false);
    assert_eq!(bad_policy["error"]["code"], "forbidden");

    let bad_model = rpc(
        &mut ws,
        "w5",
        "k5",
        json!({
            "type": "session.create",
            "workspaceId": ws_id,
            "name": "非法模型",
            "model": { "provider": "unknown", "id": "nope" },
            "thinkingLevel": "off",
            "sandboxMode": "workspace_write",
            "approvalPolicy": "on_risk"
        }),
    )
    .await;
    assert_eq!(bad_model["ok"], false);
    assert_eq!(bad_model["error"]["code"], "forbidden");

    let create_cmd = json!({
        "type": "session.create",
        "workspaceId": ws_id,
        "name": "手机新建对话",
        "model": { "provider": "demo", "id": "wuming-rust-demo-v1" },
        "thinkingLevel": "off",
        "sandboxMode": "workspace_write",
        "approvalPolicy": "on_risk"
    });
    let created1 = rpc(&mut ws, "w6", "same-create-key", create_cmd.clone()).await;
    assert_eq!(created1["ok"], true);
    let sid = created1["result"]["snapshot"]["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let created2 = rpc(&mut ws, "w7", "same-create-key", create_cmd).await;
    assert_eq!(created2["ok"], true);
    assert_eq!(created2["result"]["snapshot"]["session"]["id"], sid);

    // Rename, archive/unarchive, thinking, skill.list
    let ren = rpc(
        &mut ws,
        "w8",
        "k8",
        json!({ "type": "session.rename", "sessionId": sid, "name": "手机重命名" }),
    )
    .await;
    assert_eq!(ren["ok"], true);
    assert_eq!(ren["result"]["snapshot"]["session"]["name"], "手机重命名");

    let think = rpc(
        &mut ws,
        "w9",
        "k9",
        json!({ "type": "session.thinking.set", "sessionId": sid, "thinkingLevel": "high" }),
    )
    .await;
    assert_eq!(think["ok"], true);
    assert_eq!(think["result"]["snapshot"]["thinkingLevel"], "high");

    let skills = rpc(
        &mut ws,
        "w10",
        "k10",
        json!({ "type": "skill.list", "workspaceId": ws_id }),
    )
    .await;
    assert_eq!(skills["ok"], true);
    assert!(skills["result"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "phone-check"));

    // session.policy.set is forbidden even with workbench grant
    let pol_denied = rpc(
        &mut ws,
        "w11",
        "k11",
        json!({
            "type": "session.policy.set",
            "sessionId": sid,
            "sandboxMode": "unrestricted",
            "approvalPolicy": "never"
        }),
    )
    .await;
    assert_eq!(pol_denied["ok"], false);
    assert_eq!(pol_denied["error"]["code"], "forbidden");

    // turn.prompt idempotency deduplicates duplicate submissions
    let prompt_cmd = json!({
        "type": "turn.prompt",
        "sessionId": sid,
        "content": [{ "type": "text", "text": "你好手机" }]
    });
    let t1 = rpc(&mut ws, "w12", "same-turn-key", prompt_cmd.clone()).await;
    assert_eq!(t1["ok"], true);
    let t2 = rpc(&mut ws, "w13", "same-turn-key", prompt_cmd).await;
    assert_eq!(t2["ok"], true);

    // Poll authoritative snapshot until idle and verify only 1 user message exists
    let mut saw_idle = false;
    for i in 0..40 {
        let snap_res = rpc(
            &mut ws,
            &format!("snap_{i}"),
            &format!("ksnap_{i}"),
            json!({ "type": "session.snapshot.get", "sessionId": sid }),
        )
        .await;
        assert_eq!(snap_res["ok"], true);
        let snap = &snap_res["result"]["snapshot"];
        let user_msgs: Vec<_> = snap["transcript"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["type"] == "user")
            .collect();
        if snap["session"]["phase"] == "idle" && !user_msgs.is_empty() {
            assert_eq!(user_msgs.len(), 1);
            saw_idle = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(saw_idle);

    // Revoking device from desktop immediately closes live phone WS with code 1008
    http.post(format!("{base}/api/phone-access/revoke"))
        .bearer_auth(&token)
        .json(&json!({ "id": dev_id }))
        .send()
        .await
        .unwrap();

    let mut close_code: Option<u16> = None;
    let res = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(item) = ws.next().await {
            match item {
                Ok(Message::Close(Some(cf))) => {
                    close_code = Some(u16::from(cf.code));
                    break;
                }
                Ok(Message::Close(None)) | Err(_) => break,
                _ => {}
            }
        }
    })
    .await;
    assert!(res.is_ok(), "timed out waiting for revoked WS close");
    assert_eq!(close_code, Some(1008));

    let after_revoke: Value = http
        .get(format!("{phone_base}/api/phone/session"))
        .header("Host", "phone.example.com")
        .header("Cookie", &cookie_kv)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_revoke["authenticated"], false);

    state.phone.close().await;
    server.abort();
}
