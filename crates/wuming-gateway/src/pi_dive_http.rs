//! Pi-Dive HTTP, WebSocket, and Streamable MCP endpoints inside `wuming-gateway`.
//!
//! Replaces legacy `/api/computer-use` completely with full Freefall-parity endpoints:
//! - Status, settings, enable/disable with consent, emergency stop
//! - Task submission, listing, direct validated `act`, high-risk confirmation resolution
//! - Screen observation (with password manager blackout & Private mode)
//! - Voice WAV transcription & spoken stop-word handling
//! - Full-duplex Live mode start/stop
//! - Transparent overlay drawing clear
//! - Per-app notes & saved portable routines
//! - Diagnostics (`doctor`) & Six Clocks latency `replay`
//! - Local MCP HTTP endpoint (`/api/pi-dive/mcp`)
//! - Realtime event & v1 protocol WebSocket (`/api/pi-dive/ws` and `/v1/pi-dive/session`)

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json},
    routing::{delete, get, patch, post},
    Router,
};
use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine as _};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use wuming_ai::media::{generate_image, ImageGenRequest};
use wuming_pi_dive::{ClockRecorder, Mode, SavedRoutine};

use crate::{bad_request_err, check_auth, GatewayState};

pub fn pi_dive_routes() -> Router<GatewayState> {
    Router::new()
        .route("/api/pi-dive", get(pi_dive_status))
        .route("/api/pi-dive/enable", post(pi_dive_enable))
        .route("/api/pi-dive/stop", post(pi_dive_stop))
        .route("/api/pi-dive/settings", patch(pi_dive_update_settings))
        .route("/api/pi-dive/tasks", get(pi_dive_list_tasks).post(pi_dive_start_task))
        .route("/api/pi-dive/act", post(pi_dive_act))
        .route("/api/pi-dive/confirm/{id}", post(pi_dive_confirm))
        .route("/api/pi-dive/observe", post(pi_dive_observe))
        .route("/api/pi-dive/voice", post(pi_dive_voice))
        .route("/api/pi-dive/voice/listen", post(pi_dive_voice_listen))
        .route("/api/pi-dive/voice/test", post(pi_dive_voice_test))
        .route("/api/pi-dive/voice/verify-stt", post(pi_dive_voice_verify_stt))
        .route("/api/pi-dive/design-image", post(pi_dive_design_image))
        .route("/api/pi-dive/live/start", post(pi_dive_live_start))
        .route("/api/pi-dive/live/stop", post(pi_dive_live_stop))
        .route("/api/pi-dive/live/models", post(pi_dive_live_models))
        .route("/api/pi-dive/elevate", post(pi_dive_elevate))
        .route("/api/pi-dive/overlay/clear", post(pi_dive_overlay_clear))
        .route("/api/pi-dive/notes", get(pi_dive_list_notes).post(pi_dive_add_note))
        .route("/api/pi-dive/notes/{app}", delete(pi_dive_remove_note))
        .route("/api/pi-dive/routines", get(pi_dive_list_routines).post(pi_dive_save_routine))
        .route("/api/pi-dive/routines/{name}", delete(pi_dive_remove_routine))
        .route("/api/pi-dive/doctor", get(pi_dive_doctor))
        .route("/api/pi-dive/replay", get(pi_dive_replay))
        .route("/api/pi-dive/mcp", post(pi_dive_mcp_http))
        .route("/api/pi-dive/ws", get(pi_dive_ws_upgrade))
        .route("/v1/pi-dive/session", get(pi_dive_ws_upgrade))
}

