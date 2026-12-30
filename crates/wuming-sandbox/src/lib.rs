pub mod browser;
pub mod docker;
pub mod git;
pub mod terminal;
pub mod web;

use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;
use wuming_protocol::{ApprovalPolicy, SandboxPolicy};
use wuming_store::Store;

pub const MAX_READ_BYTES: usize = 200 * 1024;
pub const MAX_INLINE_OUTPUT_BYTES: usize = 48 * 1024;
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 60;
pub const MAX_COMMAND_TIMEOUT_SECS: u64 = 300;

/// Prevent child console subprocesses from spawning visible CMD windows or stealing
/// window focus when launched from a Windows GUI (`windows_subsystem = "windows"`) app.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn hide_console_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn hide_std_console_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("policy denied: {0}")]
    PolicyDenied(String),
    #[error("path escape rejected: {0}")]
    PathEscape(String),
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("regex error: {0}")]
    Regex(#[from] regex::Error),
    #[error("cancelled")]
    Cancelled,
    #[error("command timed out after {0}s")]
    Timeout(u64),
    #[error("store error: {0}")]
    Store(#[from] wuming_store::StoreError),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone)]
pub struct ToolExecutionOutput {
    pub content: String,
    pub is_error: bool,
    pub artifact_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorkspaceGuard {
    root: PathBuf,
    policy: SandboxPolicy,
}

impl WorkspaceGuard {
    pub fn new(root: impl AsRef<Path>, policy: SandboxPolicy) -> Result<Self, SandboxError> {
        let canonical = dunce::canonicalize(root.as_ref())?;
        if !canonical.is_dir() {
            return Err(SandboxError::InvalidArgs(format!(
                "workspace root is not a directory: {}",
                canonical.display()
            )));
        }
        Ok(Self {
            root: canonical,
            policy,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn policy(&self) -> SandboxPolicy {
        self.policy
    }

    pub fn resolve_existing(&self, raw_path: &str) -> Result<PathBuf, SandboxError> {
        let candidate = self.join_candidate(raw_path)?;
        let canonical = dunce::canonicalize(&candidate)?;
        self.check_within_bounds(&canonical, raw_path)?;
        Ok(canonical)
    }

    pub fn resolve_for_write(&self, raw_path: &str) -> Result<PathBuf, SandboxError> {
        let candidate = self.join_candidate(raw_path)?;
        if candidate.exists() {
            let canonical = dunce::canonicalize(&candidate)?;
            self.check_within_bounds(&canonical, raw_path)?;
            return Ok(canonical);
        }

        let mut existing_ancestor = candidate.as_path();
        let mut tail_parts = Vec::new();
        while !existing_ancestor.exists() {
            let name = existing_ancestor.file_name().ok_or_else(|| {
                SandboxError::PathEscape(format!("cannot resolve parent for {raw_path}"))
            })?;
            tail_parts.push(name.to_os_string());
            existing_ancestor = existing_ancestor.parent().ok_or_else(|| {
                SandboxError::PathEscape(format!("cannot resolve parent for {raw_path}"))
            })?;
        }

        let canonical_ancestor = dunce::canonicalize(existing_ancestor)?;
        self.check_within_bounds(&canonical_ancestor, raw_path)?;

        let mut final_path = canonical_ancestor;
        for part in tail_parts.into_iter().rev() {
            final_path.push(part);
        }
        Ok(final_path)
    }

    fn join_candidate(&self, raw_path: &str) -> Result<PathBuf, SandboxError> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Ok(self.root.clone());
        }
        let path = Path::new(trimmed);
        if path.is_absolute() {
            if self.policy == SandboxPolicy::Unrestricted {
                return Ok(path.to_path_buf());
            }
            // Allow absolute path only if it resolves inside workspace root
            return Ok(path.to_path_buf());
        }

        let mut normalized = self.root.clone();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(part) => normalized.push(part),
                Component::ParentDir => {
                    if self.policy != SandboxPolicy::Unrestricted && normalized == self.root {
                        return Err(SandboxError::PathEscape(format!(
                            "path escapes workspace root: {raw_path}"
                        )));
                    }
                    normalized.pop();
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(SandboxError::PathEscape(format!(
                        "invalid relative path: {raw_path}"
                    )));
                }
            }
        }
        Ok(normalized)
    }

    fn check_within_bounds(&self, canonical: &Path, raw_path: &str) -> Result<(), SandboxError> {
        if self.policy == SandboxPolicy::Unrestricted {
            return Ok(());
        }
        if !canonical.starts_with(&self.root) {
            return Err(SandboxError::PathEscape(format!(
                "path '{}' resolves outside workspace root '{}'",
                raw_path,
                self.root.display()
            )));
        }
        Ok(())
    }
}

pub fn builtin_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "read_file".into(),
            description: "Read UTF-8 text from a file in the workspace with optional 1-indexed line range.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" },
                    "start_line": { "type": "integer", "minimum": 1, "description": "Optional 1-indexed start line" },
                    "end_line": { "type": "integer", "minimum": 1, "description": "Optional 1-indexed inclusive end line number (must be >= start_line, not a line count)" }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "write_file".into(),
            description: "Create or overwrite a file in the workspace atomically.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" },
                    "content": { "type": "string", "description": "Complete file contents to write" }
                },
                "required": ["path", "content"]
            }),
        },
        ToolDefinition {
            name: "edit_file".into(),
            description: "Replace exact text inside a workspace file. Fails if target text is missing or ambiguous unless replace_all is true.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" },
                    "target": { "type": "string", "description": "Exact existing text to replace" },
                    "replacement": { "type": "string", "description": "Replacement text" },
                    "replace_all": { "type": "boolean", "description": "Replace all occurrences instead of requiring a single match" }
                },
                "required": ["path", "target", "replacement"]
            }),
        },
        ToolDefinition {
            name: "list_files".into(),
            description: "List files and directories inside the workspace, skipping common dependency/build/cache directories (.git, node_modules, .venv, venv, __pycache__, .pytest_cache, target, dist, etc.) by default.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Optional workspace-relative subdirectory" },
                    "max_depth": { "type": "integer", "minimum": 1, "maximum": 10, "description": "Maximum directory traversal depth (default 3)" },
                    "max_entries": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum entries to return (default 200)" }
                }
            }),
        },
        ToolDefinition {
            name: "search_files".into(),
            description: "Search for a literal string or regular expression across text files in the workspace, skipping common dependency/build/cache directories (.git, node_modules, .venv, __pycache__, target, dist, etc.) by default.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search text or regex pattern" },
                    "path": { "type": "string", "description": "Optional workspace-relative subdirectory" },
                    "is_regex": { "type": "boolean", "description": "Treat query as regex (default false)" },
                    "max_matches": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum matching lines to return (default 50)" }
                },
                "required": ["query"]
            }),
        },
        ToolDefinition {
            name: "run_command".into(),
            description: "Run a shell command inside the workspace directory with timeout and output capture.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Command line to execute" },
                    "cwd": { "type": "string", "description": "Optional workspace-relative working directory" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 300, "description": "Timeout in seconds (default 60)" }
                },
                "required": ["command"]
            }),
        },
        ToolDefinition {
            name: "git_status".into(),
            description: "Inspect Git branch and working/staged file changes inside the workspace.".into(),
            parameters: json!({ "type": "object", "properties": {} }),
        },
        ToolDefinition {
            name: "git_diff".into(),
            description: "View unified Git diff for working tree or staged changes in the workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "staged": { "type": "boolean", "description": "Show staged changes instead of working tree changes" },
                    "path": { "type": "string", "description": "Optional file path filter" }
                }
            }),
        },
        ToolDefinition {
            name: "web_fetch".into(),
            description: "Fetch a public HTTP/HTTPS webpage safely (private/local networks blocked) and return readable text.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Public http:// or https:// URL" }
                },
                "required": ["url"]
            }),
        },
        ToolDefinition {
            name: "web_search".into(),
            description: "Search the public web and return titles, URLs, and snippets.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "max_results": { "type": "integer", "minimum": 1, "maximum": 15, "description": "Max results (default 5)" }
                },
                "required": ["query"]
            }),
        },
        ToolDefinition {
            name: "browser_inspect".into(),
            description: "Open a public or localhost URL via local Chrome/Edge CDP, read page title/text, and optionally capture a PNG screenshot artifact.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Public or localhost URL" },
                    "screenshot": { "type": "boolean", "description": "Capture PNG screenshot to workspace artifacts (default false)" }
                },
                "required": ["url"]
            }),
        },
        ToolDefinition {
            name: "docker_exec".into(),
            description: "Run a command inside a network-isolated Docker container mounted to the workspace (fails closed if Docker is unavailable).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run inside container" },
                    "image": { "type": "string", "description": "Docker image (e.g. python:3.12-slim or alpine:3.20)" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 300 }
                },
                "required": ["command", "image"]
            }),
        },
    ]
}

