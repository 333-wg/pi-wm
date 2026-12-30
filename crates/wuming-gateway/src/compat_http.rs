use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Json, Response},
    routing::{get, patch, post, put},
    Router,
};
use chrono::Utc;
use futures::StreamExt;
use rust_embed::RustEmbed;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path as FsPath;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use uuid::Uuid;
use walkdir::WalkDir;
use wuming_protocol::{SandboxPolicy, WorkspaceRecord};
use wuming_sandbox::{git, WorkspaceGuard};

use crate::{bad_request_err, check_auth, internal_err, GatewayState};

/// Chat single-file attachment limit: 512 MB (on par with ChatGPT 512 MB / Claude 500 MB),
/// streamed directly to disk without buffering the file in RAM.
const MAX_ARTIFACT_UPLOAD_BYTES: u64 = 512 * 1024 * 1024;
/// Single project file import limit: 1 GB (local desktop folder binding has no size limit).
const MAX_PROJECT_FILE_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(RustEmbed)]
#[folder = "../../assets/web-ui/"]
struct WebUiAssets;

pub fn get_embedded_web_asset(path: &str) -> Option<Vec<u8>> {
    WebUiAssets::get(path).map(|f| f.data.into_owned())
}

pub fn compat_routes() -> Router<GatewayState> {
    Router::new()
        // 1:1 Embedded latest Pi-Wm Web & Phone UI
        .route("/", get(serve_index))
        .route("/phone", get(serve_index))
        .route("/assets/{*path}", get(serve_asset))
        .route("/third-party/{*path}", get(serve_third_party))
        // Official model context catalog & quick presets
        .route("/api/model-presets", get(serve_model_presets))
        // Projects & folder picker
        .route("/api/projects", post(create_project))
        .route("/api/projects/pick", post(pick_project))
        .route(
            "/api/projects/{id}",
            patch(rename_project).delete(delete_project),
        )
        .route("/api/projects/{id}/open-folder", post(open_project_folder))
        .route(
            "/api/projects/{id}/files",
            put(upload_project_file).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/projects/{id}/complete", post(complete_project))
        // Workspace browsing, search & Git
        .route("/api/workspaces/{id}/tree", get(workspace_tree))
        .route("/api/workspaces/{id}/search", get(workspace_search))
        .route("/api/workspaces/{id}/file", get(workspace_file))
        .route("/api/workspaces/{id}/git/status", get(workspace_git_status))
        .route("/api/workspaces/{id}/git/diff", get(workspace_git_diff))
        .route("/api/workspaces/{id}/git/details", get(workspace_git_details))
        .route("/api/workspaces/{id}/git/action", post(workspace_git_action))
        // Artifacts & directory attachments
        .route(
            "/api/workspaces/{id}/artifacts",
            post(upload_artifact).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/workspaces/{id}/directory-attachments",
            post(attach_directory),
        )
        .route("/api/artifacts/{id}", get(download_artifact))
        // Prompt optimization
        .route("/api/prompt/optimize", post(optimize_prompt))
        // Phone access management (exact Pi-Wm PhoneAccessSettings contract)
        .route("/api/phone-access/status", get(phone_access_status))
        .route("/api/phone-access/{action}", post(phone_access_control))
        // User Autonomy: Global/Workspace Rules, Long-Term Memories, & Quick Skill Authoring
        .route("/api/user-autonomy", get(user_autonomy_get))
        .route("/api/user-autonomy/settings", put(user_autonomy_update_settings))
        .route("/api/user-autonomy/rules", put(user_autonomy_save_rules))
        .route("/api/user-autonomy/memories", post(user_autonomy_save_memory))
        .route(
            "/api/user-autonomy/memories/{id}",
            patch(user_autonomy_patch_memory).delete(user_autonomy_delete_memory),
        )
        .route("/api/user-autonomy/skills", post(user_autonomy_save_skill))
}

pub fn workspace_to_wire(ws: &WorkspaceRecord) -> Value {
    json!({
        "id": ws.id,
        "name": ws.name,
        "status": "ready",
        "createdAt": ws.created_at.timestamp_millis(),
        "updatedAt": ws.updated_at.timestamp_millis(),
    })
}

async fn serve_index() -> Response {
    serve_embedded("index.html")
}

async fn serve_asset(Path(path): Path<String>) -> Response {
    serve_embedded(&format!("assets/{}", path.trim_start_matches('/')))
}

async fn serve_third_party(Path(path): Path<String>) -> Response {
    serve_embedded(&format!("third-party/{}", path.trim_start_matches('/')))
}

async fn serve_model_presets() -> Json<Value> {
    Json(crate::model_context::model_presets_payload().clone())
}

fn serve_embedded(path: &str) -> Response {
    match WebUiAssets::get(path) {
        Some(file) => {
            let mime = mime_guess::from_path(path)
                .first_or_octet_stream()
                .essence_str()
                .to_string();
            let content_type = if mime.starts_with("text/") || mime == "application/javascript" {
                format!("{mime}; charset=utf-8")
            } else {
                mime
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CACHE_CONTROL, if path == "index.html" { "no-store" } else { "public, max-age=31536000, immutable" })
                .body(Body::from(file.data.into_owned()))
                .unwrap()
        }
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("Not found"))
            .unwrap(),
    }
}