async fn enriched_status_json(state: &GatewayState) -> Value {
    let pi_for_status = state.orchestrator.pi_dive().clone();
    let mut payload = tokio::task::spawn_blocking(move || pi_for_status.status_json())
        .await
        .unwrap_or_else(|_| state.orchestrator.pi_dive().status_json());
    let active_model = match state.orchestrator.resolve_pi_dive_model().await {
        Ok((profile, api_key, official_auth)) => {
            let is_demo = profile.provider == wuming_protocol::ProviderKind::Demo;
            let is_local = profile.base_url.starts_with("http://127.0.0.1")
                || profile.base_url.starts_with("http://localhost");
            let is_official = official_auth.is_some();
            let ready = !is_demo && (api_key.is_some() || is_official || is_local);
            json!({
                "id": profile.id,
                "name": profile.name,
                "modelId": profile.model_id,
                "provider": profile.provider.as_str(),
                "isDemo": is_demo,
                "isLocal": is_local,
                "isOfficial": is_official,
                "ready": ready
            })
        }
        Err(_) => json!({
            "id": "",
            "name": "未配置",
            "modelId": "",
            "provider": "none",
            "isDemo": true,
            "isLocal": false,
            "isOfficial": false,
            "ready": false
        }),
    };

    // Build selectable model list: logged-in Official Direct-Login models + saved custom models
    let mut available_models: Vec<Value> = Vec::new();
    for meta in state.orchestrator.official().list_models_metadata() {
        let prov = meta
            .pointer("/model/provider")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mid = meta
            .pointer("/model/id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if prov.is_empty() || mid.is_empty() {
            continue;
        }
        let name = meta
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(mid);
        let supports_vision = meta
            .get("input")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().any(|v| v.as_str() == Some("image")))
            .unwrap_or(false);
        let pid = wuming_protocol::make_official_model_profile_id(prov, mid);
        available_models.push(json!({
            "id": pid,
            "name": name,
            "provider": prov,
            "modelId": mid,
            "source": "official",
            "supportsVision": supports_vision,
        }));
    }
    if let Ok(customs) = state.orchestrator.store().list_models() {
        for m in customs {
            if m.provider == wuming_protocol::ProviderKind::Demo {
                continue;
            }
            if state.orchestrator.store().get_model_kind(&m.id) != "chat" {
                continue;
            }
            let is_local = m.base_url.starts_with("http://127.0.0.1")
                || m.base_url.starts_with("http://localhost");
            if !m.has_api_key && !is_local {
                continue;
            }
            available_models.push(json!({
                "id": m.id,
                "name": m.name,
                "provider": m.provider.as_str(),
                "modelId": m.model_id,
                "source": "custom",
                "isDefault": m.is_default,
                "supportsVision": true,
            }));
        }
    }

    let image_model = match state
        .orchestrator
        .store()
        .get_default_media_model_with_key("image")
    {
        Ok(Some((rec, key))) => json!({
            "ready": key.as_deref().map(|k| !k.trim().is_empty()).unwrap_or(false)
                || rec.base_url.starts_with("http://127.0.0.1")
                || rec.base_url.starts_with("http://localhost"),
            "provider": rec.provider,
            "modelId": rec.model_id,
            "baseUrl": rec.base_url,
            "source": "media_model"
        }),
        _ => json!({
            "ready": false,
            "provider": "",
            "modelId": "",
            "baseUrl": "",
            "source": "none"
        }),
    };
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("activeModel".into(), active_model);
        obj.insert("availableModels".into(), Value::Array(available_models));
        obj.insert("imageModel".into(), image_model);
        if let Some(vi) = obj.get_mut("voiceInfo").and_then(Value::as_object_mut) {
            let store_sf = find_siliconflow_key_in_store(state);
            vi.insert("hasStoreSiliconFlowKey".into(), json!(store_sf.is_some()));
        }
    }
    payload
}

fn find_siliconflow_key_in_store(state: &GatewayState) -> Option<String> {
    let models = state.orchestrator.store().list_models().ok()?;
    for m in models {
        if m.base_url.to_ascii_lowercase().contains("siliconflow") {
            if let Ok(Some(key)) = state.orchestrator.store().get_model_api_key(&m.id) {
                if !key.trim().is_empty() {
                    return Some(key);
                }
            }
        }
    }
    None
}

async fn pi_dive_status(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    Ok(Json(enriched_status_json(&state).await))
}

