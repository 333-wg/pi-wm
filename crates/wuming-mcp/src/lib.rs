use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use wuming_protocol::McpServerSummary;

const MAX_DISCOVERY_PAGES: usize = 20;
const MAX_DISCOVERED_TOOLS: usize = 100;

#[derive(Debug, Error)]
pub enum McpError {
    #[error("server not found: {0}")]
    NotFound(String),
    #[error("server '{0}' is untrusted or its configuration changed since approval")]
    Untrusted(String),
    #[error("invalid mcp configuration: {0}")]
    InvalidConfig(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("timeout waiting for MCP server")]
    Timeout,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

fn default_true() -> bool {
    true
}

impl McpServerConfig {
    pub fn transport_kind(&self) -> Result<&'static str, McpError> {
        if let Some(ref cmd) = self.command {
            if !cmd.trim().is_empty() {
                return Ok("stdio");
            }
        }
        if let Some(ref url) = self.url {
            if url.starts_with("http://") || url.starts_with("https://") {
                return Ok("http");
            }
        }
        Err(McpError::InvalidConfig(
            "MCP server must specify either 'command' or an http(s) 'url'".into(),
        ))
    }

    pub fn canonical_digest(&self) -> String {
        let canonical = json!({
            "command": self.command,
            "args": self.args,
            "env": self.env,
            "url": self.url,
            "headers": self.headers,
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        hex::encode(hasher.finalize())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolSpec {
    pub server_id: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    trusted_digests: BTreeMap<String, String>,
}

#[derive(Clone)]
pub struct McpManager {
    data_dir: PathBuf,
}

impl McpManager {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            data_dir: data_dir.as_ref().to_path_buf(),
        }
    }

    fn config_path(&self, workspace_root: Option<&Path>, scope: &str) -> Result<PathBuf, McpError> {
        match scope {
            "global" => Ok(self.data_dir.join("mcp.json")),
            _ => {
                let ws = workspace_root
                    .ok_or_else(|| McpError::InvalidConfig("workspace required".into()))?;
                Ok(ws.join(".wuming").join("mcp.json"))
            }
        }
    }

    fn trust_path(&self, workspace_root: Option<&Path>, scope: &str) -> Result<PathBuf, McpError> {
        match scope {
            "global" => Ok(self.data_dir.join("mcp-permissions.json")),
            _ => {
                let ws = workspace_root
                    .ok_or_else(|| McpError::InvalidConfig("workspace required".into()))?;
                Ok(ws.join(".wuming").join("mcp-permissions.json"))
            }
        }
    }

    fn read_configs_from(path: &Path) -> BTreeMap<String, McpServerConfig> {
        if fs::symlink_metadata(path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return BTreeMap::new();
        }
        let Ok(raw) = fs::read_to_string(path) else {
            return BTreeMap::new();
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            return BTreeMap::new();
        };
        let map_val = val
            .get("servers")
            .or_else(|| val.get("mcpServers"))
            .or_else(|| val.get("mcp_servers"))
            .and_then(Value::as_object);
        let Some(obj) = map_val else {
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        for (k, v) in obj {
            if let Ok(cfg) = serde_json::from_value::<McpServerConfig>(v.clone()) {
                out.insert(k.clone(), cfg);
            }
        }
        out
    }

    fn read_trust_from(path: &Path) -> BTreeMap<String, String> {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<TrustFile>(&s).ok())
            .map(|f| f.trusted_digests)
            .unwrap_or_default()
    }

    fn write_configs_to(
        path: &Path,
        configs: &BTreeMap<String, McpServerConfig>,
    ) -> Result<(), McpError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = json!({ "servers": configs });
        fs::write(path, serde_json::to_string_pretty(&body)?)?;
        Ok(())
    }

    fn write_trust_to(
        path: &Path,
        digests: &BTreeMap<String, String>,
    ) -> Result<(), McpError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = TrustFile {
            trusted_digests: digests.clone(),
        };
        fs::write(path, serde_json::to_string_pretty(&body)?)?;
        Ok(())
    }