// ---- Projects ----

/// Cross-platform native folder picker.
/// On macOS, uses `/usr/bin/osascript` so picking folders works cleanly from BOTH
/// the desktop GUI app and headless CLI (`wuming serve`) without AppKit main-thread panics.
async fn pick_folder_dialog(title: Option<&str>) -> Result<Option<std::path::PathBuf>, std::io::Error> {
    let title_owned = title.map(str::to_string);
    #[cfg(target_os = "macos")]
    {
        let script = match title_owned {
            Some(t) => {
                let escaped = t.replace('\\', "\\\\").replace('"', "\\\"");
                format!("POSIX path of (choose folder with prompt \"{escaped}\")")
            }
            None => "POSIX path of (choose folder)".to_string(),
        };
        let out = Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .stdin(std::process::Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            // User clicked Cancel (AppleScript error -128) or dialog dismissed
            return Ok(None);
        }
        let chosen = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if chosen.is_empty() {
            Ok(None)
        } else {
            Ok(Some(std::path::PathBuf::from(chosen)))
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        tokio::task::spawn_blocking(move || {
            let mut dialog = rfd::FileDialog::new();
            if let Some(t) = title_owned {
                dialog = dialog.set_title(&t);
            }
            dialog.pick_folder()
        })
        .await
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
    }
}

async fn pick_project(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let picked = pick_folder_dialog(Some("选择项目文件夹"))
        .await
        .map_err(internal_err)?;
    let Some(folder) = picked else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "已取消选择项目文件夹" })),
        ));
    };
    let ws = state
        .orchestrator
        .store()
        .ensure_workspace(&folder, None)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "project": workspace_to_wire(&ws) })))
}

async fn create_project(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_request_err("Project name is required"))?;
    let slug: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let dir = state
        .orchestrator
        .store()
        .data_dir()
        .join("projects")
        .join(format!("{}-{}", slug, Utc::now().timestamp()));
    std::fs::create_dir_all(&dir).map_err(internal_err)?;
    let ws = state
        .orchestrator
        .store()
        .ensure_workspace(&dir, Some(name))
        .map_err(bad_request_err)?;
    Ok((StatusCode::CREATED, Json(json!({ "project": workspace_to_wire(&ws) }))))
}

async fn rename_project(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_request_err("Project name is required"))?;
    let ws = state
        .orchestrator
        .store()
        .rename_workspace(&id, name)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "project": workspace_to_wire(&ws) })))
}