async fn pi_dive_enable(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let val: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let enabled = val.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let accepted = val
        .get("acceptedServices")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        });
    state
        .orchestrator
        .pi_dive()
        .set_enabled(enabled, accepted)
        .map_err(bad_request_err)?;
    if enabled {
        let mut patch = serde_json::Map::new();
        if let Some(allow_drive) = val.get("allowDriveMode").and_then(Value::as_bool) {
            patch.insert("allowDriveMode".into(), json!(allow_drive));
        }
        if let Some(mode) = val.get("mode").and_then(Value::as_str) {
            patch.insert("mode".into(), json!(mode));
        }
        if !patch.is_empty() {
            state
                .orchestrator
                .pi_dive()
                .update_settings(Value::Object(patch))
                .map_err(bad_request_err)?;
        }
    }
    Ok(Json(enriched_status_json(&state).await))
}

async fn pi_dive_stop(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let val: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let disable = val.get("disable").and_then(Value::as_bool).unwrap_or(false);
    let reason = val
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("用户点击紧急急停");
    let _ = state.orchestrator.pi_dive().stop_all(reason);
    if disable {
        let _ = state.orchestrator.pi_dive().set_enabled(false, None);
    }
    Ok(Json(enriched_status_json(&state).await))
}

async fn pi_dive_update_settings(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(patch): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state
        .orchestrator
        .pi_dive()
        .update_settings(patch)
        .map_err(bad_request_err)?;
    Ok(Json(enriched_status_json(&state).await))
}

async fn pi_dive_list_tasks(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    Ok(Json(json!({
        "tasks": state.orchestrator.pi_dive().list_tasks()
    })))
}

async fn pi_dive_start_task(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mode = body.get("mode").and_then(Value::as_str).and_then(Mode::parse);
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let default_model = state
        .orchestrator
        .resolve_pi_dive_model()
        .await
        .ok();
    let task = state
        .orchestrator
        .pi_dive()
        .start_task(text, mode, provider, default_model)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "task": task })))
}

async fn pi_dive_act(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let lines: Vec<String> = body
        .get("lines")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mode = body.get("mode").and_then(Value::as_str).and_then(Mode::parse);
    let results = state
        .orchestrator
        .pi_dive()
        .act_lines(&lines, mode)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "results": results })))
}

async fn pi_dive_confirm(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let approved = body.get("approved").and_then(Value::as_bool).unwrap_or(false);
    state
        .orchestrator
        .pi_dive()
        .resolve_confirmation(&id, approved)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "ok": true, "confirmId": id, "approved": approved })))
}

async fn pi_dive_observe(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let (_, _, meta) = state
        .orchestrator
        .pi_dive()
        .observe()
        .map_err(bad_request_err)?;
    Ok(Json(meta))
}

async fn pi_dive_voice(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let wav_bytes = if let Some(b64) = body.get("wavBase64").and_then(Value::as_str) {
        BASE64_STD
            .decode(b64.trim())
            .map_err(|e| bad_request_err(format!("invalid wavBase64: {e}")))?
    } else if let Some(pcm_b64) = body.get("pcm16Base64").and_then(Value::as_str) {
        let pcm = BASE64_STD
            .decode(pcm_b64.trim())
            .map_err(|e| bad_request_err(format!("invalid pcm16Base64: {e}")))?;
        let sr = body.get("sampleRate").and_then(Value::as_u64).unwrap_or(16_000) as u32;
        wuming_pi_dive::audio::pcm16_to_wav(&pcm, sr)
    } else {
        return Err(bad_request_err("missing wavBase64 or pcm16Base64"));
    };

    let default_model = state
        .orchestrator
        .resolve_pi_dive_model()
        .await
        .ok();
    let store_sf_key = find_siliconflow_key_in_store(&state);
    let (transcript, task, warning) = state
        .orchestrator
        .pi_dive()
        .submit_voice_wav(
            &wav_bytes,
            store_sf_key.as_deref(),
            None,
            None,
            None,
            default_model,
        )
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({
        "transcript": transcript,
        "task": task,
        "warning": warning
    })))
}

async fn pi_dive_voice_listen(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let val: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let timeout_secs = val
        .get("timeoutSecs")
        .and_then(Value::as_u64)
        .unwrap_or(8);
    let default_model = state
        .orchestrator
        .resolve_pi_dive_model()
        .await
        .ok();
    let (transcript, task) = state
        .orchestrator
        .pi_dive()
        .listen_native_voice(timeout_secs, default_model)
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({
        "transcript": transcript,
        "task": task
    })))
}

