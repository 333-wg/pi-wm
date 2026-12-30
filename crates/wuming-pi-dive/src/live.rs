//! Full-duplex Live mode: persistent realtime multimodal WebSocket session
//! (Google Gemini Live API & OpenAI Realtime API) that continuously sees screen
//! changes, listens to microphone PCM16LE audio, handles barge-in / spoken stop
//! words, and dispatches `act`, `find`, `check`, `say`, `draw`, and `task` tool
//! calls through the exact same SafetyGate as the planner loop.
//!
//! Battle-tested Gemini Live protocol parity:
//! - Automatic HTTP CONNECT system proxy support (env vars + Windows Internet Settings)
//! - Dynamic discovery of account-available `bidiGenerateContent` models (`gemini-live:auto`)
//! - Synchronous `setupComplete` handshake before reporting connected
//! - `responseModalities: ["AUDIO"]` + `inputAudioTranscription` + `outputAudioTranscription`
//! - `contextWindowCompression.slidingWindow` (survives past the 2-min audio+video cap)
//! - `sessionResumption` + `goAway` proactive rotation (survives past the 10-min socket cap)

use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine as _};
use futures::{SinkExt, StreamExt};
use image::{DynamicImage, GenericImageView};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async_tls, connect_async, MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::audio::is_spoken_stop;
use crate::prompt::{build_live_prompt, build_sayhand_live_prompt};
use crate::protocol::Platform;

pub const DEFAULT_GEMINI_LIVE_PROVIDER: &str = "gemini-live:auto";
pub const DEFAULT_GEMINI_LIVE_VOICE: &str = "Aoede";
const GEMINI_REST_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const GEMINI_WS_ENDPOINT: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
const RESUMPTION_TTL_SECS: u64 = 2 * 60 * 60;
const SETUP_TIMEOUT_SECS: u64 = 15;
const MAX_VIDEO_FPS: f32 = 1.0;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoicePreset {
    pub id: &'static str,
    pub label: &'static str,
}

pub const GEMINI_LIVE_VOICE_PRESETS: &[LiveVoicePreset] = &[
    LiveVoicePreset { id: "Aoede", label: "Aoede（清亮自然女声 · 推荐）" },
    LiveVoicePreset { id: "Zephyr", label: "Zephyr（明亮温和女声）" },
    LiveVoicePreset { id: "Kore", label: "Kore（知性沉稳女声）" },
    LiveVoicePreset { id: "Leda", label: "Leda（温柔柔和女声）" },
    LiveVoicePreset { id: "Charon", label: "Charon（沉稳磁性男声 · 管家风）" },
    LiveVoicePreset { id: "Orus", label: "Orus（干练专业男声）" },
    LiveVoicePreset { id: "Puck", label: "Puck（轻快活泼男声）" },
    LiveVoicePreset { id: "Fenrir", label: "Fenrir（低沉有力男声）" },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveConfig {
    /// `gemini-live:auto`, `gemini-live:<model>`, or `openai-realtime:<model>`
    #[serde(default = "default_live_provider")]
    pub provider: String,
    #[serde(default = "default_true")]
    pub full_duplex: bool,
    #[serde(default = "default_max_fps")]
    pub max_fps: f32,
    /// False (default): Authentic Freefall Live mode — Live directly calls fast `act`/`find`/`check`/`draw`/`open_app`
    /// in ~0.3s and only delegates complex multi-step jobs via `task(op="delegate")`.
    /// True: Optional Sayhand dual-brain mode routing every action through the Vision Brain.
    #[serde(default)]
    pub sayhand_brain: bool,
    /// When false in Sayhand mode, Live stays silent; when true, gives brief spoken replies.
    #[serde(default = "default_true")]
    pub live_voice_reply: bool,
    /// Prebuilt Gemini Live voice name (e.g. `Aoede`, `Zephyr`, `Kore`, `Charon`, `Puck`).
    #[serde(default = "default_live_voice")]
    pub voice_name: String,
}

fn default_live_provider() -> String {
    DEFAULT_GEMINI_LIVE_PROVIDER.into()
}
fn default_live_voice() -> String {
    DEFAULT_GEMINI_LIVE_VOICE.into()
}
fn default_true() -> bool {
    true
}
fn default_max_fps() -> f32 {
    1.0
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            provider: default_live_provider(),
            full_duplex: true,
            max_fps: 1.0,
            sayhand_brain: false,
            live_voice_reply: true,
            voice_name: default_live_voice(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredLiveModel {
    pub id: String,
    pub display_name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LiveEvent {
    State { state: String, detail: Option<String> },
    Transcript { role: String, text: String, r#final: bool },
    ToolCall { call_id: String, name: String, arguments: Value },
    AgentAudioPcm16 { base64_pcm: String, sample_rate: u32 },
    BargedIn,
    Error { message: String },
}

#[derive(Debug, Clone)]
pub enum LiveInbound {
    ScreenJpeg(Vec<u8>),
    MicPcm16(Vec<u8>),
    UserText(String),
    SystemNote(String),
    ToolResult { call_id: String, name: String, output: Value },
}

/// Compute changed pixel fraction (0..=1) between two frames
/// to avoid streaming duplicate frames to the realtime model.
pub fn frame_diff_fraction(prev: Option<&DynamicImage>, cur: &DynamicImage) -> f64 {
    let Some(prev) = prev else {
        return 1.0;
    };
    if prev.dimensions() != cur.dimensions() {
        return 1.0;
    }
    let w = 160u32;
    let h = ((cur.height() as f64 * w as f64 / cur.width().max(1) as f64).round() as u32).max(1);
    let a = prev.resize_exact(w, h, image::imageops::FilterType::Nearest).to_luma8();
    let b = cur.resize_exact(w, h, image::imageops::FilterType::Nearest).to_luma8();
    let mut changed = 0usize;
    let total = (w * h) as usize;
    for (pa, pb) in a.as_raw().iter().zip(b.as_raw().iter()) {
        if pa.abs_diff(*pb) > 22 {
            changed += 1;
        }
    }
    changed as f64 / total.max(1) as f64
}

pub fn live_tool_declarations() -> Value {
    json!([
        {
            "name": "open_app",
            "description": "Launch or switch to a desktop app or open a website URL immediately (e.g. '微信', 'Chrome', 'QQ音乐', '记事本', 'https://www.bilibili.com'). Always use this when the user asks to open an app or website.",
            "parameters": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "App name (Chinese or English) or full URL to open."
                    }
                },
                "required": ["target"]
            }
        },
        {
            "name": "act",
            "description": "Execute Pi-Dive desktop command lines in order (open \"App\", click @\"target\", double @\"target\", move @\"target\", scroll @\"target\" 0 480, type \"text\", press KEY, wait MS). Use @\"visual description\" or a find ref (@t1) instead of pixel coordinates. For scroll, DY > 0 scrolls down (480 = half page, 900 = full page), DY < 0 scrolls up. Max 12 lines.",
            "parameters": {
                "type": "object",
                "properties": {
                    "lines": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "One command line per item, e.g. [\"click @\\\"搜索框\\\"\", \"type \\\"天气\\\"\", \"press enter\"]."
                    }
                },
                "required": ["lines"]
            }
        },
        {
            "name": "find",
            "description": "Locate a visible UI element on screen by description using Accessibility tree + Vision Grounding. Returns a ref (t1, t2...) that can be used as @t1 in act/draw, or found=false.",
            "parameters": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Short description of the visible UI element, e.g. '搜索框', '发送按钮', 'second video'."
                    }
                },
                "required": ["target"]
            }
        },
        {
            "name": "check",
            "description": "Ask a fast verifier a yes/no question about the current screen to confirm an outcome.",
            "parameters": {
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "Yes/no question about the current screen."
                    }
                },
                "required": ["question"]
            }
        },
        {
            "name": "say",
            "description": "Show a short visual text message card on screen for the user to read.",
            "parameters": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Short message text." }
                },
                "required": ["text"]
            }
        },
        {
            "name": "draw",
            "description": "Draw visual annotations on screen without clicking (circle @\"target\" 30, arrow 40 40 @\"target\", step 1 @\"target\" \"点这里\", label @\"target\" \"这里\", answer \"说明\", clear).",
            "parameters": {
                "type": "object",
                "properties": {
                    "lines": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "One draw line per item (max 12)."
                    }
                },
                "required": ["lines"]
            }
        },
        {
            "name": "task",
            "description": "Delegate a complex or multi-step desktop job to Pi-Dive's visual planner (op='delegate'), or query/stop tasks ('status', 'stop', 'add'). Use delegate immediately for multi-step workflows.",
            "parameters": {
                "type": "object",
                "properties": {
                    "op": {
                        "type": "string",
                        "enum": ["delegate", "add", "status", "stop"],
                        "description": "delegate runs a full multi-step job in background and reports back when done."
                    },
                    "text": {
                        "type": "string",
                        "description": "Complete task description when op is delegate or add."
                    }
                },
                "required": ["op"]
            }
        }
    ])
}