pub fn is_mutating_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "write_file" | "edit_file" | "run_command" | "docker_exec"
    )
}

pub fn check_sandbox_allowed(tool_name: &str, policy: SandboxPolicy) -> Result<(), SandboxError> {
    if policy == SandboxPolicy::ReadOnly && is_mutating_tool(tool_name) {
        return Err(SandboxError::PolicyDenied(format!(
            "tool '{tool_name}' is not allowed in read_only sandbox mode"
        )));
    }
    Ok(())
}

pub fn requires_approval(tool_name: &str, approval_policy: ApprovalPolicy) -> bool {
    match approval_policy {
        ApprovalPolicy::Never | ApprovalPolicy::OnFailure => false,
        ApprovalPolicy::Always => true,
        ApprovalPolicy::OnRisk => {
            is_mutating_tool(tool_name) || matches!(tool_name, "web_fetch" | "web_search")
        }
    }
}

pub fn summarize_tool_call(tool_name: &str, args: &Value) -> String {
    match tool_name {
        "write_file" => format!(
            "写入文件 {}",
            args.get("path").and_then(Value::as_str).unwrap_or("?")
        ),
        "edit_file" => format!(
            "修改文件 {}",
            args.get("path").and_then(Value::as_str).unwrap_or("?")
        ),
        "run_command" => format!(
            "执行命令: {}",
            args.get("command").and_then(Value::as_str).unwrap_or("?")
        ),
        "read_file" => format!(
            "读取文件 {}",
            args.get("path").and_then(Value::as_str).unwrap_or("?")
        ),
        "search_files" => format!(
            "搜索内容: {}",
            args.get("query").and_then(Value::as_str).unwrap_or("?")
        ),
        "list_files" => format!(
            "列出目录 {}",
            args.get("path").and_then(Value::as_str).unwrap_or(".")
        ),
        "git_status" => "查看 Git 状态".into(),
        "git_diff" => "查看 Git 差异".into(),
        "web_fetch" => format!(
            "访问网页 {}",
            args.get("url").and_then(Value::as_str).unwrap_or("?")
        ),
        "web_search" => format!(
            "联网搜索: {}",
            args.get("query").and_then(Value::as_str).unwrap_or("?")
        ),
        _ => format!("调用工具 {tool_name}"),
    }
}

async fn run_cancellable<T>(
    cancel: &CancellationToken,
    fut: impl std::future::Future<Output = Result<T, SandboxError>>,
) -> Result<T, SandboxError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SandboxError::Cancelled),
        res = fut => res,
    }
}