async fn pi_dive_voice_test(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let val: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let text = val
        .get("text")
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())
        .unwrap_or("你好，我是贾维斯，现在换上了全新的自然音色，随时听候差遣。");
    let store_sf_key = find_siliconflow_key_in_store(&state);
    let outcome = state
        .orchestrator
        .pi_dive()
        .speak_test_async(text, store_sf_key.as_deref())
        .await;
    Ok(Json(json!({
        "ok": true,
        "spoken": text,
        "engineUsed": outcome.engine_used,
        "voiceLabel": outcome.voice_label,
        "fallbackReason": outcome.fallback_reason,
    })))
}

async fn pi_dive_voice_verify_stt(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let val: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let explicit_key = val.get("apiKey").and_then(Value::as_str);
    let store_sf_key = find_siliconflow_key_in_store(&state);
    let msg = state
        .orchestrator
        .pi_dive()
        .verify_stt_key(explicit_key, store_sf_key.as_deref())
        .await
        .map_err(bad_request_err)?;
    Ok(Json(json!({
        "ok": true,
        "message": msg,
        "status": enriched_status_json(&state).await,
    })))
}

async fn pi_dive_design_image(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let raw_prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw_prompt.is_empty() {
        return Err(bad_request_err("请输入你想设计的信息图内容或主题"));
    }
    let include_screen = body
        .get("includeScreenContext")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let size = body
        .get("size")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("1024x1024")
        .to_string();

    // Optional on-screen context (respects password manager blackout & private app scope)
    let mut screen_hint = String::new();
    if include_screen {
        if let Ok((_, elements, meta)) = state.orchestrator.pi_dive().observe() {
            let app = meta
                .get("frontmost_app")
                .and_then(Value::as_str)
                .unwrap_or("桌面");
            let labels: Vec<String> = elements
                .elements
                .values()
                .filter_map(|e| {
                    let t = e.label.as_deref()?.trim();
                    if t.is_empty() || t.len() > 40 {
                        None
                    } else {
                        Some(t.to_string())
                    }
                })
                .take(12)
                .collect();
            if !labels.is_empty() {
                screen_hint = format!(
                    "\n参考当前屏幕软件（{}）可见信息要点：{}",
                    app,
                    labels.join("、")
                );
            }
        }
    }

    let mode_kind = body
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("jarvis_avatar");

    let final_prompt = if mode_kind == "jarvis_avatar" {
        format!(
            "Ultra-crisp 1:1 square cinema-grade 3D sci-fi VFX artwork of a futuristic J.A.R.V.I.S.-inspired holographic AI companion robot / neural core: {raw_prompt}. Centered symmetrical portrait with clean dark margins for circular HUD framing, isolated on pure solid pitch-black #000000 background, dramatic neon volumetric lighting, NO text, NO letters, NO watermark."
        )
    } else {
        format!(
            "请设计一张现代、高颜值、结构清晰、排版精美的视觉信息卡片（Infographic / Information Card）：\n主题与内容：{raw_prompt}{screen_hint}\n要求：布局留白均衡、主次分明、图标简洁清晰、色彩和谐高级、易读性强。"
        )
    };

    // 1. Prefer explicitly configured default Image Media Model in Pi-Wm Settings -> Models
    let mut candidates: Vec<(String, String, String, String)> = Vec::new();
    if let Ok(Some((rec, key))) = state
        .orchestrator
        .store()
        .get_default_media_model_with_key("image")
    {
        let api_key = key.unwrap_or_default();
        if !rec.base_url.trim().is_empty() && !rec.model_id.trim().is_empty() {
            candidates.push((rec.base_url, api_key, rec.model_id, rec.provider));
        }
    }
    // 2. Fallback: try current active OpenAI-compatible model endpoint with standard image model names
    if candidates.is_empty() {
        if let Ok((profile, Some(api_key), _)) = state
            .orchestrator
            .resolve_default_execution_model()
            .await
        {
            if profile.provider != wuming_protocol::ProviderKind::Demo
                && !profile.base_url.trim().is_empty()
                && !api_key.trim().is_empty()
            {
                candidates.push((
                    profile.base_url.clone(),
                    api_key.clone(),
                    "gpt-image-1".into(),
                    profile.name.clone(),
                ));
                candidates.push((
                    profile.base_url,
                    api_key,
                    "dall-e-3".into(),
                    profile.name,
                ));
            }
        }
    }

    if candidates.is_empty() {
        return Err(bad_request_err(
            "尚未配置生图模型。请先到「设置 -> 模型」中添加一个生图模型（如 gpt-image-1 / dall-e-3 / Flux 等），再回来一键生成信息设计图。",
        ));
    }

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| bad_request_err(format!("创建网络客户端失败: {e}")))?;

    let mut last_err = String::new();
    for (base_url, api_key, model_id, provider_name) in candidates {
        let req = ImageGenRequest {
            base_url,
            api_key,
            model: model_id.clone(),
            prompt: final_prompt.clone(),
            size: Some(size.clone()),
        };
        match generate_image(&http, &req).await {
            Ok(res) => {
                let mut saved_path: Option<String> = None;
                let mut data_url: Option<String> = None;
                if let Some(ref b64) = res.b64_json {
                    data_url = Some(format!("data:image/png;base64,{b64}"));
                    if let Ok(bytes) = BASE64_STD.decode(b64.trim()) {
                        let designs_dir = state
                            .orchestrator
                            .pi_dive()
                            .data_dir()
                            .join("pi-dive")
                            .join("designs");
                        let _ = std::fs::create_dir_all(&designs_dir);
                        let file = designs_dir.join(format!(
                            "design-{}.png",
                            chrono::Utc::now().timestamp_millis()
                        ));
                        if std::fs::write(&file, bytes).is_ok() {
                            saved_path = Some(file.to_string_lossy().to_string());
                        }
                    }
                }
                if state.orchestrator.pi_dive().settings().voice.speak_replies {
                    state
                        .orchestrator
                        .pi_dive()
                        .speak_test("信息设计图已经为你生成好了");
                }
                return Ok(Json(json!({
                    "ok": true,
                    "url": res.url,
                    "dataUrl": data_url,
                    "savedPath": saved_path,
                    "revisedPrompt": res.revised_prompt,
                    "modelUsed": format!("{provider_name} / {model_id}"),
                })));
            }
            Err(err) => {
                last_err = err.to_string();
            }
        }
    }

    Err(bad_request_err(format!(
        "调用生图接口失败：{last_err}。建议在「设置 -> 模型」中单独添加一个支持生图的模型（如 gpt-image-1 / dall-e-3 / Flux）。"
    )))
}

