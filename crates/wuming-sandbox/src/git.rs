use std::path::Path;
use tokio::process::Command;
use wuming_protocol::{FileTreeEntry, GitFileChange, GitStatusSummary};

use crate::{SandboxError, WorkspaceGuard};

pub fn list_directory_entries(
    guard: &WorkspaceGuard,
    rel_path: &str,
) -> Result<Vec<FileTreeEntry>, SandboxError> {
    let target = guard.resolve_existing(rel_path)?;
    if !target.is_dir() {
        return Err(SandboxError::InvalidArgs(format!(
            "not a directory: {rel_path}"
        )));
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&target)?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), ".git" | "node_modules" | "target") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let rel = entry
            .path()
            .strip_prefix(guard.root())
            .unwrap_or(&entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        entries.push(FileTreeEntry {
            name,
            path: rel,
            is_dir: meta.is_dir(),
            size_bytes: if meta.is_file() { meta.len() } else { 0 },
        });
    }
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(entries)
}

pub async fn git_status(workspace_root: &Path) -> Result<GitStatusSummary, SandboxError> {
    let mut check_cmd = Command::new("git");
    crate::hide_console_window(&mut check_cmd)
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(workspace_root)
        .kill_on_drop(true);
    let check = check_cmd.output().await;

    let Ok(out) = check else {
        return Ok(GitStatusSummary {
            is_repo: false,
            branch: None,
            ahead: 0,
            behind: 0,
            changes: vec![],
        });
    };

    if !out.status.success() {
        return Ok(GitStatusSummary {
            is_repo: false,
            branch: None,
            ahead: 0,
            behind: 0,
            changes: vec![],
        });
    }

    let mut status_cmd = Command::new("git");
    crate::hide_console_window(&mut status_cmd)
        .args(["status", "--porcelain=v1", "-b"])
        .current_dir(workspace_root)
        .kill_on_drop(true);
    let status_out = status_cmd.output().await?;

    let text = String::from_utf8_lossy(&status_out.stdout);
    let mut branch = None;
    let mut ahead = 0u32;
    let mut behind = 0u32;
    let mut changes = Vec::new();

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            let main_part = rest.split("...").next().unwrap_or(rest).trim();
            let clean_branch = main_part
                .strip_prefix("No commits yet on ")
                .or_else(|| main_part.strip_prefix("Initial commit on "))
                .unwrap_or(main_part)
                .trim();
            if !clean_branch.is_empty() {
                branch = Some(clean_branch.to_string());
            }
            if let Some(bracket) = rest.find('[') {
                let meta = &rest[bracket..];
                if let Some(pos) = meta.find("ahead ") {
                    ahead = meta[pos + 6..]
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                        .parse()
                        .unwrap_or(0);
                }
                if let Some(pos) = meta.find("behind ") {
                    behind = meta[pos + 7..]
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                        .parse()
                        .unwrap_or(0);
                }
            }
            continue;
        }
        if line.len() >= 3 {
            let bytes = line.as_bytes();
            let idx = (bytes[0] as char).to_string();
            let wt = (bytes[1] as char).to_string();
            let path = line[3..].trim().to_string();
            changes.push(GitFileChange {
                path,
                index_status: idx,
                worktree_status: wt,
            });
        }
    }

    Ok(GitStatusSummary {
        is_repo: true,
        branch,
        ahead,
        behind,
        changes,
    })
}

pub async fn git_diff(
    workspace_root: &Path,
    staged: bool,
    path_filter: Option<&str>,
) -> Result<String, SandboxError> {
    let mut args = vec!["diff", "--no-color"];
    if staged {
        args.push("--cached");
    }
    if let Some(p) = path_filter {
        if !p.trim().is_empty() {
            args.push("--");
            args.push(p.trim());
        }
    }
    let mut diff_cmd = Command::new("git");
    crate::hide_console_window(&mut diff_cmd)
        .args(&args)
        .current_dir(workspace_root)
        .kill_on_drop(true);
    let out = diff_cmd.output().await?;
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}