/// Sayhand Dual-Brain Live tool declarations:
/// Live ONLY listens, watches, fixes ASR homophones against the visible screen, and delegates
/// real desktop execution to the high-IQ Vision Brain (`operate`), instant app opener (`open_app`),
/// or immediate task control (`control`).
pub fn sayhand_live_tool_declarations() -> Value {
    json!([
        {
            "name": "operate",
            "description": "Hand a desktop task to the high-IQ Vision Brain & Pre-Aiming Hands (clicking, typing, scrolling, searching, reading bookmarks, navigating menus, multi-step tasks, or correcting/continuing a task). Always fix speech-recognition homophones against visible screen text in `goal`. IRON RULE: Call `operate` AT MOST ONCE per user command — NEVER call `operate` a second time for the same request while the hands are already working!",
            "parameters": {
                "type": "object",
                "properties": {
                    "goal": {
                        "type": "string",
                        "description": "Complete, clear instruction of what to do on this PC, using exact visible names from screen when applicable (e.g. '在当前浏览器的收藏夹里找到并打开八尺公益站')."
                    },
                    "think": {
                        "type": "boolean",
                        "description": "Set true for multi-step planning, research, comparison, or tricky navigation; false for simple direct actions."
                    }
                },
                "required": ["goal"]
            }
        },
        {
            "name": "open_app",
            "description": "Fast-path (<0.3s) launch or switch to a desktop app or https:// URL when the user ONLY wants to open an app or website (e.g. 'Edge', 'Chrome', '微信', '记事本', 'QQ游戏', 'https://www.bilibili.com'). Never pass edge:// or chrome:// here — use `operate` instead.",
            "parameters": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "App name (Chinese or English) or https:// URL."
                    }
                },
                "required": ["target"]
            }
        },
        {
            "name": "control",
            "description": "Immediately stop the current hands task, or confirm/cancel a pending safety confirmation prompt.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["stop", "confirm", "cancel"],
                        "description": "stop = abort current task right now; confirm/cancel = answer pending high-risk confirmation."
                    }
                },
                "required": ["action"]
            }
        }
    ])
}

/// Shared pooled HTTP/2 client for Gemini REST calls (keeps TLS warm across clicks & Vision Brain turns).
pub(crate) fn pooled_gemini_http_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .read_timeout(Duration::from_secs(25))
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30));
    if let Some(proxy_url) = detect_system_http_proxy() {
        if let Ok(p) = reqwest::Proxy::all(proxy_url.as_str()) {
            builder = builder.proxy(p);
        }
    }
    let built = builder
        .build()
        .map_err(|e| format!("初始化 Gemini HTTP 客户端失败: {e}"))?;
    let _ = CLIENT.set(built);
    CLIENT
        .get()
        .ok_or_else(|| "无法初始化 Gemini HTTP 客户端".to_string())
}

static CACHED_GROUNDER_MODEL: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn cached_grounder_model() -> Option<String> {
    CACHED_GROUNDER_MODEL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone())
}

fn set_cached_grounder_model(model: &str) {
    if let Ok(mut g) = CACHED_GROUNDER_MODEL
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *g = Some(model.to_string());
    }
}

static CACHED_VISION_CANDIDATES: OnceLock<Mutex<Option<(Vec<String>, Vec<String>)>>> =
    OnceLock::new();

fn rank_gemini_smart_vision_model(id: &str) -> i32 {
    let low = id.to_ascii_lowercase();
    if low.contains("embed")
        || low.contains("tts")
        || low.contains("imagen")
        || low.contains("veo")
        || low.contains("aqa")
        || low.contains("live")
        || low.contains("native-audio")
        || low.contains("transcribe")
        || low.contains("translate")
        || low.contains("-image")
        || low.contains("image-generation")
        || low.contains("robotics")
        || low.contains("deep-research")
        || low.contains("thinking-exp")
    {
        return -1;
    }
    // Empirically verified fast + high-IQ models first so free AI Studio keys never stall on 429 Pro/3.8!
    if low == "gemini-3-flash-preview" {
        return 100;
    }
    if low == "gemini-3.1-flash-lite" {
        return 94;
    }
    if low == "gemini-3.1-flash-lite-preview" {
        return 90;
    }
    if low == "gemini-3.1-pro-preview" {
        return 84;
    }
    if low == "gemini-2.5-pro" {
        return 80;
    }
    if low == "gemini-pro-latest" {
        return 76;
    }
    rank_gemini_grounder_model(id)
}

/// Discover & cache ordered Google Gemini Vision Brain candidates on this API key so `providers.rs`
/// can fail over in <1s whenever a specific Gemini model hits 429/503/timeout:
/// - `think_hard = false` -> empirically verified sub-1s Flash Lite / Flash models first
/// - `think_hard = true`  -> verified high-IQ `gemini-3-flash-preview` -> `3.1-flash-lite` -> `3.1-pro-preview`
pub(crate) async fn discover_gemini_vision_candidates(
    api_key: &str,
    think_hard: bool,
) -> Vec<String> {
    if let Ok(g) = CACHED_VISION_CANDIDATES
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        if let Some((ref fast_list, ref smart_list)) = *g {
            let chosen = if think_hard { smart_list } else { fast_list };
            if !chosen.is_empty() {
                return chosen.clone();
            }
        }
    }
    let mut scored_fast: Vec<(i32, String)> = Vec::new();
    let mut scored_smart: Vec<(i32, String)> = Vec::new();
    if let Ok(http) = pooled_gemini_http_client() {
        let url = format!("{GEMINI_REST_BASE}/models?pageSize=200");
        if let Ok(resp) = http
            .get(&url)
            .header("x-goog-api-key", api_key.trim())
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(arr) = val.get("models").and_then(Value::as_array) {
                        for m in arr {
                            let ok_gen = m
                                .get("supportedGenerationMethods")
                                .and_then(Value::as_array)
                                .is_some_and(|methods| {
                                    methods.iter().any(|x| {
                                        x.as_str().is_some_and(|s| {
                                            s.eq_ignore_ascii_case("generateContent")
                                        })
                                    })
                                });
                            if !ok_gen {
                                continue;
                            }
                            let raw = m.get("name").and_then(Value::as_str).unwrap_or("");
                            let id = raw.strip_prefix("models/").unwrap_or(raw).trim();
                            if id.is_empty() {
                                continue;
                            }
                            let rf = rank_gemini_grounder_model(id);
                            if rf > 0 {
                                scored_fast.push((rf, id.to_string()));
                            }
                            let rs = rank_gemini_smart_vision_model(id);
                            if rs > 0 {
                                scored_smart.push((rs, id.to_string()));
                            }
                        }
                    }
                }
            }
        }
    }
    scored_fast.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored_smart.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut fast_list: Vec<String> = scored_fast.into_iter().take(5).map(|x| x.1).collect();
    let mut smart_list: Vec<String> = scored_smart.into_iter().take(5).map(|x| x.1).collect();
    for fb in [
        "gemini-3.1-flash-lite",
        "gemini-3.1-flash-lite-preview",
        "gemini-3-flash-preview",
        "gemini-flash-lite-latest",
    ] {
        if !fast_list.iter().any(|m| m == fb) {
            fast_list.push(fb.to_string());
        }
    }
    for fb in [
        "gemini-3-flash-preview",
        "gemini-3.1-flash-lite",
        "gemini-3.1-flash-lite-preview",
        "gemini-3.1-pro-preview",
    ] {
        if !smart_list.iter().any(|m| m == fb) {
            smart_list.push(fb.to_string());
        }
    }
    if let Ok(mut g) = CACHED_VISION_CANDIDATES
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *g = Some((fast_list.clone(), smart_list.clone()));
    }
    if think_hard { smart_list } else { fast_list }
}