async fn pi_dive_live_start(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    if let Some(prov) = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = state
            .orchestrator
            .pi_dive()
            .update_settings(json!({ "live": { "provider": prov } }));
    }
    let want_openai = state
        .orchestrator
        .pi_dive()
        .settings()
        .live
        .provider
        .starts_with("openai");
    let explicit = body
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let from_saved = if explicit.is_none() {
        state
            .orchestrator
            .pi_dive()
            .current_live_api_key(want_openai)
    } else {
        None
    };
    let from_store = if explicit.is_none() && from_saved.is_none() {
        state
            .orchestrator
            .store()
            .list_models()
            .ok()
            .and_then(|models| {
                models.into_iter().find_map(|m| {
                    let low = m.base_url.to_ascii_lowercase();
                    let matches = if want_openai {
                        low.contains("openai.com")
                    } else {
                        low.contains("googleapis.com") || low.contains("gemini")
                    };
                    if matches {
                        state.orchestrator.store().get_model_api_key(&m.id).ok().flatten()
                    } else {
                        None
                    }
                })
            })
    } else {
        None
    };
    let api_key = explicit
        .or(from_saved)
        .or(from_store)
        .ok_or_else(|| bad_request_err("启动实时模式需要提供 Google Gemini（AIza...）或 OpenAI API 密钥，可在下方粘贴后点击保存/开启"))?;
    let default_model = state.orchestrator.resolve_pi_dive_model().await.ok();
    let mut res = state
        .orchestrator
        .pi_dive()
        .start_live_mode(api_key, default_model)
        .await
        .map_err(bad_request_err)?;
    if let Some(obj) = res.as_object_mut() {
        obj.insert("status".into(), enriched_status_json(&state).await);
    }
    Ok(Json(res))
}