async fn delete_project(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state
        .orchestrator
        .store()
        .delete_workspace(&id)
        .map_err(bad_request_err)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn open_project_folder(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer.exe")
            .arg(&ws.root_path)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&ws.root_path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open")
            .arg(&ws.root_path)
            .spawn();
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn upload_project_file(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Body,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let rel_raw = headers
        .get("x-wuming-project-path")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| bad_request_err("X-Wuming-Project-Path is required"))?;
    let rel = percent_decode(rel_raw);
    let guard =
        WorkspaceGuard::new(&ws.root_path, SandboxPolicy::WorkspaceWrite).map_err(bad_request_err)?;
    let target = guard.resolve_for_write(&rel).map_err(bad_request_err)?;
    let parent = target
        .parent()
        .ok_or_else(|| bad_request_err("Invalid project file path"))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(internal_err)?;

    let tmp_path = parent.join(format!(".wuming-upload-{}.tmp", Uuid::new_v4().simple()));
    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .map_err(internal_err)?;
    let mut stream = body.into_data_stream();
    let mut written: u64 = 0;

    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(err) => {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(bad_request_err(format!("上传连接中断：{err}")));
            }
        };
        written = written.saturating_add(chunk.len() as u64);
        if written > MAX_PROJECT_FILE_UPLOAD_BYTES {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "单个项目文件不能超过 1 GB（本地桌面端建议直接选择本地项目目录，无大小限制）" })),
            ));
        }
        if let Err(err) = file.write_all(&chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(internal_err(err));
        }
    }
    if let Err(err) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(internal_err(err));
    }
    drop(file);

    if let Err(err) = tokio::fs::rename(&tmp_path, &target).await {
        // On Windows, renaming over an existing file can fail; remove existing target and retry once.
        let _ = tokio::fs::remove_file(&target).await;
        if let Err(err2) = tokio::fs::rename(&tmp_path, &target).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(internal_err(format!("{err}; retry: {err2}")));
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn complete_project(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "project": workspace_to_wire(&ws) })))
}

// ---- Workspace Tree / Search / File / Git ----

async fn workspace_tree(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let rel = query.get("path").map(String::as_str).unwrap_or(".").to_string();
    let root_path = ws.root_path.clone();
    let entries = tokio::task::spawn_blocking(move || {
        let guard = WorkspaceGuard::new(&root_path, SandboxPolicy::ReadOnly)
            .map_err(|e| e.to_string())?;
        git::list_directory_entries(&guard, &rel).map_err(|e| e.to_string())
    })
    .await
    .map_err(internal_err)?
    .map_err(bad_request_err)?;
    let now = Utc::now().timestamp_millis();
    let mapped: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            json!({
                "path": e.path,
                "name": e.name,
                "kind": if e.is_dir { "directory" } else { "file" },
                "size": e.size_bytes,
                "modifiedAt": now,
            })
        })
        .collect();
    let rel_resp = query.get("path").map(String::as_str).unwrap_or(".");
    Ok(Json(json!({
        "path": rel_resp,
        "entries": mapped,
        "truncated": false
    })))
}

async fn workspace_search(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let q = query.get("query").map(String::as_str).unwrap_or("").trim().to_string();
    let q_lower = q.to_lowercase();
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 200);
    let root_path = ws.root_path.clone();
    let now = Utc::now().timestamp_millis();

    let (entries, truncated) = tokio::task::spawn_blocking(move || {
        let root = FsPath::new(&root_path);
        let mut entries = Vec::new();
        let mut truncated = false;
        for entry in WalkDir::new(root)
            .max_depth(8)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                if e.file_type().is_dir() {
                    let n = e.file_name().to_string_lossy();
                    return !matches!(
                        n.as_ref(),
                        ".git" | "node_modules" | "target" | "dist" | ".venv" | "venv" | "__pycache__"
                    );
                }
                true
            })
            .flatten()
        {
            if entry.depth() == 0 {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(root)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .replace('\\', "/");
            if !q_lower.is_empty() && !rel.to_lowercase().contains(&q_lower) {
                continue;
            }
            if entries.len() >= limit {
                truncated = true;
                break;
            }
            let meta = entry.metadata().ok();
            let is_dir = entry.file_type().is_dir();
            entries.push(json!({
                "path": rel,
                "name": entry.file_name().to_string_lossy(),
                "kind": if is_dir { "directory" } else { "file" },
                "size": meta.map(|m| m.len()).unwrap_or(0),
                "modifiedAt": now,
            }));
        }
        (entries, truncated)
    })
    .await
    .map_err(internal_err)?;

    Ok(Json(json!({
        "query": q,
        "entries": entries,
        "truncated": truncated
    })))
}

