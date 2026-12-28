use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::Json,
    routing::post,
    Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::Utc;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wuming_ai::official::{
    extract_chatgpt_account_id, login_deepseek_with_origin, revoke_deepseek_with_origin,
    validate_authorize_url, AuthNotifyEvent, OfficialAuth, DEEPSEEK_AUTH_HEADER,
};
use wuming_ai::{AiClient, ChatMessage, CompletionRequest};
use wuming_protocol::{
    ModelProfile, ProviderKind, ThinkingLevel, OFFICIAL_PROVIDER_CHATGPT, OFFICIAL_PROVIDER_CLAUDE,
    OFFICIAL_PROVIDER_DEEPSEEK, OFFICIAL_PROVIDER_GROK,
};

#[derive(Default)]
struct MockDeepSeekState {
    origin: String,
    challenge: String,
    redirect_uri: String,
    state_param: String,
    canceled_ids: Vec<String>,
    logged_out_tokens: Vec<String>,
}

#[tokio::test]
async fn deepseek_direct_login_pkce_callback_cancel_and_logout() {
    let mock = Arc::new(Mutex::new(MockDeepSeekState::default()));

    let app = Router::new()
        .route(
            "/auth-api/v0/dsh/auth_init",
            post(
                |State(st): State<Arc<Mutex<MockDeepSeekState>>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    assert_eq!(
                        headers.get("x-client-locale").and_then(|v| v.to_str().ok()),
                        Some("zh_CN")
                    );
                    assert_eq!(body["code_challenge_method"], "S256");
                    let mut guard = st.lock().unwrap();
                    guard.challenge = body["code_challenge"].as_str().unwrap().to_string();
                    guard.redirect_uri = body["redirect_uri"].as_str().unwrap().to_string();
                    guard.state_param = body["state"].as_str().unwrap().to_string();
                    let auth_url = format!("{}/dsh/authorize?authorize_id=auth_123", guard.origin);
                    Json(json!({
                        "code": 0,
                        "data": {
                            "biz_code": 0,
                            "biz_data": {
                                "authorize_id": "auth_123",
                                "authorize_url": auth_url,
                                "expires_in": 300
                            }
                        }
                    }))
                },
            ),
        )
        .route(
            "/auth-api/v0/dsh/auth_exchange",
            post(
                |State(st): State<Arc<Mutex<MockDeepSeekState>>>, Json(body): Json<Value>| async move {
                    let guard = st.lock().unwrap();
                    let verifier = body["code_verifier"].as_str().unwrap();
                    let expected_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
                    assert_eq!(expected_challenge, guard.challenge);
                    assert_eq!(body["code"], "ds_auth_code_999");
                    assert_eq!(body["redirect_uri"], guard.redirect_uri);
                    let authorized_url = format!("{}/dsh/authorized", guard.origin);
                    Json(json!({
                        "code": 0,
                        "data": {
                            "biz_code": 0,
                            "biz_data": {
                                "token": "dsh_live_secret_token_abc",
                                "authorized_url": authorized_url
                            }
                        }
                    }))
                },
            ),
        )
        .route(
            "/auth-api/v0/dsh/auth_cancel",
            post(
                |State(st): State<Arc<Mutex<MockDeepSeekState>>>, Json(body): Json<Value>| async move {
                    st.lock()
                        .unwrap()
                        .canceled_ids
                        .push(body["authorize_id"].as_str().unwrap_or("").to_string());
                    Json(json!({ "code": 0, "data": { "biz_code": 0, "biz_data": {} } }))
                },
            ),
        )
        .route(
            "/auth-api/v0/users/logout",
            post(
                |State(st): State<Arc<Mutex<MockDeepSeekState>>>, headers: HeaderMap| async move {
                    let tok = headers
                        .get(DEEPSEEK_AUTH_HEADER)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    st.lock().unwrap().logged_out_tokens.push(tok);
                    Json(json!({ "code": 0, "data": { "biz_code": 0, "biz_data": {} } }))
                },
            ),
        )
        .with_state(mock.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    mock.lock().unwrap().origin = origin.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // 1. Happy path login with tampered-state rejection followed by valid callback
    let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
    let url_tx = Arc::new(Mutex::new(Some(url_tx)));
    let cancel = CancellationToken::new();
    let origin_clone = origin.clone();
    let login_task = tokio::spawn(async move {
        login_deepseek_with_origin(&origin_clone, cancel, move |evt| {
            if let AuthNotifyEvent::AuthUrl { url, .. } = evt {
                if let Some(tx) = url_tx.lock().unwrap().take() {
                    let _ = tx.send(url);
                }
            }
        })
        .await
    });

    let auth_url = url_rx.await.unwrap();
    assert!(auth_url.ends_with("/dsh/authorize?authorize_id=auth_123"));

    let (redirect_uri, state_param) = {
        let g = mock.lock().unwrap();
        (g.redirect_uri.clone(), g.state_param.clone())
    };
    let http = reqwest::Client::new();

    // Tampered state must be rejected with 400
    let bad = http
        .get(format!("{redirect_uri}?code=evil&state=wrong_state"))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // Valid callback must complete login
    let ok = http
        .get(format!("{redirect_uri}?code=ds_auth_code_999&state={state_param}"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    let cred = login_task.await.unwrap().unwrap();
    assert_eq!(cred.access, "dsh_live_secret_token_abc");
    assert_eq!(cred.refresh, "not-applicable");

    // 2. Logout calls remote revoke with dedicated header
    revoke_deepseek_with_origin(&origin, &cred.access).await;
    assert_eq!(
        mock.lock().unwrap().logged_out_tokens,
        vec!["dsh_live_secret_token_abc".to_string()]
    );

    // 3. Cancellation calls auth_cancel
    let (c_url_tx, c_url_rx) = tokio::sync::oneshot::channel::<String>();
    let c_url_tx = Arc::new(Mutex::new(Some(c_url_tx)));
    let cancel2 = CancellationToken::new();
    let cancel2_trigger = cancel2.clone();
    let origin_clone2 = origin.clone();
    let cancel_task = tokio::spawn(async move {
        login_deepseek_with_origin(&origin_clone2, cancel2, move |evt| {
            if let AuthNotifyEvent::AuthUrl { url, .. } = evt {
                if let Some(tx) = c_url_tx.lock().unwrap().take() {
                    let _ = tx.send(url);
                }
            }
        })
        .await
    });
    let _ = c_url_rx.await.unwrap();
    cancel2_trigger.cancel();
    assert!(cancel_task.await.unwrap().is_err());
    assert_eq!(mock.lock().unwrap().canceled_ids, vec!["auth_123".to_string()]);

    server.abort();
}

#[tokio::test]
async fn official_auth_refuses_custom_endpoints() {
    let client = AiClient::new();
    let base_model = |provider: ProviderKind, base_url: &str| ModelProfile {
        id: "official:test".into(),
        name: "test".into(),
        provider,
        base_url: base_url.into(),
        model_id: "deepseek-flash".into(),
        context_window: 128_000,
        max_output_tokens: 1024,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };

    let cases = vec![
        (
            base_model(ProviderKind::Anthropic, "https://evil.example.com/anthropic"),
            OfficialAuth::DeepSeekAccount {
                token: "secret".into(),
            },
        ),
        (
            base_model(ProviderKind::Anthropic, "https://evil.example.com"),
            OfficialAuth::AnthropicOAuth {
                access_token: "sk-ant-oat-secret".into(),
            },
        ),
        (
            base_model(ProviderKind::OpenAiResponses, "https://evil.example.com"),
            OfficialAuth::OpenAiCodex {
                access_token: "jwt".into(),
                account_id: "acc_1".into(),
            },
        ),
        (
            base_model(ProviderKind::OpenAiResponses, "https://evil.example.com/v1"),
            OfficialAuth::XaiOAuth {
                access_token: "xai_secret".into(),
            },
        ),
    ];

    for (model, auth) in cases {
        let req = CompletionRequest {
            model,
            api_key: None,
            official_auth: Some(auth),
            system_prompt: "sys".into(),
            messages: vec![ChatMessage::User {
                content: "hi".into(),
            }],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            temperature: None,
            session_id: None,
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        let err = client
            .complete_stream(&req, tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("custom endpoints"),
            "expected endpoint isolation error, got: {err}"
        );
    }
}

#[test]
fn authorize_host_allowlist_and_chatgpt_jwt_extraction() {
    assert!(validate_authorize_url(OFFICIAL_PROVIDER_DEEPSEEK, "https://platform.deepseek.com/dsh/authorize?x=1").is_ok());
    assert!(validate_authorize_url(OFFICIAL_PROVIDER_DEEPSEEK, "https://evil.deepseek.com/dsh/authorize").is_err());
    assert!(validate_authorize_url(OFFICIAL_PROVIDER_DEEPSEEK, "http://platform.deepseek.com/dsh/authorize").is_err());

    assert!(validate_authorize_url(OFFICIAL_PROVIDER_CLAUDE, "https://claude.ai/oauth/authorize").is_ok());
    assert!(validate_authorize_url(OFFICIAL_PROVIDER_CHATGPT, "https://auth.openai.com/oauth/authorize").is_ok());
    assert!(validate_authorize_url(OFFICIAL_PROVIDER_GROK, "https://auth.x.ai/device").is_ok());

    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    let payload = URL_SAFE_NO_PAD.encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct_42"}}"#);
    let fake_jwt = format!("{header}.{payload}.sig");
    assert_eq!(extract_chatgpt_account_id(&fake_jwt).unwrap(), "acct_42");
}