pub async fn execute_tool(
    guard: &WorkspaceGuard,
    store: Option<(&Store, &str)>,
    tool_name: &str,
    args: &Value,
    cancel: CancellationToken,
) -> Result<ToolExecutionOutput, SandboxError> {
    if cancel.is_cancelled() {
        return Err(SandboxError::Cancelled);
    }
    check_sandbox_allowed(tool_name, guard.policy())?;

    let raw_output = match tool_name {
        "read_file" => exec_read_file(guard, args)?,
        "write_file" => exec_write_file(guard, args)?,
        "edit_file" => exec_edit_file(guard, args)?,
        "list_files" => exec_list_files(guard, args)?,
        "search_files" => exec_search_files(guard, args)?,
        "run_command" => exec_run_command(guard, args, cancel).await?,
        "git_status" => {
            let status = run_cancellable(&cancel, git::git_status(guard.root())).await?;
            ToolExecutionOutput {
                content: serde_json::to_string_pretty(&status).unwrap_or_default(),
                is_error: false,
                artifact_id: None,
            }
        }
        "git_diff" => {
            let staged = args.get("staged").and_then(Value::as_bool).unwrap_or(false);
            let path = args.get("path").and_then(Value::as_str);
            let diff = run_cancellable(&cancel, git::git_diff(guard.root(), staged, path)).await?;
            ToolExecutionOutput {
                content: if diff.trim().is_empty() {
                    "(no diff)".into()
                } else {
                    diff
                },
                is_error: false,
                artifact_id: None,
            }
        }
        "web_fetch" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| SandboxError::InvalidArgs("missing required 'url'".into()))?;
            let body = run_cancellable(&cancel, web::safe_web_fetch(url)).await?;
            ToolExecutionOutput {
                content: body,
                is_error: false,
                artifact_id: None,
            }
        }
        "web_search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| SandboxError::InvalidArgs("missing required 'query'".into()))?;
            let max_results = args
                .get("max_results")
                .and_then(Value::as_u64)
                .unwrap_or(5) as usize;
            let body = run_cancellable(&cancel, web::web_search(query, max_results)).await?;
            ToolExecutionOutput {
                content: body,
                is_error: false,
                artifact_id: None,
            }
        }
        "browser_inspect" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| SandboxError::InvalidArgs("missing required 'url'".into()))?;
            let capture = args
                .get("screenshot")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let snap = run_cancellable(&cancel, browser::inspect_page_cdp(url, capture)).await?;
            let mut art_id = None;
            if let (Some(png), Some((st, ws_id))) = (snap.screenshot_png, store) {
                if let Ok(meta) = st.save_artifact(ws_id, "browser-screenshot.png", "image/png", &png) {
                    art_id = Some(meta.id);
                }
            }
            ToolExecutionOutput {
                content: format!(
                    "URL: {}\nTitle: {}\n\n{}",
                    snap.url, snap.title, snap.text_preview
                ),
                is_error: false,
                artifact_id: art_id,
            }
        }
        "docker_exec" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| SandboxError::InvalidArgs("missing required 'command'".into()))?;
            let image = args
                .get("image")
                .and_then(Value::as_str)
                .ok_or_else(|| SandboxError::InvalidArgs("missing required 'image'".into()))?;
            let timeout = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS);
            docker::exec_in_docker(guard.root(), image, command, timeout, cancel).await?
        }
        _ => {
            return Ok(ToolExecutionOutput {
                content: format!("Unknown tool: {tool_name}"),
                is_error: true,
                artifact_id: None,
            })
        }
    };

    Ok(maybe_spill_output(raw_output, tool_name, store)?)
}

fn maybe_spill_output(
    mut output: ToolExecutionOutput,
    tool_name: &str,
    store: Option<(&Store, &str)>,
) -> Result<ToolExecutionOutput, SandboxError> {
    if output.content.len() <= MAX_INLINE_OUTPUT_BYTES {
        return Ok(output);
    }

    let artifact_id = if let Some((st, workspace_id)) = store {
        let meta = st.save_artifact(
            workspace_id,
            &format!("{tool_name}-output.txt"),
            "text/plain; charset=utf-8",
            output.content.as_bytes(),
        )?;
        Some(meta.id)
    } else {
        None
    };

    let total_bytes = output.content.len();
    let preview = truncate_utf8(&output.content, MAX_INLINE_OUTPUT_BYTES);
    let notice = match &artifact_id {
        Some(id) => format!(
            "\n\n[输出过长，已截断至前 {} 字节（完整大小 {} 字节）；完整内容已保存为附件 {}。请勿凭前半截猜测缺失数据，可调用 artifact_read(artifact_id=\"{}\") 按行或关键词读取完整内容]",
            preview.len(),
            total_bytes,
            id,
            id
        ),
        None => format!(
            "\n\n[输出过长，已截断至前 {} 字节（完整大小 {} 字节）]",
            preview.len(),
            total_bytes
        ),
    };

    output.content = format!("{preview}{notice}");
    output.artifact_id = artifact_id;
    Ok(output)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    &s[..idx]
}