/// Rank Gemini Flash vision models by empirically verified real-world speed & free-tier reliability.
pub fn rank_gemini_grounder_model(id: &str) -> i32 {
    let low = id.to_ascii_lowercase();
    if low.contains("embed")
        || low.contains("tts")
        || low.contains("imagen")
        || low.contains("veo")
        || low.contains("aqa")
        || low.contains("live")
        || low.contains("native-audio")
        || low.contains("transcribe")
        || low.contains("translate")
        || low.contains("image-generation")
        || low.contains("-image")
        || low.contains("robotics")
        || low.contains("deep-research")
        || low.contains("thinking-exp")
    {
        return -1;
    }
    // Empirically benchmarked on Google AI Studio with real 1088x680 screenshots:
    // - gemini-3.1-flash-lite: ~0.94s, 1px accurate!
    // - gemini-3.1-flash-lite-preview: ~0.96s, 1px accurate!
    // - gemini-3-flash-preview: ~2.0s, high-IQ, 1px accurate!
    // - gemini-3.8/3.7/3.6-flash: frequently 429/503/timeout on free keys -> demote!
    if low == "gemini-3.1-flash-lite" {
        return 100;
    }
    if low == "gemini-3.1-flash-lite-preview" {
        return 96;
    }
    if low == "gemini-3-flash-preview" {
        return 92;
    }
    if low == "gemini-flash-lite-latest" {
        return 88;
    }
    if low == "gemini-2.5-flash-lite" {
        return 84;
    }
    if low == "gemini-2.5-flash" {
        return 80;
    }
    if low == "gemini-3.5-flash-lite" {
        return 75;
    }
    if matches!(
        low.as_str(),
        "gemini-3.8-flash" | "gemini-3.7-flash" | "gemini-3.6-flash" | "gemini-flash-latest"
    ) {
        return 35;
    }
    if low.contains("flash-lite") {
        return 72;
    }
    if low.contains("flash") && !low.contains("1.5") && !low.contains("1.0") {
        return 60;
    }
    if low.contains("flash") {
        return 45;
    }
    10
}

async fn discover_gemini_grounder_candidates(api_key: &str) -> Vec<String> {
    let mut cands: Vec<String> = Vec::new();
    if let Some(cached) = cached_grounder_model() {
        cands.push(cached);
    }
    if let Ok(http) = pooled_gemini_http_client() {
        let url = format!("{GEMINI_REST_BASE}/models?pageSize=200");
        if let Ok(resp) = http.get(&url).header("x-goog-api-key", api_key).send().await {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    let mut scored: Vec<(i32, String)> = Vec::new();
                    if let Some(arr) = val.get("models").and_then(Value::as_array) {
                        for m in arr {
                            let supports_gen = m
                                .get("supportedGenerationMethods")
                                .and_then(Value::as_array)
                                .map(|methods| {
                                    methods.iter().any(|x| {
                                        x.as_str().is_some_and(|s| {
                                            s.eq_ignore_ascii_case("generateContent")
                                        })
                                    })
                                })
                                .unwrap_or(false);
                            if !supports_gen {
                                continue;
                            }
                            let raw_name = m.get("name").and_then(Value::as_str).unwrap_or("");
                            let id = raw_name.strip_prefix("models/").unwrap_or(raw_name).trim();
                            let rank = rank_gemini_grounder_model(id);
                            if rank > 0 {
                                scored.push((rank, id.to_string()));
                            }
                        }
                    }
                    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    for (_, id) in scored.into_iter().take(4) {
                        if !cands.iter().any(|c| c == &id) {
                            cands.push(id);
                        }
                    }
                }
            }
        }
    }
    for fallback in [
        "gemini-3.1-flash-lite",
        "gemini-3.1-flash-lite-preview",
        "gemini-3-flash-preview",
        "gemini-flash-lite-latest",
    ] {
        if !cands.iter().any(|c| c == fallback) {
            cands.push(fallback.to_string());
        }
    }
    cands
}

/// Fast visual grounding via Gemini Flash REST (`generateContent` on 0-1000 normalized grid,
/// matching Freefall's `ProviderGrounder`). Reuses the user's Gemini Live key + pooled TLS + system proxy.
/// Automatically discovers & caches the active Flash model (e.g. `gemini-3.8-flash`), avoiding stale 404s.
pub async fn ground_target_with_gemini(
    api_key: &str,
    target: &str,
    frame_jpeg: &[u8],
    frame_width: i64,
    frame_height: i64,
) -> Result<Option<(i64, i64)>, String> {
    let key = api_key.trim();
    if key.is_empty() || frame_jpeg.is_empty() || frame_width <= 0 || frame_height <= 0 {
        return Ok(None);
    }
    let http = pooled_gemini_http_client()?;
    let prompt = format!(
        "Locate the center of the UI element on this screenshot: \"{target}\".\n\
         Important rules:\n\
         1. The target text may come from speech recognition and contain Chinese/English homophones or slight typos \
         (for example '巴契工艺站' or '八尺工艺站' matching visible '八尺公益站', or 'English' matching a language toggle 'EN'/'英文'/'English'). \
         Always match the closest visible label or control on screen.\n\
         2. If the target mentions a dropdown/menu/list/area to scroll (e.g. '收藏夹菜单', '收藏夹列表', '评论区'), \
         return the center INSIDE the open list/scrollable area itself — NOT the small toolbar toggle button at the top.\n\
         Reply with ONLY `click X Y` on a 0-1000 normalized coordinate grid (0 0 is top-left, 1000 1000 is bottom-right), \
         or `NOT_FOUND` if truly nothing matching is visible."
    );

    // Compact to <= 1280px wide for fast upload & lower vision latency while still mapping 0-1000 back to exact pixels
    let compact_bytes: std::borrow::Cow<'_, [u8]> = if frame_width > 1280 {
        if let Ok(img) = image::load_from_memory(frame_jpeg) {
            let nw = 1280u32;
            let nh = ((img.height() as f64 * nw as f64 / img.width().max(1) as f64).round() as u32).max(1);
            let resized = img.resize_exact(nw, nh, image::imageops::FilterType::Triangle);
            let mut buf = Vec::with_capacity(64 * 1024);
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 78);
            if enc.encode_image(&resized).is_ok() {
                std::borrow::Cow::Owned(buf)
            } else {
                std::borrow::Cow::Borrowed(frame_jpeg)
            }
        } else {
            std::borrow::Cow::Borrowed(frame_jpeg)
        }
    } else {
        std::borrow::Cow::Borrowed(frame_jpeg)
    };
    let b64 = BASE64_STD.encode(compact_bytes.as_ref());

    let candidates = if let Some(cached) = cached_grounder_model() {
        vec![cached]
    } else {
        discover_gemini_grounder_candidates(key).await
    };

    let mut tried_discovery = candidates.len() > 1;
    let mut queue = candidates;
    let mut idx = 0usize;
    let mut last_err = String::new();

    while idx < queue.len() {
        let model = queue[idx].clone();
        idx += 1;
        let url = format!("{GEMINI_REST_BASE}/models/{model}:generateContent");
        let gen_cfg = json!({
            "temperature": 0.0,
            "maxOutputTokens": 48
        });
        let body = json!({
            "contents": [{
                "role": "user",
                "parts": [
                    { "inlineData": { "mimeType": "image/jpeg", "data": b64 } },
                    { "text": prompt }
                ]
            }],
            "generationConfig": gen_cfg
        });
        let resp = match http
            .post(&url)
            .header("x-goog-api-key", key)
            .json(&body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = redact_key(&e.to_string(), key);
                continue;
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let err_text = redact_key(&resp.text().await.unwrap_or_default(), key);
            last_err = format!("HTTP {status}: {err_text}");
            if status.as_u16() == 404 {
                if !tried_discovery {
                    tried_discovery = true;
                    for extra in discover_gemini_grounder_candidates(key).await {
                        if !queue.iter().any(|c| c == &extra) {
                            queue.push(extra);
                        }
                    }
                }
                continue;
            }
            return Err(last_err);
        }
        set_cached_grounder_model(&model);
        let val: Value = resp.json().await.map_err(|e| e.to_string())?;
        let text = val
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter(|p| p.get("thought").and_then(Value::as_bool) != Some(true))
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        return Ok(parse_norm1000_point(&text, frame_width, frame_height));
    }
    if last_err.is_empty() {
        Ok(None)
    } else {
        Err(last_err)
    }
}

/// Parse a `click X Y` or `X Y` coordinate on a 0..=1000 grid into pixel coordinates.
pub fn parse_norm1000_point(text: &str, width: i64, height: i64) -> Option<(i64, i64)> {
    let upper = text.to_ascii_uppercase();
    if upper.contains("NOT_FOUND") || upper.contains("NONE") {
        return None;
    }
    let nums: Vec<f64> = text
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0.0 && *n <= 1000.0)
        .collect();
    if nums.len() < 2 {
        return None;
    }
    let px = ((nums[0] / 1000.0) * width as f64).round() as i64;
    let py = ((nums[1] / 1000.0) * height as f64).round() as i64;
    Some((px.clamp(1, (width - 1).max(1)), py.clamp(1, (height - 1).max(1))))
}