async fn pi_dive_live_models(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let explicit = body
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let models = state
        .orchestrator
        .pi_dive()
        .discover_live_models(explicit)
        .await
        .map_err(bad_request_err)?;
    let recommended = models.first().map(|m| m.id.clone()).unwrap_or_default();
    let message = if models.is_empty() {
        "密钥连通成功，但账号当前列表未返回标有实时通话能力的模型；仍可尝试直接连接。".to_string()
    } else {
        format!(
            "验证通过！检测到 {} 个可用谷歌实时模型，推荐优先使用：{}",
            models.len(),
            recommended
        )
    };
    Ok(Json(json!({
        "ok": true,
        "message": message,
        "recommended": recommended,
        "models": models,
        "status": enriched_status_json(&state).await,
    })))
}

async fn pi_dive_live_stop(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state.orchestrator.pi_dive().stop_live_mode();
    Ok(Json(json!({
        "live": false,
        "status": enriched_status_json(&state).await,
    })))
}

async fn pi_dive_elevate(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    #[cfg(target_os = "windows")]
    {
        let exe = std::env::current_exe()
            .map_err(|e| bad_request_err(format!("无法定位当前程序路径: {e}")))?;
        let current_pid = std::process::id();
        let is_desktop = exe
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_ascii_lowercase().contains("wuming-desktop"))
            .unwrap_or(false);
        let exe_str = exe.to_string_lossy().replace('\'', "''");
        let ps = if is_desktop {
            format!(
                "Start-Process -FilePath '{exe_str}' -ArgumentList '--wait-pid','{current_pid}' -Verb RunAs"
            )
        } else {
            format!("Start-Process -FilePath '{exe_str}' -Verb RunAs")
        };
        let status = tokio::task::spawn_blocking(move || {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            std::process::Command::new("powershell")
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
                .creation_flags(CREATE_NO_WINDOW)
                .status()
        })
        .await
        .map_err(|e| bad_request_err(format!("请求 Windows 管理员授权任务异常: {e}")))?
        .map_err(|e| bad_request_err(format!("请求 Windows 管理员授权失败: {e}")))?;
        if !status.success() {
            return Err(bad_request_err("你取消了管理员授权弹窗，或当前系统策略禁止提权"));
        }
        let orch = state.orchestrator.clone();
        let phone = state.phone.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            orch.shutdown();
            phone.close_sync();
            std::process::exit(0);
        });
        Ok(Json(json!({
            "elevating": true,
            "message": "已通过 Windows UAC 管理员授权，正在以管理员身份重启 Pi-Wm..."
        })))
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(bad_request_err("当前系统不支持一键管理员重启"))
    }
}

async fn pi_dive_overlay_clear(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    state.orchestrator.pi_dive().clear_drawings();
    Ok(Json(json!({ "cleared": true })))
}

async fn pi_dive_list_notes(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    Ok(Json(json!({
        "appNotes": state.orchestrator.pi_dive().list_app_notes()
    })))
}

async fn pi_dive_add_note(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let app = body.get("app").and_then(Value::as_str).unwrap_or("");
    let note = body.get("note").and_then(Value::as_str).unwrap_or("");
    let store = state
        .orchestrator
        .pi_dive()
        .add_app_note(app, note)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "appNotes": store })))
}

async fn pi_dive_remove_note(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(app): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let store = state
        .orchestrator
        .pi_dive()
        .remove_app_note(&app)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "appNotes": store })))
}

async fn pi_dive_list_routines(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    Ok(Json(json!({
        "routines": state.orchestrator.pi_dive().list_routines()
    })))
}

async fn pi_dive_save_routine(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(routine): Json<SavedRoutine>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let list = state
        .orchestrator
        .pi_dive()
        .save_routine(routine)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "routines": list })))
}