async fn workspace_file(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let rel = query
        .get("path")
        .map(String::as_str)
        .ok_or_else(|| bad_request_err("Workspace path is required"))?
        .to_string();
    let root_path = ws.root_path.clone();
    let rel_clone = rel.clone();
    let (content, bytes_read, total_bytes, truncated, binary) =
        tokio::task::spawn_blocking(move || -> Result<(String, usize, u64, bool, bool), String> {
            use std::io::Read;
            let guard = WorkspaceGuard::new(&root_path, SandboxPolicy::ReadOnly)
                .map_err(|e| e.to_string())?;
            let resolved = guard.resolve_existing(&rel_clone).map_err(|e| e.to_string())?;
            let meta = std::fs::metadata(&resolved).map_err(|e| e.to_string())?;
            let total_bytes = meta.len();
            let max_bytes: usize = 256 * 1024;
            let mut file = std::fs::File::open(&resolved).map_err(|e| e.to_string())?;
            let mut bytes = Vec::with_capacity((total_bytes as usize).min(max_bytes + 1));
            file.by_ref()
                .take((max_bytes + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            let binary = bytes.iter().take(4096).any(|&b| b == 0);
            let truncated = bytes.len() > max_bytes || total_bytes > max_bytes as u64;
            let slice = if bytes.len() > max_bytes {
                &bytes[..max_bytes]
            } else {
                &bytes[..]
            };
            let content = if binary {
                String::new()
            } else {
                String::from_utf8_lossy(slice).to_string()
            };
            Ok((content, slice.len(), total_bytes, truncated, binary))
        })
        .await
        .map_err(internal_err)?
        .map_err(bad_request_err)?;
    Ok(Json(json!({
        "path": rel,
        "content": content,
        "bytesRead": bytes_read,
        "totalBytes": total_bytes,
        "truncated": truncated,
        "binary": binary,
    })))
}

async fn workspace_git_status(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let st = git::git_status(FsPath::new(&ws.root_path))
        .await
        .map_err(internal_err)?;
    let entries: Vec<Value> = st
        .changes
        .into_iter()
        .map(|c| {
            json!({
                "path": c.path,
                "indexStatus": c.index_status,
                "worktreeStatus": c.worktree_status,
            })
        })
        .collect();
    let mut obj = json!({
        "isRepository": st.is_repo,
        "entries": entries,
        "truncated": false
    });
    if let Some(b) = st.branch {
        obj["branch"] = json!(b);
    }
    Ok(Json(obj))
}

async fn workspace_git_diff(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let staged = query.get("staged").map(|v| v == "true").unwrap_or(false);
    let path_filter = query.get("path").map(String::as_str);
    let content = git::git_diff(FsPath::new(&ws.root_path), staged, path_filter)
        .await
        .map_err(internal_err)?;
    let mut obj = json!({
        "staged": staged,
        "content": content,
        "truncated": false
    });
    if let Some(p) = path_filter {
        obj["path"] = json!(p);
    }
    Ok(Json(obj))
}

async fn workspace_git_details(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let root = FsPath::new(&ws.root_path);
    let st = git::git_status(root).await.map_err(internal_err)?;

    let mut branches = Vec::new();
    let mut remotes = Vec::new();
    let mut has_commits = false;

    if st.is_repo {
        let mut branch_cmd = Command::new("git");
        wuming_sandbox::hide_console_window(&mut branch_cmd)
            .args(["branch", "--format=%(refname:short)"])
            .current_dir(root);
        if let Ok(out) = branch_cmd.output().await {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let b = line.trim();
                if !b.is_empty() {
                    branches.push(b.to_string());
                }
            }
        }
        let mut head_cmd = Command::new("git");
        wuming_sandbox::hide_console_window(&mut head_cmd)
            .args(["rev-parse", "--verify", "HEAD"])
            .current_dir(root);
        if let Ok(out) = head_cmd.output().await {
            has_commits = out.status.success();
        }
        let mut remote_cmd = Command::new("git");
        wuming_sandbox::hide_console_window(&mut remote_cmd)
            .args(["remote", "-v"])
            .current_dir(root);
        if let Ok(out) = remote_cmd.output().await {
            let mut seen = HashMap::<String, String>::new();
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    seen.entry(parts[0].to_string())
                        .or_insert_with(|| parts[1].to_string());
                }
            }
            for (name, url) in seen {
                remotes.push(json!({ "name": name, "url": url, "pushUrl": url }));
            }
        }
    }

    Ok(Json(json!({
        "branches": branches,
        "writable": true,
        "isRepository": st.is_repo,
        "workspaceRoot": ws.root_path,
        "repositoryRoot": ws.root_path,
        "branch": st.branch,
        "hasCommits": has_commits,
        "ahead": st.ahead,
        "behind": st.behind,
        "conflicts": 0,
        "remotes": remotes,
    })))
}