fn exec_read_file(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecutionOutput, SandboxError> {
    use std::io::Read;
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| SandboxError::InvalidArgs("missing required 'path'".into()))?;
    let path = guard.resolve_existing(raw_path)?;
    let meta = fs::metadata(&path)?;
    let total_file_bytes = meta.len() as usize;
    let mut file = fs::File::open(&path)?;
    let mut bytes = Vec::with_capacity(total_file_bytes.min(MAX_READ_BYTES + 1));
    file.by_ref()
        .take((MAX_READ_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;

    if bytes.iter().take(4096).any(|&b| b == 0) {
        return Ok(ToolExecutionOutput {
            content: format!(
                "Binary file detected ({} bytes): {}",
                total_file_bytes,
                raw_path
            ),
            is_error: false,
            artifact_id: None,
        });
    }

    let truncated_bytes = bytes.len() > MAX_READ_BYTES || total_file_bytes > MAX_READ_BYTES;
    let slice = if bytes.len() > MAX_READ_BYTES {
        &bytes[..MAX_READ_BYTES]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();

    let start_line = args
        .get("start_line")
        .and_then(Value::as_u64)
        .map(|n| n.max(1) as usize)
        .unwrap_or(1);
    let explicit_end_line = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|n| n.max(1) as usize);
    if let Some(end) = explicit_end_line {
        if end < start_line {
            let suggested_end = (start_line + end)
                .saturating_sub(1)
                .min(total_lines.max(start_line));
            return Ok(ToolExecutionOutput {
                content: format!(
                    "Invalid line range for '{}': end_line ({}) is less than start_line ({}). Note: end_line is a 1-indexed inclusive line number (not a line count); to read {} lines from line {}, pass start_line={}, end_line={}. File has {} lines total.",
                    raw_path,
                    end,
                    start_line,
                    end,
                    start_line,
                    start_line,
                    suggested_end,
                    total_lines
                ),
                is_error: true,
                artifact_id: None,
            });
        }
    }
    let end_line = explicit_end_line.unwrap_or(total_lines.max(1));

    if total_lines > 0 && start_line > total_lines {
        return Ok(ToolExecutionOutput {
            content: format!(
                "File: {} has only {} lines; requested start_line={} is past end of file.",
                raw_path, total_lines, start_line
            ),
            is_error: true,
            artifact_id: None,
        });
    }

    let mut out = String::new();
    let mut hasher = Sha256::new();
    hasher.update(slice);
    let digest = hex::encode(hasher.finalize());
    out.push_str(&format!(
        "File: {} (lines {}-{} of {}, sha256: {}...)\n",
        raw_path,
        start_line.min(total_lines.max(1)),
        end_line.min(total_lines),
        total_lines,
        &digest[..12]
    ));

    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        if line_no >= start_line && line_no <= end_line {
            out.push_str(&format!("{line_no:>5} | {line}\n"));
        }
    }
    if truncated_bytes {
        out.push_str(&format!(
            "\n[文件超过 {} KiB 上限，仅读取前段内容]\n",
            MAX_READ_BYTES / 1024
        ));
    }

    Ok(ToolExecutionOutput {
        content: out,
        is_error: false,
        artifact_id: None,
    })
}

fn exec_write_file(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecutionOutput, SandboxError> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| SandboxError::InvalidArgs("missing required 'path'".into()))?;
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| SandboxError::InvalidArgs("missing required 'content'".into()))?;

    let target_path = guard.resolve_for_write(raw_path)?;
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let parent_dir = target_path.parent().unwrap_or(guard.root());
    let mut tmp = tempfile::NamedTempFile::new_in(parent_dir)?;
    std::io::Write::write_all(&mut tmp, content.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&target_path).map_err(|e| SandboxError::Io(e.error))?;

    Ok(ToolExecutionOutput {
        content: format!("Successfully wrote {} bytes to {}", content.len(), raw_path),
        is_error: false,
        artifact_id: None,
    })
}

fn exec_edit_file(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecutionOutput, SandboxError> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| SandboxError::InvalidArgs("missing required 'path'".into()))?;
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| SandboxError::InvalidArgs("missing required 'target'".into()))?;
    let replacement = args
        .get("replacement")
        .and_then(Value::as_str)
        .ok_or_else(|| SandboxError::InvalidArgs("missing required 'replacement'".into()))?;
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if target.is_empty() {
        return Err(SandboxError::InvalidArgs("target cannot be empty".into()));
    }

    let path = guard.resolve_existing(raw_path)?;
    let original = fs::read_to_string(&path)?;
    let match_count = original.matches(target).count();
    if match_count == 0 {
        return Ok(ToolExecutionOutput {
            content: format!("Edit failed: target text not found in {raw_path}"),
            is_error: true,
            artifact_id: None,
        });
    }
    if match_count > 1 && !replace_all {
        return Ok(ToolExecutionOutput {
            content: format!(
                "Edit failed: target text matched {match_count} times in {raw_path}; include more context or set replace_all=true"
            ),
            is_error: true,
            artifact_id: None,
        });
    }

    let updated = if replace_all {
        original.replace(target, replacement)
    } else {
        original.replacen(target, replacement, 1)
    };

    let parent_dir = path.parent().unwrap_or(guard.root());
    let mut tmp = tempfile::NamedTempFile::new_in(parent_dir)?;
    std::io::Write::write_all(&mut tmp, updated.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&path).map_err(|e| SandboxError::Io(e.error))?;

    Ok(ToolExecutionOutput {
        content: format!(
            "Successfully replaced {} occurrence(s) in {}",
            if replace_all { match_count } else { 1 },
            raw_path
        ),
        is_error: false,
        artifact_id: None,
    })
}

fn should_skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | ".wuming-rust-data"
            | ".wuming-data"
            | "dist"
            | ".venv"
            | "venv"
            | "__pycache__"
            | ".pytest_cache"
            | ".mypy_cache"
            | ".ruff_cache"
            | ".tox"
            | ".next"
            | ".nuxt"
            | ".svelte-kit"
            | ".turbo"
            | ".cache"
            | ".vite"
            | "coverage"
    )
}