    pub fn list_servers(&self, workspace_root: Option<&Path>) -> Vec<McpServerSummary> {
        let mut merged: HashMap<String, (String, McpServerConfig, bool)> = HashMap::new();

        if let (Ok(cfg_p), Ok(tr_p)) = (
            self.config_path(None, "global"),
            self.trust_path(None, "global"),
        ) {
            let trust = Self::read_trust_from(&tr_p);
            for (id, cfg) in Self::read_configs_from(&cfg_p) {
                let digest = cfg.canonical_digest();
                let trusted = trust.get(&id).map(String::as_str) == Some(digest.as_str());
                merged.insert(id, ("global".into(), cfg, trusted));
            }
        }

        if let Some(ws) = workspace_root {
            if let (Ok(cfg_p), Ok(tr_p)) = (
                self.config_path(Some(ws), "workspace"),
                self.trust_path(Some(ws), "workspace"),
            ) {
                let trust = Self::read_trust_from(&tr_p);
                for (id, cfg) in Self::read_configs_from(&cfg_p) {
                    let digest = cfg.canonical_digest();
                    let trusted = trust.get(&id).map(String::as_str) == Some(digest.as_str());
                    merged.insert(id, ("workspace".into(), cfg, trusted));
                }
            }
        }

        let mut list: Vec<McpServerSummary> = merged
            .into_iter()
            .map(|(id, (scope, cfg, trusted))| {
                let transport = cfg.transport_kind().unwrap_or("invalid").to_string();
                let discovery_status = if !cfg.enabled {
                    "disabled"
                } else if !trusted {
                    "untrusted"
                } else {
                    "ready"
                };
                McpServerSummary {
                    id,
                    scope,
                    transport,
                    config_digest: cfg.canonical_digest(),
                    trusted,
                    enabled: cfg.enabled,
                    discovery_status: discovery_status.into(),
                    tool_count: 0,
                }
            })
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    pub fn configure_server(
        &self,
        workspace_root: Option<&Path>,
        scope: &str,
        id: &str,
        cfg: McpServerConfig,
    ) -> Result<McpServerSummary, McpError> {
        let transport = cfg.transport_kind()?;
        let cfg_p = self.config_path(workspace_root, scope)?;
        let tr_p = self.trust_path(workspace_root, scope)?;

        let mut configs = Self::read_configs_from(&cfg_p);
        configs.insert(id.to_string(), cfg.clone());
        Self::write_configs_to(&cfg_p, &configs)?;

        // Always revoke prior trust on config write
        let mut trust = Self::read_trust_from(&tr_p);
        trust.remove(id);
        Self::write_trust_to(&tr_p, &trust)?;

        Ok(McpServerSummary {
            id: id.to_string(),
            scope: scope.to_string(),
            transport: transport.into(),
            config_digest: cfg.canonical_digest(),
            trusted: false,
            enabled: cfg.enabled,
            discovery_status: "untrusted".into(),
            tool_count: 0,
        })
    }

    pub fn trust_server(
        &self,
        workspace_root: Option<&Path>,
        scope: &str,
        id: &str,
    ) -> Result<McpServerSummary, McpError> {
        let cfg_p = self.config_path(workspace_root, scope)?;
        let tr_p = self.trust_path(workspace_root, scope)?;
        let configs = Self::read_configs_from(&cfg_p);
        let cfg = configs
            .get(id)
            .ok_or_else(|| McpError::NotFound(id.to_string()))?;
        let digest = cfg.canonical_digest();
        let mut trust = Self::read_trust_from(&tr_p);
        trust.insert(id.to_string(), digest.clone());
        Self::write_trust_to(&tr_p, &trust)?;

        Ok(McpServerSummary {
            id: id.to_string(),
            scope: scope.to_string(),
            transport: cfg.transport_kind()?.into(),
            config_digest: digest,
            trusted: true,
            enabled: cfg.enabled,
            discovery_status: if cfg.enabled { "ready" } else { "disabled" }.into(),
            tool_count: 0,
        })
    }

    pub fn untrust_server(
        &self,
        workspace_root: Option<&Path>,
        scope: &str,
        id: &str,
    ) -> Result<(), McpError> {
        let tr_p = self.trust_path(workspace_root, scope)?;
        let mut trust = Self::read_trust_from(&tr_p);
        trust.remove(id);
        Self::write_trust_to(&tr_p, &trust)?;
        Ok(())
    }

    pub fn get_server_config(
        &self,
        workspace_root: Option<&Path>,
        id: &str,
    ) -> Result<(String, McpServerConfig), McpError> {
        for scope in ["workspace", "global"] {
            let Ok(cfg_p) = self.config_path(workspace_root, scope) else {
                continue;
            };
            let configs = Self::read_configs_from(&cfg_p);
            if let Some(cfg) = configs.get(id) {
                return Ok((scope.to_string(), cfg.clone()));
            }
        }
        Err(McpError::NotFound(id.to_string()))
    }

    pub fn remove_server(
        &self,
        workspace_root: Option<&Path>,
        id: &str,
    ) -> Result<(), McpError> {
        let (scope, _) = self.get_server_config(workspace_root, id)?;
        let cfg_p = self.config_path(workspace_root, &scope)?;
        let tr_p = self.trust_path(workspace_root, &scope)?;
        let mut configs = Self::read_configs_from(&cfg_p);
        configs.remove(id);
        Self::write_configs_to(&cfg_p, &configs)?;
        let mut trust = Self::read_trust_from(&tr_p);
        trust.remove(id);
        Self::write_trust_to(&tr_p, &trust)?;
        Ok(())
    }

    pub fn set_enabled(
        &self,
        workspace_root: Option<&Path>,
        id: &str,
        enabled: bool,
    ) -> Result<McpServerSummary, McpError> {
        let (scope, mut cfg) = self.get_server_config(workspace_root, id)?;
        let cfg_p = self.config_path(workspace_root, &scope)?;
        let tr_p = self.trust_path(workspace_root, &scope)?;
        let old_digest = cfg.canonical_digest();
        let mut trust = Self::read_trust_from(&tr_p);
        let was_trusted = trust.get(id).map(String::as_str) == Some(old_digest.as_str());

        cfg.enabled = enabled;
        let new_digest = cfg.canonical_digest();
        let mut configs = Self::read_configs_from(&cfg_p);
        configs.insert(id.to_string(), cfg.clone());
        Self::write_configs_to(&cfg_p, &configs)?;

        if was_trusted {
            trust.insert(id.to_string(), new_digest.clone());
            Self::write_trust_to(&tr_p, &trust)?;
        }

        let discovery_status = if !cfg.enabled {
            "disabled"
        } else if !was_trusted {
            "untrusted"
        } else {
            "ready"
        };
        Ok(McpServerSummary {
            id: id.to_string(),
            scope,
            transport: cfg.transport_kind()?.into(),
            config_digest: new_digest,
            trusted: was_trusted,
            enabled: cfg.enabled,
            discovery_status: discovery_status.into(),
            tool_count: 0,
        })
    }

    fn resolve_trusted(
        &self,
        workspace_root: Option<&Path>,
        id: &str,
    ) -> Result<McpServerConfig, McpError> {
        for scope in ["workspace", "global"] {
            let Ok(cfg_p) = self.config_path(workspace_root, scope) else {
                continue;
            };
            let Ok(tr_p) = self.trust_path(workspace_root, scope) else {
                continue;
            };
            let configs = Self::read_configs_from(&cfg_p);
            if let Some(cfg) = configs.get(id) {
                if !cfg.enabled {
                    return Err(McpError::Untrusted(format!("{id} (disabled)")));
                }
                let trust = Self::read_trust_from(&tr_p);
                let digest = cfg.canonical_digest();
                if trust.get(id).map(String::as_str) != Some(digest.as_str()) {
                    return Err(McpError::Untrusted(id.to_string()));
                }
                return Ok(cfg.clone());
            }
        }
        Err(McpError::NotFound(id.to_string()))
    }

    pub async fn discover_tools(
        &self,
        workspace_root: Option<&Path>,
        server_id: &str,
    ) -> Result<Vec<McpToolSpec>, McpError> {
        let cfg = self.resolve_trusted(workspace_root, server_id)?;
        match cfg.transport_kind()? {
            "stdio" => discover_stdio_tools(server_id, &cfg).await,
            "http" => discover_http_tools(server_id, &cfg).await,
            other => Err(McpError::InvalidConfig(other.into())),
        }
    }

    pub async fn call_tool(
        &self,
        workspace_root: Option<&Path>,
        server_id: &str,
        tool_name: &str,
        arguments: &Value,
    ) -> Result<Value, McpError> {
        let cfg = self.resolve_trusted(workspace_root, server_id)?;
        match cfg.transport_kind()? {
            "stdio" => call_stdio_tool(&cfg, tool_name, arguments).await,
            "http" => call_http_tool(&cfg, tool_name, arguments).await,
            other => Err(McpError::InvalidConfig(other.into())),
        }
    }
}

async fn stdio_exchange(
    cfg: &McpServerConfig,
    requests: Vec<Value>,
) -> Result<Vec<Value>, McpError> {
    let command = cfg
        .command
        .as_deref()
        .ok_or_else(|| McpError::InvalidConfig("missing stdio command".into()))?;
    let mut cmd = Command::new(command);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    cmd.args(&cfg.args)
        .envs(&cfg.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd.spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| McpError::Protocol("missing child stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| McpError::Protocol("missing child stdout".into()))?;
    let mut reader = BufReader::new(stdout).lines();

    let send_recv = async {
        // Initialize handshake
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "wuming-rust", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        write_json_line(&mut stdin, &init_req).await?;
        let _init_resp = read_matching_response(&mut reader, 1).await?;

        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        write_json_line(&mut stdin, &notif).await?;

        let mut replies = Vec::with_capacity(requests.len());
        for (idx, mut req) in requests.into_iter().enumerate() {
            let id = (idx + 2) as u64;
            req["jsonrpc"] = json!("2.0");
            req["id"] = json!(id);
            write_json_line(&mut stdin, &req).await?;
            let reply = read_matching_response(&mut reader, id).await?;
            replies.push(reply);
        }
        Ok::<Vec<Value>, McpError>(replies)
    };

    let result = tokio::time::timeout(Duration::from_secs(20), send_recv)
        .await
        .map_err(|_| McpError::Timeout)?;
    let _ = child.kill().await;
    result
}

async fn write_json_line(
    stdin: &mut tokio::process::ChildStdin,
    val: &Value,
) -> Result<(), McpError> {
    let mut line = serde_json::to_string(val)?;
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

async fn read_matching_response(
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    expected_id: u64,
) -> Result<Value, McpError> {
    while let Some(line) = reader.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|e| McpError::Protocol(format!("non-JSON stdout from MCP server: {e}")))?;
        if val.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(McpError::Protocol("invalid jsonrpc version".into()));
        }
        if val.get("id").and_then(Value::as_u64) == Some(expected_id) {
            if let Some(err) = val.get("error") {
                return Err(McpError::Protocol(format!("MCP error: {err}")));
            }
            return val
                .get("result")
                .cloned()
                .ok_or_else(|| McpError::Protocol("missing result in MCP reply".into()));
        }
    }
    Err(McpError::Protocol("MCP server closed stdout unexpectedly".into()))
}

async fn discover_stdio_tools(
    server_id: &str,
    cfg: &McpServerConfig,
) -> Result<Vec<McpToolSpec>, McpError> {
    let replies = stdio_exchange(
        cfg,
        vec![json!({ "method": "tools/list", "params": {} })],
    )
    .await?;
    parse_tools_page(server_id, &replies[0])
}

async fn call_stdio_tool(
    cfg: &McpServerConfig,
    tool_name: &str,
    arguments: &Value,
) -> Result<Value, McpError> {
    let replies = stdio_exchange(
        cfg,
        vec![json!({
            "method": "tools/call",
            "params": { "name": tool_name, "arguments": arguments }
        })],
    )
    .await?;
    Ok(replies.into_iter().next().unwrap_or(Value::Null))
}

async fn http_rpc(cfg: &McpServerConfig, body: &Value) -> Result<Value, McpError> {
    let url = cfg
        .url
        .as_deref()
        .ok_or_else(|| McpError::InvalidConfig("missing http url".into()))?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let mut req = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(body);
    for (k, v) in &cfg.headers {
        req = req.header(k, v);
    }
    let resp = req.send().await?;
    let text = resp.text().await?;
    let val: Value = if let Some(data_line) = text.lines().find_map(|l| l.strip_prefix("data:")) {
        serde_json::from_str(data_line.trim())?
    } else {
        serde_json::from_str(&text)?
    };
    if let Some(err) = val.get("error") {
        return Err(McpError::Protocol(format!("MCP HTTP error: {err}")));
    }
    val.get("result")
        .cloned()
        .ok_or_else(|| McpError::Protocol("missing result in HTTP MCP response".into()))
}

async fn discover_http_tools(
    server_id: &str,
    cfg: &McpServerConfig,
) -> Result<Vec<McpToolSpec>, McpError> {
    let mut all = Vec::new();
    let mut seen_cursors = HashSet::new();
    let mut seen_names = HashSet::new();
    let mut cursor: Option<String> = None;

    for _ in 0..MAX_DISCOVERY_PAGES {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let res = http_rpc(
            cfg,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": params }),
        )
        .await?;
        for tool in parse_tools_page(server_id, &res)? {
            if !seen_names.insert(tool.name.clone()) {
                return Err(McpError::Protocol(format!(
                    "duplicate MCP tool name '{}'",
                    tool.name
                )));
            }
            all.push(tool);
            if all.len() > MAX_DISCOVERED_TOOLS {
                return Err(McpError::Protocol("MCP tool catalog exceeds 100 tools".into()));
            }
        }
        match res.get("nextCursor").and_then(Value::as_str) {
            Some(next) if !next.is_empty() => {
                if !seen_cursors.insert(next.to_string()) {
                    return Err(McpError::Protocol("repeated pagination cursor".into()));
                }
                cursor = Some(next.to_string());
            }
            _ => break,
        }
    }
    Ok(all)
}

async fn call_http_tool(
    cfg: &McpServerConfig,
    tool_name: &str,
    arguments: &Value,
) -> Result<Value, McpError> {
    http_rpc(
        cfg,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": tool_name, "arguments": arguments }
        }),
    )
    .await
}