async fn workspace_git_action(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let root = FsPath::new(&ws.root_path);
    let kind = body.get("type").and_then(Value::as_str).unwrap_or("");

    let validate_git_ref = |raw: &str, label: &str| -> Result<String, (StatusCode, Json<Value>)> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.contains('\0') {
            return Err(bad_request_err(format!("无效的 {label} 名称")));
        }
        Ok(trimmed.to_string())
    };

    let args: Vec<String> = match kind {
        "init" => vec!["init".into()],
        "branch.switch" => {
            let branch = validate_git_ref(body["branch"].as_str().unwrap_or("main"), "分支")?;
            vec!["checkout".into(), branch]
        }
        "branch.create" => {
            let branch = validate_git_ref(body["branch"].as_str().unwrap_or("feature"), "分支")?;
            vec!["checkout".into(), "-b".into(), branch]
        }
        "stage" => {
            let mut v = vec!["add".into(), "--".into()];
            if let Some(arr) = body["paths"].as_array() {
                for p in arr.iter().filter_map(Value::as_str) {
                    v.push(p.into());
                }
            }
            v
        }
        "unstage" => {
            let mut v = vec!["reset".into(), "HEAD".into(), "--".into()];
            if let Some(arr) = body["paths"].as_array() {
                for p in arr.iter().filter_map(Value::as_str) {
                    v.push(p.into());
                }
            }
            v
        }
        "commit" => vec![
            "commit".into(),
            "-m".into(),
            body["message"].as_str().unwrap_or("update").into(),
        ],
        "remote.save" => {
            let name = validate_git_ref(body["name"].as_str().unwrap_or("origin"), "远程")?;
            let url = body["url"].as_str().unwrap_or("").trim().to_string();
            if url.is_empty() || url.starts_with('-') {
                return Err(bad_request_err("远程地址不能为空且格式需合法"));
            }
            let mut check_cmd = Command::new("git");
            wuming_sandbox::hide_console_window(&mut check_cmd)
                .args(["remote", "get-url", &name])
                .current_dir(root)
                .stdin(std::process::Stdio::null());
            let exists = check_cmd
                .output()
                .await
                .map(|o| o.status.success())
                .unwrap_or(false);
            if exists {
                vec!["remote".into(), "set-url".into(), name, url]
            } else {
                vec!["remote".into(), "add".into(), name, url]
            }
        }
        "remote.remove" => {
            let name = validate_git_ref(body["name"].as_str().unwrap_or("origin"), "远程")?;
            vec!["remote".into(), "remove".into(), name]
        }
        "fetch" => {
            let remote = validate_git_ref(body["remote"].as_str().unwrap_or("origin"), "远程")?;
            vec!["fetch".into(), remote]
        }
        "pull" => {
            let remote = validate_git_ref(body["remote"].as_str().unwrap_or("origin"), "远程")?;
            let branch = validate_git_ref(body["branch"].as_str().unwrap_or("main"), "分支")?;
            vec!["pull".into(), remote, branch]
        }
        "push" => {
            let remote = validate_git_ref(body["remote"].as_str().unwrap_or("origin"), "远程")?;
            let branch = validate_git_ref(body["branch"].as_str().unwrap_or("main"), "分支")?;
            vec!["push".into(), remote, branch]
        }
        other => return Err(bad_request_err(format!("Unsupported git action: {other}"))),
    };

    let mut action_cmd = Command::new("git");
    wuming_sandbox::hide_console_window(&mut action_cmd)
        .args(&args)
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = action_cmd.spawn().map_err(internal_err)?;
    let out = match tokio::time::timeout(std::time::Duration::from_secs(45), child.wait_with_output()).await {
        Ok(res) => res.map_err(internal_err)?,
        Err(_) => {
            return Err(bad_request_err(
                "Git 操作超时（超过 45 秒未响应，可能正在等待凭据认证或网络不通）",
            ));
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        return Err(bad_request_err(format!(
            "Git 操作失败：{} {}",
            stderr.trim(),
            stdout.trim()
        )));
    }
    let msg = if !stdout.trim().is_empty() {
        stdout.trim().to_string()
    } else if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else {
        format!("Git {kind} 执行成功")
    };
    Ok(Json(json!({ "message": msg })))
}

// ---- Artifacts ----

