use std::path::Path;
use std::time::Duration;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{SandboxError, ToolExecutionOutput, DEFAULT_COMMAND_TIMEOUT_SECS, MAX_COMMAND_TIMEOUT_SECS};

/// Execute a command inside a network-isolated, resource-bounded Docker container.
/// Never silently falls back to the host shell if Docker is unavailable.
pub async fn exec_in_docker(
    workspace_root: &Path,
    image: &str,
    command: &str,
    timeout_secs: u64,
    cancel: CancellationToken,
) -> Result<ToolExecutionOutput, SandboxError> {
    let trimmed_img = image.trim();
    if trimmed_img.is_empty() {
        return Err(SandboxError::InvalidArgs("docker image cannot be empty".into()));
    }
    let timeout = timeout_secs
        .max(1)
        .min(MAX_COMMAND_TIMEOUT_SECS)
        .max(1.min(DEFAULT_COMMAND_TIMEOUT_SECS));

    let mount_spec = format!("{}:/workspace", workspace_root.display());
    let mut cmd = Command::new("docker");
    crate::hide_console_window(&mut cmd).args([
        "run",
        "--rm",
        "--network",
        "none",
        "--memory",
        "512m",
        "--cpus",
        "1",
        "--pids-limit",
        "128",
        "-v",
        &mount_spec,
        "-w",
        "/workspace",
        trimmed_img,
        "sh",
        "-c",
        command,
    ])
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);

    let child = cmd.spawn().map_err(|e| {
        SandboxError::PolicyDenied(format!(
            "Docker process sandbox unavailable (no host fallback allowed): {e}"
        ))
    })?;

    let output = tokio::select! {
        _ = cancel.cancelled() => return Err(SandboxError::Cancelled),
        res = tokio::time::timeout(Duration::from_secs(timeout), child.wait_with_output()) => {
            match res {
                Ok(inner) => inner?,
                Err(_) => return Err(SandboxError::Timeout(timeout)),
            }
        }
    };

    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut combined = format!("[Docker: {trimmed_img}] Exit code: {code}\n");
    if !stdout.trim().is_empty() {
        combined.push_str("--- stdout ---\n");
        combined.push_str(&stdout);
        if !combined.ends_with('\n') {
            combined.push('\n');
        }
    }
    if !stderr.trim().is_empty() {
        combined.push_str("--- stderr ---\n");
        combined.push_str(&stderr);
        if !combined.ends_with('\n') {
            combined.push('\n');
        }
    }
    Ok(ToolExecutionOutput {
        content: combined,
        is_error: !output.status.success(),
        artifact_id: None,
    })
}