fn exec_list_files(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecutionOutput, SandboxError> {
    let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let max_depth = args
        .get("max_depth")
        .and_then(Value::as_u64)
        .unwrap_or(3)
        .clamp(1, 10) as usize;
    let max_entries = args
        .get("max_entries")
        .and_then(Value::as_u64)
        .unwrap_or(200)
        .clamp(1, 500) as usize;

    let base = guard.resolve_existing(raw_path)?;
    let mut entries = Vec::new();
    let mut truncated = false;

    let walker = WalkDir::new(&base)
        .max_depth(max_depth)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                if let Some(name) = e.file_name().to_str() {
                    return !should_skip_dir(name);
                }
            }
            true
        });

    for entry in walker.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        if entries.len() >= max_entries {
            truncated = true;
            break;
        }
        let rel = entry
            .path()
            .strip_prefix(guard.root())
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        if entry.file_type().is_dir() {
            entries.push(format!("{rel}/"));
        } else {
            entries.push(rel);
        }
    }

    let mut out = if entries.is_empty() {
        "(empty directory)".to_string()
    } else {
        entries.join("\n")
    };
    if truncated {
        out.push_str(&format!("\n... (reached max_entries={max_entries})"));
    }

    Ok(ToolExecutionOutput {
        content: out,
        is_error: false,
        artifact_id: None,
    })
}

fn exec_search_files(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecutionOutput, SandboxError> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| SandboxError::InvalidArgs("missing required 'query'".into()))?;
    if query.is_empty() {
        return Err(SandboxError::InvalidArgs("query cannot be empty".into()));
    }
    let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let is_regex = args.get("is_regex").and_then(Value::as_bool).unwrap_or(false);
    let max_matches = args
        .get("max_matches")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 200) as usize;

    let base = guard.resolve_existing(raw_path)?;
    let pattern = if is_regex {
        RegexBuilder::new(query).case_insensitive(false).build()?
    } else {
        RegexBuilder::new(&regex::escape(query))
            .case_insensitive(true)
            .build()?
    };

    let mut matches = Vec::new();
    let mut truncated = false;

    let walker = WalkDir::new(&base)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                if let Some(name) = e.file_name().to_str() {
                    return !should_skip_dir(name);
                }
            }
            true
        });

    'outer: for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        if bytes.iter().take(1024).any(|&b| b == 0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };

        let rel = entry
            .path()
            .strip_prefix(guard.root())
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");

        for (idx, line) in text.lines().enumerate() {
            if pattern.is_match(line) {
                let clipped = truncate_utf8(line.trim(), 240);
                matches.push(format!("{}:{}: {}", rel, idx + 1, clipped));
                if matches.len() >= max_matches {
                    truncated = true;
                    break 'outer;
                }
            }
        }
    }

    let mut out = if matches.is_empty() {
        format!("No matches found for '{query}'")
    } else {
        matches.join("\n")
    };
    if truncated {
        out.push_str(&format!("\n... (reached max_matches={max_matches})"));
    }

    Ok(ToolExecutionOutput {
        content: out,
        is_error: false,
        artifact_id: None,
    })
}

#[cfg(windows)]
fn wrap_windows_powershell_utf8(command: &str) -> String {
    format!(
        "$ProgressPreference = 'SilentlyContinue'\n\
         $__wuming_utf8 = New-Object System.Text.UTF8Encoding($false)\n\
         try {{ [Console]::InputEncoding = $__wuming_utf8; [Console]::OutputEncoding = $__wuming_utf8 }} catch {{}}\n\
         $OutputEncoding = $__wuming_utf8\n\
         $PSDefaultParameterValues['Get-Content:Encoding'] = 'utf8'\n\
         {command}"
    )
}

#[cfg(windows)]
fn decode_windows_acp(bytes: &[u8]) -> Option<String> {
    const CP_ACP: u32 = 0;
    const MB_ERR_INVALID_CHARS: u32 = 0x0000_0008;
    extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            dw_flags: u32,
            lp_multi_byte_str: *const u8,
            cb_multi_byte: i32,
            lp_wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
    }
    if bytes.is_empty() {
        return Some(String::new());
    }
    let len = i32::try_from(bytes.len()).ok()?;
    for flags in [MB_ERR_INVALID_CHARS, 0] {
        let wide_len = unsafe {
            MultiByteToWideChar(CP_ACP, flags, bytes.as_ptr(), len, std::ptr::null_mut(), 0)
        };
        if wide_len > 0 {
            let mut buf = vec![0u16; wide_len as usize];
            let written = unsafe {
                MultiByteToWideChar(
                    CP_ACP,
                    flags,
                    bytes.as_ptr(),
                    len,
                    buf.as_mut_ptr(),
                    wide_len,
                )
            };
            if written > 0 {
                buf.truncate(written as usize);
                return Some(String::from_utf16_lossy(&buf));
            }
        }
    }
    None
}

fn decode_command_output(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    #[cfg(windows)]
    if let Some(decoded) = decode_windows_acp(bytes) {
        return decoded;
    }
    String::from_utf8_lossy(bytes).into_owned()
}

const MAX_COMMAND_CAPTURE_BYTES: u64 = 2 * 1024 * 1024;
const POST_EXIT_PIPE_IDLE_TIMEOUT: Duration = Duration::from_millis(500);
const POST_EXIT_PIPE_MAX_DRAIN: Duration = Duration::from_secs(3);

fn kill_process_tree(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(windows)]
    {
        let mut tk = std::process::Command::new("taskkill.exe");
        hide_std_console_window(&mut tk)
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let _ = tk.status();
    }
    #[cfg(not(windows))]
    {
        let pid_str = pid.to_string();
        let _ = std::process::Command::new("pkill")
            .args(["-TERM", "-P", &pid_str])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid_str])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::process::Command::new("pkill")
            .args(["-KILL", "-P", &pid_str])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid_str])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

