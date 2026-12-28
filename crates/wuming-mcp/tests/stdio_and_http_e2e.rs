use axum::{routing::post, Json, Router};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tempfile::tempdir;
use tokio::net::TcpListener;
use wuming_mcp::{McpManager, McpServerConfig};

#[tokio::test]
async fn http_mcp_paginated_discovery_and_tool_call() {
    let app = Router::new().route(
        "/mcp",
        post(|Json(req): Json<Value>| async move {
            let id = req.get("id").cloned().unwrap_or(json!(1));
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            let result = match method {
                "tools/list" => {
                    let cursor = req.pointer("/params/cursor").and_then(Value::as_str);
                    if cursor.is_none() {
                        json!({
                            "tools": [{ "name": "ping", "description": "Ping tool", "inputSchema": { "type": "object" } }],
                            "nextCursor": "page2"
                        })
                    } else {
                        json!({
                            "tools": [{ "name": "echo", "description": "Echo tool", "inputSchema": { "type": "object" } }]
                        })
                    }
                }
                "tools/call" => {
                    let msg = req
                        .pointer("/params/arguments/msg")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    json!({ "content": [{ "type": "text", "text": format!("echo:{msg}") }] })
                }
                _ => json!({}),
            };
            Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let data = tempdir().unwrap();
    let mgr = McpManager::new(data.path());
    let cfg = McpServerConfig {
        enabled: true,
        command: None,
        args: vec![],
        env: BTreeMap::new(),
        url: Some(format!("http://{addr}/mcp")),
        headers: BTreeMap::new(),
    };

    mgr.configure_server(None, "global", "mock-http", cfg)
        .unwrap();
    // Untrusted server must fail closed
    assert!(mgr.discover_tools(None, "mock-http").await.is_err());

    mgr.trust_server(None, "global", "mock-http").unwrap();
    let tools = mgr.discover_tools(None, "mock-http").await.unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].name, "ping");
    assert_eq!(tools[1].name, "echo");

    let call_res = mgr
        .call_tool(None, "mock-http", "echo", &json!({ "msg": "rust-mcp" }))
        .await
        .unwrap();
    assert_eq!(call_res["content"][0]["text"], "echo:rust-mcp");

    server.abort();
}
