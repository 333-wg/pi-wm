use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use chrono::Utc;
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wuming_ai::{AiClient, ChatMessage, CompletionRequest, StreamDelta};
use wuming_protocol::{ModelProfile, ProviderKind, ThinkingLevel, ToolCallSpec};

#[tokio::test]
async fn openai_sse_streaming_tool_assembly_and_retry_on_429() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = attempts.clone();

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let count = attempts_clone.fetch_add(1, Ordering::SeqCst);
            async move {
                if count == 0 {
                    return (StatusCode::TOO_MANY_REQUESTS, "rate limited").into_response();
                }
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"思考中...\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"世界\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_abc\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"Cargo.toml\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":123,\"completion_tokens\":45,\"prompt_tokens_details\":{\"cached_tokens\":30}}}\n\n",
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

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m1".into(),
        name: "mock-openai".into(),
        provider: ProviderKind::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        model_id: "test-model".into(),
        context_window: 128_000,
        max_output_tokens: 1024,
        has_api_key: true,
        is_default: true,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let req = CompletionRequest {
        model,
        api_key: Some("sk-test".into()),
        official_auth: None,
        system_prompt: "sys".into(),
        messages: vec![ChatMessage::User {
            content: "hi".into(),
        }],
        tools: vec![],
        thinking_level: ThinkingLevel::Medium,
        temperature: None,
        session_id: Some("ses_cache_test".into()),
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let resp = client
        .complete_stream(&req, tx, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(resp.text, "你好世界");
    assert_eq!(resp.reasoning.as_deref(), Some("思考中..."));
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].id, "call_abc");
    assert_eq!(resp.tool_calls[0].name, "read_file");
    assert_eq!(resp.tool_calls[0].arguments["path"], "Cargo.toml");
    // OpenAI prompt_tokens (123) includes cached_tokens (30) -> uncached input = 93
    assert_eq!(resp.usage.input_tokens, 93);
    assert_eq!(resp.usage.output_tokens, 45);
    assert_eq!(resp.usage.cache_read_tokens, 30);
    assert_eq!(resp.usage.total_input_tokens(), 123);
    assert_eq!(resp.cache_usage_evidence.source, "provider_response");
    assert_eq!(resp.cache_usage_evidence.read, "reported");
    assert!(resp.serialized_payload.is_some());

    let mut deltas = Vec::new();
    while let Ok(d) = rx.try_recv() {
        deltas.push(d);
    }
    assert!(deltas.iter().any(|d| matches!(d, StreamDelta::Reasoning(s) if s == "思考中...")));
    assert!(deltas.iter().any(|d| matches!(d, StreamDelta::Text(s) if s == "你好")));

    server.abort();
}

#[tokio::test]
async fn anthropic_sse_streaming_thinking_text_and_tool_use() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            let sse = concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":200,\"cache_read_input_tokens\":50,\"cache_creation_input_tokens\":10}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"分析需求\"}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"收到，马上检查。\"}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_99\",\"name\":\"list_files\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"src\\\"}\"}}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":88}}\n\n"
            );
            Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from(sse))
                .unwrap()
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m2".into(),
        name: "mock-claude".into(),
        provider: ProviderKind::Anthropic,
        base_url: format!("http://{addr}"),
        model_id: "claude-sonnet-4-5".into(),
        context_window: 200_000,
        max_output_tokens: 4096,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let req = CompletionRequest {
        model,
        api_key: Some("sk-ant-test".into()),
        official_auth: None,
        system_prompt: "sys".into(),
        messages: vec![ChatMessage::User {
            content: "check".into(),
        }],
        tools: vec![],
        thinking_level: ThinkingLevel::High,
        temperature: None,
        session_id: None,
    };

    let (tx, _rx) = mpsc::unbounded_channel();
    let resp = client
        .complete_stream(&req, tx, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(resp.reasoning.as_deref(), Some("分析需求"));
    assert_eq!(resp.text, "收到，马上检查。");
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].id, "toolu_99");
    assert_eq!(resp.tool_calls[0].name, "list_files");
    assert_eq!(resp.tool_calls[0].arguments["path"], "src");
    assert_eq!(resp.usage.input_tokens, 200);
    assert_eq!(resp.usage.output_tokens, 88);
    assert_eq!(resp.usage.cache_read_tokens, 50);
    assert_eq!(resp.usage.cache_write_tokens, 10);
    assert_eq!(resp.cache_usage_evidence.source, "provider_response");
    assert_eq!(resp.cache_usage_evidence.read, "reported");
    assert_eq!(resp.cache_usage_evidence.write, "reported");
    // Verify ephemeral cache_control markers were attached to system and last user message
    let payload = resp.serialized_payload.as_ref().unwrap();
    assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(payload["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral");

    server.abort();
}