fn parse_tools_page(server_id: &str, result: &Value) -> Result<Vec<McpToolSpec>, McpError> {
    let arr = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| McpError::Protocol("missing 'tools' array".into()))?;
    let mut out = Vec::with_capacity(arr.len());
    for t in arr {
        let name = t
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| McpError::Protocol("tool missing name".into()))?;
        let description = t
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let input_schema = t
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}));
        out.push(McpToolSpec {
            server_id: server_id.to_string(),
            name: name.to_string(),
            description,
            input_schema,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn trust_digest_pinning_fails_closed_on_config_change() {
        let data = tempdir().unwrap();
        let ws = tempdir().unwrap();
        let mgr = McpManager::new(data.path());

        let cfg = McpServerConfig {
            enabled: true,
            command: Some("echo".into()),
            args: vec!["ok".into()],
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
        };
        let summary = mgr
            .configure_server(Some(ws.path()), "workspace", "local-echo", cfg.clone())
            .unwrap();
        assert!(!summary.trusted);

        let trusted = mgr
            .trust_server(Some(ws.path()), "workspace", "local-echo")
            .unwrap();
        assert!(trusted.trusted);

        // Modifying args must revoke trust automatically
        let mut modified = cfg;
        modified.args.push("tampered".into());
        let after = mgr
            .configure_server(Some(ws.path()), "workspace", "local-echo", modified)
            .unwrap();
        assert!(!after.trusted);
    }
}