async fn upload_artifact(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Body,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let _ws = state
        .orchestrator
        .store()
        .get_workspace(&id)
        .map_err(bad_request_err)?;
    let raw_name = headers
        .get("x-wuming-file-name")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("upload.bin");
    let name = percent_decode(raw_name);
    let mime = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream");

    let artifacts_dir = state.orchestrator.store().artifacts_dir().to_path_buf();
    tokio::fs::create_dir_all(&artifacts_dir)
        .await
        .map_err(internal_err)?;
    let tmp_path = artifacts_dir.join(format!("upload-{}.tmp", Uuid::new_v4().simple()));
    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .map_err(internal_err)?;
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let mut stream = body.into_data_stream();

    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(err) => {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(bad_request_err(format!("上传附件中断：{err}")));
            }
        };
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        if total_bytes > MAX_ARTIFACT_UPLOAD_BYTES {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "单个附件不能超过 512 MB（超大项目文件夹请直接拖拽文件夹引用，无需上传）" })),
            ));
        }
        hasher.update(&chunk);
        if let Err(err) = file.write_all(&chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(internal_err(err));
        }
    }
    if let Err(err) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(internal_err(err));
    }
    drop(file);

    let sha256 = hex::encode(hasher.finalize());
    let meta = state
        .orchestrator
        .store()
        .commit_artifact_temp_file(&id, &name, mime, &tmp_path, sha256, total_bytes)
        .map_err(bad_request_err)?;
    let kind = if meta.mime_type.starts_with("image/") {
        "image"
    } else {
        "file"
    };
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "artifact": {
                "id": meta.id,
                "name": meta.filename,
                "mimeType": meta.mime_type,
                "size": meta.size_bytes,
                "sizeBytes": meta.size_bytes,
                "sha256": meta.sha256,
                "kind": kind,
            }
        })),
    ))
}

async fn attach_directory(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let explicit_path = body.and_then(|Json(val)| {
        val.get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let path = match explicit_path {
        Some(p) => p,
        None => {
            let picked = pick_folder_dialog(Some("选择要引用的项目文件夹"))
                .await
                .map_err(internal_err)?;
            let Some(folder) = picked else {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "Project selection was cancelled",
                        "cancelled": true
                    })),
                ));
            };
            folder.to_string_lossy().to_string()
        }
    };
    let granted = state
        .orchestrator
        .store()
        .add_directory_attachment(&id, &path)
        .map_err(bad_request_err)?;
    let manifest = json!({
        "type": "local_directory_reference",
        "id": granted.id,
        "directoryId": granted.id,
        "name": granted.name,
        "path": granted.path,
        "access": "read_only",
        "tool": "directory_read",
        "hint": "使用 directory_read 工具并传入此 directoryId 只读查看该目录文件",
        "notice": "Local directory reference, not a ZIP. Use directory_read with directoryId equal to id to list/search/read on demand. No files have been uploaded. References do not grant write or shell permissions."
    });
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
    let safe_name: String = granted.name.chars().take(220).collect();
    let meta = state
        .orchestrator
        .store()
        .save_artifact(
            &id,
            &format!("{safe_name}.directory.json"),
            "text/x-wuming-directory",
            &manifest_bytes,
        )
        .map_err(bad_request_err)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "artifact": {
                "id": meta.id,
                "name": meta.filename,
                "mimeType": "text/x-wuming-directory",
                "size": meta.size_bytes,
                "sizeBytes": meta.size_bytes,
                "sha256": meta.sha256,
                "kind": "file",
            },
            "directory": {
                "id": granted.id,
                "name": granted.name,
                "path": granted.path
            }
        })),
    ))
}

async fn download_artifact(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let store = state.orchestrator.store();
    let meta = store.get_artifact_meta(&id).map_err(bad_request_err)?;
    let path = store.artifact_storage_path(&meta);
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(bad_request_err)?;
    let file_len = file.metadata().await.map(|m| m.len()).unwrap_or(meta.size_bytes);
    let stream = futures::stream::try_unfold(file, |mut f| async move {
        let mut buf = vec![0u8; 64 * 1024];
        let n = f.read(&mut buf).await?;
        if n == 0 {
            Ok::<Option<(axum::body::Bytes, tokio::fs::File)>, std::io::Error>(None)
        } else {
            buf.truncate(n);
            Ok(Some((axum::body::Bytes::from(buf), f)))
        }
    });
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, &meta.mime_type)
        .header(header::CONTENT_LENGTH, file_len.to_string())
        .header("x-content-type-options", "nosniff");
    let mime_lower = meta.mime_type.to_ascii_lowercase();
    if mime_lower.contains("html") || mime_lower.contains("svg") || mime_lower.contains("xml") {
        builder = builder.header(header::CONTENT_DISPOSITION, "attachment");
    }
    Ok(builder.body(Body::from_stream(stream)).unwrap())
}