#[tokio::test]
async fn openai_responses_sse_streaming_and_function_call() {
    let app = Router::new().route(
        "/v1/responses",
        post(|| async {
            let sse = concat!(
                "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"先分析\"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"回答：\"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"已通过 Responses API 回复\"}\n\n",
                "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_resp_1\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
                "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"README.md\\\"}\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":77,\"output_tokens\":33,\"input_tokens_details\":{\"cached_tokens\":12}}}}\n\n"
            );
            Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from(sse))
                .unwrap()
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m3".into(),
        name: "mock-responses".into(),
        provider: ProviderKind::OpenAiResponses,
        base_url: format!("http://{addr}/v1"),
        model_id: "gpt-6.3-astra".into(),
        context_window: 128_000,
        max_output_tokens: 4096,
        has_api_key: true,
        is_default: true,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let req = CompletionRequest {
        model,
        api_key: Some("sk-resp-test".into()),
        official_auth: None,
        system_prompt: "sys".into(),
        messages: vec![ChatMessage::User {
            content: "hi".into(),
        }],
        tools: vec![],
        thinking_level: ThinkingLevel::Medium,
        temperature: None,
        session_id: Some("ses_resp_cache".into()),
    };

    let (tx, _rx) = mpsc::unbounded_channel();
    let resp = client
        .complete_stream(&req, tx, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(resp.reasoning.as_deref(), Some("先分析"));
    assert_eq!(resp.text, "回答：已通过 Responses API 回复");
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].id, "call_resp_1");
    assert_eq!(resp.tool_calls[0].name, "read_file");
    assert_eq!(resp.tool_calls[0].arguments["path"], "README.md");
    // OpenAI Responses input_tokens (77) includes cached_tokens (12) -> uncached input = 65
    assert_eq!(resp.usage.input_tokens, 65);
    assert_eq!(resp.usage.output_tokens, 33);
    assert_eq!(resp.usage.cache_read_tokens, 12);
    assert_eq!(resp.usage.total_input_tokens(), 77);
    assert_eq!(resp.cache_usage_evidence.read, "reported");

    server.abort();
}

#[tokio::test]
async fn anthropic_merges_parallel_tool_results_and_roundtrips_thinking_signature() {
    use axum::Json;
    use serde_json::{json, Value};
    use std::sync::Mutex;
    use wuming_protocol::ToolCallSpec;

    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured_clone = captured.clone();

    let app = Router::new().route(
        "/v1/messages",
        post(move |Json(payload): Json<Value>| {
            captured_clone.lock().unwrap().push(payload);
            async {
                let sse = concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"多工具推理\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_abc_123\"}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"两个工具结果都已收到\"}}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":20}}\n\n"
                );
                Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m_multi".into(),
        name: "mock-anthropic-multi".into(),
        provider: ProviderKind::Anthropic,
        base_url: format!("http://{addr}"),
        model_id: "claude-sonnet-4-6".into(),
        context_window: 200_000,
        max_output_tokens: 4096,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let req = CompletionRequest {
        model,
        api_key: Some("sk-ant-test".into()),
        official_auth: None,
        system_prompt: "sys".into(),
        messages: vec![
            ChatMessage::User {
                content: "你用什么模型".into(),
            },
            ChatMessage::Assistant {
                content: "我来查一下".into(),
                reasoning: Some("先执行两个命令".into()),
                reasoning_signature: Some("sig_prev_turn".into()),
                tool_calls: vec![
                    ToolCallSpec {
                        id: "call_00_abc".into(),
                        name: "run_command".into(),
                        arguments: json!({"command": "echo 1"}),
                    },
                    ToolCallSpec {
                        id: "call_01_def".into(),
                        name: "run_command".into(),
                        arguments: json!({"command": "echo 2"}),
                    },
                ],
            },
            ChatMessage::ToolResult {
                tool_call_id: "call_00_abc".into(),
                tool_name: "run_command".into(),
                content: "out1".into(),
                is_error: false,
            },
            ChatMessage::ToolResult {
                tool_call_id: "call_01_def".into(),
                tool_name: "run_command".into(),
                content: "out2".into(),
                is_error: true,
            },
            ChatMessage::User {
                content: "你好".into(),
            },
        ],
        tools: vec![],
        thinking_level: ThinkingLevel::High,
        temperature: None,
        session_id: None,
    };

    let (tx, _rx) = mpsc::unbounded_channel();
    let resp = client
        .complete_stream(&req, tx, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(resp.text, "两个工具结果都已收到");
    assert_eq!(resp.reasoning.as_deref(), Some("多工具推理"));
    assert_eq!(resp.reasoning_signature.as_deref(), Some("sig_abc_123"));

    let payloads = captured.lock().unwrap();
    let msgs = payloads[0]["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[2]["role"], "user");

    let assistant_blocks = msgs[1]["content"].as_array().unwrap();
    assert_eq!(assistant_blocks[0]["type"], "thinking");
    assert_eq!(assistant_blocks[0]["thinking"], "先执行两个命令");
    assert_eq!(assistant_blocks[0]["signature"], "sig_prev_turn");

    let user_blocks = msgs[2]["content"].as_array().unwrap();
    assert_eq!(user_blocks.len(), 3);
    assert_eq!(user_blocks[0]["type"], "tool_result");
    assert_eq!(user_blocks[0]["tool_use_id"], "call_00_abc");
    assert_eq!(user_blocks[1]["type"], "tool_result");
    assert_eq!(user_blocks[1]["tool_use_id"], "call_01_def");
    assert_eq!(user_blocks[2]["type"], "text");
    assert_eq!(user_blocks[2]["text"], "你好");

    server.abort();
}

#[tokio::test]
async fn openai_sends_prompt_cache_key_strips_surgically_and_preserves_usage_evidence() {
    use axum::Json;
    use serde_json::Value;
    use std::sync::Mutex;

    let seen_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_clone = seen_bodies.clone();

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let bodies = seen_clone.clone();
            async move {
                bodies.lock().unwrap().push(body.clone());
                // Reject prompt_cache_key on first request to verify surgical fallback preserves stream_options.
                if body.get("prompt_cache_key").is_some() {
                    return (
                        StatusCode::BAD_REQUEST,
                        "{\"error\":{\"message\":\"unknown field: prompt_cache_key\"}}",
                    )
                        .into_response();
                }
                // Return relay-style cache fields followed by a trailing empty usage chunk.
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":20,\"input_tokens_details\":{\"cached_tokens\":800},\"cache_creation_input_tokens\":50}}\n\n",
                    "data: {\"choices\":[],\"usage\":{}}\n\n",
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

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m_relay".into(),
        name: "relay/gpt".into(),
        provider: ProviderKind::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        model_id: "gpt-relay".into(),
        context_window: 128_000,
        max_output_tokens: 1024,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let req = CompletionRequest {
        model,
        api_key: Some("sk-test".into()),
        official_auth: None,
        system_prompt: "sys".into(),
        messages: vec![ChatMessage::User {
            content: "hi".into(),
        }],
        tools: vec![],
        thinking_level: ThinkingLevel::Off,
        temperature: None,
        session_id: Some("ses_relay_sticky".into()),
    };

    // Call 1: sends prompt_cache_key -> 400 -> strips ONLY prompt_cache_key, keeps stream_options!
    let (tx1, _rx1) = mpsc::unbounded_channel();
    let resp1 = client
        .complete_stream(&req, tx1, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resp1.usage.cache_read_tokens, 800);
    assert_eq!(resp1.usage.cache_write_tokens, 50);
    assert_eq!(resp1.usage.input_tokens, 150);
    assert_eq!(resp1.cache_usage_evidence.source, "provider_response");
    assert_eq!(resp1.cache_usage_evidence.read, "reported");
    assert_eq!(resp1.cache_usage_evidence.write, "reported");

    // Call 2: remembers prompt_cache_key rejection, succeeds on FIRST attempt without 400 retry!
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let _resp2 = client
        .complete_stream(&req, tx2, CancellationToken::new())
        .await
        .unwrap();

    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[0]["prompt_cache_key"], "ses_relay_sticky");
    assert!(bodies[0].get("stream_options").is_some());
    assert!(bodies[1].get("prompt_cache_key").is_none());
    assert!(bodies[1].get("stream_options").is_some());
    assert!(bodies[2].get("prompt_cache_key").is_none());
    assert!(bodies[2].get("stream_options").is_some());

    server.abort();
}

#[tokio::test]
async fn openai_treats_prompt_cache_miss_tokens_as_reported_zero_read() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"miss\"}}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":500,\"completion_tokens\":10,\"prompt_cache_miss_tokens\":500}}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from(sse))
                .unwrap()
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m_miss".into(),
        name: "ds/chat".into(),
        provider: ProviderKind::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        model_id: "deepseek-chat".into(),
        context_window: 128_000,
        max_output_tokens: 1024,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let req = CompletionRequest {
        model,
        api_key: Some("sk-test".into()),
        official_auth: None,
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
    let resp = client
        .complete_stream(&req, tx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resp.usage.input_tokens, 500);
    assert_eq!(resp.usage.cache_read_tokens, 0);
    assert_eq!(resp.cache_usage_evidence.read, "reported");

    server.abort();
}

#[tokio::test]
async fn openai_responses_sanitizes_dangling_and_orphan_tool_calls_before_sending() {
    use axum::Json;
    use serde_json::Value;
    use std::sync::Mutex;

    let seen_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_clone = seen_bodies.clone();

    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(payload): Json<Value>| {
            let seen = seen_clone.clone();
            async move {
                seen.lock().unwrap().push(payload.clone());
                // Strictly verify every function_call has a matching function_call_output
                // and every function_call_output matches a preceding function_call.
                let input = payload["input"].as_array().unwrap();
                let mut seen_calls = std::collections::HashSet::new();
                let mut seen_outputs = std::collections::HashSet::new();
                for item in input {
                    match item.get("type").and_then(Value::as_str).unwrap_or("") {
                        "function_call" => {
                            seen_calls.insert(item["call_id"].as_str().unwrap().to_string());
                        }
                        "function_call_output" => {
                            let cid = item["call_id"].as_str().unwrap().to_string();
                            if !seen_calls.contains(&cid) {
                                return Response::builder()
                                    .status(400)
                                    .header("content-type", "application/json")
                                    .body(axum::body::Body::from(format!(
                                        "{{\"error\":{{\"message\":\"No tool call found for function call output {cid}\"}}}}"
                                    )))
                                    .unwrap();
                            }
                            seen_outputs.insert(cid);
                        }
                        _ => {}
                    }
                }
                for cid in &seen_calls {
                    if !seen_outputs.contains(cid) {
                        return Response::builder()
                            .status(400)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(format!(
                                "{{\"error\":{{\"message\":\"No tool output found for function call {cid}\"}}}}"
                            )))
                            .unwrap();
                    }
                }

                let sse = concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"已恢复正常\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":50,\"output_tokens\":8}}}\n\n"
                );
                Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m_resp_san".into(),
        name: "custom/responses".into(),
        provider: ProviderKind::OpenAiResponses,
        base_url: format!("http://{addr}/v1"),
        model_id: "gpt-test".into(),
        context_window: 128_000,
        max_output_tokens: 1024,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let req = CompletionRequest {
        model,
        api_key: Some("sk-test".into()),
        official_auth: None,
        system_prompt: "sys".into(),
        messages: vec![
            // Orphan tool result at start should be dropped
            ChatMessage::ToolResult {
                tool_call_id: "call_orphan_0".into(),
                tool_name: "run_command".into(),
                content: "stale".into(),
                is_error: false,
            },
            ChatMessage::User {
                content: "帮我检查文件".into(),
            },
            // Dangling tool calls (partial: tc1 succeeded, tc2 never got output before user message)
            ChatMessage::Assistant {
                content: "".into(),
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![
                    ToolCallSpec {
                        id: "call_ok_1".into(),
                        name: "list_files".into(),
                        arguments: json!({}),
                    },
                    ToolCallSpec {
                        id: "call_dangling_2".into(),
                        name: "run_command".into(),
                        arguments: json!({"command": "dir"}),
                    },
                ],
            },
            ChatMessage::ToolResult {
                tool_call_id: "call_ok_1".into(),
                tool_name: "list_files".into(),
                content: "README.md".into(),
                is_error: false,
            },
            // Duplicate tool result should be dropped
            ChatMessage::ToolResult {
                tool_call_id: "call_ok_1".into(),
                tool_name: "list_files".into(),
                content: "duplicate".into(),
                is_error: false,
            },
            ChatMessage::User {
                content: "咋回事".into(),
            },
        ],
        tools: vec![],
        thinking_level: ThinkingLevel::Off,
        temperature: None,
        session_id: None,
    };

    let (tx, _rx) = mpsc::unbounded_channel();
    let resp = client
        .complete_stream(&req, tx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resp.text, "已恢复正常");

    let bodies = seen_bodies.lock().unwrap();
    let input = bodies[0]["input"].as_array().unwrap();
    let types_and_ids: Vec<(String, String)> = input
        .iter()
        .map(|it| {
            let ty = it["type"].as_str().unwrap_or("").to_string();
            let id = it
                .get("call_id")
                .or_else(|| it.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (ty, id)
        })
        .collect();
    assert_eq!(
        types_and_ids,
        vec![
            ("message".into(), "user".into()),
            ("function_call".into(), "call_ok_1".into()),
            ("function_call".into(), "call_dangling_2".into()),
            ("function_call_output".into(), "call_ok_1".into()),
            ("function_call_output".into(), "call_dangling_2".into()),
            ("message".into(), "user".into()),
        ]
    );

    server.abort();
}

#[tokio::test]
async fn openai_chat_completions_sanitizes_dangling_tool_calls_before_sending() {
    use axum::Json;
    use serde_json::Value;
    use std::sync::Mutex;

    let seen_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_clone = seen_bodies.clone();

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(payload): Json<Value>| {
            let seen = seen_clone.clone();
            async move {
                seen.lock().unwrap().push(payload);
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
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

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m_cc_san".into(),
        name: "custom/chat".into(),
        provider: ProviderKind::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        model_id: "gpt-test".into(),
        context_window: 128_000,
        max_output_tokens: 1024,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let req = CompletionRequest {
        model,
        api_key: Some("sk-test".into()),
        official_auth: None,
        system_prompt: "sys".into(),
        messages: vec![
            ChatMessage::User {
                content: "run".into(),
            },
            ChatMessage::Assistant {
                content: "".into(),
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![ToolCallSpec {
                    id: "call_missing_out".into(),
                    name: "run_command".into(),
                    arguments: json!({"command": "echo hi"}),
                }],
            },
            ChatMessage::User {
                content: "next".into(),
            },
        ],
        tools: vec![],
        thinking_level: ThinkingLevel::Off,
        temperature: None,
        session_id: None,
    };

    let (tx, _rx) = mpsc::unbounded_channel();
    let resp = client
        .complete_stream(&req, tx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resp.text, "ok");

    let bodies = seen_bodies.lock().unwrap();
    let msgs = bodies[0]["messages"].as_array().unwrap();
    let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, vec!["system", "user", "assistant", "tool", "user"]);
    assert_eq!(msgs[3]["tool_call_id"], "call_missing_out");

    server.abort();
}

#[tokio::test]
async fn domestic_models_send_native_thinking_and_replay_reasoning_content() {
    use axum::Json;
    use serde_json::{json, Value};
    use std::sync::Mutex;
    use wuming_protocol::ToolCallSpec;

    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured_clone = captured.clone();

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(payload): Json<Value>| {
            captured_clone.lock().unwrap().push(payload);
            async {
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"深度思考\",\"content\":\"完成\"}}]}\n\n",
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

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let mk = |model_id: &str| ModelProfile {
        id: format!("m_{model_id}"),
        name: model_id.into(),
        provider: ProviderKind::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        model_id: model_id.into(),
        context_window: 128_000,
        max_output_tokens: 4096,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };

    // 1. Qwen3 sends enable_thinking: true
    let (tx, _rx) = mpsc::unbounded_channel();
    client
        .complete_stream(
            &CompletionRequest {
                model: mk("qwen3.5-plus"),
                api_key: Some("sk-qwen".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![ChatMessage::User { content: "hi".into() }],
                tools: vec![],
                thinking_level: ThinkingLevel::High,
                temperature: None,
                session_id: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    // 2. GLM-5 / Doubao Seed sends thinking: { type: "enabled" }
    let (tx, _rx) = mpsc::unbounded_channel();
    client
        .complete_stream(
            &CompletionRequest {
                model: mk("glm-5"),
                api_key: Some("sk-glm".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![ChatMessage::User { content: "hi".into() }],
                tools: vec![],
                thinking_level: ThinkingLevel::High,
                temperature: None,
                session_id: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    // 3. DeepSeek replays reasoning_content on assistant tool-call turns
    let (tx, _rx) = mpsc::unbounded_channel();
    client
        .complete_stream(
            &CompletionRequest {
                model: mk("deepseek-chat"),
                api_key: Some("sk-ds".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![
                    ChatMessage::User { content: "check".into() },
                    ChatMessage::Assistant {
                        content: "".into(),
                        reasoning: Some("先调用工具检查".into()),
                        reasoning_signature: None,
                        tool_calls: vec![ToolCallSpec {
                            id: "call_ds_1".into(),
                            name: "read_file".into(),
                            arguments: json!({"path":"a.txt"}),
                        }],
                    },
                    ChatMessage::ToolResult {
                        tool_call_id: "call_ds_1".into(),
                        tool_name: "read_file".into(),
                        content: "ok".into(),
                        is_error: false,
                    },
                ],
                tools: vec![],
                thinking_level: ThinkingLevel::High,
                temperature: None,
                session_id: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    let payloads = captured.lock().unwrap();
    assert_eq!(payloads[0]["enable_thinking"], true);
    assert!(payloads[0].get("reasoning_effort").is_none());
    assert_eq!(
        payloads[1]["thinking"],
        json!({ "type": "enabled", "clear_thinking": false })
    );
    assert_eq!(payloads[2]["thinking"], json!({ "type": "enabled" }));
    assert_eq!(payloads[2]["messages"][2]["reasoning_content"], "先调用工具检查");

    server.abort();
}

#[tokio::test]
async fn anthropic_relay_falls_back_to_bearer_auth_on_401() {
    use axum::http::HeaderMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();

    let app = Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap| {
            let h = hits_clone.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                let bearer = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if bearer != "Bearer sk-relay-claude" {
                    return (StatusCode::UNAUTHORIZED, "require bearer").into_response();
                }
                let sse = concat!(
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"relay ok\"}}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n"
                );
                Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m_relay_ant".into(),
        name: "relay/claude-sonnet-4-6".into(),
        provider: ProviderKind::Anthropic,
        base_url: format!("http://{addr}/v1"),
        model_id: "claude-sonnet-4-6".into(),
        context_window: 1_000_000,
        max_output_tokens: 64_000,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let resp = client
        .complete_stream(
            &CompletionRequest {
                model,
                api_key: Some("sk-relay-claude".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![ChatMessage::User { content: "hi".into() }],
                tools: vec![],
                thinking_level: ThinkingLevel::Off,
                temperature: None,
                session_id: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(resp.text, "relay ok");
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    server.abort();
}

#[tokio::test]
async fn anthropic_preserves_usage_against_zero_delta_handles_sse_error_and_multiblock_thinking() {
    use axum::Json;
    use serde_json::Value;
    use std::sync::Mutex;

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_clone = seen.clone();
    let call_num = Arc::new(AtomicUsize::new(0));
    let call_clone = call_num.clone();

    let app = Router::new().route(
        "/v1/messages",
        post(move |Json(payload): Json<Value>| {
            let s = seen_clone.clone();
            let n = call_clone.fetch_add(1, Ordering::SeqCst);
            async move {
                s.lock().unwrap().push(payload);
                if n == 0 {
                    // Proxy emits 0 placeholders in message_delta + 2 thinking blocks + redacted_thinking
                    let sse = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12000,\"cache_read_input_tokens\":8000,\"cache_creation_input_tokens\":500}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"第一段思考\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_part_1\"}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"enc_blob_xyz\"}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"thinking\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"第二段思考\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_part_2\"}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"text\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"text_delta\",\"text\":\"搞定\"}}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":0,\"output_tokens\":150,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}\n\n"
                    );
                    Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse))
                        .unwrap()
                } else if n == 1 {
                    let sse = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50}}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"收到多段思考\"}}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":10}}\n\n"
                    );
                    Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse))
                        .unwrap()
                } else {
                    // SSE mid-stream overflow error must surface as Err, not empty 0-token Ok
                    let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 210000 tokens > 200000 maximum\"}}\n\n";
                    Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse))
                        .unwrap()
                }
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m_ant_fix".into(),
        name: "custom/claude-opus-4-7".into(),
        provider: ProviderKind::Anthropic,
        base_url: format!("http://{addr}"),
        model_id: "claude-opus-4-7".into(),
        context_window: 1_000_000,
        max_output_tokens: 4096,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };

    // Call 1: custom-key Opus 4.7 must omit temperature even when requested (e.g. compaction)
    let (tx, _rx) = mpsc::unbounded_channel();
    let r1 = client
        .complete_stream(
            &CompletionRequest {
                model: model.clone(),
                api_key: Some("sk-ant-test".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![ChatMessage::User { content: "hi".into() }],
                tools: vec![],
                thinking_level: ThinkingLevel::Off,
                temperature: Some(0.2),
                session_id: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(r1.usage.input_tokens, 12_000);
    assert_eq!(r1.usage.cache_read_tokens, 8_000);
    assert_eq!(r1.usage.cache_write_tokens, 500);
    assert_eq!(r1.usage.output_tokens, 150);
    assert_eq!(r1.cache_usage_evidence.read, "reported");
    assert_eq!(r1.cache_usage_evidence.write, "reported");

    // Call 2: replay multi-block thinking + redacted_thinking intact
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let _r2 = client
        .complete_stream(
            &CompletionRequest {
                model: model.clone(),
                api_key: Some("sk-ant-test".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![
                    ChatMessage::User { content: "hi".into() },
                    ChatMessage::Assistant {
                        content: r1.text.clone(),
                        reasoning: r1.reasoning.clone(),
                        reasoning_signature: r1.reasoning_signature.clone(),
                        tool_calls: vec![],
                    },
                    ChatMessage::User { content: "继续".into() },
                ],
                tools: vec![],
                thinking_level: ThinkingLevel::High,
                temperature: None,
                session_id: None,
            },
            tx2,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    // Call 3: SSE error must return Err matching is_context_overflow_message
    let (tx3, _rx3) = mpsc::unbounded_channel();
    let err = client
        .complete_stream(
            &CompletionRequest {
                model,
                api_key: Some("sk-ant-test".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![ChatMessage::User { content: "too big".into() }],
                tools: vec![],
                thinking_level: ThinkingLevel::Off,
                temperature: None,
                session_id: None,
            },
            tx3,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(wuming_protocol::is_context_overflow_message(&err.to_string()));

    let bodies = seen.lock().unwrap();
    assert!(bodies[0].get("temperature").is_none(), "Opus 4.7 must not receive temperature");
    let asst_blocks = bodies[1]["messages"][1]["content"].as_array().unwrap();
    assert_eq!(asst_blocks[0]["type"], "thinking");
    assert_eq!(asst_blocks[0]["signature"], "sig_part_1");
    assert_eq!(asst_blocks[1]["type"], "redacted_thinking");
    assert_eq!(asst_blocks[1]["data"], "enc_blob_xyz");
    assert_eq!(asst_blocks[2]["type"], "thinking");
    assert_eq!(asst_blocks[2]["signature"], "sig_part_2");

    server.abort();
}

#[tokio::test]
async fn openai_compat_overflow_preserves_thinking_strips_old_reasoning_and_adapts_max_completion_tokens() {
    use axum::Json;
    use serde_json::Value;
    use std::sync::Mutex;

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_clone = seen.clone();
    let step = Arc::new(AtomicUsize::new(0));
    let step_clone = step.clone();

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(payload): Json<Value>| {
            let s = seen_clone.clone();
            let idx = step_clone.fetch_add(1, Ordering::SeqCst);
            async move {
                s.lock().unwrap().push(payload.clone());
                if idx == 0 {
                    // Chinese context overflow error must NOT strip thinking/stream_options
                    return (
                        StatusCode::BAD_REQUEST,
                        "{\"error\":{\"message\":\"输入过长，超出最大上下文限制\"}}",
                    )
                        .into_response();
                }
                if idx == 1 && payload.get("max_tokens").is_some() {
                    return (
                        StatusCode::BAD_REQUEST,
                        "{\"error\":{\"message\":\"Unsupported parameter: max_tokens. Use max_completion_tokens instead.\"}}",
                    )
                        .into_response();
                }
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20}}\n\n",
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

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m_oai_fix".into(),
        name: "oai/o3".into(),
        provider: ProviderKind::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        model_id: "o3-test".into(),
        context_window: 128_000,
        max_output_tokens: 4096,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };

    // Call 1: hits Chinese overflow 400 -> must fail on single attempt without stripping fields
    let (tx1, _rx1) = mpsc::unbounded_channel();
    let err = client
        .complete_stream(
            &CompletionRequest {
                model: model.clone(),
                api_key: Some("sk-test".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![
                    ChatMessage::User { content: "turn1".into() },
                    ChatMessage::Assistant {
                        content: "ans1".into(),
                        reasoning: Some("old turn reasoning should be stripped".into()),
                        reasoning_signature: None,
                        tool_calls: vec![],
                    },
                    ChatMessage::User { content: "turn2".into() },
                ],
                tools: vec![],
                thinking_level: ThinkingLevel::High,
                temperature: None,
                session_id: Some("ses_1".into()),
            },
            tx1,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(wuming_protocol::is_context_overflow_message(&err.to_string()));

    // Call 2: thinking + stream_options are STILL intact; adapts max_tokens -> max_completion_tokens
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let resp = client
        .complete_stream(
            &CompletionRequest {
                model,
                api_key: Some("sk-test".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![ChatMessage::User { content: "hi".into() }],
                tools: vec![],
                thinking_level: ThinkingLevel::High,
                temperature: None,
                session_id: Some("ses_1".into()),
            },
            tx2,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(resp.text, "ok");

    let bodies = seen.lock().unwrap();
    // Call 1 made only 1 request (did NOT retry-strip on overflow) and stripped old turn reasoning_content
    assert_eq!(bodies.len(), 3);
    assert!(bodies[0]["messages"][2].get("reasoning_content").is_none());
    // Call 2 still had reasoning_effort & stream_options preserved, then adapted to max_completion_tokens
    assert_eq!(bodies[1]["reasoning_effort"], "high");
    assert!(bodies[1].get("stream_options").is_some());
    assert_eq!(bodies[2]["max_completion_tokens"], 4096);
    assert!(bodies[2].get("max_tokens").is_none());

    server.abort();
}

#[tokio::test]
async fn openai_responses_replays_encrypted_reasoning_and_surfaces_sse_overflow_as_provider_status() {
    use axum::Json;
    use serde_json::Value;
    use std::sync::Mutex;

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_clone = seen.clone();
    let step = Arc::new(AtomicUsize::new(0));
    let step_clone = step.clone();

    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(payload): Json<Value>| {
            let s = seen_clone.clone();
            let idx = step_clone.fetch_add(1, Ordering::SeqCst);
            async move {
                s.lock().unwrap().push(payload);
                let sse = if idx == 0 {
                    concat!(
                        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"encrypted_content\":\"enc_cot_abc\"}}\n\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"第一步完成\"}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":20}}}\n\n"
                    )
                } else {
                    "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"Your input exceeds the context window of this model.\"}}}\n\n"
                };
                Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m_resp_enc".into(),
        name: "openai/gpt-5.4".into(),
        provider: ProviderKind::OpenAiResponses,
        base_url: format!("http://{addr}/v1"),
        model_id: "gpt-5.4".into(),
        context_window: 272_000,
        max_output_tokens: 4096,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };

    let (tx1, _rx1) = mpsc::unbounded_channel();
    let r1 = client
        .complete_stream(
            &CompletionRequest {
                model: model.clone(),
                api_key: Some("sk-test".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![ChatMessage::User { content: "step1".into() }],
                tools: vec![],
                thinking_level: ThinkingLevel::High,
                temperature: None,
                session_id: Some("ses_resp_1".into()),
            },
            tx1,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(r1.reasoning_signature.is_some());

    // Turn 2: replays encrypted reasoning item and receives SSE response.failed overflow as ProviderStatus
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let err = client
        .complete_stream(
            &CompletionRequest {
                model,
                api_key: Some("sk-test".into()),
                official_auth: None,
                system_prompt: "sys".into(),
                messages: vec![
                    ChatMessage::User { content: "step1".into() },
                    ChatMessage::Assistant {
                        content: r1.text.clone(),
                        reasoning: r1.reasoning.clone(),
                        reasoning_signature: r1.reasoning_signature.clone(),
                        tool_calls: vec![],
                    },
                    ChatMessage::User { content: "step2".into() },
                ],
                tools: vec![],
                thinking_level: ThinkingLevel::High,
                temperature: None,
                session_id: Some("ses_resp_1".into()),
            },
            tx2,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    match err {
        wuming_ai::AiError::ProviderStatus { status, body } => {
            assert_eq!(status, 400);
            assert!(wuming_protocol::is_context_overflow_message(&body));
        }
        other => panic!("expected ProviderStatus for SSE overflow, got {other:?}"),
    }

    let bodies = seen.lock().unwrap();
    let input = bodies[1]["input"].as_array().unwrap();
    assert!(
        input.iter().any(|it| it["type"] == "reasoning" && it["encrypted_content"] == "enc_cot_abc"),
        "encrypted reasoning item must be replayed on subsequent Responses turns"
    );

    server.abort();
}

#[tokio::test]
async fn unrelated_400_errors_never_permanently_blacklist_prompt_caching() {
    use axum::Json;
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    let anth_calls = Arc::new(AtomicUsize::new(0));
    let anth_calls_c = anth_calls.clone();
    let anth_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let anth_bodies_c = anth_bodies.clone();

    let oai_calls = Arc::new(AtomicUsize::new(0));
    let oai_calls_c = oai_calls.clone();
    let oai_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let oai_bodies_c = oai_bodies.clone();

    let app = Router::new()
        .route(
            "/v1/messages",
            post(move |Json(body): Json<Value>| {
                let calls = anth_calls_c.clone();
                let bodies = anth_bodies_c.clone();
                async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    bodies.lock().unwrap().push(body);
                    if n == 0 {
                        // Contains the word "system", previously falsely blacklisted cache_control!
                        return (StatusCode::BAD_REQUEST, "transient internal system error").into_response();
                    }
                    let sse = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":100}}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n"
                    );
                    Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse))
                        .unwrap()
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let calls = oai_calls_c.clone();
                let bodies = oai_bodies_c.clone();
                async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    bodies.lock().unwrap().push(body);
                    if n < 3 {
                        // Unrelated 400 that still fails even after stripping optional fields -> must NOT blacklist prompt_cache_key!
                        return (StatusCode::BAD_REQUEST, "bad user tool payload").into_response();
                    }
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":2,\"prompt_tokens_details\":{\"cached_tokens\":100}}}\n\ndata: [DONE]\n\n";
                    Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse))
                        .unwrap()
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let anth_model = ModelProfile {
        id: "m-anth".into(),
        name: "claude".into(),
        provider: ProviderKind::Anthropic,
        base_url: format!("http://{addr}"),
        model_id: "claude-sonnet-4-6".into(),
        context_window: 200_000,
        max_output_tokens: 4096,
        is_default: false,
        has_api_key: true,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let anth_req = CompletionRequest {
        model: anth_model,
        api_key: Some("sk-anth".into()),
        official_auth: None,
        system_prompt: "stable system".into(),
        messages: vec![
            ChatMessage::User { content: "u1".into() },
            ChatMessage::Assistant {
                content: "a1".into(),
                reasoning: None,
                reasoning_signature: None,
                tool_calls: vec![],
            },
            ChatMessage::User { content: "u2".into() },
        ],
        tools: vec![],
        thinking_level: ThinkingLevel::Off,
        temperature: None,
        session_id: Some("ses_anth_1".into()),
    };
    // Call 1 fails with "transient internal system error"
    let (tx, _rx) = mpsc::unbounded_channel();
    assert!(client.complete_stream(&anth_req, tx, CancellationToken::new()).await.is_err());
    // Call 2 MUST still send cache_control (both system + rolling 2 user breakpoints)!
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let resp = client.complete_stream(&anth_req, tx2, CancellationToken::new()).await.unwrap();
    assert_eq!(resp.usage.cache_read_tokens, 100);
    {
        let bodies = anth_bodies.lock().unwrap();
        let last = bodies.last().unwrap();
        assert!(last["system"][0].get("cache_control").is_some(), "system cache_control must remain enabled");
        assert!(last["messages"][0]["content"][0].get("cache_control").is_some(), "penultimate user breakpoint must be set");
        assert!(last["messages"][2]["content"][0].get("cache_control").is_some(), "last user breakpoint must be set");
    }

    let oai_model = ModelProfile {
        id: "m-oai".into(),
        name: "gpt".into(),
        provider: ProviderKind::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        model_id: "gpt-4o".into(),
        context_window: 128_000,
        max_output_tokens: 4096,
        is_default: false,
        has_api_key: true,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let oai_req = CompletionRequest {
        model: oai_model,
        api_key: Some("sk-oai".into()),
        official_auth: None,
        system_prompt: "sys".into(),
        messages: vec![ChatMessage::User { content: "hello".into() }],
        tools: vec![],
        thinking_level: ThinkingLevel::Off,
        temperature: None,
        session_id: Some("ses_oai_1".into()),
    };
    // First call fails across fallback retries -> must NOT blacklist prompt_cache_key
    let (tx3, _rx3) = mpsc::unbounded_channel();
    assert!(client.complete_stream(&oai_req, tx3, CancellationToken::new()).await.is_err());
    // Subsequent call MUST still include prompt_cache_key!
    let (tx4, _rx4) = mpsc::unbounded_channel();
    let oai_resp = client.complete_stream(&oai_req, tx4, CancellationToken::new()).await.unwrap();
    assert_eq!(oai_resp.usage.cache_read_tokens, 100);
    {
        let bodies = oai_bodies.lock().unwrap();
        assert_eq!(
            bodies.last().unwrap()["prompt_cache_key"],
            "ses_oai_1",
            "prompt_cache_key must NOT be blacklisted after an unrelated 400 error"
        );
    }

    server.abort();
}

#[tokio::test]
async fn openai_stream_retries_after_mid_stream_body_decode_disconnect() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = attempts.clone();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let count = attempts_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                if count == 0 {
                    // Send a partial chunked SSE frame (so reasoning delta IS emitted),
                    // then abruptly close the TCP stream without sending the terminating `0\r\n\r\n`.
                    // This reliably produces reqwest::Error Kind::Decode ("error decoding response body").
                    let chunk = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"半截思考\"}}]}\n\n";
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n",
                        chunk.len(),
                        chunk
                    );
                    let _ = socket.write_all(raw.as_bytes()).await;
                    let _ = socket.flush().await;
                    drop(socket);
                } else {
                    let body = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"重试成功\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(raw.as_bytes()).await;
                    let _ = socket.flush().await;
                }
            });
        }
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m-retry".into(),
        name: "mock-unstable".into(),
        provider: ProviderKind::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        model_id: "gpt-test".into(),
        context_window: 128_000,
        max_output_tokens: 1024,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let req = CompletionRequest {
        model,
        api_key: Some("sk-test".into()),
        official_auth: None,
        system_prompt: "sys".into(),
        messages: vec![ChatMessage::User { content: "hi".into() }],
        tools: vec![],
        thinking_level: ThinkingLevel::Medium,
        temperature: None,
        session_id: None,
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let resp = client
        .complete_stream(&req, tx, CancellationToken::new())
        .await
        .expect("mid-stream decode disconnect should retry and succeed");

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(resp.text, "重试成功");

    let mut saw_partial_reasoning = false;
    let mut saw_retrying = false;
    let mut retrying_err = String::new();
    while let Ok(delta) = rx.try_recv() {
        match delta {
            StreamDelta::Reasoning(r) if r == "半截思考" => saw_partial_reasoning = true,
            StreamDelta::Retrying {
                attempt,
                next_attempt,
                error,
                ..
            } => {
                assert_eq!(attempt, 1);
                assert_eq!(next_attempt, 2);
                saw_retrying = true;
                retrying_err = error;
            }
            _ => {}
        }
    }
    assert!(saw_partial_reasoning, "first attempt should have emitted partial reasoning");
    assert!(saw_retrying, "client must emit StreamDelta::Retrying to reset partial UI draft");
    assert!(
        retrying_err.contains("error decoding response body") && retrying_err.contains("("),
        "formatted reqwest error should preserve underlying cause, got: {retrying_err}"
    );

    server.abort();
}

#[tokio::test]
async fn openai_json_content_type_falls_back_to_sse_and_retries_empty_body() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = attempts.clone();

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let count = attempts_clone.fetch_add(1, Ordering::SeqCst);
            async move {
                if count == 0 {
                    return Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(""))
                        .unwrap();
                }
                // Mislabelled content-type: application/json with actual SSE payload
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"兼容回退成功\"}}]}\n\n",
                    "data: [DONE]\n\n"
                );
                Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = AiClient::new();
    let model = ModelProfile {
        id: "m-fallback".into(),
        name: "mock-json-sse".into(),
        provider: ProviderKind::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        model_id: "gpt-test".into(),
        context_window: 128_000,
        max_output_tokens: 1024,
        has_api_key: true,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let req = CompletionRequest {
        model,
        api_key: Some("sk-test".into()),
        official_auth: None,
        system_prompt: "sys".into(),
        messages: vec![ChatMessage::User { content: "hi".into() }],
        tools: vec![],
        thinking_level: ThinkingLevel::Off,
        temperature: None,
        session_id: None,
    };

    let (tx, _rx) = mpsc::unbounded_channel();
    let resp = client
        .complete_stream(&req, tx, CancellationToken::new())
        .await
        .expect("empty JSON body should retry and mislabelled SSE should parse cleanly");

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(resp.text, "兼容回退成功");

    server.abort();
}
