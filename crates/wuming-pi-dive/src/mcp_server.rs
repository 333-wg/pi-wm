//! Standard MCP Server (JSON-RPC 2.0 over stdio or loopback HTTP with Bearer token)
//! exposing all 9 Pi-Dive tools (1:1 parity with Freefall's `freefall mcp`):
//! - `pi_dive_observe`
//! - `pi_dive_run_task`
//! - `pi_dive_task_status`
//! - `pi_dive_tasks`
//! - `pi_dive_act`
//! - `pi_dive_decide`
//! - `pi_dive_point`
//! - `pi_dive_stop`
//! - `pi_dive_set_mode`

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::brain::PiDiveRuntime;
use crate::decider::DecisionQuestion;
use crate::protocol::Mode;

pub fn mcp_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "pi_dive_observe",
            "description": "Return the latest screen JPEG, frame sequence, mode, frontmost app, accessibility element count and tasks.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "pi_dive_run_task",
            "description": "Start a Pi-Dive desktop task (supports single tasks, instant commands, saved routines, and multi-task numbered/Markdown checklists) in the current mode or override mode (dry-run, background, drive, guide). Returns task id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Natural language task, multi-task checklist, or instant command" },
                    "mode": { "type": "string", "enum": ["dry-run", "background", "drive", "guide"] },
                    "provider": { "type": "string", "description": "Optional vendor:model override" }
                },
                "required": ["text"]
            }
        }),
        json!({
            "name": "pi_dive_task_status",
            "description": "Look up one Pi-Dive task by numeric id.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "integer" } },
                "required": ["id"]
            }
        }),
        json!({
            "name": "pi_dive_tasks",
            "description": "List recent Pi-Dive tasks and their states/outcomes.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "pi_dive_act",
            "description": "Execute up to 12 validated Pi-Dive command lines (including click, type, press KEY, press #N, press \"Name\", press button \"Name\", open, scroll) in order through the SafetyGate in the current mode.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lines": { "type": "array", "items": { "type": "string" } },
                    "mode": { "type": "string", "enum": ["dry-run", "background", "drive", "guide"] }
                },
                "required": ["lines"]
            }
        }),
        json!({
            "name": "pi_dive_point",
            "description": "Locate a UI target by description from the accessibility tree and press it safely.",
            "inputSchema": {
                "type": "object",
                "properties": { "instruction": { "type": "string" } },
                "required": ["instruction"]
            }
        }),
        json!({
            "name": "pi_dive_decide",
            "description": "Ask fast typed predicate/choice/score questions about the current screen without acting.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "questions": { "type": "array", "items": { "type": "object" } }
                },
                "required": ["questions"]
            }
        }),
        json!({
            "name": "pi_dive_stop",
            "description": "Immediately cancel active tasks, pending confirmations, live sessions, and release held keys.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "pi_dive_set_mode",
            "description": "Switch Pi-Dive input mode (dry-run, background, drive, guide).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["dry-run", "background", "drive", "guide"] }
                },
                "required": ["mode"]
            }
        }),
    ]
}

/// Dispatch one MCP JSON-RPC 2.0 request against a live `PiDiveRuntime`.
pub async fn handle_mcp_jsonrpc(rt: &PiDiveRuntime, req: &Value) -> Value {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(json!({}));

    match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "pi-dive", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
        "notifications/initialized" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": mcp_tool_definitions() }
        }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call_pi_dive_tool(rt, name, &args).await {
                Ok(content) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "content": content, "isError": false }
                }),
                Err(err) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": err }],
                        "isError": true
                    }
                }),
            }
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {other}") }
        }),
    }
}