async fn kill_process_tree_async(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    let _ = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || kill_process_tree(Some(pid))),
    )
    .await;
}

async fn read_pipe_bounded<R>(
    pipe: Option<R>,
    cancel: CancellationToken,
    child_exited: CancellationToken,
) -> (Vec<u8>, bool, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let Some(mut reader) = pipe else {
        return (Vec::new(), false, false);
    };
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut kept_open_after_exit = false;
    let mut chunk = [0u8; 8192];

    // Phase 1: read while the direct shell process is running.
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return (buf, truncated, false),
            read_res = reader.read(&mut chunk) => {
                match read_res {
                    Ok(0) | Err(_) => return (buf, truncated, false),
                    Ok(n) => {
                        let remaining = (MAX_COMMAND_CAPTURE_BYTES as usize).saturating_sub(buf.len());
                        if remaining > 0 {
                            buf.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                        if n > remaining {
                            truncated = true;
                        }
                    }
                }
            }
            _ = child_exited.cancelled() => {
                break;
            }
        }
    }

    // Phase 2: direct shell exited; drain buffered pipe data with bounded idle & total
    // deadlines so detached background children inheriting stdout/stderr can never hang
    // `run_command` or block cancellation.
    let deadline = tokio::time::Instant::now() + POST_EXIT_PIPE_MAX_DRAIN;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            kept_open_after_exit = true;
            break;
        }
        let wait = (deadline - now).min(POST_EXIT_PIPE_IDLE_TIMEOUT);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return (buf, truncated, false),
            res = tokio::time::timeout(wait, reader.read(&mut chunk)) => {
                match res {
                    Ok(Ok(0)) | Ok(Err(_)) => break,
                    Ok(Ok(n)) => {
                        let remaining = (MAX_COMMAND_CAPTURE_BYTES as usize).saturating_sub(buf.len());
                        if remaining > 0 {
                            buf.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                        if n > remaining {
                            truncated = true;
                        }
                    }
                    Err(_) => {
                        kept_open_after_exit = true;
                        break;
                    }
                }
            }
        }
    }

    (buf, truncated, kept_open_after_exit)
}