/// Redact secret API keys from error messages before surfacing them to the UI.
fn redact_key(text: &str, api_key: &str) -> String {
    let k = api_key.trim();
    if k.len() >= 8 {
        text.replace(k, "[REDACTED]")
    } else {
        text.to_string()
    }
}

/// Parse proxy string from env var or Windows `ProxyServer` registry value into a normalized `http://...` URL.
pub fn parse_http_proxy_url(raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Windows ProxyServer can be `http=127.0.0.1:7890;https=127.0.0.1:7890` or bare `127.0.0.1:7890`.
    let candidate = if trimmed.contains('=') && !trimmed.contains("://") {
        let mut https_val: Option<&str> = None;
        let mut http_val: Option<&str> = None;
        for part in trimmed.split(';') {
            let p = part.trim();
            if let Some((k, v)) = p.split_once('=') {
                let kl = k.trim().to_ascii_lowercase();
                let vv = v.trim();
                if vv.is_empty() {
                    continue;
                }
                if kl == "https" {
                    https_val = Some(vv);
                } else if kl == "http" {
                    http_val = Some(vv);
                }
            }
        }
        https_val.or(http_val)?
    } else {
        trimmed
    };

    if candidate.to_ascii_lowercase().starts_with("socks") {
        // SOCKS proxies are skipped here (TUN or HTTP proxy supported directly)
        return None;
    }

    let with_scheme = if candidate.contains("://") {
        candidate.to_string()
    } else {
        format!("http://{candidate}")
    };
    let parsed = Url::parse(&with_scheme).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    if parsed.host_str().is_none() {
        return None;
    }
    Some(parsed)
}

#[cfg(target_os = "windows")]
fn detect_windows_registry_proxy() -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let subkey = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings");
    let enable_name = wide("ProxyEnable");
    let mut enabled: u32 = 0;
    let mut enabled_len: u32 = std::mem::size_of::<u32>() as u32;
    let rc_en = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(enable_name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut enabled as *mut u32).cast()),
            Some(&mut enabled_len),
        )
    };
    if rc_en.is_err() || enabled == 0 {
        return None;
    }

    let server_name = wide("ProxyServer");
    let mut buf = vec![0u16; 512];
    let mut byte_len: u32 = (buf.len() * std::mem::size_of::<u16>()) as u32;
    let rc_srv = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(server_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut byte_len),
        )
    };
    if rc_srv.is_err() || byte_len < 2 {
        return None;
    }
    let u16_len = (byte_len as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..u16_len])
        .trim_end_matches('\0')
        .trim()
        .to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[cfg(not(target_os = "windows"))]
fn detect_windows_registry_proxy() -> Option<String> {
    None
}

/// Detect active HTTP proxy from env vars (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`) or Windows Internet Settings.
pub fn detect_system_http_proxy() -> Option<Url> {
    for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        if let Ok(val) = std::env::var(key) {
            if let Some(u) = parse_http_proxy_url(&val) {
                return Some(u);
            }
        }
    }
    if let Some(win_val) = detect_windows_registry_proxy() {
        if let Some(u) = parse_http_proxy_url(&win_val) {
            return Some(u);
        }
    }
    None
}

/// Build a reqwest client that automatically honors both env proxies and Windows system proxy.
pub fn build_proxy_aware_http_client(timeout_secs: u64) -> Result<Client, String> {
    let mut builder = Client::builder().timeout(Duration::from_secs(timeout_secs));
    if let Some(proxy_url) = detect_system_http_proxy() {
        if let Ok(p) = reqwest::Proxy::all(proxy_url.as_str()) {
            builder = builder.proxy(p);
        }
    }
    builder.build().map_err(|e| format!("初始化网络客户端失败: {e}"))
}

/// Open a TLS WebSocket connection, automatically tunneling via HTTP `CONNECT` when a system proxy is active.
async fn connect_ws_with_proxy(
    req: Request<()>,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, String> {
    let target_url = Url::parse(&req.uri().to_string())
        .map_err(|e| format!("无效 WebSocket 地址: {e}"))?;
    let host = target_url
        .host_str()
        .ok_or_else(|| "WebSocket 地址缺少主机名".to_string())?;
    let port = target_url
        .port_or_known_default()
        .unwrap_or(if target_url.scheme() == "wss" { 443 } else { 80 });

    if let Some(proxy) = detect_system_http_proxy() {
        let proxy_host = proxy.host_str().unwrap_or("127.0.0.1");
        let proxy_port = proxy.port_or_known_default().unwrap_or(8080);
        let mut stream = tokio::time::timeout(
            Duration::from_secs(10),
            TcpStream::connect((proxy_host, proxy_port)),
        )
        .await
        .map_err(|_| format!("连接系统代理 ({proxy_host}:{proxy_port}) 超时"))?
        .map_err(|e| format!("无法连接系统代理 ({proxy_host}:{proxy_port})：{e}"))?;

        let mut connect_req = format!(
            "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: Keep-Alive\r\n"
        );
        if !proxy.username().is_empty() {
            let creds = format!("{}:{}", proxy.username(), proxy.password().unwrap_or(""));
            connect_req.push_str(&format!(
                "Proxy-Authorization: Basic {}\r\n",
                BASE64_STD.encode(creds.as_bytes())
            ));
        }
        connect_req.push_str("\r\n");

        stream
            .write_all(connect_req.as_bytes())
            .await
            .map_err(|e| format!("发送代理 CONNECT 隧道请求失败: {e}"))?;

        let mut resp_buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 512];
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!("代理 ({proxy_host}:{proxy_port}) 建立 HTTPS 隧道超时"));
            }
            let n = tokio::time::timeout(rem, stream.read(&mut tmp))
                .await
                .map_err(|_| "读取代理响应超时".to_string())?
                .map_err(|e| format!("读取代理响应失败: {e}"))?;
            if n == 0 {
                return Err("代理服务器提前关闭了连接".into());
            }
            resp_buf.extend_from_slice(&tmp[..n]);
            if resp_buf.windows(4).any(|w| w == b"\r\n\r\n") || resp_buf.len() >= 8192 {
                break;
            }
        }
        let header_text = String::from_utf8_lossy(&resp_buf);
        let status_line = header_text.lines().next().unwrap_or("");
        if !status_line.contains(" 200") {
            return Err(format!(
                "代理 ({proxy_host}:{proxy_port}) 拒绝了连接到 {host}:{port}：{status_line}"
            ));
        }

        let (ws, _) = tokio::time::timeout(Duration::from_secs(12), client_async_tls(req, stream))
            .await
            .map_err(|_| "通过代理进行 WebSocket TLS 握手超时".to_string())?
            .map_err(|e| format!("通过代理握手失败: {e}"))?;
        return Ok(ws);
    }

    let (ws, _) = tokio::time::timeout(Duration::from_secs(12), connect_async(req))
        .await
        .map_err(|_| "直连 Google/OpenAI 实时服务器超时（国内网络请确认代理或 TUN 模式已开启）".to_string())?
        .map_err(|e| format!("直连实时服务器失败（国内网络请确认代理或 TUN 模式已开启）：{e}"))?;
    Ok(ws)
}

/// Rank Gemini Live model IDs so `auto` picks the best native-audio / full-duplex model first.
pub fn rank_gemini_live_model(id: &str) -> i32 {
    let low = id.to_ascii_lowercase();
    if low == "gemini-live-duplex-1" {
        return 100;
    }
    if low == "gemini-live-1" {
        return 96;
    }
    if low == "gemini-4-live" {
        return 94;
    }
    if low == "gemini-3.8-live" {
        return 92;
    }
    if low.starts_with("gemini-2.5-flash-native-audio-preview") {
        return 90;
    }
    if low.contains("native-audio") && low.contains("flash") {
        return 85;
    }
    if low.contains("live") && low.contains("flash") {
        return 80;
    }
    if low.contains("native-audio") {
        return 75;
    }
    if low.contains("live") {
        return 70;
    }
    if low.contains("2.5-flash") {
        return 60;
    }
    if low.contains("2.0-flash") {
        return 50;
    }
    10
}