// ---- Prompt Optimize ----

async fn optimize_prompt(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        return Err(bad_request_err("请输入提示词"));
    }
    let (model, api_key, official_auth) = state
        .orchestrator
        .resolve_default_execution_model()
        .await
        .map_err(internal_err)?;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let req = wuming_ai::CompletionRequest {
        model,
        api_key,
        official_auth,
        system_prompt: "请将用户的开发需求草稿润色成更清晰、具体、可执行的一段指令，只返回优化后的正文，不要额外寒暄。".into(),
        messages: vec![wuming_ai::ChatMessage::User {
            content: text.to_string(),
        }],
        tools: vec![],
        thinking_level: wuming_protocol::ThinkingLevel::Off,
        temperature: Some(0.2),
        session_id: None,
    };
    let resp = state
        .orchestrator
        .ai()
        .complete_stream(&req, tx, tokio_util::sync::CancellationToken::new())
        .await
        .map_err(bad_request_err)?;
    let optimized = if resp.text.trim().is_empty() {
        text.to_string()
    } else {
        resp.text.trim().to_string()
    };
    Ok(Json(json!({ "text": optimized })))
}

// ---- Phone Access Control ----

async fn phone_access_status(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    Ok(Json(state.phone.status_json()))
}

async fn phone_access_control(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(action): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let val: Value = if body.is_empty() {
        json!({})
    } else {
        let parsed: Value =
            serde_json::from_slice(&body).map_err(|_| bad_request_err("Invalid input"))?;
        if !parsed.is_object() {
            return Err(bad_request_err("Invalid input"));
        }
        parsed
    };
    let res = state.phone.control(&state, &action, &val).await?;
    Ok(Json(res))
}

// ---- User Autonomy: Global/Workspace Rules, Long-Term Memories & Direct Skill Authoring ----

fn build_user_autonomy_payload(
    state: &GatewayState,
    workspace_id: Option<&str>,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let store = state.orchestrator.store();
    let settings = store.get_autonomy_settings();
    let global_path = store.global_rules_path();
    let global_content = store.read_global_rules().map_err(internal_err)?;
    let ws_id_clean = workspace_id.map(str::trim).filter(|s| !s.is_empty());

    let workspace_rules = if let Some(ws_id) = ws_id_clean {
        if let Ok(ws) = store.get_workspace(ws_id) {
            let p = FsPath::new(&ws.root_path).join("AGENTS.md");
            let exists = p.is_file();
            let content = if exists {
                std::fs::read_to_string(&p).unwrap_or_default()
            } else {
                String::new()
            };
            Some(json!({
                "workspaceId": ws.id,
                "workspaceName": ws.name,
                "path": p.to_string_lossy(),
                "exists": exists,
                "content": content,
            }))
        } else {
            None
        }
    } else {
        None
    };

    let memories = store
        .list_user_memories(ws_id_clean, true)
        .map_err(internal_err)?;

    Ok(json!({
        "settings": settings,
        "globalRules": {
            "path": global_path.to_string_lossy(),
            "exists": global_path.is_file(),
            "content": global_content,
        },
        "workspaceRules": workspace_rules,
        "memories": memories,
    }))
}

async fn user_autonomy_get(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    let ws_id = query.get("workspaceId").map(String::as_str);
    Ok(Json(build_user_autonomy_payload(&state, ws_id)?))
}