async fn exec_run_command(
    guard: &WorkspaceGuard,
    args: &Value,
    cancel: CancellationToken,
) -> Result<ToolExecutionOutput, SandboxError> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| SandboxError::InvalidArgs("missing required 'command'".into()))?;
    let cwd_raw = args.get("cwd").and_then(Value::as_str).unwrap_or(".");
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS)
        .clamp(1, MAX_COMMAND_TIMEOUT_SECS);

    let cwd = guard.resolve_existing(cwd_raw)?;
    if !cwd.is_dir() {
        return Err(SandboxError::InvalidArgs(format!(
            "cwd is not a directory: {cwd_raw}"
        )));
    }

    #[cfg(windows)]
    let mut cmd = {
        let wrapped = wrap_windows_powershell_utf8(command);
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-Command", &wrapped])
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8");
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        let shell = if cfg!(target_os = "macos") && Path::new("/bin/zsh").exists() {
            "/bin/zsh"
        } else {
            "sh"
        };
        let mut c = Command::new(shell);
        c.args(["-c", command]);
        #[cfg(target_os = "macos")]
        {
            let cur_path = std::env::var("PATH").unwrap_or_default();
            let mut parts: Vec<String> = cur_path
                .split(':')
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            let mut extras = vec![
                "/opt/homebrew/bin".to_string(),
                "/opt/homebrew/sbin".to_string(),
                "/usr/local/bin".to_string(),
            ];
            if let Ok(home) = std::env::var("HOME") {
                extras.push(format!("{home}/.cargo/bin"));
                extras.push(format!("{home}/.local/bin"));
            }
            for dir in extras {
                if Path::new(&dir).is_dir() && !parts.iter().any(|p| p == &dir) {
                    parts.push(dir);
                }
            }
            if !parts.is_empty() {
                c.env("PATH", parts.join(":"));
            }
        }
        c
    };

    hide_console_window(&mut cmd)
        .current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn()?;
    let pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let child_exited = CancellationToken::new();
    let stdout_task = tokio::spawn(read_pipe_bounded(
        stdout_pipe,
        cancel.clone(),
        child_exited.clone(),
    ));
    let stderr_task = tokio::spawn(read_pipe_bounded(
        stderr_pipe,
        cancel.clone(),
        child_exited.clone(),
    ));

    let wait_status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            kill_process_tree_async(pid).await;
            let _ = child.kill().await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(SandboxError::Cancelled);
        }
        res = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()) => {
            match res {
                Ok(inner) => inner?,
                Err(_) => {
                    kill_process_tree_async(pid).await;
                    let _ = child.kill().await;
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(SandboxError::Timeout(timeout_secs));
                }
            }
        }
    };

    child_exited.cancel();
    let stdout_abort = stdout_task.abort_handle();
    let stderr_abort = stderr_task.abort_handle();
    let (stdout_joined, stderr_joined) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            stdout_abort.abort();
            stderr_abort.abort();
            return Err(SandboxError::Cancelled);
        }
        joined = async { tokio::join!(stdout_task, stderr_task) } => joined,
    };

    let (stdout_bytes, stdout_trunc, stdout_kept_open) = stdout_joined.unwrap_or_default();
    let (stderr_bytes, stderr_trunc, stderr_kept_open) = stderr_joined.unwrap_or_default();

    let exit_code = wait_status.code().unwrap_or(-1);
    let stdout = decode_command_output(&stdout_bytes);
    let stderr = decode_command_output(&stderr_bytes);

    let mut combined = format!("Exit code: {exit_code}\n");
    if !stdout.trim().is_empty() {
        combined.push_str("--- stdout ---\n");
        combined.push_str(&stdout);
        if stdout_trunc {
            combined.push_str("\n[stdout exceeded 2 MiB capture limit and was truncated]\n");
        }
        if !combined.ends_with('\n') {
            combined.push('\n');
        }
    }
    if !stderr.trim().is_empty() {
        combined.push_str("--- stderr ---\n");
        combined.push_str(&stderr);
        if stderr_trunc {
            combined.push_str("\n[stderr exceeded 2 MiB capture limit and was truncated]\n");
        }
        if !combined.ends_with('\n') {
            combined.push('\n');
        }
    }
    if stdout_kept_open || stderr_kept_open {
        combined.push_str(
            "[Note: command exited, but a detached/background child process kept stdout/stderr open; stopped waiting for pipe EOF.]\n",
        );
    }

    Ok(ToolExecutionOutput {
        content: combined,
        is_error: !wait_status.success(),
        artifact_id: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn sandbox_enforces_bounds_and_executes_tools() {
        let ws = tempdir().unwrap();
        let data = tempdir().unwrap();
        let (store, _) = Store::open(data.path()).unwrap();
        let ws_rec = store.ensure_workspace(ws.path(), Some("test")).unwrap();

        let guard = WorkspaceGuard::new(ws.path(), SandboxPolicy::WorkspaceWrite).unwrap();
        let cancel = CancellationToken::new();

        // Escape must fail
        let escape = execute_tool(
            &guard,
            Some((&store, &ws_rec.id)),
            "read_file",
            &json!({"path": "../outside.txt"}),
            cancel.clone(),
        )
        .await;
        assert!(matches!(escape, Err(SandboxError::PathEscape(_))));

        // Write -> Edit -> Read -> Search -> List -> Run command
        let w = execute_tool(
            &guard,
            Some((&store, &ws_rec.id)),
            "write_file",
            &json!({"path": "src/hello.txt", "content": "hello rust\nline two\n"}),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(!w.is_error);

        let e = execute_tool(
            &guard,
            Some((&store, &ws_rec.id)),
            "edit_file",
            &json!({"path": "src/hello.txt", "target": "hello rust", "replacement": "hello wuming-rust"}),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(!e.is_error);

        let r = execute_tool(
            &guard,
            Some((&store, &ws_rec.id)),
            "read_file",
            &json!({"path": "src/hello.txt"}),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(r.content.contains("hello wuming-rust"));

        let s = execute_tool(
            &guard,
            Some((&store, &ws_rec.id)),
            "search_files",
            &json!({"query": "wuming-rust"}),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(s.content.contains("src/hello.txt:1:"));

        let cmd = execute_tool(
            &guard,
            Some((&store, &ws_rec.id)),
            "run_command",
            &json!({"command": "echo rust-ok"}),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(!cmd.is_error);
        assert!(cmd.content.contains("rust-ok"));

        // UTF-8 Chinese preservation across PowerShell / Unix shell output
        let zh_shell_cmd = if cfg!(windows) {
            "Write-Output '图示管理-新建图示-返回会话'"
        } else {
            "printf '%s\\n' '图示管理-新建图示-返回会话'"
        };
        let zh_cmd = execute_tool(
            &guard,
            Some((&store, &ws_rec.id)),
            "run_command",
            &json!({"command": zh_shell_cmd}),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(!zh_cmd.is_error);
        assert!(
            zh_cmd.content.contains("图示管理-新建图示-返回会话"),
            "expected clean UTF-8 Chinese output, got: {}",
            zh_cmd.content
        );
        assert!(!zh_cmd.content.contains("????"));
        assert!(!zh_cmd.content.contains('\u{FFFD}'));

        #[cfg(windows)]
        {
            // Verify PowerShell pipe to native executable does not turn Chinese into ASCII '?'
            let pipe_cmd = execute_tool(
                &guard,
                Some((&store, &ws_rec.id)),
                "run_command",
                &json!({"command": "@'\n图示管理-管道测试\n'@ | findstr /R \".\""}),
                cancel.clone(),
            )
            .await
            .unwrap();
            assert!(!pipe_cmd.is_error, "pipe failed: {}", pipe_cmd.content);
            assert!(
                pipe_cmd.content.contains("图示管理-管道测试"),
                "piped Chinese must stay UTF-8 (no ???? corruption), got: {}",
                pipe_cmd.content
            );
        }

        // Read-only policy must reject writes
        let ro_guard = WorkspaceGuard::new(ws.path(), SandboxPolicy::ReadOnly).unwrap();
        let denied = execute_tool(
            &ro_guard,
            None,
            "write_file",
            &json!({"path": "a.txt", "content": "x"}),
            cancel,
        )
        .await;
        assert!(matches!(denied, Err(SandboxError::PolicyDenied(_))));
    }

    #[tokio::test]
    async fn list_and_search_skip_python_venv_and_caches_and_read_validates_line_range() {
        let ws = tempdir().unwrap();
        let guard = WorkspaceGuard::new(ws.path(), SandboxPolicy::WorkspaceWrite).unwrap();
        let cancel = CancellationToken::new();

        fs::create_dir_all(ws.path().join("backend/.venv/Lib/site-packages")).unwrap();
        fs::create_dir_all(ws.path().join("backend/__pycache__")).unwrap();
        fs::create_dir_all(ws.path().join(".pytest_cache/v")).unwrap();
        fs::create_dir_all(ws.path().join("backend/app")).unwrap();

        fs::write(
            ws.path().join("backend/.venv/Lib/site-packages/fastapi.py"),
            "FastAPI_MARKER = True\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("backend/__pycache__/main.py"),
            "FastAPI_MARKER = True\n",
        )
        .unwrap();
        fs::write(
            ws.path().join(".pytest_cache/v/state.txt"),
            "FastAPI_MARKER = True\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("backend/app/main.py"),
            "line1\nline2\nFastAPI_MARKER = True\nline4\n",
        )
        .unwrap();

        let listed = execute_tool(&guard, None, "list_files", &json!({"max_depth": 4}), cancel.clone())
            .await
            .unwrap();
        assert!(listed.content.contains("backend/app/main.py"));
        assert!(!listed.content.contains(".venv"));
        assert!(!listed.content.contains("__pycache__"));
        assert!(!listed.content.contains(".pytest_cache"));

        let searched = execute_tool(
            &guard,
            None,
            "search_files",
            &json!({"query": "FastAPI_MARKER"}),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(searched.content.contains("backend/app/main.py:3:"));
        assert!(!searched.content.contains(".venv"));
        assert!(!searched.content.contains("__pycache__"));
        assert!(!searched.content.contains(".pytest_cache"));

        // Explicit path into .venv still works when caller targets it directly
        let explicit_venv = execute_tool(
            &guard,
            None,
            "list_files",
            &json!({"path": "backend/.venv", "max_depth": 3}),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(explicit_venv.content.contains("fastapi.py"));

        // Inverted end_line < start_line returns actionable error instead of silent empty output
        let inverted = execute_tool(
            &guard,
            None,
            "read_file",
            &json!({"path": "backend/app/main.py", "start_line": 3, "end_line": 2}),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(inverted.is_error);
        assert!(inverted.content.contains("end_line (2) is less than start_line (3)"));
        assert!(inverted.content.contains("not a line count"));

        // start_line past EOF returns clear error
        let past_eof = execute_tool(
            &guard,
            None,
            "read_file",
            &json!({"path": "backend/app/main.py", "start_line": 20}),
            cancel,
        )
        .await
        .unwrap();
        assert!(past_eof.is_error);
        assert!(past_eof.content.contains("past end of file"));
    }

    #[tokio::test]
    async fn ssrf_blocks_private_and_loopback_urls() {
        assert!(web::validate_public_url("http://127.0.0.1/admin").await.is_err());
        assert!(web::validate_public_url("http://localhost/test").await.is_err());
        assert!(web::validate_public_url("http://192.168.1.1/").await.is_err());
        assert!(web::validate_public_url("http://10.0.0.1/").await.is_err());
        assert!(web::validate_public_url("file:///etc/passwd").await.is_err());
        assert!(web::validate_public_url("https://example.com:8443/").await.is_err());
    }

    #[tokio::test]
    async fn git_and_pty_terminal_work_locally() {
        let ws = tempdir().unwrap();
        let status = git::git_status(ws.path()).await.unwrap();
        assert!(!status.is_repo);

        // Real native PTY/ConPTY test
        let tm = terminal::TerminalManager::new();
        let info = tm.spawn("ws_test", ws.path(), 80, 24).unwrap();
        assert!(info.alive);
        tm.write_input(&info.id, "echo PTY_OK\r\n").unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        let sb = tm.read_scrollback(&info.id).unwrap();
        assert!(!sb.is_empty());
        tm.resize(&info.id, 100, 30).unwrap();
        assert!(tm.close(&info.id));
    }

    #[tokio::test]
    async fn run_command_does_not_hang_when_detached_child_inherits_pipes() {
        let ws = tempdir().unwrap();
        let guard = WorkspaceGuard::new(ws.path(), SandboxPolicy::WorkspaceWrite).unwrap();
        let cancel = CancellationToken::new();

        #[cfg(windows)]
        let command = r#"
$p = Start-Process -FilePath "powershell.exe" -ArgumentList "-NoProfile","-Command","Start-Sleep -Seconds 15" -WindowStyle Hidden -PassThru
Write-Output "STARTED_BG:$($p.Id)"
"#;
        #[cfg(not(windows))]
        let command = r#"sleep 15 & echo "STARTED_BG:$!""#;

        let started = std::time::Instant::now();
        let out = execute_tool(
            &guard,
            None,
            "run_command",
            &json!({ "command": command, "timeout_secs": 30 }),
            cancel,
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();

        // Clean up the spawned sleeper process if still alive so the test leaves no orphan.
        if let Some(pid_line) = out.content.lines().find(|l| l.contains("STARTED_BG:")) {
            if let Some(pid_str) = pid_line.split("STARTED_BG:").nth(1) {
                if let Ok(pid) = pid_str.trim().parse::<u32>() {
                    kill_process_tree(Some(pid));
                }
            }
        }

        assert!(!out.is_error, "unexpected error output: {}", out.content);
        assert!(
            out.content.contains("STARTED_BG:"),
            "expected preserved stdout before pipe drain cutoff, got: {}",
            out.content
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "command hung waiting on inherited pipe EOF for {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn run_command_cancels_promptly_while_running() {
        let ws = tempdir().unwrap();
        let guard = WorkspaceGuard::new(ws.path(), SandboxPolicy::WorkspaceWrite).unwrap();
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel_trigger.cancel();
        });

        #[cfg(windows)]
        let command = "Start-Sleep -Seconds 25";
        #[cfg(not(windows))]
        let command = "sleep 25";

        let started = std::time::Instant::now();
        let res = execute_tool(
            &guard,
            None,
            "run_command",
            &json!({ "command": command, "timeout_secs": 30 }),
            cancel,
        )
        .await;
        let elapsed = started.elapsed();

        assert!(
            matches!(res, Err(SandboxError::Cancelled)),
            "expected Cancelled, got {:?}",
            res
        );
        assert!(
            elapsed < Duration::from_secs(6),
            "cancellation took too long: {:?}",
            elapsed
        );
    }
}