/// Query Google AI Studio `/v1beta/models` and list every model unlocked by this key
/// that supports `bidiGenerateContent` (Gemini Live API).
pub async fn discover_gemini_live_models(api_key: &str) -> Result<Vec<DiscoveredLiveModel>, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("请先填入 Google AI Studio 免费 API 密钥（以 AIza 开头）".into());
    }
    let http = build_proxy_aware_http_client(12)?;
    let url = format!("{GEMINI_REST_BASE}/models?pageSize=200");
    let resp = http
        .get(&url)
        .header("x-goog-api-key", key)
        .send()
        .await
        .map_err(|e| {
            let msg = redact_key(&e.to_string(), key);
            format!("无法连接 Google AI Studio（请确认已开启可访问 Google 的网络/代理）：{msg}")
        })?;

    let status = resp.status();
    if status.as_u16() == 400 || status.as_u16() == 401 || status.as_u16() == 403 {
        let body = redact_key(&resp.text().await.unwrap_or_default(), key);
        if body.to_ascii_lowercase().contains("location")
            || body.to_ascii_lowercase().contains("region")
            || body.to_ascii_lowercase().contains("country")
        {
            return Err("当前代理地区不受 Google Gemini 支持，请把代理节点切换到美国 / 日本 / 新加坡等地区后重试。".into());
        }
        return Err("Google Gemini 密钥无效或没有权限，请到 aistudio.google.com/apikey 重新复制完整的 AIza... 密钥。".into());
    }
    if !status.is_success() {
        let body = redact_key(&resp.text().await.unwrap_or_default(), key);
        return Err(format!("Google API 返回异常 ({status})：{body}"));
    }

    let val: Value = resp.json().await.map_err(|e| format!("解析模型列表失败: {e}"))?;
    let mut found: Vec<DiscoveredLiveModel> = Vec::new();
    if let Some(arr) = val.get("models").and_then(Value::as_array) {
        for m in arr {
            let supports_bidi = m
                .get("supportedGenerationMethods")
                .and_then(Value::as_array)
                .map(|methods| {
                    methods.iter().any(|x| {
                        x.as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case("bidiGenerateContent"))
                    })
                })
                .unwrap_or(false);
            if !supports_bidi {
                continue;
            }
            let raw_name = m.get("name").and_then(Value::as_str).unwrap_or("");
            let id = raw_name.strip_prefix("models/").unwrap_or(raw_name).trim();
            if id.is_empty() {
                continue;
            }
            // Skip pure translate/transcribe variants unless nothing else exists
            let low = id.to_ascii_lowercase();
            if low.contains("translate") || low.contains("transcribe") {
                continue;
            }
            let display_name = m
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_string();
            let description = m
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            found.push(DiscoveredLiveModel {
                id: id.to_string(),
                display_name,
                description,
            });
        }
    }

    found.sort_by(|a, b| {
        rank_gemini_live_model(&b.id)
            .cmp(&rank_gemini_live_model(&a.id))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(found)
}

/// Build the battle-tested `BidiGenerateContentSetup` payload matching Freefall's Gemini Live API
/// (with optional `speechConfig` prebuilt voice selection).
pub fn build_gemini_setup_payload(
    model: &str,
    platform: Platform,
    resumption_handle: Option<&str>,
    sayhand_brain: bool,
    live_voice_reply: bool,
    voice_name: &str,
) -> Value {
    let model_res = if model.starts_with("models/") {
        model.to_string()
    } else {
        format!("models/{model}")
    };

    let mut resumption = json!({});
    if let Some(h) = resumption_handle.filter(|s| !s.trim().is_empty()) {
        resumption["handle"] = json!(h);
    }

    let (sys_text, tools_decl) = if sayhand_brain {
        (
            build_sayhand_live_prompt(platform, live_voice_reply),
            sayhand_live_tool_declarations(),
        )
    } else {
        (build_live_prompt(platform), live_tool_declarations())
    };

    let mut gen_cfg = json!({
        "responseModalities": ["AUDIO"],
        "mediaResolution": "MEDIA_RESOLUTION_MEDIUM"
    });
    let clean_voice = voice_name.trim();
    if !clean_voice.is_empty() {
        gen_cfg["speechConfig"] = json!({
            "voiceConfig": {
                "prebuiltVoiceConfig": {
                    "voiceName": clean_voice
                }
            }
        });
    }

    json!({
        "setup": {
            "model": model_res,
            "generationConfig": gen_cfg,
            "systemInstruction": {
                "parts": [{ "text": sys_text }]
            },
            "tools": [{ "functionDeclarations": tools_decl }],
            "inputAudioTranscription": {},
            "outputAudioTranscription": {},
            "realtimeInputConfig": {
                "activityHandling": "START_OF_ACTIVITY_INTERRUPTS",
                "automaticActivityDetection": {
                    "silenceDurationMs": 380
                }
            },
            "contextWindowCompression": {
                "slidingWindow": {}
            },
            "sessionResumption": resumption
        }
    })
}

/// Spawn a live realtime WebSocket session against Gemini Live or OpenAI Realtime.
/// Signals `ready_tx` ONLY after the real remote WebSocket connects and completes initial setup!
pub async fn run_live_session(
    cfg: LiveConfig,
    platform: Platform,
    api_key: String,
    mut inbound_rx: mpsc::UnboundedReceiver<LiveInbound>,
    event_tx: mpsc::UnboundedSender<LiveEvent>,
    ready_tx: oneshot::Sender<Result<String, String>>,
    cancel: CancellationToken,
) -> Result<(), String> {
    if let Some(model) = cfg.provider.strip_prefix("gemini-live:") {
        run_gemini_live(
            model,
            cfg.max_fps,
            cfg.sayhand_brain,
            cfg.live_voice_reply,
            &cfg.voice_name,
            platform,
            &api_key,
            &mut inbound_rx,
            &event_tx,
            ready_tx,
            cancel,
        )
        .await
    } else if let Some(model) = cfg.provider.strip_prefix("openai-realtime:") {
        run_openai_realtime(
            model,
            cfg.sayhand_brain,
            cfg.live_voice_reply,
            platform,
            &api_key,
            &mut inbound_rx,
            &event_tx,
            ready_tx,
            cancel,
        )
        .await
    } else {
        let msg = format!(
            "不支持的实时模式配置 '{}'，请选择 Gemini Live 或 OpenAI Realtime",
            cfg.provider
        );
        let _ = ready_tx.send(Err(msg.clone()));
        Err(msg)
    }
}

fn friendly_gemini_close_reason(raw: &str, api_key: &str) -> String {
    let clean = redact_key(raw, api_key);
    let low = clean.to_ascii_lowercase();
    if low.contains("api key") || low.contains("unauthenticated") || low.contains("permission") || low.contains("401") || low.contains("403") {
        return format!("Google Gemini 密钥无效或无权限（请检查 AIza... 密钥）：{clean}");
    }
    if low.contains("location") || low.contains("region") || low.contains("country") {
        return "当前网络所在地区不支持 Google Gemini，请切换代理节点到美国 / 日本 / 新加坡后重试。".into();
    }
    if low.contains("not found") || low.contains("not supported") || low.contains("1008") {
        return format!("当前选择的 Gemini 实时模型不可用，建议改选「自动选最佳免费模型」：{clean}");
    }
    if low.contains("quota") || low.contains("resource_exhausted") || low.contains("429") {
        return "当前已触发 Google 免费层限速（每分钟限额或并发上限），请稍等 1 分钟再试。".into();
    }
    if clean.trim().is_empty() {
        "与 Google Gemini 实时服务器断开连接".into()
    } else {
        format!("Google Gemini 实时连接中断：{clean}")
    }
}

async fn resolve_gemini_model_candidates(requested: &str, api_key: &str) -> Result<Vec<String>, String> {
    let trimmed = requested.trim().strip_prefix("models/").unwrap_or(requested.trim());
    let is_auto = trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("auto")
        || trimmed == "gemini-2.5-flash-native-audio-preview";

    if !is_auto {
        return Ok(vec![trimmed.to_string()]);
    }

    match discover_gemini_live_models(api_key).await {
        Ok(list) if !list.is_empty() => Ok(list.into_iter().take(4).map(|m| m.id).collect()),
        Ok(_) => Ok(vec![
            "gemini-2.5-flash-native-audio-preview-12-2025".into(),
            "gemini-live-1".into(),
            "gemini-live-duplex-1".into(),
            "gemini-4-live".into(),
        ]),
        Err(e) => {
            // Surface auth/region/network failure immediately instead of trying 4 dead sockets
            Err(e)
        }
    }
}

struct GeminiConnectedSocket {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    resumption_handle: Option<String>,
    resumption_at: Option<Instant>,
}

async fn open_gemini_socket(
    model: &str,
    platform: Platform,
    api_key: &str,
    resumption_handle: Option<&str>,
    sayhand_brain: bool,
    live_voice_reply: bool,
    voice_name: &str,
) -> Result<GeminiConnectedSocket, String> {
    let mut req = GEMINI_WS_ENDPOINT
        .into_client_request()
        .map_err(|e| format!("构造 Gemini WebSocket 请求失败: {e}"))?;
    req.headers_mut().insert(
        "x-goog-api-key",
        api_key
            .trim()
            .parse()
            .map_err(|_| "API 密钥包含非法字符，请重新复制粘贴".to_string())?,
    );

    let mut ws = connect_ws_with_proxy(req).await?;
    let setup = build_gemini_setup_payload(
        model,
        platform,
        resumption_handle,
        sayhand_brain,
        live_voice_reply,
        voice_name,
    );
    ws.send(Message::Text(setup.to_string().into()))
        .await
        .map_err(|e| format!("发送 Gemini 初始化配置失败: {e}"))?;

    let mut saved_handle = resumption_handle.map(ToString::to_string);
    let mut saved_at = saved_handle.as_ref().map(|_| Instant::now());
    let deadline = Instant::now() + Duration::from_secs(SETUP_TIMEOUT_SECS);

    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            let _ = ws.close(None).await;
            return Err("等待 Google Gemini 初始化握手超时，请检查代理延迟或切换节点".into());
        }
        let next = tokio::time::timeout(rem, ws.next())
            .await
            .map_err(|_| "等待 Google Gemini 初始化握手超时".to_string())?;
        let Some(frame_res) = next else {
            return Err(friendly_gemini_close_reason("服务端在握手前关闭了连接", api_key));
        };
        let frame = frame_res.map_err(|e| friendly_gemini_close_reason(&e.to_string(), api_key))?;
        let text = match frame {
            Message::Text(t) => t.to_string(),
            Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
            Message::Close(cf) => {
                let reason = cf
                    .map(|c| format!("code={}, reason={}", c.code, c.reason))
                    .unwrap_or_else(|| "连接被服务端关闭".into());
                return Err(friendly_gemini_close_reason(&reason, api_key));
            }
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p)).await;
                continue;
            }
            _ => continue,
        };
        if let Ok(val) = serde_json::from_str::<Value>(&text) {
            if let Some(upd) = val
                .get("sessionResumptionUpdate")
                .or_else(|| val.get("session_resumption_update"))
            {
                if let Some(h) = upd
                    .get("newHandle")
                    .or_else(|| upd.get("new_handle"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    saved_handle = Some(h.to_string());
                    saved_at = Some(Instant::now());
                }
            }
            if let Some(err) = val.get("error") {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| err.get("status").and_then(Value::as_str))
                    .unwrap_or("unknown setup error");
                return Err(friendly_gemini_close_reason(msg, api_key));
            }
            if val.get("setupComplete").is_some() || val.get("setup_complete").is_some() {
                return Ok(GeminiConnectedSocket {
                    ws,
                    resumption_handle: saved_handle,
                    resumption_at: saved_at,
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_gemini_live(
    requested_model: &str,
    max_fps: f32,
    sayhand_brain: bool,
    live_voice_reply: bool,
    voice_name: &str,
    platform: Platform,
    api_key: &str,
    inbound_rx: &mut mpsc::UnboundedReceiver<LiveInbound>,
    event_tx: &mpsc::UnboundedSender<LiveEvent>,
    ready_tx: oneshot::Sender<Result<String, String>>,
    cancel: CancellationToken,
) -> Result<(), String> {
    let mut ready_tx = Some(ready_tx);
    let _ = event_tx.send(LiveEvent::State {
        state: "connecting".into(),
        detail: Some("正在连接 Google Gemini 实时语音...".into()),
    });

    let candidates = match resolve_gemini_model_candidates(requested_model, api_key).await {
        Ok(c) => c,
        Err(e) => {
            let _ = event_tx.send(LiveEvent::Error { message: e.clone() });
            let _ = event_tx.send(LiveEvent::State {
                state: "stopped".into(),
                detail: Some(e.clone()),
            });
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(e.clone()));
            }
            return Err(e);
        }
    };

    // Try candidate models in priority order until one passes `setupComplete`
    let mut active_model = String::new();
    let mut conn: Option<GeminiConnectedSocket> = None;
    let mut last_err = String::new();
    for cand in &candidates {
        if cancel.is_cancelled() {
            break;
        }
        match open_gemini_socket(
            cand,
            platform,
            api_key,
            None,
            sayhand_brain,
            live_voice_reply,
            voice_name,
        )
        .await
        {
            Ok(sock) => {
                active_model = cand.clone();
                conn = Some(sock);
                break;
            }
            Err(e) => {
                last_err = e;
            }
        }
    }

    let Some(mut sock) = conn else {
        let err = if last_err.is_empty() {
            "未能连接到 Google Gemini 实时语音".into()
        } else {
            last_err
        };
        let _ = event_tx.send(LiveEvent::Error { message: err.clone() });
        let _ = event_tx.send(LiveEvent::State {
            state: "stopped".into(),
            detail: Some(err.clone()),
        });
        if let Some(tx) = ready_tx.take() {
            let _ = tx.send(Err(err.clone()));
        }
        return Err(err);
    };

    let _ = event_tx.send(LiveEvent::State {
        state: "connected".into(),
        detail: Some(active_model.clone()),
    });
    if let Some(tx) = ready_tx.take() {
        let _ = tx.send(Ok(active_model.clone()));
    }

    let min_frame_interval = Duration::from_secs_f32(1.0 / max_fps.clamp(0.1, MAX_VIDEO_FPS));
    let mut last_frame_sent: Option<Instant> = None;
    let mut user_heard = String::new();
    let mut reconnect_count: u32 = 0;

    'outer: loop {
        let (mut write, mut read) = sock.ws.split();
        let mut go_away_received = false;

        let disconnect_reason: Option<String> = loop {
            if go_away_received {
                let has_valid_handle = sock.resumption_handle.is_some()
                    && sock
                        .resumption_at
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(RESUMPTION_TTL_SECS));
                if has_valid_handle {
                    break Some("proactive_rotate".into());
                }
            }

            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = write.close().await;
                    break 'outer;
                }
                maybe_inb = inbound_rx.recv() => {
                    let Some(inb) = maybe_inb else {
                        break 'outer;
                    };
                    let msg = match inb {
                        LiveInbound::ScreenJpeg(bytes) => {
                            if last_frame_sent.is_some_and(|t| t.elapsed() < min_frame_interval) {
                                continue;
                            }
                            last_frame_sent = Some(Instant::now());
                            json!({
                                "realtimeInput": {
                                    "video": {
                                        "mimeType": "image/jpeg",
                                        "data": BASE64_STD.encode(&bytes)
                                    }
                                }
                            })
                        }
                        LiveInbound::MicPcm16(pcm) => {
                            if pcm.is_empty() {
                                continue;
                            }
                            json!({
                                "realtimeInput": {
                                    "audio": {
                                        "mimeType": "audio/pcm;rate=16000",
                                        "data": BASE64_STD.encode(&pcm)
                                    }
                                }
                            })
                        }
                        LiveInbound::UserText(text) => {
                            if is_spoken_stop(&text) {
                                let _ = event_tx.send(LiveEvent::BargedIn);
                                let _ = write.send(Message::Text(
                                    json!({ "clientContent": { "turns": [], "turnComplete": false } }).to_string().into()
                                )).await;
                                continue;
                            }
                            json!({
                                "realtimeInput": { "text": text }
                            })
                        }
                        LiveInbound::SystemNote(note) => json!({
                            "realtimeInput": { "text": note }
                        }),
                        LiveInbound::ToolResult { call_id, name, output } => json!({
                            "toolResponse": {
                                "functionResponses": [{
                                    "id": call_id,
                                    "name": name,
                                    "response": output
                                }]
                            }
                        }),
                    };
                    if let Err(e) = write.send(Message::Text(msg.to_string().into())).await {
                        break Some(format!("send_err:{e}"));
                    }
                }
                maybe_frame = read.next() => {
                    let Some(frame_res) = maybe_frame else {
                        break Some("eof".into());
                    };
                    let frame = match frame_res {
                        Ok(f) => f,
                        Err(e) => break Some(format!("recv_err:{e}")),
                    };
                    let text = match frame {
                        Message::Text(t) => t.to_string(),
                        Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                        Message::Ping(p) => {
                            let _ = write.send(Message::Pong(p)).await;
                            continue;
                        }
                        Message::Close(cf) => {
                            let r = cf
                                .map(|c| format!("code={}, reason={}", c.code, c.reason))
                                .unwrap_or_else(|| "closed".into());
                            break Some(r);
                        }
                        _ => continue,
                    };
                    let Ok(val) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };

                    if let Some(upd) = val
                        .get("sessionResumptionUpdate")
                        .or_else(|| val.get("session_resumption_update"))
                    {
                        if let Some(h) = upd
                            .get("newHandle")
                            .or_else(|| upd.get("new_handle"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            sock.resumption_handle = Some(h.to_string());
                            sock.resumption_at = Some(Instant::now());
                        }
                    }

                    if val.get("goAway").is_some() || val.get("go_away").is_some() {
                        go_away_received = true;
                    }

                    if let Some(err) = val.get("error") {
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .or_else(|| err.get("status").and_then(Value::as_str))
                            .unwrap_or("unknown error");
                        let _ = event_tx.send(LiveEvent::Error {
                            message: friendly_gemini_close_reason(msg, api_key),
                        });
                    }

                    if let Some(va) = val.get("voiceActivity") {
                        if va.get("type").and_then(Value::as_str) == Some("ACTIVITY_START") {
                            user_heard.clear();
                        }
                    }

                    if let Some(sc) = val.get("serverContent").or_else(|| val.get("server_content")) {
                        let interrupted = sc.get("interrupted").and_then(Value::as_bool) == Some(true);
                        if interrupted {
                            let _ = event_tx.send(LiveEvent::BargedIn);
                        }
                        if let Some(in_tx) = sc.get("inputTranscription").or_else(|| sc.get("input_transcription")) {
                            let piece = in_tx.get("text").and_then(Value::as_str).unwrap_or("");
                            if !piece.is_empty() {
                                user_heard.push_str(piece);
                                if is_spoken_stop(piece) || is_spoken_stop(&user_heard) {
                                    let _ = event_tx.send(LiveEvent::BargedIn);
                                }
                                let finished = in_tx.get("finished").and_then(Value::as_bool).unwrap_or(false);
                                let _ = event_tx.send(LiveEvent::Transcript {
                                    role: "user".into(),
                                    text: if finished { user_heard.clone() } else { piece.to_string() },
                                    r#final: finished,
                                });
                                if finished {
                                    user_heard.clear();
                                }
                            } else if in_tx.get("finished").and_then(Value::as_bool) == Some(true)
                                && !user_heard.is_empty()
                            {
                                let _ = event_tx.send(LiveEvent::Transcript {
                                    role: "user".into(),
                                    text: user_heard.clone(),
                                    r#final: true,
                                });
                                user_heard.clear();
                            }
                        }
                        if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(Value::as_array) {
                            for p in parts {
                                if p.get("thought").and_then(Value::as_bool) == Some(true) {
                                    continue;
                                }
                                if let Some(inline) = p.get("inlineData").or_else(|| p.get("inline_data")) {
                                    if let Some(b64) = inline.get("data").and_then(Value::as_str) {
                                        if !b64.is_empty() {
                                            let _ = event_tx.send(LiveEvent::AgentAudioPcm16 {
                                                base64_pcm: b64.to_string(),
                                                sample_rate: 24_000,
                                            });
                                        }
                                    }
                                }
                                // Note: in `responseModalities: ["AUDIO"]` sessions, Gemini 2.5/3/4
                                // puts real spoken words in `outputTranscription.text` while
                                // `modelTurn.parts[].text` carries internal planning / scratchpad
                                // thoughts (sometimes omitting `thought: true`), so never emit it as transcript!
                            }
                        }
                        if !interrupted {
                            if let Some(out_tx) = sc.get("outputTranscription").or_else(|| sc.get("output_transcription")) {
                                if let Some(t) = out_tx.get("text").and_then(Value::as_str) {
                                    if !t.is_empty() {
                                        let finished = out_tx.get("finished").and_then(Value::as_bool).unwrap_or(false);
                                        let _ = event_tx.send(LiveEvent::Transcript {
                                            role: "assistant".into(),
                                            text: t.to_string(),
                                            r#final: finished,
                                        });
                                    }
                                }
                            }
                        }
                        if sc.get("turnComplete").and_then(Value::as_bool) == Some(true) {
                            let _ = event_tx.send(LiveEvent::Transcript {
                                role: "assistant".into(),
                                text: String::new(),
                                r#final: true,
                            });
                        }
                    }

                    let tool_calls = val
                        .pointer("/toolCall/functionCalls")
                        .or_else(|| val.pointer("/tool_call/function_calls"))
                        .or_else(|| val.pointer("/toolCall/function_calls"))
                        .and_then(Value::as_array);
                    if let Some(calls) = tool_calls {
                        for c in calls {
                            let call_id = c.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            let name = c.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                            let args = c.get("args").cloned().unwrap_or(json!({}));
                            let _ = event_tx.send(LiveEvent::ToolCall {
                                call_id,
                                name,
                                arguments: args,
                            });
                        }
                    }
                }
            }
        };

        if cancel.is_cancelled() {
            break 'outer;
        }

        // Seamless automatic resumption past 10-minute socket cap / transient drops
        let valid_handle = sock
            .resumption_handle
            .as_deref()
            .filter(|_| {
                sock.resumption_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(RESUMPTION_TTL_SECS))
            })
            .map(ToString::to_string);

        let is_proactive = disconnect_reason.as_deref() == Some("proactive_rotate");
        if valid_handle.is_some() && reconnect_count < 60 {
            reconnect_count += 1;
            let _ = event_tx.send(LiveEvent::State {
                state: "reconnecting".into(),
                detail: Some(if is_proactive {
                    format!("{active_model}（10 分钟无感续连中...）")
                } else {
                    format!("{active_model}（断线自动续连第 {reconnect_count} 次...）")
                }),
            });
            if !is_proactive {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            if cancel.is_cancelled() {
                break 'outer;
            }
            match open_gemini_socket(
                &active_model,
                platform,
                api_key,
                valid_handle.as_deref(),
                sayhand_brain,
                live_voice_reply,
                voice_name,
            )
            .await
            {
                Ok(new_sock) => {
                    sock = new_sock;
                    let _ = event_tx.send(LiveEvent::State {
                        state: "connected".into(),
                        detail: Some(active_model.clone()),
                    });
                    continue 'outer;
                }
                Err(e) => {
                    let _ = event_tx.send(LiveEvent::Error { message: e.clone() });
                    let _ = event_tx.send(LiveEvent::State {
                        state: "stopped".into(),
                        detail: Some(e),
                    });
                    return Ok(());
                }
            }
        }

        if let Some(reason) = disconnect_reason {
            let msg = friendly_gemini_close_reason(&reason, api_key);
            let _ = event_tx.send(LiveEvent::Error { message: msg.clone() });
            let _ = event_tx.send(LiveEvent::State {
                state: "stopped".into(),
                detail: Some(msg),
            });
            return Ok(());
        }
        break 'outer;
    }

    let _ = event_tx.send(LiveEvent::State {
        state: "stopped".into(),
        detail: None,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_openai_realtime(
    model: &str,
    sayhand_brain: bool,
    live_voice_reply: bool,
    platform: Platform,
    api_key: &str,
    inbound_rx: &mut mpsc::UnboundedReceiver<LiveInbound>,
    event_tx: &mpsc::UnboundedSender<LiveEvent>,
    ready_tx: oneshot::Sender<Result<String, String>>,
    cancel: CancellationToken,
) -> Result<(), String> {
    let mut ready_tx = Some(ready_tx);
    let url = format!("wss://api.openai.com/v1/realtime?model={model}");
    let mut req = url
        .into_client_request()
        .map_err(|e| format!("openai realtime request error: {e}"))?;
    req.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", api_key.trim())
            .parse()
            .map_err(|_| "OpenAI 密钥包含非法字符".to_string())?,
    );
    req.headers_mut().insert("OpenAI-Beta", "realtime=v1".parse().unwrap());

    let _ = event_tx.send(LiveEvent::State {
        state: "connecting".into(),
        detail: Some(format!("OpenAI Realtime ({model})")),
    });
    let ws = match connect_ws_with_proxy(req).await {
        Ok(w) => w,
        Err(e) => {
            let msg = format!("连接 OpenAI Realtime 失败：{e}");
            let _ = event_tx.send(LiveEvent::Error { message: msg.clone() });
            let _ = event_tx.send(LiveEvent::State {
                state: "stopped".into(),
                detail: Some(msg.clone()),
            });
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(msg.clone()));
            }
            return Err(msg);
        }
    };
    let (mut write, mut read) = ws.split();

    let raw_tools = if sayhand_brain {
        sayhand_live_tool_declarations()
    } else {
        live_tool_declarations()
    };
    let tools: Vec<Value> = raw_tools
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|mut t| {
            if let Some(obj) = t.as_object_mut() {
                obj.insert("type".into(), json!("function"));
            }
            t
        })
        .collect();
    let sys_instr = if sayhand_brain {
        build_sayhand_live_prompt(platform, live_voice_reply)
    } else {
        build_live_prompt(platform)
    };
    let update = json!({
        "type": "session.update",
        "session": {
            "instructions": sys_instr,
            "tools": tools,
            "turn_detection": { "type": "server_vad" }
        }
    });
    if let Err(e) = write.send(Message::Text(update.to_string().into())).await {
        let msg = format!("发送 OpenAI Realtime 配置失败: {e}");
        if let Some(tx) = ready_tx.take() {
            let _ = tx.send(Err(msg.clone()));
        }
        return Err(msg);
    }

    let _ = event_tx.send(LiveEvent::State {
        state: "connected".into(),
        detail: Some(model.to_string()),
    });
    if let Some(tx) = ready_tx.take() {
        let _ = tx.send(Ok(model.to_string()));
    }

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            Some(inb) = inbound_rx.recv() => {
                let msg = match inb {
                    LiveInbound::MicPcm16(pcm) => json!({
                        "type": "input_audio_buffer.append",
                        "audio": BASE64_STD.encode(&pcm)
                    }),
                    LiveInbound::ScreenJpeg(bytes) => json!({
                        "type": "conversation.item.create",
                        "item": {
                            "type": "message",
                            "role": "user",
                            "content": [{
                                "type": "input_image",
                                "image_url": format!("data:image/jpeg;base64,{}", BASE64_STD.encode(&bytes))
                            }]
                        }
                    }),
                    LiveInbound::UserText(text) => {
                        if is_spoken_stop(&text) {
                            let _ = event_tx.send(LiveEvent::BargedIn);
                            let _ = write.send(Message::Text(json!({"type":"response.cancel"}).to_string().into())).await;
                            continue;
                        }
                        let _ = write.send(Message::Text(json!({
                            "type": "conversation.item.create",
                            "item": {
                                "type": "message",
                                "role": "user",
                                "content": [{ "type": "input_text", "text": text }]
                            }
                        }).to_string().into())).await;
                        json!({ "type": "response.create" })
                    }
                    LiveInbound::SystemNote(note) => {
                        let _ = write.send(Message::Text(json!({
                            "type": "conversation.item.create",
                            "item": {
                                "type": "message",
                                "role": "user",
                                "content": [{ "type": "input_text", "text": note }]
                            }
                        }).to_string().into())).await;
                        json!({ "type": "response.create" })
                    }
                    LiveInbound::ToolResult { call_id, output, .. } => {
                        let _ = write.send(Message::Text(json!({
                            "type": "conversation.item.create",
                            "item": {
                                "type": "function_call_output",
                                "call_id": call_id,
                                "output": output.to_string()
                            }
                        }).to_string().into())).await;
                        json!({ "type": "response.create" })
                    }
                };
                if write.send(Message::Text(msg.to_string().into())).await.is_err() {
                    break;
                }
            }
            Some(Ok(frame)) = read.next() => {
                let Message::Text(t) = frame else { continue };
                if let Ok(val) = serde_json::from_str::<Value>(&t) {
                    match val.get("type").and_then(Value::as_str).unwrap_or("") {
                        "input_audio_buffer.speech_started" => {
                            let _ = event_tx.send(LiveEvent::BargedIn);
                        }
                        "response.audio.delta" => {
                            if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                                let _ = event_tx.send(LiveEvent::AgentAudioPcm16 {
                                    base64_pcm: delta.to_string(),
                                    sample_rate: 24_000,
                                });
                            }
                        }
                        "response.text.delta" | "response.audio_transcript.delta" => {
                            if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                                let _ = event_tx.send(LiveEvent::Transcript {
                                    role: "assistant".into(),
                                    text: delta.to_string(),
                                    r#final: false,
                                });
                            }
                        }
                        "response.done" => {
                            let _ = event_tx.send(LiveEvent::Transcript {
                                role: "assistant".into(),
                                text: String::new(),
                                r#final: true,
                            });
                        }
                        "error" => {
                            let msg = val.pointer("/error/message").and_then(Value::as_str).unwrap_or("OpenAI Realtime error");
                            let _ = event_tx.send(LiveEvent::Error {
                                message: redact_key(msg, api_key),
                            });
                        }
                        "response.function_call_arguments.done" => {
                            let call_id = val.get("call_id").and_then(Value::as_str).unwrap_or("").to_string();
                            let name = val.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                            let args_str = val.get("arguments").and_then(Value::as_str).unwrap_or("{}");
                            let args = serde_json::from_str::<Value>(args_str).unwrap_or(json!({}));
                            let _ = event_tx.send(LiveEvent::ToolCall { call_id, name, arguments: args });
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let _ = event_tx.send(LiveEvent::State {
        state: "stopped".into(),
        detail: None,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_windows_and_env_proxy_formats() {
        let p1 = parse_http_proxy_url("127.0.0.1:7890").unwrap();
        assert_eq!(p1.host_str(), Some("127.0.0.1"));
        assert_eq!(p1.port(), Some(7890));

        let p2 = parse_http_proxy_url("http=127.0.0.1:10809;https=127.0.0.1:10810").unwrap();
        assert_eq!(p2.port(), Some(10810));

        let p3 = parse_http_proxy_url("http://user:pass@127.0.0.1:7897").unwrap();
        assert_eq!(p3.username(), "user");
        assert_eq!(p3.password(), Some("pass"));
        assert_eq!(p3.port(), Some(7897));

        assert!(parse_http_proxy_url("socks5://127.0.0.1:1080").is_none());
    }

    #[test]
    fn gemini_setup_payload_has_compression_resumption_and_audio_only_modality() {
        let payload = build_gemini_setup_payload(
            "gemini-2.5-flash-native-audio-preview-12-2025",
            Platform::Windows,
            Some("handle-abc"),
            false,
            true,
            "Aoede",
        );
        assert_eq!(
            payload.pointer("/setup/model").and_then(Value::as_str),
            Some("models/gemini-2.5-flash-native-audio-preview-12-2025")
        );
        assert_eq!(
            payload.pointer("/setup/generationConfig/responseModalities"),
            Some(&json!(["AUDIO"]))
        );
        assert_eq!(
            payload
                .pointer("/setup/generationConfig/speechConfig/voiceConfig/prebuiltVoiceConfig/voiceName")
                .and_then(Value::as_str),
            Some("Aoede")
        );
        assert!(payload.pointer("/setup/contextWindowCompression/slidingWindow").is_some());
        assert_eq!(
            payload.pointer("/setup/sessionResumption/handle").and_then(Value::as_str),
            Some("handle-abc")
        );
        assert!(payload.pointer("/setup/inputAudioTranscription").is_some());
        assert!(payload.pointer("/setup/outputAudioTranscription").is_some());
    }

    #[test]
    fn live_model_ranking_prefers_duplex_and_native_audio() {
        assert!(rank_gemini_live_model("gemini-live-duplex-1") > rank_gemini_live_model("gemini-2.0-flash-exp"));
        assert!(
            rank_gemini_live_model("gemini-2.5-flash-native-audio-preview-12-2025")
                > rank_gemini_live_model("gemini-2.0-flash-exp")
        );
    }

    #[test]
    fn norm1000_point_parser_maps_grid_to_pixels() {
        assert_eq!(parse_norm1000_point("click 500 250", 1920, 1200), Some((960, 300)));
        assert_eq!(parse_norm1000_point("NOT_FOUND", 1920, 1200), None);
        assert_eq!(parse_norm1000_point("100 900", 1000, 500), Some((100, 450)));
        assert!(rank_gemini_grounder_model("gemini-3.1-flash-lite") > rank_gemini_grounder_model("gemini-3-flash-preview"));
        assert!(rank_gemini_grounder_model("gemini-3-flash-preview") > rank_gemini_grounder_model("gemini-3.8-flash"));
        assert!(rank_gemini_grounder_model("gemini-2.5-flash-image") < 0);
        assert!(rank_gemini_grounder_model("gemini-4-live") < 0);
    }
}