async fn user_autonomy_update_settings(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let store = state.orchestrator.store();
    let mut current = store.get_autonomy_settings();
    if let Some(v) = body.get("allowAgentWriteRules").and_then(Value::as_bool) {
        current.allow_agent_write_rules = v;
    }
    if let Some(v) = body.get("allowAgentWriteSkills").and_then(Value::as_bool) {
        current.allow_agent_write_skills = v;
    }
    if let Some(v) = body.get("requireApprovalForChanges").and_then(Value::as_bool) {
        current.require_approval_for_changes = v;
    }
    store
        .save_autonomy_settings(&current)
        .map_err(internal_err)?;
    let ws_id = body.get("workspaceId").and_then(Value::as_str);
    Ok(Json(build_user_autonomy_payload(&state, ws_id)?))
}

async fn user_autonomy_save_rules(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let scope = body
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("global");
    let content = body
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ws_id = body.get("workspaceId").and_then(Value::as_str);

    if scope == "workspace" {
        let wid = ws_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| bad_request_err("保存项目规则需要提供 workspaceId"))?;
        let ws = state
            .orchestrator
            .store()
            .get_workspace(wid)
            .map_err(bad_request_err)?;
        let guard = WorkspaceGuard::new(&ws.root_path, SandboxPolicy::WorkspaceWrite)
            .map_err(bad_request_err)?;
        let path = guard
            .resolve_for_write("AGENTS.md")
            .map_err(bad_request_err)?;
        if content.len() > 64 * 1024 {
            return Err(bad_request_err("项目规则内容不能超过 64 KB"));
        }
        std::fs::write(&path, content).map_err(internal_err)?;
    } else {
        state
            .orchestrator
            .store()
            .write_global_rules(content)
            .map_err(bad_request_err)?;
    }
    Ok(Json(build_user_autonomy_payload(&state, ws_id)?))
}

async fn user_autonomy_save_memory(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let id = body.get("id").and_then(Value::as_str);
    let scope = body
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("global");
    let ws_id = body.get("workspaceId").and_then(Value::as_str);
    let category = body
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("preference");
    let title = body.get("title").and_then(Value::as_str).unwrap_or("");
    let content = body.get("content").and_then(Value::as_str).unwrap_or("");
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);

    let memory = state
        .orchestrator
        .store()
        .save_user_memory(id, scope, ws_id, category, title, content, enabled, "user")
        .map_err(bad_request_err)?;
    let mut payload = build_user_autonomy_payload(&state, ws_id)?;
    payload["memory"] = json!(memory);
    Ok(Json(payload))
}

async fn user_autonomy_patch_memory(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let store = state.orchestrator.store();
    let existing = store.get_user_memory(&id).map_err(bad_request_err)?;
    let next_enabled = body
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(existing.enabled);
    let next_title = body
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&existing.title);
    let next_content = body
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or(&existing.content);
    let next_category = body
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or(&existing.category);
    let next_scope = body
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or(&existing.scope);
    let ws_id = body
        .get("workspaceId")
        .and_then(Value::as_str)
        .or(existing.workspace_id.as_deref());

    let memory = store
        .save_user_memory(
            Some(&id),
            next_scope,
            ws_id,
            next_category,
            next_title,
            next_content,
            next_enabled,
            &existing.source,
        )
        .map_err(bad_request_err)?;
    let mut payload = build_user_autonomy_payload(&state, ws_id)?;
    payload["memory"] = json!(memory);
    Ok(Json(payload))
}

async fn user_autonomy_delete_memory(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    state
        .orchestrator
        .store()
        .delete_user_memory(&id)
        .map_err(bad_request_err)?;
    let ws_id = query.get("workspaceId").map(String::as_str);
    let mut payload = build_user_autonomy_payload(&state, ws_id)?;
    payload["deletedId"] = json!(id);
    Ok(Json(payload))
}

async fn user_autonomy_save_skill(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let id = body.get("id").and_then(Value::as_str).unwrap_or("");
    let name = body.get("name").and_then(Value::as_str).unwrap_or(id);
    let description = body
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let skill_body = body.get("body").and_then(Value::as_str).unwrap_or("");
    let scope = body
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("global");
    let ws_id = body.get("workspaceId").and_then(Value::as_str);
    let ws_path = ws_id.and_then(|wid| {
        state
            .orchestrator
            .store()
            .get_workspace(wid)
            .ok()
            .map(|w| std::path::PathBuf::from(w.root_path))
    });
    let summary = state
        .orchestrator
        .skills()
        .save_skill(
            ws_path.as_deref(),
            scope,
            id,
            name,
            description,
            skill_body,
            &[],
        )
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "skill": summary })))
}

pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}