/// Execute one of the 9 Pi-Dive MCP tools, returning MCP content items (text + optional JPEG image).
pub async fn call_pi_dive_tool(
    rt: &PiDiveRuntime,
    name: &str,
    args: &Value,
) -> Result<Vec<Value>, String> {
    match name {
        "pi_dive_observe" => {
            let (_, _, mut meta) = rt.observe()?;
            let jpeg = meta
                .as_object_mut()
                .and_then(|o| o.remove("jpeg"))
                .and_then(|v| v.as_str().map(ToString::to_string))
                .unwrap_or_default();
            Ok(vec![
                json!({ "type": "text", "text": meta.to_string() }),
                json!({ "type": "image", "data": jpeg, "mimeType": "image/jpeg" }),
            ])
        }
        "pi_dive_run_task" => {
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required 'text'".to_string())?
                .to_string();
            let mode = args.get("mode").and_then(Value::as_str).and_then(Mode::parse);
            let provider = args.get("provider").and_then(Value::as_str).map(ToString::to_string);
            let task = rt.start_task(text, mode, provider, None).await?;
            Ok(vec![json!({
                "type": "text",
                "text": serde_json::to_string_pretty(&task).unwrap_or_default()
            })])
        }
        "pi_dive_task_status" => {
            let id = args
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| "missing numeric 'id'".to_string())?;
            let task = rt
                .get_task(id)
                .ok_or_else(|| format!("unknown task id {id}"))?;
            Ok(vec![json!({
                "type": "text",
                "text": serde_json::to_string_pretty(&task).unwrap_or_default()
            })])
        }
        "pi_dive_tasks" => {
            let list = rt.list_tasks();
            Ok(vec![json!({
                "type": "text",
                "text": serde_json::to_string_pretty(&list).unwrap_or_default()
            })])
        }
        "pi_dive_act" => {
            let lines: Vec<String> = args
                .get("lines")
                .and_then(Value::as_array)
                .ok_or_else(|| "missing 'lines' array".to_string())?
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect();
            let mode = args.get("mode").and_then(Value::as_str).and_then(Mode::parse);
            let res = rt.act_lines(&lines, mode).await?;
            Ok(vec![json!({
                "type": "text",
                "text": serde_json::to_string_pretty(&res).unwrap_or_default()
            })])
        }
        "pi_dive_point" => {
            let instr = args
                .get("instruction")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing 'instruction'".to_string())?;
            let res = rt.point_instruction(instr).await?;
            Ok(vec![json!({
                "type": "text",
                "text": serde_json::to_string_pretty(&res).unwrap_or_default()
            })])
        }
        "pi_dive_decide" => {
            let qs: Vec<DecisionQuestion> = serde_json::from_value(
                args.get("questions").cloned().unwrap_or(json!([])),
            )
            .map_err(|e| format!("invalid questions: {e}"))?;
            let ans = rt.decide(&qs, None).await?;
            Ok(vec![json!({
                "type": "text",
                "text": serde_json::to_string_pretty(&ans).unwrap_or_default()
            })])
        }
        "pi_dive_stop" => {
            let res = rt.stop_all("stopped via MCP pi_dive_stop");
            Ok(vec![json!({ "type": "text", "text": res.to_string() })])
        }
        "pi_dive_set_mode" => {
            let m_str = args
                .get("mode")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing 'mode'".to_string())?;
            let mode = Mode::parse(m_str).ok_or_else(|| format!("unknown mode '{m_str}'"))?;
            let updated = rt.set_mode(mode, None)?;
            Ok(vec![json!({
                "type": "text",
                "text": serde_json::to_string_pretty(&updated).unwrap_or_default()
            })])
        }
        other => Err(format!("unknown pi-dive tool '{other}'")),
    }
}

/// Run Pi-Dive MCP server over stdio (`wuming pi-dive mcp`).
pub async fn serve_mcp_stdio(rt: PiDiveRuntime) -> Result<(), String> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin).lines();
    while let Ok(Some(line)) = reader.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let resp = handle_mcp_jsonrpc(&rt, &req).await;
        if req.get("id").is_some() {
            let mut out = serde_json::to_string(&resp).unwrap_or_default();
            out.push('\n');
            stdout
                .write_all(out.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            let _ = stdout.flush().await;
        }
    }
    Ok(())
}