async fn pi_dive_remove_routine(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let list = state
        .orchestrator
        .pi_dive()
        .remove_routine(&name)
        .map_err(bad_request_err)?;
    Ok(Json(json!({ "routines": list })))
}

async fn pi_dive_doctor(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    let diag = state.orchestrator.pi_dive().diagnose();
    Ok(Json(serde_json::to_value(diag).unwrap_or_default()))
}

async fn pi_dive_replay(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    check_auth(&headers, None, &state.auth_token)?;
    match ClockRecorder::replay_latest(state.orchestrator.pi_dive().data_dir()) {
        Ok((rows, table)) => Ok(Json(json!({ "rows": rows, "table": table }))),
        Err(msg) => Ok(Json(json!({ "rows": [], "table": msg }))),
    }
}

async fn pi_dive_mcp_http(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Accept either gateway auth token or explicit PI_DIVE_MCP_TOKEN (32+ chars)
    let ok = if check_auth(&headers, None, &state.auth_token).is_ok() {
        true
    } else if let Ok(mcp_tok) = std::env::var("PI_DIVE_MCP_TOKEN") {
        mcp_tok.len() >= 32 && check_auth(&headers, None, &mcp_tok).is_ok()
    } else {
        false
    };
    if !ok {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized MCP call" })),
        ));
    }
    let resp = wuming_pi_dive::handle_mcp_jsonrpc(state.orchestrator.pi_dive(), &req).await;
    Ok(Json(resp))
}

async fn pi_dive_ws_upgrade(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    check_auth(&headers, Some(&query), &state.auth_token)?;
    Ok(ws.on_upgrade(move |socket| handle_pi_dive_ws(socket, state)))
}

async fn handle_pi_dive_ws(socket: WebSocket, state: GatewayState) {
    let (mut sender, mut receiver) = socket.split();
    let pi = state.orchestrator.pi_dive().clone();
    let mut rx = pi.subscribe();

    // Send initial status snapshot immediately on connect.
    let pi_init = pi.clone();
    let init_data = tokio::task::spawn_blocking(move || pi_init.status_json())
        .await
        .unwrap_or_else(|_| pi.status_json());
    let init = json!({
        "type": "snapshot",
        "data": init_data,
    });
    if sender.send(Message::Text(init.to_string().into())).await.is_err() {
        return;
    }

    let pi_lag = pi.clone();
    let send_task = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    if let Ok(text) = serde_json::to_string(&ev) {
                        if sender.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "pi-dive WS lagged; resending snapshot");
                    let pi_snap = pi_lag.clone();
                    let snap_data = tokio::task::spawn_blocking(move || pi_snap.status_json())
                        .await
                        .unwrap_or_else(|_| pi_lag.status_json());
                    let snap = json!({ "type": "snapshot", "data": snap_data });
                    if sender.send(Message::Text(snap.to_string().into())).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        match msg {
            Message::Text(txt) => {
                if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
                    match kind {
                        "input.text.append" => {
                            let text = val
                                .pointer("/data/text")
                                .or_else(|| val.get("text"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let default_model = state
                                .orchestrator
                                .resolve_pi_dive_model()
                                .await
                                .ok();
                            let _ = pi.start_task(text, None, None, default_model).await;
                        }
                        "confirm.reply" => {
                            let cid = val
                                .pointer("/data/confirm_id")
                                .or_else(|| val.get("confirmId"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let ok = val
                                .pointer("/data/approved")
                                .or_else(|| val.get("approved"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let _ = pi.resolve_confirmation(cid, ok);
                        }
                        "stop" | "computer.input.nack" => {
                            let _ = pi.stop_all("客户端请求停止");
                        }
                        _ => {}
                    }
                }
            }
            Message::Binary(bytes) => {
                if let Some((kind, _seq, _ts, payload)) = wuming_pi_dive::protocol::decode_media_frame(&bytes) {
                    if kind == wuming_pi_dive::protocol::media_kind::MIC_PCM16 {
                        let _ = pi.send_live_audio_pcm16(payload.to_vec());
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    send_task.abort();
}
