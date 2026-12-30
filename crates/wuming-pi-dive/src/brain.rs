//! Core pure-Rust Pi-Dive Brain & Session Runtime.
//!
//! Orchestrates:
//! - Persistent configuration, privacy consent, per-app notes, and saved routines
//! - Background user-input monitor polling (Esc twice kill-switch, user takeover, talk hotkey)
//! - Instant local command fast-path (<1ms, zero LLM cost)
//! - Saved routine replay fast-path
//! - Streaming multi-turn visual planner loop (line-by-line parse -> safety gate -> confirm -> execute)
//! - Native transparent visual companion & Guide drawing overlay updates
//! - Voice STT/TTS & Full-duplex Live mode session lifecycle
//! - Six Clocks local JSONL latency logging
//! - All 9 Pi-Dive MCP / agent operations (`observe`, `run_task`, `task_status`, `tasks`, `act`, `point`, `decide`, `stop`, `set_mode`)

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use wuming_ai::{AiClient, ChatMessage, ImageAttachment, OfficialAuth};
use wuming_protocol::ModelProfile;

use crate::audio::{
    is_spoken_stop, mask_secret_preview, sanitize_speech_text, silence_speech, speak_with_config,
    speak_with_config_background, transcribe_wav, verify_stt_api_key, SpeakOutcome, VoiceConfig,
    VoiceSecrets,
};
use crate::edge_tts::{default_edge_voice, EDGE_VOICE_PRESETS};
use crate::clock::{ActionClock, ClockRecorder};
use crate::commands::{
    parse_line, usage_hint_for_line, Command, CoordinateSpace, LineParser, Parsed, MAX_ACT_LINES,
};
use crate::decider::{
    decide_with_gemini_key, DecisionAnswer, DecisionQuestion, LocalDecider, ModelDecider,
};
use crate::done_check::{self, RanRecord};
use crate::draw::DrawShape;
use crate::elements::ElementTable;
use crate::instant::{
    fallback_site_for_open, match_instant, match_instant_named, pointer_in_frame, InstantIntent,
};
use crate::live::{
    discover_gemini_live_models, ground_target_with_gemini, run_live_session, DiscoveredLiveModel,
    LiveConfig, LiveEvent, LiveInbound, DEFAULT_GEMINI_LIVE_PROVIDER, DEFAULT_GEMINI_LIVE_VOICE,
    GEMINI_LIVE_VOICE_PRESETS,
};
use crate::named_press;
use crate::notes_routines::{AppNotesStore, RoutineRecorder, RoutinesStore, SavedRoutine};
use crate::platform::{
    create_native_backend, CapturedFrame, DesktopBackend, OverlaySnapshot, PlatformDiagnostics,
};
use crate::privacy::{CaptureScope, ConsentStore, TargetBinding};
use crate::prompt::{
    build_archived_turn_summary, build_system_prompt, build_turn_context_full, PromptOptions,
    TurnContextExtras,
};
use crate::protocol::{
    AxElement, CompanionVisualState, ConfirmRequest, DisplayInfo, Mode, Platform, TaskRecord,
};
use crate::providers::{stream_planner_conversation, ResolvedProvider};
use crate::readback;
use crate::recover;
use crate::redraw;
use crate::safety::{
    planned_start_launch_text, redact_secrets, typed_summary, ArbiterDecision, InputArbiter,
    PointerTolerance, SafetyAction, SafetyGate,
};
use crate::sayhand_frame::{Drift, Rect as FrameRect, Settle as SayhandSettle};
use crate::sayhand_phrases;
use crate::settle::{
    churn_areas, evaluate_settle, real_changes, FrameRing, RingFrame, SettleDecision, StreamGuard,
    DEFAULT_REACT_S, QUIET_S, SETTLE_EXTRA_S,
};
use crate::task_queue;
use crate::vision_crops::{
    build_inspect_zoom_in_space, build_press_zoom_in_space, frames_visibly_differ, region_drifted,
    ExtraImage, FrameHistory,
};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiDiveSettings {
    pub enabled: bool,
    pub mode: Mode,
    /// Explicit opt-in required before Drive mode can control real mouse & keyboard.
    pub allow_drive_mode: bool,
    /// Optional single-app Private mode target name (when Some, everything outside its windows is blacked out).
    pub private_app: Option<String>,
    /// Black out visible password manager desktop windows before sending frames.
    pub hide_password_managers: bool,
    /// Ask before irreversible actions (send/delete). Logins, payments, signatures, quit/close ALWAYS ask unless full_trust_mode is enabled.
    pub confirm_risky: bool,
    /// Explicit opt-in "Full Trust / Highest Permission" mode: auto-approves all confirmations (including closing tabs/windows) without pausing.
    #[serde(default)]
    pub full_trust_mode: bool,
    pub pointer_tolerance: PointerTolerance,
    /// Maximum screenshot width sent to models (smaller = faster for local vision models).
    pub max_width: u32,
    /// Maximum planning turns per task.
    pub max_turns: u32,
    /// Optional explicit model profile ID saved in Pi-Wm (supports BOTH official direct-login models
    /// like `official:claude:claude-sonnet-4-6` / `official:chatgpt:gpt-5.4` AND custom saved models).
    #[serde(default)]
    pub model_profile_id: Option<String>,
    /// Optional provider override (`vendor:model`, e.g. `gemini:gemini-2.5-flash`, `ollama:qwen2.5vl`, `fake:demo`).
    /// When empty, uses `model_profile_id` or the active default model configured in Pi-Wm.
    pub provider_override: Option<String>,
    /// Optional fast decision model override (`local` or `vendor:model`).
    pub decider_override: Option<String>,
    /// Confirmation countdown timeout in seconds (no answer = deny).
    pub confirm_timeout_s: u32,
    /// Per-step Act-Then-Read-Back verification (Freefall `read_back` parity): checks live UIA state
    /// after each action line and stops the rest of the turn if a step failed or had no effect.
    #[serde(default = "default_true")]
    pub per_step_readback: bool,
    #[serde(default)]
    pub settings_version: u32,
    pub voice: VoiceConfig,
    pub live: LiveConfig,
}

impl Default for PiDiveSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: Mode::Background,
            allow_drive_mode: false,
            private_app: None,
            hide_password_managers: true,
            confirm_risky: true,
            full_trust_mode: false,
            pointer_tolerance: PointerTolerance::Standard,
            max_width: 1920,
            max_turns: 24,
            model_profile_id: None,
            provider_override: None,
            decider_override: None,
            confirm_timeout_s: 30,
            per_step_readback: true,
            settings_version: 6,
            voice: VoiceConfig::default(),
            live: LiveConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PiDiveEvent {
    StateChanged {
        enabled: bool,
        mode: Mode,
        visual_state: CompanionVisualState,
        label: String,
    },
    TaskUpdated {
        task: TaskRecord,
    },
    ConfirmRequested {
        request: ConfirmRequest,
    },
    ConfirmResolved {
        confirm_id: String,
        approved: bool,
    },
    Say {
        text: String,
    },
    DrawUpdated {
        overlay: OverlaySnapshot,
    },
    Killed {
        reason: String,
    },
    TalkHotkey {
        pressed: bool,
    },
    LiveEvent {
        event: LiveEvent,
    },
}

struct PendingConfirm {
    task_id: u64,
    request: ConfirmRequest,
    responder: oneshot::Sender<bool>,
}

struct LiveHandle {
    inbound_tx: mpsc::UnboundedSender<LiveInbound>,
    cancel: CancellationToken,
    state: String,
    active_model: String,
    reconnect_count: u32,
}

#[derive(Clone)]
struct ActiveLiveDispatch {
    task_id: u64,
    goal: String,
    dispatched_at: Instant,
    user_speech_at: Option<Instant>,
    is_open_app: bool,
}

struct LiveToolRuntimeState {
    refs: Mutex<HashMap<String, (i64, i64, String)>>,
    next_ref: AtomicU32,
    answered: Mutex<HashMap<String, Value>>,
    act_lock: tokio::sync::Mutex<()>,
    frame_kick: Arc<tokio::sync::Notify>,
    trace_path: PathBuf,
    last_user_speech_at: Mutex<Option<Instant>>,
    active_dispatch: Mutex<Option<ActiveLiveDispatch>>,
    /// Freefall `live/agent.py` denial cascade guard: queued `act` calls behind a denied call are skipped.
    denials: AtomicU32,
    last_activity: Mutex<Instant>,
    burst_until: Mutex<Option<Instant>>,
}

impl LiveToolRuntimeState {
    fn new(trace_path: PathBuf) -> Self {
        Self {
            refs: Mutex::new(HashMap::new()),
            next_ref: AtomicU32::new(1),
            answered: Mutex::new(HashMap::new()),
            act_lock: tokio::sync::Mutex::new(()),
            frame_kick: Arc::new(tokio::sync::Notify::new()),
            trace_path,
            last_user_speech_at: Mutex::new(None),
            active_dispatch: Mutex::new(None),
            denials: AtomicU32::new(0),
            last_activity: Mutex::new(Instant::now()),
            burst_until: Mutex::new(None),
        }
    }

    fn mark_activity(&self) {
        if let Ok(mut g) = self.last_activity.lock() {
            *g = Instant::now();
        }
    }

    fn trigger_burst(&self) {
        self.mark_activity();
        if let Ok(mut g) = self.burst_until.lock() {
            *g = Some(Instant::now() + Duration::from_millis(2200));
        }
    }

    /// Freefall `live/session.py` adaptive frame pacing:
    /// 500ms burst right after actions -> 1000ms while active -> 3000ms when idle.
    fn frame_cadence(&self) -> Duration {
        let in_burst = self
            .burst_until
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|until| Instant::now() < until);
        if in_burst {
            return Duration::from_millis(500);
        }
        let recently_active = self
            .last_activity
            .lock()
            .ok()
            .is_some_and(|t| t.elapsed() < Duration::from_secs(15));
        if recently_active {
            Duration::from_millis(1000)
        } else {
            Duration::from_millis(3000)
        }
    }

    fn note_denial(&self) {
        self.denials.fetch_add(1, Ordering::SeqCst);
    }

    fn reset_denials(&self) {
        self.denials.store(0, Ordering::SeqCst);
    }

    fn has_denials(&self) -> bool {
        self.denials.load(Ordering::SeqCst) > 0
    }

    fn mark_user_speech(&self, at: Instant) {
        self.mark_activity();
        self.reset_denials();
        if let Ok(mut g) = self.last_user_speech_at.lock() {
            *g = Some(at);
        }
    }

    fn record_dispatch(&self, task_id: u64, goal: String, is_open_app: bool) {
        let speech_at = self.last_user_speech_at.lock().ok().and_then(|g| *g);
        if let Ok(mut g) = self.active_dispatch.lock() {
            *g = Some(ActiveLiveDispatch {
                task_id,
                goal,
                dispatched_at: Instant::now(),
                user_speech_at: speech_at,
                is_open_app,
            });
        }
    }

    fn clear_dispatch_if(&self, task_id: Option<u64>) {
        if let Ok(mut g) = self.active_dispatch.lock() {
            match task_id {
                None => *g = None,
                Some(tid) => {
                    if g.as_ref().is_some_and(|d| d.task_id == tid) {
                        *g = None;
                    }
                }
            }
        }
    }

    /// Prevent Gemini Live from firing two back-to-back `operate` calls for the same user turn
    /// and killing the in-flight Vision Brain mid-thought!
    fn should_dedup_operate(&self, goal: &str, task_still_running: bool) -> Option<(u64, &'static str)> {
        let speech_at = self.last_user_speech_at.lock().ok().and_then(|g| *g);
        let guard = self.active_dispatch.lock().ok()?;
        let prev = guard.as_ref()?;
        let elapsed = prev.dispatched_at.elapsed();
        let no_new_speech = match (speech_at, prev.user_speech_at) {
            (None, _) => true,
            (Some(cur), Some(old)) => cur <= prev.dispatched_at || cur == old,
            (Some(cur), None) => cur <= prev.dispatched_at,
        };
        if no_new_speech {
            if (task_still_running && elapsed < Duration::from_secs(15))
                || elapsed < Duration::from_millis(3500)
            {
                return Some((prev.task_id, "same_turn_no_new_speech"));
            }
        }
        if task_still_running
            && elapsed < Duration::from_millis(3500)
            && sayhand_phrases::goals_substantially_similar(&prev.goal, goal)
        {
            return Some((prev.task_id, "similar_goal_still_running"));
        }
        None
    }

    /// Prevent double-launching an app when Watchdog and Gemini Live both trigger `open_app`
    /// for the exact same user utterance.
    fn should_dedup_open_app(&self, target: &str) -> bool {
        let speech_at = self.last_user_speech_at.lock().ok().and_then(|g| *g);
        let Ok(guard) = self.active_dispatch.lock() else {
            return false;
        };
        let Some(prev) = guard.as_ref() else {
            return false;
        };
        let elapsed = prev.dispatched_at.elapsed();
        if elapsed >= Duration::from_secs(5) {
            return false;
        }
        let no_new_speech = match (speech_at, prev.user_speech_at) {
            (None, _) => true,
            (Some(cur), Some(old)) => cur <= prev.dispatched_at || cur == old,
            (Some(cur), None) => cur <= prev.dispatched_at,
        };
        no_new_speech
            && (prev.is_open_app || sayhand_phrases::goals_substantially_similar(&prev.goal, target))
    }

    fn remember_ref(&self, x: i64, y: i64, label: String) -> String {
        let n = self.next_ref.fetch_add(1, Ordering::SeqCst);
        let id = format!("t{n}");
        if let Ok(mut g) = self.refs.lock() {
            if g.len() >= 128 {
                g.clear();
            }
            g.insert(id.clone(), (x, y, label));
        }
        id
    }

    fn lookup_ref(&self, id: &str) -> Option<(i64, i64)> {
        self.refs
            .lock()
            .ok()
            .and_then(|g| g.get(id).map(|(x, y, _)| (*x, *y)))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LiveRefToken {
    Description(String),
    RefId(String),
}

#[derive(Debug, PartialEq, Eq)]
struct LiveRefSpan {
    start: usize,
    end: usize,
    kind: LiveRefToken,
}

/// Extract `@"desc"`, `@'desc'`, and `@tN` reference spans from a Live command or draw line.
fn extract_live_ref_spans(line: &str) -> Vec<LiveRefSpan> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut in_plain_quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_plain_quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                in_plain_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_plain_quote = Some(b);
            i += 1;
            continue;
        }
        if b == b'@' {
            let valid_before = i == 0
                || matches!(bytes[i - 1], b' ' | b'\t' | b'(' | b',');
            if valid_before && i + 1 < bytes.len() {
                let next = bytes[i + 1];
                if next == b'"' || next == b'\'' {
                    let quote = next;
                    let mut j = i + 2;
                    let mut desc = String::new();
                    let mut closed = false;
                    while j < bytes.len() {
                        if bytes[j] == b'\\' && j + 1 < bytes.len() {
                            desc.push(bytes[j + 1] as char);
                            j += 2;
                            continue;
                        }
                        if bytes[j] == quote {
                            closed = true;
                            j += 1;
                            break;
                        }
                        // Advance by full UTF-8 char
                        let ch = line[j..].chars().next().unwrap();
                        desc.push(ch);
                        j += ch.len_utf8();
                    }
                    if closed && !desc.trim().is_empty() {
                        out.push(LiveRefSpan {
                            start: i,
                            end: j,
                            kind: LiveRefToken::Description(desc),
                        });
                        i = j;
                        continue;
                    }
                } else if next == b't' && i + 2 < bytes.len() && bytes[i + 2].is_ascii_digit() {
                    let mut j = i + 2;
                    while j < bytes.len() && bytes[j].is_ascii_digit() {
                        j += 1;
                    }
                    let boundary_ok = j == bytes.len()
                        || !bytes[j].is_ascii_alphanumeric();
                    if boundary_ok {
                        out.push(LiveRefSpan {
                            start: i,
                            end: j,
                            kind: LiveRefToken::RefId(line[i + 1..j].to_string()),
                        });
                        i = j;
                        continue;
                    }
                }
            }
        }
        let ch = line[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    out
}

/// If a Live model forgets `@` on a pointer target (e.g. `click "搜索框"` or `click t1`),
/// normalize it into `click @"搜索框"` / `click @t1` so the resolver handles it smoothly.
fn normalize_missing_at_pointer_target(line: &str) -> String {
    let trimmed = line.trim();
    let Some((verb_raw, rest_raw)) = trimmed.split_once(char::is_whitespace) else {
        return trimmed.to_string();
    };
    let verb = verb_raw.to_ascii_lowercase();
    let rest = rest_raw.trim_start();
    let is_pointer_verb = matches!(
        verb.as_str(),
        "click"
            | "left_click"
            | "tap"
            | "double"
            | "double_click"
            | "right_click"
            | "rightclick"
            | "move"
            | "hover"
            | "scroll"
    );
    if !is_pointer_verb || rest.starts_with('@') || rest.starts_with('#') {
        return trimmed.to_string();
    }
    if rest.starts_with('"') || rest.starts_with('\'') {
        return format!("{verb_raw} @{rest}");
    }
    if rest.starts_with('t') {
        let tok = rest.split_whitespace().next().unwrap_or("");
        if tok.len() >= 2 && tok[1..].bytes().all(|b| b.is_ascii_digit()) {
            return format!("{verb_raw} @{rest}");
        }
    }
    trimmed.to_string()
}

fn extract_lines_arg(args: &Value) -> Vec<String> {
    if let Some(arr) = args.get("lines").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(s) = args
        .get("lines")
        .or_else(|| args.get("line"))
        .or_else(|| args.get("command"))
        .and_then(Value::as_str)
    {
        return s
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
    }
    Vec::new()
}

fn live_status_failed(status: &str) -> bool {
    let t = status.trim();
    t.is_empty()
        || t == "no result"
        || t.starts_with("denied")
        || t.starts_with("error")
        || t.contains("(rejected:")
        || t.contains("(denied:")
        || t.contains("(error:")
}

/// Convert tiny notch-scale scroll deltas (`scroll X Y 0 5` -> `scroll X Y 0 600`) that Live models
/// emit as wheel-notches instead of screenshot pixels, so bookmarks lists & pages visibly scroll cleanly.
fn scale_small_live_scroll_notches(line: &str) -> String {
    let toks: Vec<&str> = line.split_whitespace().collect();
    if toks.len() == 5 && toks[0].eq_ignore_ascii_case("scroll") {
        if let (Ok(dx), Ok(dy)) = (toks[3].parse::<i64>(), toks[4].parse::<i64>()) {
            let new_dx = if dx != 0 && dx.abs() <= 25 { dx * 120 } else { dx };
            let new_dy = if dy != 0 && dy.abs() <= 25 { dy * 120 } else { dy };
            if new_dx != dx || new_dy != dy {
                return format!("{} {} {} {} {}", toks[0], toks[1], toks[2], new_dx, new_dy);
            }
        }
    }
    line.to_string()
}

/// True when a scroll target refers to the general page/screen/body rather than a specific sub-pane,
/// so we can scroll screen center immediately in 0ms without burning a Vision Grounder call.
fn is_generic_scroll_area(desc: &str) -> bool {
    let low = desc.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "网页"
            | "页面"
            | "屏幕"
            | "窗口"
            | "主体"
            | "身体"
            | "正文"
            | "内容"
            | "当前页"
            | "当前页面"
            | "主页面"
            | "中间"
            | "列表"
            | "page"
            | "webpage"
            | "body"
            | "screen"
            | "window"
            | "content"
            | "main"
            | "document"
            | "center"
    )
}

#[cfg(target_os = "windows")]
fn is_current_process_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

#[cfg(not(target_os = "windows"))]
fn is_current_process_elevated() -> bool {
    false
}

/// Snapshot of an in-flight task saved when the user takes over mouse/keyboard so they can say "继续" to resume.
#[derive(Clone)]
struct PausedSession {
    request: String,
    history: Vec<String>,
    scratch_notes: Vec<String>,
    conversation: Vec<ChatMessage>,
    paused_at: Instant,
}

/// Live mirror of the active task's progress so `pause_active_task` captures up-to-the-moment state.
#[derive(Clone, Default)]
struct ActiveTaskScratch {
    task_id: u64,
    request: String,
    history: Vec<String>,
    scratch_notes: Vec<String>,
    conversation: Vec<ChatMessage>,
}

/// Compact memory of recent tasks (sayhand `past` parity) so follow-ups like "继续刚才那个" or "发给老王" work.
#[derive(Clone)]
struct PastTaskSummary {
    request: String,
    notes: Vec<String>,
    recent_steps: Vec<String>,
    ending: String,
    finished_at: Instant,
}

fn is_resume_phrase(text: &str) -> bool {
    let clean: String = text
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        clean.as_str(),
        "继续"
            | "继续吧"
            | "继续做"
            | "继续执行"
            | "继续刚才那个"
            | "接着做"
            | "接着干"
            | "接着来"
            | "接着刚才那个"
            | "恢复"
            | "continue"
            | "resume"
            | "goon"
            | "keepgoing"
    )
}

fn close_click_point(a: (i64, i64), b: (i64, i64)) -> bool {
    (a.0 - b.0).abs() <= 16 && (a.1 - b.1).abs() <= 16
}

/// Result returned by a single task execution (used by both standalone runs and sequential list runs).
struct SingleTaskOutcome {
    state: String,
    outcome: String,
    summary: String,
    answer: Option<String>,
    routine_candidate: Option<Value>,
}

fn format_subtasks(subtasks: &[(u32, String, bool, bool)]) -> Option<String> {
    if subtasks.is_empty() {
        return None;
    }
    let lines: Vec<String> = subtasks
        .iter()
        .map(|(id, title, active, done)| {
            let mark = if *done {
                "[x]"
            } else if *active {
                "[>]"
            } else {
                "[ ]"
            };
            format!("{mark} #{id} {title}")
        })
        .collect();
    Some(lines.join("\n"))
}

/// Maximum mutating commands allowed to stream in one confident turn before pausing for a fresh screenshot.
const MAX_STEPS_PER_TURN: u32 = 6;

/// After `open "App"` executes inside a turn, only `press "Name"` (which waits up to 6s for the
/// new window's UIA control), `wait`/`wait_screen`, or non-mutating annotations may follow without
/// waiting for a fresh screenshot. Any raw pixel click/drag/scroll/type after `open` stops the turn.
fn open_blocks_followup(cmd: &Command) -> bool {
    cmd.is_mutating() && !matches!(cmd.verb.as_str(), "el_named" | "point")
}

fn format_displays_layout(displays: &[DisplayInfo], active_id: u32) -> Option<String> {
    if displays.len() <= 1 {
        return None;
    }
    let mut lines = vec![format!(
        "Displays ({} total; currently viewing Display #{active_id}, use `switch_display N` to switch):",
        displays.len()
    )];
    for d in displays {
        let mark = if d.id == active_id { " [ACTIVE]" } else { "" };
        lines.push(format!(
            "- Display #{}: {}x{} at ({:.0}, {:.0}){mark}",
            d.id,
            d.width_pt.round() as i64,
            d.height_pt.round() as i64,
            d.origin[0],
            d.origin[1]
        ));
    }
    Some(lines.join("\n"))
}

/// Shared pure-Rust Pi-Dive engine powering Desktop UI, HTTP/WS Gateway, CLI, Agent Tools, and MCP Server.
#[derive(Clone)]
pub struct PiDiveRuntime {
    data_dir: PathBuf,
    backend: Arc<dyn DesktopBackend>,
    ai: AiClient,
    settings: Arc<Mutex<PiDiveSettings>>,
    voice_secrets: Arc<Mutex<VoiceSecrets>>,
    consent: Arc<Mutex<ConsentStore>>,
    app_notes: Arc<Mutex<AppNotesStore>>,
    routines: Arc<Mutex<RoutinesStore>>,
    arbiter: Arc<Mutex<InputArbiter>>,
    gate: Arc<Mutex<SafetyGate>>,
    overlay: Arc<Mutex<OverlaySnapshot>>,
    tasks: Arc<Mutex<HashMap<u64, TaskRecord>>>,
    next_task_id: Arc<AtomicU64>,
    frame_seq: Arc<AtomicU32>,
    last_frame: Arc<Mutex<Option<CapturedFrame>>>,
    last_elements: Arc<Mutex<Option<ElementTable>>>,
    last_frame_at: Arc<Mutex<Option<Instant>>>,
    frame_ring: Arc<Mutex<FrameRing>>,
    frame_history: Arc<Mutex<FrameHistory>>,
    active_display_override: Arc<Mutex<Option<u32>>>,
    paused_session: Arc<Mutex<Option<PausedSession>>>,
    active_scratch: Arc<Mutex<Option<ActiveTaskScratch>>>,
    past_tasks: Arc<Mutex<VecDeque<PastTaskSummary>>>,
    recent_opens: Arc<Mutex<HashMap<String, Instant>>>,
    last_scroll: Arc<Mutex<Option<(f64, i64, i64)>>>,
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    active_task_id: Arc<Mutex<Option<u64>>>,
    active_task_started_at: Arc<Mutex<Option<Instant>>>,
    /// Monotonic generation bumped on stop/pause/turnaround so pre-aiming glides abort in < 10 ms.
    action_generation: Arc<AtomicU64>,
    pending_confirms: Arc<Mutex<HashMap<String, PendingConfirm>>>,
    live_handle: Arc<Mutex<Option<LiveHandle>>>,
    live_last_error: Arc<Mutex<Option<String>>>,
    event_tx: broadcast::Sender<PiDiveEvent>,
    clock: ClockRecorder,
    started_at: Instant,
    monitor_loop_started: Arc<Mutex<bool>>,
    screen_watcher_started: Arc<Mutex<bool>>,
}

fn action_generation_matches(current: u64, expected: u64) -> bool {
    current == expected
}

#[cfg(test)]
mod action_generation_tests {
    use super::{action_generation_matches, open_blocks_followup, Command};

    #[test]
    fn rejects_results_from_an_old_action_generation() {
        assert!(action_generation_matches(7, 7));
        assert!(!action_generation_matches(8, 7));
    }

    #[test]
    fn open_allows_named_press_followup_but_blocks_blind_pixel_clicks() {
        let mut cmd = Command {
            verb: "click".into(),
            args: serde_json::Map::new(),
            raw: "click 1 2".into(),
            index: 0,
            source: None,
            draw: None,
        };
        assert!(open_blocks_followup(&cmd));
        cmd.verb = "el_named".into();
        assert!(!open_blocks_followup(&cmd));
        cmd.verb = "wait".into();
        assert!(!open_blocks_followup(&cmd));
    }
}

impl PiDiveRuntime {
    pub fn new(data_dir: impl AsRef<Path>, ai: AiClient) -> Self {
        Self::with_backend(data_dir, ai, create_native_backend())
    }

    pub fn with_backend(
        data_dir: impl AsRef<Path>,
        ai: AiClient,
        backend: Arc<dyn DesktopBackend>,
    ) -> Self {
        let dir = data_dir.as_ref().to_path_buf();
        let pi_dir = dir.join("pi-dive");
        let _ = fs::create_dir_all(&pi_dir);

        let settings_path = pi_dir.join("settings.json");
        let loaded_from_disk = settings_path.exists();
        let mut settings: PiDiveSettings = fs::read_to_string(&settings_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        // One-time upgrades for older settings.json.
        if loaded_from_disk && settings.settings_version < 6 {
            if settings.settings_version < 2 {
                if !settings.voice.voice_local_only && settings.voice.stt_provider == "whisper-local" {
                    settings.voice.stt_provider = "auto".into();
                }
                if settings.voice.stt_language.is_empty() {
                    settings.voice.stt_language = "zh".into();
                }
                settings.voice.speak_replies = true;
            }
            if settings.settings_version < 3 {
                if settings.voice.tts_provider.trim().is_empty()
                    || settings.voice.tts_provider == "local"
                {
                    settings.voice.tts_provider = "edge".into();
                }
                if settings.voice.tts_voice.trim().is_empty() {
                    settings.voice.tts_voice = default_edge_voice().into();
                }
                if settings.voice.tts_rate.trim().is_empty() {
                    settings.voice.tts_rate = "+5%".into();
                }
            }
            if settings.max_turns <= 8 {
                settings.max_turns = 24;
            }
            if settings.settings_version < 5 {
                if settings.max_width == 1440 || settings.max_width == 1280 {
                    settings.max_width = 1920;
                }
                if backend.platform() == Platform::Windows
                    && settings.allow_drive_mode
                    && settings.mode == Mode::Background
                {
                    settings.mode = Mode::Drive;
                }
            }
            // v6 upgrade: default Live mode to authentic Freefall Direct Live (`sayhand_brain = false`)
            // so simple clicks/shortcuts/drawings run in ~0.3s while complex multi-step jobs delegate cleanly,
            // and default Gemini Live voice to natural `Aoede`.
            settings.live.sayhand_brain = false;
            if settings.live.voice_name.trim().is_empty() {
                settings.live.voice_name = DEFAULT_GEMINI_LIVE_VOICE.into();
            }
            settings.settings_version = 6;
            if let Ok(body) = serde_json::to_string_pretty(&settings) {
                let _ = fs::write(&settings_path, body);
            }
        }
        // Upgrade deprecated hardcoded preview string to auto-discovery of live models
        if settings.live.provider.trim() == "gemini-live:gemini-2.5-flash-native-audio-preview" {
            settings.live.provider = DEFAULT_GEMINI_LIVE_PROVIDER.into();
            if loaded_from_disk {
                if let Ok(body) = serde_json::to_string_pretty(&settings) {
                    let _ = fs::write(&settings_path, body);
                }
            }
        }

        if matches!(
            std::env::var("PI_DIVE_ENABLE")
                .or_else(|_| std::env::var("WUMING_ENABLE_PI_DIVE"))
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        ) {
            settings.enabled = true;
        }

        let voice_secrets = VoiceSecrets::load(&pi_dir.join("voice-secrets.json"));
        let consent = ConsentStore::load(&pi_dir.join("consent.json"));
        let app_notes = AppNotesStore::load(&pi_dir.join("app-notes.json"));
        let routines = RoutinesStore::load(&pi_dir.join("routines.json"));
        let platform = backend.platform();
        let mut gate = SafetyGate::new(platform);
        gate.confirm_risky = settings.confirm_risky;
        gate.full_trust_mode = settings.full_trust_mode;
        let mut arbiter = InputArbiter::new();
        arbiter.pointer_tolerance = settings.pointer_tolerance;

        let (event_tx, _) = broadcast::channel(512);
        let clock = ClockRecorder::new(&dir);

        Self {
            data_dir: dir,
            backend,
            ai,
            settings: Arc::new(Mutex::new(settings)),
            voice_secrets: Arc::new(Mutex::new(voice_secrets)),
            consent: Arc::new(Mutex::new(consent)),
            app_notes: Arc::new(Mutex::new(app_notes)),
            routines: Arc::new(Mutex::new(routines)),
            arbiter: Arc::new(Mutex::new(arbiter)),
            gate: Arc::new(Mutex::new(gate)),
            overlay: Arc::new(Mutex::new(OverlaySnapshot::default())),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            next_task_id: Arc::new(AtomicU64::new(1)),
            frame_seq: Arc::new(AtomicU32::new(1)),
            last_frame: Arc::new(Mutex::new(None)),
            last_elements: Arc::new(Mutex::new(None)),
            last_frame_at: Arc::new(Mutex::new(None)),
            frame_ring: Arc::new(Mutex::new(FrameRing::default())),
            frame_history: Arc::new(Mutex::new(FrameHistory::new())),
            active_display_override: Arc::new(Mutex::new(None)),
            paused_session: Arc::new(Mutex::new(None)),
            active_scratch: Arc::new(Mutex::new(None)),
            past_tasks: Arc::new(Mutex::new(VecDeque::new())),
            recent_opens: Arc::new(Mutex::new(HashMap::new())),
            last_scroll: Arc::new(Mutex::new(None)),
            active_cancel: Arc::new(Mutex::new(None)),
            active_task_id: Arc::new(Mutex::new(None)),
            active_task_started_at: Arc::new(Mutex::new(None)),
            action_generation: Arc::new(AtomicU64::new(1)),
            pending_confirms: Arc::new(Mutex::new(HashMap::new())),
            live_handle: Arc::new(Mutex::new(None)),
            live_last_error: Arc::new(Mutex::new(None)),
            event_tx,
            clock,
            started_at: Instant::now(),
            monitor_loop_started: Arc::new(Mutex::new(false)),
            screen_watcher_started: Arc::new(Mutex::new(false)),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn backend(&self) -> &Arc<dyn DesktopBackend> {
        &self.backend
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PiDiveEvent> {
        self.event_tx.subscribe()
    }

    pub fn settings(&self) -> PiDiveSettings {
        self.settings.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn is_enabled(&self) -> bool {
        self.settings.lock().map(|g| g.enabled).unwrap_or(false)
    }

    fn save_settings_locked(&self, s: &PiDiveSettings) {
        let path = self.data_dir.join("pi-dive").join("settings.json");
        if let Ok(body) = serde_json::to_string_pretty(s) {
            let _ = fs::write(path, body);
        }
    }

    pub fn update_settings(&self, patch: Value) -> Result<PiDiveSettings, String> {
        let mut s = self.settings.lock().map_err(|_| "settings lock poisoned")?;
        if let Some(v) = patch.get("enabled").and_then(Value::as_bool) {
            s.enabled = v;
        }
        if let Some(m) = patch.get("mode").and_then(Value::as_str) {
            let parsed = Mode::parse(m).ok_or_else(|| format!("无效模式 '{m}'"))?;
            if parsed == Mode::Drive
                && !patch
                    .get("allowDriveMode")
                    .and_then(Value::as_bool)
                    .unwrap_or(s.allow_drive_mode)
            {
                return Err("切换到驾驶模式（Drive）前请先开启「允许接管鼠标键盘」授权".into());
            }
            s.mode = parsed;
        }
        if let Some(v) = patch.get("allowDriveMode").and_then(Value::as_bool) {
            s.allow_drive_mode = v;
            if !v && s.mode == Mode::Drive {
                s.mode = Mode::Background;
            }
        }
        if let Some(v) = patch.get("privateApp") {
            s.private_app = v
                .as_str()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
        }
        if let Some(v) = patch.get("hidePasswordManagers").and_then(Value::as_bool) {
            s.hide_password_managers = v;
        }
        if let Some(v) = patch.get("confirmRisky").and_then(Value::as_bool) {
            s.confirm_risky = v;
            if let Ok(mut g) = self.gate.lock() {
                g.confirm_risky = v;
            }
        }
        if let Some(v) = patch.get("fullTrustMode").and_then(Value::as_bool) {
            s.full_trust_mode = v;
            if let Ok(mut g) = self.gate.lock() {
                g.full_trust_mode = v;
            }
        }
        if let Some(v) = patch.get("pointerTolerance").and_then(Value::as_str) {
            s.pointer_tolerance = if v.eq_ignore_ascii_case("assistive") {
                PointerTolerance::Assistive
            } else {
                PointerTolerance::Standard
            };
            if let Ok(mut a) = self.arbiter.lock() {
                a.pointer_tolerance = s.pointer_tolerance;
            }
        }
        if let Some(v) = patch.get("maxWidth").and_then(Value::as_u64) {
            s.max_width = (v as u32).clamp(320, 3840);
        }
        if let Some(v) = patch.get("maxTurns").and_then(Value::as_u64) {
            s.max_turns = (v as u32).clamp(1, 60);
        }
        if let Some(v) = patch.get("modelProfileId") {
            s.model_profile_id = v
                .as_str()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
        }
        if let Some(v) = patch.get("providerOverride") {
            s.provider_override = v
                .as_str()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
        }
        if let Some(v) = patch.get("deciderOverride") {
            s.decider_override = v
                .as_str()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
        }
        if let Some(v) = patch.get("confirmTimeoutS").and_then(Value::as_u64) {
            s.confirm_timeout_s = (v as u32).clamp(5, 120);
        }
        if let Some(v) = patch.get("perStepReadback").and_then(Value::as_bool) {
            s.per_step_readback = v;
        }
        if let Some(voice) = patch.get("voice").and_then(Value::as_object) {
            if let Some(x) = voice.get("sttProvider").and_then(Value::as_str) {
                s.voice.stt_provider = x.to_string();
            }
            if let Some(x) = voice.get("sttLanguage").and_then(Value::as_str) {
                s.voice.stt_language = x.to_string();
            }
            if let Some(x) = voice.get("sttBaseUrl").and_then(Value::as_str) {
                s.voice.stt_base_url = x.trim().to_string();
            }
            if let Some(x) = voice.get("voiceLocalOnly").and_then(Value::as_bool) {
                s.voice.voice_local_only = x;
            }
            if let Some(x) = voice.get("whisperLocalUrl").and_then(Value::as_str) {
                s.voice.whisper_local_url = x.to_string();
            }
            if let Some(x) = voice.get("speakReplies").and_then(Value::as_bool) {
                s.voice.speak_replies = x;
            }
            if let Some(x) = voice.get("ttsProvider").and_then(Value::as_str) {
                s.voice.tts_provider = x.trim().to_string();
            }
            if let Some(x) = voice.get("ttsVoice").and_then(Value::as_str) {
                if !x.trim().is_empty() {
                    s.voice.tts_voice = x.trim().to_string();
                }
            }
            if let Some(x) = voice.get("ttsRate").and_then(Value::as_str) {
                if !x.trim().is_empty() {
                    s.voice.tts_rate = x.trim().to_string();
                }
            }
            if let Some(x) = voice.get("talkShortcut").and_then(Value::as_str) {
                s.voice.talk_shortcut = x.to_string();
            }
            if voice.get("clearSttApiKey").and_then(Value::as_bool) == Some(true) {
                if let Ok(mut sec) = self.voice_secrets.lock() {
                    sec.stt_api_key.clear();
                    let _ = sec.save(&self.data_dir.join("pi-dive").join("voice-secrets.json"));
                }
            } else if let Some(x) = voice.get("sttApiKey").and_then(Value::as_str) {
                let trimmed = x.trim();
                if !trimmed.is_empty() {
                    if let Ok(mut sec) = self.voice_secrets.lock() {
                        sec.stt_api_key = trimmed.to_string();
                        let _ = sec.save(&self.data_dir.join("pi-dive").join("voice-secrets.json"));
                    }
                }
            }
        }
        if let Some(live) = patch.get("live").and_then(Value::as_object) {
            if let Some(x) = live.get("provider").and_then(Value::as_str) {
                let trimmed = x.trim();
                if !trimmed.is_empty() {
                    s.live.provider = trimmed.to_string();
                }
            }
            if let Some(x) = live.get("fullDuplex").and_then(Value::as_bool) {
                s.live.full_duplex = x;
            }
            if let Some(x) = live.get("sayhandBrain").and_then(Value::as_bool) {
                s.live.sayhand_brain = x;
            }
            if let Some(x) = live.get("liveVoiceReply").and_then(Value::as_bool) {
                s.live.live_voice_reply = x;
            }
            if let Some(x) = live.get("voiceName").and_then(Value::as_str) {
                let trimmed = x.trim();
                if !trimmed.is_empty() {
                    s.live.voice_name = trimmed.to_string();
                }
            }
            if live.get("clearApiKey").and_then(Value::as_bool) == Some(true) {
                if let Ok(mut sec) = self.voice_secrets.lock() {
                    sec.live_api_key.clear();
                    let _ = sec.save(&self.data_dir.join("pi-dive").join("voice-secrets.json"));
                }
            } else if let Some(x) = live.get("apiKey").and_then(Value::as_str) {
                let trimmed = x.trim();
                if !trimmed.is_empty() {
                    if let Ok(mut sec) = self.voice_secrets.lock() {
                        sec.live_api_key = trimmed.to_string();
                        let _ = sec.save(&self.data_dir.join("pi-dive").join("voice-secrets.json"));
                    }
                }
            }
        }

        let cloned = s.clone();
        self.save_settings_locked(&cloned);
        drop(s);

        if cloned.enabled {
            self.start_monitor_loop();
            self.start_screen_watcher();
        }
        let _ = self.event_tx.send(PiDiveEvent::StateChanged {
            enabled: cloned.enabled,
            mode: cloned.mode,
            visual_state: CompanionVisualState::Idle,
            label: String::new(),
        });
        Ok(cloned)
    }

    pub fn set_enabled(&self, enabled: bool, accepted_services: Option<Vec<String>>) -> Result<PiDiveSettings, String> {
        if enabled {
            if let Some(services) = accepted_services {
                if let Ok(mut c) = self.consent.lock() {
                    c.accept(&services);
                    let _ = c.save(&self.data_dir.join("pi-dive").join("consent.json"));
                }
            }
            let _ = self.backend.ensure_monitor();
            self.start_monitor_loop();
            self.start_screen_watcher();
        } else {
            self.stop_all("用户关闭了 Pi-Dive");
        }
        self.update_settings(json!({ "enabled": enabled }))
    }

    pub fn set_mode(&self, mode: Mode, drive_consent: Option<bool>) -> Result<PiDiveSettings, String> {
        let mut patch = json!({ "mode": mode.as_str() });
        if let Some(dc) = drive_consent {
            patch["allowDriveMode"] = json!(dc);
        }
        self.update_settings(patch)
    }

    /// Start background polling task for OS input hooks (Esc twice kill-switch, user takeover, Ctrl+Space).
    pub fn start_monitor_loop(&self) {
        let should_start = self
            .monitor_loop_started
            .lock()
            .map(|mut g| {
                if *g {
                    false
                } else {
                    *g = true;
                    true
                }
            })
            .unwrap_or(false);
        if !should_start {
            return;
        }
        let _ = self.backend.ensure_monitor();
        let rt = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(50));
                loop {
                    ticker.tick().await;
                    let events = rt.backend.drain_user_events();
                    if events.is_empty() {
                        continue;
                    }
                    let busy = rt
                        .active_cancel
                        .lock()
                        .map(|g| g.is_some())
                        .unwrap_or(false);
                    let waiting_confirm = rt
                        .pending_confirms
                        .lock()
                        .map(|g| !g.is_empty())
                        .unwrap_or(false);
                    let past_grace = rt
                        .active_task_started_at
                        .lock()
                        .ok()
                        .and_then(|g| *g)
                        .is_some_and(|t| t.elapsed() >= Duration::from_millis(1200));
                    let takeover_armed = busy && !waiting_confirm && past_grace;
                    let mode = rt.settings().mode;
                    for ev in events {
                        let decision = rt
                            .arbiter
                            .lock()
                            .map(|mut a| a.observe(ev, takeover_armed && mode != Mode::Background))
                            .unwrap_or(ArbiterDecision::Ignore);
                        match decision {
                            ArbiterDecision::KillAll => {
                                if matches!(ev.kind, crate::safety::UserEventKind::StopPillClicked) {
                                    // Clicking Sayhand's floating top Stop Pill aborts the active task
                                    // without hanging up a full-duplex Live phone call.
                                    let live_active = rt
                                        .live_handle
                                        .lock()
                                        .ok()
                                        .and_then(|g| g.as_ref().map(|h| h.state == "connected" || h.state == "reconnecting"))
                                        .unwrap_or(false);
                                    if live_active {
                                        rt.stop_all_tasks_only("已点击顶部停止按钮，任务已中止");
                                    } else {
                                        rt.stop_all("已点击顶部停止按钮");
                                    }
                                } else {
                                    rt.stop_all("连按两次 Esc 触发紧急急停");
                                }
                            }
                            ArbiterDecision::Interrupt => {
                                if matches!(ev.kind, crate::safety::UserEventKind::KeyDown { escape: true }) {
                                    rt.clear_drawings();
                                }
                                if takeover_armed && matches!(mode, Mode::Drive | Mode::DryRun) {
                                    rt.pause_active_task(
                                        "检测到你操作了键鼠，已暂时让位；处理完后说「继续」可接着刚才的进度做",
                                    );
                                }
                            }
                            ArbiterDecision::TalkStart => {
                                rt.set_visual(CompanionVisualState::Listening, "正在聆听...", None, None);
                                let _ = rt.event_tx.send(PiDiveEvent::TalkHotkey { pressed: true });
                            }
                            ArbiterDecision::TalkStop => {
                                rt.set_visual(CompanionVisualState::Idle, "", None, None);
                                let _ = rt.event_tx.send(PiDiveEvent::TalkHotkey { pressed: false });
                            }
                            ArbiterDecision::Ignore => {}
                        }
                    }
                }
            });
        }
    }

    pub fn diagnose(&self) -> PlatformDiagnostics {
        self.backend.diagnose()
    }

    pub fn status_json(&self) -> Value {
        let s = self.settings();
        let diag = self.backend.diagnose();
        let pending_confirms: Vec<ConfirmRequest> = self
            .pending_confirms
            .lock()
            .map(|g| g.values().map(|p| p.request.clone()).collect())
            .unwrap_or_default();
        let tasks = self.list_tasks();
        let overlay = self.overlay.lock().map(|g| g.clone()).unwrap_or_default();
        let notes = self.app_notes.lock().map(|g| g.clone()).unwrap_or_default();
        let routines: Vec<SavedRoutine> = self
            .routines
            .lock()
            .map(|g| g.routines.values().cloned().collect())
            .unwrap_or_default();
        let (live_state, live_active_model, live_reconnects) = self
            .live_handle
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref()
                    .map(|h| (h.state.clone(), h.active_model.clone(), h.reconnect_count))
            })
            .unwrap_or_else(|| ("stopped".into(), String::new(), 0));
        let live_last_error = self
            .live_last_error
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_default();
        let consent = self.consent.lock().map(|g| g.clone()).unwrap_or_default();
        let running_windows: Vec<String> = {
            let mut seen = std::collections::BTreeSet::new();
            for w in self.backend.list_windows() {
                let stem = w
                    .exe_name
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or(&w.exe_name)
                    .trim_end_matches(".exe")
                    .trim_end_matches(".EXE")
                    .trim();
                if !stem.is_empty() {
                    seen.insert(stem.to_string());
                }
            }
            seen.into_iter().take(40).collect()
        };

        let voice_sec = self.voice_secrets.lock().map(|g| g.clone()).unwrap_or_default();
        let eff_stt_key = voice_sec.effective_stt_key();
        let has_stt_key = eff_stt_key.is_some();
        let stt_key_preview = eff_stt_key
            .as_deref()
            .map(mask_secret_preview)
            .unwrap_or_default();
        let want_openai_live = s.live.provider.starts_with("openai");
        let eff_live_key = voice_sec.effective_live_key(want_openai_live);
        let has_live_key = eff_live_key.is_some();
        let live_key_preview = eff_live_key
            .as_deref()
            .map(mask_secret_preview)
            .unwrap_or_default();
        let has_saved_live_key = !voice_sec.live_api_key.trim().is_empty();

        json!({
            "brand": "pi-dive",
            "supported": diag.native_supported,
            "platform": diag.platform,
            "isElevated": is_current_process_elevated(),
            "enabled": s.enabled,
            "ready": diag.problems.is_empty(),
            "settings": s,
            "voiceInfo": {
                "hasSttApiKey": has_stt_key,
                "sttApiKeyPreview": stt_key_preview,
                "edgeVoices": EDGE_VOICE_PRESETS,
            },
            "liveInfo": {
                "state": live_state,
                "provider": s.live.provider,
                "activeModel": live_active_model,
                "voiceName": s.live.voice_name,
                "voices": GEMINI_LIVE_VOICE_PRESETS,
                "hasApiKey": has_live_key,
                "hasSavedApiKey": has_saved_live_key,
                "apiKeyPreview": live_key_preview,
                "lastError": live_last_error,
                "reconnectCount": live_reconnects,
            },
            "diagnostics": diag,
            "visualState": overlay.state,
            "overlay": overlay,
            "liveState": live_state,
            "pendingConfirmations": pending_confirms,
            "tasks": tasks,
            "appNotes": notes,
            "routines": routines,
            "runningApps": running_windows,
            "consent": consent,
        })
    }

    pub fn list_tasks(&self) -> Vec<TaskRecord> {
        let mut list: Vec<TaskRecord> = self
            .tasks
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();
        list.sort_by(|a, b| b.id.cmp(&a.id));
        list.truncate(30);
        list
    }

    pub fn get_task(&self, id: u64) -> Option<TaskRecord> {
        self.tasks.lock().ok().and_then(|g| g.get(&id).cloned())
    }

    /// Soft-pause the active task when the user clicks/scrolls/types, preserving its full
    /// multi-turn conversation, notes, and history so saying "继续" resumes right where it left off.
    pub fn pause_active_task(&self, reason: &str) {
        self.action_generation.fetch_add(1, Ordering::Relaxed);
        let paused_task_id = if let Ok(mut active_id) = self.active_task_id.lock() {
            let id = active_id.take();
            if id.is_some() {
                if let Ok(mut guard) = self.active_cancel.lock() {
                    if let Some(tok) = guard.take() {
                        tok.cancel();
                    }
                }
            }
            id
        } else {
            None
        };
        self.reject_pending_confirmations(paused_task_id);
        self.backend.release_all_inputs();
        self.backend.set_status_pill(None, false);
        self.backend.dismiss_assistant_pointer();
        if let Ok(mut g) = self.gate.lock() {
            g.held.clear();
        }
        let saved_scratch = self.active_scratch.lock().ok().and_then(|mut g| g.take());
        if let Some(mut sc) = saved_scratch {
            sc.history.push(
                "User took over mouse/keyboard here; task paused. Screen state may have changed when resuming."
                    .into(),
            );
            if let Ok(mut ps) = self.paused_session.lock() {
                *ps = Some(PausedSession {
                    request: sc.request,
                    history: sc.history,
                    scratch_notes: sc.scratch_notes,
                    conversation: sc.conversation,
                    paused_at: Instant::now(),
                });
            }
            if let Ok(mut map) = self.tasks.lock() {
                let now = chrono::Utc::now().timestamp_millis();
                if let Some(t) = map.get_mut(&sc.task_id) {
                    if t.state == "running" {
                        t.state = "paused".into();
                        t.outcome = Some("paused".into());
                        t.summary = Some(reason.to_string());
                        t.updated_at = now;
                        let cloned = t.clone();
                        drop(map);
                        let _ = self.event_tx.send(PiDiveEvent::TaskUpdated { task: cloned });
                    }
                }
            }
        }
        self.set_visual(CompanionVisualState::Paused, reason, None, None);
    }

    /// Emergency stop everything: cancels active planner & live session, denies pending confirmations,
    /// releases all held keys/mouse buttons, resets visual overlay.
    pub fn stop_all(&self, reason: &str) -> Value {
        self.action_generation.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut active_id) = self.active_task_id.lock() {
            *active_id = None;
        }
        self.reject_pending_confirmations(None);
        if let Ok(mut guard) = self.active_cancel.lock() {
            if let Some(tok) = guard.take() {
                tok.cancel();
            }
        }
        if let Ok(mut ps) = self.paused_session.lock() {
            *ps = None;
        }
        if let Ok(mut sc) = self.active_scratch.lock() {
            *sc = None;
        }
        if let Ok(mut ov) = self.active_display_override.lock() {
            *ov = None;
        }
        if let Ok(mut live) = self.live_handle.lock() {
            if let Some(h) = live.take() {
                h.cancel.cancel();
            }
        }
        self.backend.release_all_inputs();
        self.backend.set_status_pill(None, false);
        self.backend.dismiss_assistant_pointer();
        silence_speech();
        if let Ok(mut g) = self.gate.lock() {
            g.held.clear();
        }
        if let Ok(mut a) = self.arbiter.lock() {
            a.kill.reset();
        }
        // Mark running tasks stopped
        if let Ok(mut map) = self.tasks.lock() {
            let now = chrono::Utc::now().timestamp_millis();
            for t in map.values_mut() {
                if t.state == "running" || t.state == "waiting_confirm" || t.state == "queued" {
                    t.state = "stopped".into();
                    t.outcome = Some("stopped".into());
                    t.summary = Some(reason.to_string());
                    t.updated_at = now;
                }
            }
        }
        // Immediately wipe and hide the entire transparent overlay so nothing lingers after stop/disable.
        let cleared_overlay = OverlaySnapshot::default();
        if let Ok(mut ov) = self.overlay.lock() {
            *ov = cleared_overlay.clone();
        }
        self.backend.clear_overlay();
        let _ = self.event_tx.send(PiDiveEvent::DrawUpdated {
            overlay: cleared_overlay,
        });
        let s = self.settings();
        let _ = self.event_tx.send(PiDiveEvent::StateChanged {
            enabled: s.enabled,
            mode: s.mode,
            visual_state: CompanionVisualState::Idle,
            label: String::new(),
        });
        let _ = self.event_tx.send(PiDiveEvent::Killed {
            reason: reason.to_string(),
        });
        json!({ "stopped": true, "reason": reason })
    }

    pub fn resolve_confirmation(&self, confirm_id: &str, approved: bool) -> Result<(), String> {
        let item = self
            .pending_confirms
            .lock()
            .map_err(|_| "confirm lock poisoned")?
            .remove(confirm_id)
            .ok_or_else(|| format!("未找到待确认项 '{confirm_id}'"))?;
        let _ = item.responder.send(approved);
        let _ = self.event_tx.send(PiDiveEvent::ConfirmResolved {
            confirm_id: confirm_id.to_string(),
            approved,
        });
        if let Ok(mut ov) = self.overlay.lock() {
            ov.confirm_banner = None;
            self.backend.update_overlay(&ov);
        }
        Ok(())
    }

    pub fn clear_drawings(&self) {
        if let Ok(mut ov) = self.overlay.lock() {
            ov.shapes.clear();
            ov.answer_card = None;
            ov.confirm_banner = None;
            if ov.state == CompanionVisualState::Paused {
                ov.state = CompanionVisualState::Idle;
                ov.label.clear();
            }
            let cloned = ov.clone();
            drop(ov);
            self.backend.update_overlay(&cloned);
            let _ = self.event_tx.send(PiDiveEvent::DrawUpdated { overlay: cloned });
        }
    }

    fn set_visual(&self, state: CompanionVisualState, label: &str, x: Option<i64>, y: Option<i64>) {
        let mode = self.settings().mode;
        let enabled = self.is_enabled();
        if let Ok(mut ov) = self.overlay.lock() {
            ov.state = state;
            ov.label = label.to_string();
            if x.is_some() {
                ov.target_x = x;
            }
            if y.is_some() {
                ov.target_y = y;
            }
            let cloned = ov.clone();
            drop(ov);
            self.backend.update_overlay(&cloned);
            let _ = self.event_tx.send(PiDiveEvent::StateChanged {
                enabled,
                mode,
                visual_state: state,
                label: label.to_string(),
            });
        }
    }

    fn apply_draw_shape(&self, shape: DrawShape, frame_region: [f64; 4], frame_size: [u32; 2]) {
        if let Ok(mut ov) = self.overlay.lock() {
            ov.frame_region = Some(frame_region);
            ov.frame_size = Some(frame_size);
            match &shape {
                DrawShape::Clear => {
                    ov.shapes.clear();
                    ov.answer_card = None;
                }
                DrawShape::Erase { id } => {
                    ov.shapes.retain(|s| s.id() != Some(id.as_str()));
                }
                DrawShape::Answer { text, .. } => {
                    ov.answer_card = Some(text.clone());
                    ov.shapes.push(shape);
                }
                DrawShape::Point { x, y, label, .. } => {
                    ov.target_x = Some(*x);
                    ov.target_y = Some(*y);
                    if let Some(l) = label {
                        ov.label = l.clone();
                    }
                    ov.shapes.push(shape);
                }
                other => {
                    if let Some(id) = other.id() {
                        ov.shapes.retain(|s| s.id() != Some(id));
                    }
                    ov.shapes.push(shape);
                }
            }
            let cloned = ov.clone();
            drop(ov);
            self.backend.update_overlay(&cloned);
            let _ = self.event_tx.send(PiDiveEvent::DrawUpdated { overlay: cloned });
        }
    }

    fn push_ring_frame(&self, frame: &CapturedFrame) {
        if let Ok(mut ring) = self.frame_ring.lock() {
            ring.push(RingFrame {
                seq: frame.seq,
                t: self.started_at.elapsed().as_secs_f64(),
                width: frame.width,
                height: frame.height,
                changed: frame.changed,
                changed_rect: frame.changed_rect,
                windows: frame.windows_count,
            });
        }
    }

    /// Capture current screen frame + accessibility element table (`pi_dive_observe`).
    pub fn observe(&self) -> Result<(CapturedFrame, ElementTable, Value), String> {
        self.observe_with_max_width(None)
    }

    /// Capture current screen frame with an optional temporary resolution override (e.g. 1920 for `look_closer`).
    pub fn observe_with_max_width(
        &self,
        max_width_override: Option<u32>,
    ) -> Result<(CapturedFrame, ElementTable, Value), String> {
        self.observe_with_options(max_width_override, false)
    }

    /// Capture current screen frame with optional resolution override and optional UIA skip
    /// (authentic Sayhand pure-visual `Drive` mode skips the 350–600ms Windows UIA tree walk!).
    pub fn observe_with_options(
        &self,
        max_width_override: Option<u32>,
        skip_elements: bool,
    ) -> Result<(CapturedFrame, ElementTable, Value), String> {
        let s = self.settings();
        let (scope, binding) = self.resolve_scope(&s)?;
        let seq = self.frame_seq.fetch_add(1, Ordering::SeqCst);
        let eff_width = max_width_override.unwrap_or(s.max_width);
        let frame = self
            .backend
            .capture_frame(&scope, seq, s.hide_password_managers, eff_width)?;
        let elements = if skip_elements {
            ElementTable::default()
        } else {
            self.backend.read_elements(
                binding,
                frame.region,
                [frame.width, frame.height],
                frame.seq,
            )
        };
        self.push_ring_frame(&frame);
        let frontmost = self.backend.frontmost_app();
        if let Ok(mut hist) = self.frame_history.lock() {
            hist.record(
                frame.display_id,
                frame.width,
                frame.height,
                frontmost.as_deref().unwrap_or(""),
                &frame.jpeg_bytes,
            );
        }
        if let Ok(mut g) = self.last_frame.lock() {
            *g = Some(frame.clone());
        }
        if let Ok(mut g) = self.last_elements.lock() {
            *g = Some(elements.clone());
        }
        if let Ok(mut g) = self.last_frame_at.lock() {
            *g = Some(Instant::now());
        }
        let meta = json!({
            "frame_seq": frame.seq,
            "width": frame.width,
            "height": frame.height,
            "display": frame.display_id,
            "mode": s.mode.as_str(),
            "platform": self.backend.platform().as_str(),
            "changed": frame.changed,
            "changed_rect": frame.changed_rect,
            "frontmost_app": frontmost,
            "private_app": s.private_app,
            "element_count": elements.elements.len(),
            "password_windows_masked": frame.password_windows_masked,
            "tasks": self.list_tasks(),
            "jpeg": BASE64_STD.encode(&frame.jpeg_bytes),
        });
        Ok((frame, elements, meta))
    }

    fn resolve_scope(&self, s: &PiDiveSettings) -> Result<(CaptureScope, Option<TargetBinding>), String> {
        let displays = self.backend.displays();
        let display_count = displays.len().max(1) as u32;
        let display_id = self
            .active_display_override
            .lock()
            .ok()
            .and_then(|g| *g)
            .filter(|&id| id >= 1 && id <= display_count)
            .unwrap_or_else(|| self.backend.active_display_id().clamp(1, display_count));

        if let Some(ref app_name) = s.private_app {
            let (binding, resolved_name) = self
                .backend
                .find_or_open_target_binding(app_name, s.mode)?;
            Ok((
                CaptureScope::Private {
                    display: display_id,
                    binding,
                    name: resolved_name,
                },
                Some(binding),
            ))
        } else {
            Ok((CaptureScope::FullScreen { display: display_id }, None))
        }
    }

    /// Resolve which planner model to use: explicit arg > settings override > Pi-Wm active model > saved Gemini Vision > Demo.
    pub fn resolve_provider(
        &self,
        explicit_spec: Option<&str>,
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
    ) -> Result<ResolvedProvider, String> {
        let saved_gemini = self.current_live_api_key(false);
        if let Some(spec) = explicit_spec.filter(|s| !s.trim().is_empty()) {
            return ResolvedProvider::from_spec_with_gemini_key(spec, saved_gemini);
        }
        let s = self.settings();
        if let Some(ref spec) = s.provider_override {
            if !spec.trim().is_empty() {
                return ResolvedProvider::from_spec_with_gemini_key(spec, saved_gemini);
            }
        }
        if let Some((profile, key, auth)) = wuming_model {
            if profile.provider != wuming_protocol::ProviderKind::Demo {
                return Ok(ResolvedProvider::from_wuming_profile(profile, key, auth));
            }
        }
        if let Some(gkey) = saved_gemini {
            if let Ok(gp) = ResolvedProvider::from_spec_with_gemini_key("gemini:auto", Some(gkey)) {
                return Ok(gp);
            }
        }
        Ok(ResolvedProvider::demo())
    }

    fn gemini_fallback_provider(&self) -> Option<ResolvedProvider> {
        let gkey = self.current_live_api_key(false)?;
        ResolvedProvider::from_spec_with_gemini_key("gemini:auto", Some(gkey)).ok()
    }

    /// Execute a batch of validated Pi-Dive command lines (`pi_dive_act`, max 12 lines).
    pub async fn act_lines(&self, lines: &[String], mode_override: Option<Mode>) -> Result<Vec<String>, String> {
        self.act_lines_with_context(lines, mode_override, None).await
    }

    /// Execute validated Pi-Dive command lines. Skips expensive full-screen capture & UIA tree walks
    /// when none of the commands need `#N` elements or fresh pixels (making keyboard/open/wait/scroll 10-20x faster!).
    async fn act_lines_with_context(
        &self,
        lines: &[String],
        mode_override: Option<Mode>,
        cached: Option<(CapturedFrame, ElementTable)>,
    ) -> Result<Vec<String>, String> {
        let s = self.settings();
        if !s.enabled && mode_override != Some(Mode::DryRun) && mode_override != Some(Mode::Guide) {
            return Err("Pi-Dive 尚未开启，请在设置中开启 Pi-Dive 后重试".into());
        }
        if lines.is_empty() {
            return Ok(Vec::new());
        }
        if lines.len() > MAX_ACT_LINES {
            return Err(format!(
                "单次 act 最多允许 {MAX_ACT_LINES} 条指令，当前传入 {} 条，已整批拒绝",
                lines.len()
            ));
        }
        let mode = mode_override.unwrap_or(s.mode);
        if mode == Mode::Drive && !s.allow_drive_mode {
            return Err("驾驶模式（Drive）未获得授权，已拒绝执行".into());
        }

        let needs_fresh_observe = lines.iter().any(|l| {
            let trimmed = l.trim().to_ascii_lowercase();
            l.contains('#')
                || (trimmed.starts_with("press ") && l.contains('"'))
                || trimmed.starts_with("copy ")
                || trimmed.starts_with("inspect ")
                || trimmed.starts_with("look_closer")
                || trimmed.starts_with("el_")
        });

        let expected_generation = self.action_generation.load(Ordering::Acquire);
        let (frame, mut elements) = if let Some(pair) = cached {
            pair
        } else if !needs_fresh_observe {
            self.lightweight_frame_and_elements(&s)
        } else {
            let (f, e, _) = self.observe()?;
            (f, e)
        };
        let (_, binding) = self.resolve_scope(&s)?;
        let seen_layers = elements.open_layers();
        let act_cancel = CancellationToken::new();
        let mut results = Vec::new();
        let mut cmd_idx = 0usize;
        for line in lines {
            for seg in crate::commands::split_glued_commands(line) {
                let Some(parsed) = parse_line(
                    &seg,
                    frame.width as i64,
                    frame.height as i64,
                    CoordinateSpace::Pixels,
                    Some(&elements),
                    cmd_idx,
                ) else {
                    continue;
                };
                cmd_idx += 1;
                match parsed {
                    Parsed::Rejected(rej) => {
                        results.push(format!("{} (rejected: {})", rej.raw, rej.reason));
                        return Ok(results);
                    }
                    Parsed::Command(cmd) => {
                        let exec_cmd = if cmd.verb == "el_named" {
                            match self
                                .resolve_named_press(
                                    &cmd,
                                    binding,
                                    &frame,
                                    &mut elements,
                                    &seen_layers,
                                    &act_cancel,
                                )
                                .await
                            {
                                Ok(n) => {
                                    let mut m = serde_json::Map::new();
                                    m.insert("n".into(), json!(n));
                                    Command {
                                        verb: "el_press".into(),
                                        args: m,
                                        raw: cmd.raw.clone(),
                                        index: cmd.index,
                                        source: cmd.source.clone(),
                                        draw: None,
                                    }
                                }
                                Err(why) => {
                                    results.push(format!("error: {why}"));
                                    return Ok(results);
                                }
                            }
                        } else {
                            cmd
                        };
                        let res = self
                            .dispatch_single_command(
                                &exec_cmd,
                                mode,
                                binding,
                                &frame,
                                &elements,
                                0,
                                0,
                                expected_generation,
                            )
                            .await;
                        let failed = res.starts_with("denied") || res.starts_with("error");
                        results.push(res);
                        if failed {
                            return Ok(results);
                        }
                    }
                }
            }
        }
        Ok(results)
    }

    /// Return cached frame metadata (0ms, zero screenshot, zero UIA walk) or synthetic display geometry
    /// so pure keyboard/open/wait/direct-pixel commands execute immediately without a ~300ms observe stall.
    fn lightweight_frame_and_elements(&self, s: &PiDiveSettings) -> (CapturedFrame, ElementTable) {
        if let Some(f) = self.last_frame.lock().ok().and_then(|g| g.clone()) {
            let e = self
                .last_elements
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_default();
            return (f, e);
        }
        let displays = self.backend.displays();
        let active_id = self.backend.active_display_id();
        let disp = displays
            .iter()
            .find(|d| d.id == active_id)
            .or_else(|| displays.first())
            .cloned()
            .unwrap_or(DisplayInfo {
                id: 1,
                width_pt: 1920.0,
                height_pt: 1080.0,
                scale: 1.0,
                origin: [0.0, 0.0],
            });
        let raw_w = disp.width_pt.max(1.0);
        let raw_h = disp.height_pt.max(1.0);
        let max_w = s.max_width.max(320) as f64;
        let (fw, fh) = if raw_w > max_w {
            let scale = max_w / raw_w;
            (max_w.round() as u32, (raw_h * scale).round().max(1.0) as u32)
        } else {
            (raw_w.round() as u32, raw_h.round() as u32)
        };
        let frame = CapturedFrame {
            jpeg_bytes: Vec::new(),
            width: fw,
            height: fh,
            scale: disp.scale,
            region: [disp.origin[0], disp.origin[1], raw_w, raw_h],
            display_id: disp.id,
            seq: self.frame_seq.load(Ordering::SeqCst),
            captured_at: self.started_at.elapsed().as_secs_f64(),
            changed: false,
            changed_rect: None,
            password_windows_masked: 0,
            windows_count: None,
        };
        (frame, ElementTable::default())
    }

    /// Ask the fast decision model typed questions about the current screen (`pi_dive_decide`).
    pub async fn decide(
        &self,
        questions: &[DecisionQuestion],
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
    ) -> Result<Vec<DecisionAnswer>, String> {
        let (frame, _, _) = self.observe()?;
        let b64 = BASE64_STD.encode(&frame.jpeg_bytes);
        let s = self.settings();
        let saved_gemini = self.current_live_api_key(false);
        if let Some(ref spec) = s.decider_override {
            if !spec.eq_ignore_ascii_case("local") {
                if spec.to_ascii_lowercase().starts_with("gemini:") {
                    if let Some(ref gkey) = saved_gemini {
                        if let Ok(ans) = decide_with_gemini_key(gkey, questions, Some(&b64)).await {
                            return Ok(ans);
                        }
                    }
                }
                if let Ok(prov) =
                    ResolvedProvider::from_spec_with_gemini_key(spec, saved_gemini.clone())
                {
                    if let Some(profile) = prov.profile {
                        let dec = ModelDecider {
                            ai: &self.ai,
                            model: profile,
                            api_key: prov.api_key,
                            official_auth: prov.official_auth,
                        };
                        return dec.decide(questions, Some(&b64)).await;
                    }
                }
            }
        }
        if let Some((profile, key, auth)) = wuming_model {
            if profile.provider != wuming_protocol::ProviderKind::Demo {
                let dec = ModelDecider {
                    ai: &self.ai,
                    model: profile,
                    api_key: key,
                    official_auth: auth,
                };
                return dec.decide(questions, Some(&b64)).await;
            }
        }
        if let Some(ref gkey) = saved_gemini {
            if let Ok(ans) = decide_with_gemini_key(gkey, questions, Some(&b64)).await {
                return Ok(ans);
            }
        }
        Ok(LocalDecider.answer_questions(questions))
    }

    /// Start background change-gated screen stream (Freefall parity):
    /// monitors the display at low cadence while enabled and refreshes the hot frame cache
    /// only when visible pixels change by >= 1.5%, cutting first-turn task capture latency to <1ms.
    pub fn start_screen_watcher(&self) {
        let should_start = self
            .screen_watcher_started
            .lock()
            .map(|mut g| {
                if *g {
                    false
                } else {
                    *g = true;
                    true
                }
            })
            .unwrap_or(false);
        if !should_start {
            return;
        }
        let rt = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(1200));
                let mut last_refresh = Instant::now() - Duration::from_secs(10);
                loop {
                    ticker.tick().await;
                    if !rt.is_enabled() {
                        continue;
                    }
                    let busy = rt
                        .active_cancel
                        .lock()
                        .map(|g| g.is_some())
                        .unwrap_or(false);
                    if busy {
                        continue;
                    }
                    let rt_cap = rt.clone();
                    let cap_res = tokio::task::spawn_blocking(move || {
                        let s = rt_cap.settings();
                        let (scope, binding) = rt_cap.resolve_scope(&s)?;
                        let seq = rt_cap.frame_seq.fetch_add(1, Ordering::SeqCst);
                        let cap_w = if s.mode == Mode::Drive && s.private_app.is_none() {
                            s.max_width.clamp(640, 1088)
                        } else {
                            s.max_width
                        };
                        let frame = rt_cap.backend.capture_frame(
                            &scope,
                            seq,
                            s.hide_password_managers,
                            cap_w,
                        )?;
                        // Idle watcher captures pixels ONLY (no background COM UIA walk fighting Chrome/Edge!).
                        // Cached-property UIA runs on demand in <50ms when a task actually executes.
                        Ok::<(CapturedFrame, Option<TargetBinding>, bool), String>((
                            frame,
                            binding,
                            true,
                        ))
                    })
                    .await;

                    if let Ok(Ok((frame, binding, pure_visual))) = cap_res {
                        rt.push_ring_frame(&frame);
                        if frame.changed || last_refresh.elapsed() >= Duration::from_secs(5) {
                            let elements = if pure_visual {
                                Some(ElementTable::default())
                            } else {
                                let rt_ax = rt.clone();
                                let reg = frame.region;
                                let sz = [frame.width, frame.height];
                                let seq = frame.seq;
                                tokio::task::spawn_blocking(move || {
                                    rt_ax.backend.read_elements(binding, reg, sz, seq)
                                })
                                .await
                                .ok()
                            };
                            if let Some(el) = elements {
                                if let Ok(mut g) = rt.last_frame.lock() {
                                    *g = Some(frame);
                                }
                                if let Ok(mut g) = rt.last_elements.lock() {
                                    *g = Some(el);
                                }
                                if let Ok(mut g) = rt.last_frame_at.lock() {
                                    *g = Some(Instant::now());
                                }
                                last_refresh = Instant::now();
                            }
                        }
                    }
                }
            });
        }
    }

    /// Return hot change-gated cached frame (<1ms) if fresher than 1800ms, otherwise capture live.
    pub fn observe_fast(&self) -> Result<(CapturedFrame, ElementTable), String> {
        let s = self.settings();
        self.observe_fast_with_options(s.max_width, false)
    }

    /// Sayhand adaptive-resolution fast capture: reuses hot cache only when its resolution fits
    /// `max_width` and skips Windows UIA tree walk in pure-visual Drive mode (0–15ms instead of 560ms!).
    pub fn observe_fast_with_options(
        &self,
        max_width: u32,
        skip_elements: bool,
    ) -> Result<(CapturedFrame, ElementTable), String> {
        let fresh = self
            .last_frame_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|ts| ts.elapsed() <= Duration::from_millis(1800));
        if fresh {
            let f = self.last_frame.lock().ok().and_then(|g| g.clone());
            let e = self.last_elements.lock().ok().and_then(|g| g.clone());
            if let (Some(frame), Some(elements)) = (f, e) {
                let want_sharp = max_width >= 1500;
                let size_fits = if want_sharp {
                    frame.width >= 1400 || frame.width >= frame.region[2].round() as u32
                } else {
                    frame.width <= max_width + 48
                };
                let elems_ok = skip_elements || !elements.elements.is_empty();
                if size_fits && elems_ok {
                    return Ok((
                        frame,
                        if skip_elements {
                            ElementTable::default()
                        } else {
                            elements
                        },
                    ));
                }
            }
        }
        let (frame, elements, _) = self.observe_with_options(Some(max_width), skip_elements)?;
        Ok((frame, elements))
    }

    /// Pointer lane: locate a target description from Accessibility tree first,
    /// then fall back to a single-shot vision grounding call (`pi_dive_point`).
    pub async fn point_instruction(&self, instruction: &str) -> Result<Vec<String>, String> {
        self.point_instruction_with_model(instruction, None).await
    }

    pub async fn point_instruction_with_model(
        &self,
        instruction: &str,
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
    ) -> Result<Vec<String>, String> {
        let (frame, elements) = self.observe_fast()?;
        // Stage 1: Direct UIA fuzzy match (0ms)
        if let Some((n, _)) = elements.find_by_description(instruction) {
            return self
                .act_lines_with_context(&[format!("press #{n}")], None, Some((frame, elements)))
                .await;
        }
        let provider = self.resolve_provider(None, wuming_model)?;
        // Stage 2: Freefall `ax+choice` — text-only Decider picks from numbered UIA rows (~300ms)
        if !elements.elements.is_empty() {
            if let Some(ref profile) = provider.profile {
                if profile.provider != wuming_protocol::ProviderKind::Demo {
                    let dec = ModelDecider {
                        ai: &self.ai,
                        model: profile.clone(),
                        api_key: provider.api_key.clone(),
                        official_auth: provider.official_auth.clone(),
                    };
                    if let Some((n, _)) = dec.choose_element(instruction, &elements, 40).await {
                        return self
                            .act_lines_with_context(
                                &[format!("press #{n}")],
                                None,
                                Some((frame, elements)),
                            )
                            .await;
                    }
                }
            }
        }
        // Stage 3: Fast Gemini Flash Vision Grounder (~0.5s) when a Gemini key is saved
        if let Some(gkey) = self.current_live_api_key(false) {
            if let Ok(Some((x, y))) = ground_target_with_gemini(
                &gkey,
                instruction,
                &frame.jpeg_bytes,
                frame.width as i64,
                frame.height as i64,
            )
            .await
            {
                return self
                    .act_lines_with_context(
                        &[format!("click {x} {y}")],
                        None,
                        Some((frame, elements)),
                    )
                    .await;
            }
        }
        // Stage 4: Active vision model visual grounding fallback
        if let Some(mut profile) = provider.profile {
            if profile.provider != wuming_protocol::ProviderKind::Demo {
                profile.max_output_tokens = profile.max_output_tokens.min(64).max(32);
                let b64 = BASE64_STD.encode(&frame.jpeg_bytes);
                let req = wuming_ai::CompletionRequest {
                    model: profile,
                    api_key: provider.api_key,
                    official_auth: provider.official_auth,
                    system_prompt: "You are a precise UI visual grounding pointer. Reply ONLY with two space-separated integers `X Y` for the pixel center of the requested target, or `NONE` if not visible.".into(),
                    messages: vec![wuming_ai::ChatMessage::UserWithImages {
                        content: format!(
                            "Screenshot size: {}x{} pixels. Find the exact center pixel of: {}",
                            frame.width, frame.height, instruction
                        ),
                        images: vec![wuming_ai::ImageAttachment::with_caption_and_detail(
                            "image/jpeg",
                            b64,
                            format!("Current screen ({}x{} pixels):", frame.width, frame.height),
                            "high",
                        )],
                    }],
                    tools: Vec::new(),
                    thinking_level: wuming_protocol::ThinkingLevel::Off,
                    temperature: Some(0.0),
                    session_id: None,
                };
                let (tx, _rx) = mpsc::unbounded_channel();
                if let Ok(Ok(resp)) = tokio::time::timeout(
                    Duration::from_secs(10),
                    self.ai
                        .complete_stream(&req, tx, CancellationToken::new()),
                )
                .await
                {
                    let nums: Vec<i64> = resp
                        .text
                        .split(|c: char| !c.is_ascii_digit())
                        .filter(|s| !s.is_empty())
                        .filter_map(|s| s.parse::<i64>().ok())
                        .collect();
                    if nums.len() >= 2 {
                        let (x, y) = (nums[0], nums[1]);
                        if x >= 0 && y >= 0 && x <= frame.width as i64 && y <= frame.height as i64 {
                            return self
                                .act_lines_with_context(
                                    &[format!("click {x} {y}")],
                                    None,
                                    Some((frame, elements)),
                                )
                                .await;
                        }
                    }
                }
            }
        }
        Err(format!("未能从控件树或视觉定位中找到 '{instruction}'，请尝试更具体的目标描述"))
    }

    /// Launch a full Pi-Dive task (instant local command -> saved routine -> Sayhand streaming multi-turn Vision Brain).
    pub async fn start_task(
        &self,
        text: String,
        mode_override: Option<Mode>,
        provider_spec: Option<String>,
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
    ) -> Result<TaskRecord, String> {
        self.start_task_with_think(text, mode_override, provider_spec, wuming_model, false)
            .await
    }

    pub async fn start_task_with_think(
        &self,
        text: String,
        mode_override: Option<Mode>,
        provider_spec: Option<String>,
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
        think_first: bool,
    ) -> Result<TaskRecord, String> {
        let req_text = text.trim().to_string();
        if req_text.is_empty() {
            return Err("指令内容不能为空".into());
        }
        if is_spoken_stop(&req_text) || sayhand_phrases::is_stop(&req_text) {
            self.stop_all("收到停止指令");
            return Err("已停止全部正在运行的任务".into());
        }

        let s = self.settings();
        let mode = mode_override.unwrap_or(s.mode);
        if !s.enabled && mode != Mode::DryRun && mode != Mode::Guide {
            return Err("Pi-Dive 尚未开启；试跑（dry-run）和向导（guide）可直接体验，实际操控请先在设置中开启 Pi-Dive".into());
        }
        if mode == Mode::Drive && !s.allow_drive_mode {
            return Err("当前未授权驾驶模式（Drive），请先开启「允许接管鼠标键盘」".into());
        }

        let backup_wuming_provider = wuming_model
            .as_ref()
            .filter(|(p, _, _)| p.provider != wuming_protocol::ProviderKind::Demo)
            .map(|(p, k, a)| ResolvedProvider::from_wuming_profile(p.clone(), k.clone(), a.clone()));
        let provider = self.resolve_provider(provider_spec.as_deref(), wuming_model)?;
        let task_id = self.next_task_id.fetch_add(1, Ordering::SeqCst);
        let now = chrono::Utc::now().timestamp_millis();
        let record = TaskRecord {
            id: task_id,
            text: req_text.clone(),
            mode,
            state: "running".into(),
            outcome: None,
            summary: None,
            notes: Vec::new(),
            steps: Vec::new(),
            answer: None,
            routine_candidate: None,
            created_at: now,
            updated_at: now,
        };
        if let Ok(mut map) = self.tasks.lock() {
            let now = chrono::Utc::now().timestamp_millis();
            for old in map.values_mut() {
                if matches!(old.state.as_str(), "running" | "waiting_confirm" | "queued") {
                    old.state = "superseded".into();
                    old.outcome = Some("superseded".into());
                    old.summary = Some("被新的任务接替".into());
                    old.updated_at = now;
                }
            }
            map.insert(task_id, record.clone());
        }
        let _ = self.event_tx.send(PiDiveEvent::TaskUpdated { task: record.clone() });

        let task_generation = self
            .action_generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        self.reject_pending_confirmations(None);
        if let Ok(mut active_id) = self.active_task_id.lock() {
            *active_id = Some(task_id);
        }
        let cancel = CancellationToken::new();
        if let Ok(mut guard) = self.active_cancel.lock() {
            if let Some(prev) = guard.replace(cancel.clone()) {
                prev.cancel();
            }
        }
        if let Ok(mut started) = self.active_task_started_at.lock() {
            *started = Some(Instant::now());
        }

        let rt = self.clone();
        tokio::spawn(async move {
            rt.execute_task_loop(
                task_id,
                req_text,
                mode,
                provider,
                backup_wuming_provider,
                think_first,
                cancel,
                task_generation,
            )
            .await;
        });

        Ok(record)
    }

    async fn wait_for_screen_settle(
        &self,
        since_t: f64,
        act_instant: Instant,
        churn: &[[i64; 4]],
        any_opened: bool,
        capture_width: u32,
        skip_elements: bool,
        cancel: &CancellationToken,
    ) -> (bool, Option<(CapturedFrame, ElementTable)>) {
        // Fast path: Sayhand continuous 20 FPS DXGI FrameStore tile-aware settle!
        // Ignores playing videos, animated wallpapers, and blinking carets, and exits in ~180ms
        // as soon as the UI genuinely reacts and settles.
        if let Some(store) = self.backend.background_frame_store() {
            if store.latest().is_some() {
                let s_cfg = if any_opened {
                    SayhandSettle::patient()
                } else {
                    SayhandSettle::default()
                };
                let cancel_flag = cancel.clone();
                let st_bg = store.clone();
                let reacted = tokio::task::spawn_blocking(move || {
                    st_bg.settle(act_instant, s_cfg, || cancel_flag.is_cancelled())
                })
                .await
                .unwrap_or(false);
                if cancel.is_cancelled() {
                    return (false, None);
                }
                let rt_obs = self.clone();
                let fresh = tokio::task::spawn_blocking(move || {
                    rt_obs.observe_with_options(Some(capture_width), skip_elements)
                })
                .await
                .ok()
                .and_then(Result::ok)
                .map(|(f, e, _)| (f, e));
                return (reacted, fresh);
            }
        }

        let react_s = if any_opened { 1.8 } else { DEFAULT_REACT_S };
        let cap_s = react_s + SETTLE_EXTRA_S;
        let mut latest: Option<(CapturedFrame, ElementTable)> = None;
        let mut saw_real_change = false;

        // Initial brief reaction pause so the target app processes the posted input before our first poll.
        let initial_ms = if any_opened { 380 } else { 180 };
        tokio::select! {
            _ = cancel.cancelled() => return (false, None),
            _ = tokio::time::sleep(Duration::from_millis(initial_ms)) => {}
        }

        loop {
            if cancel.is_cancelled() {
                break;
            }
            let rt_obs = self.clone();
            if let Ok(Ok((f, e, _))) = tokio::task::spawn_blocking(move || {
                rt_obs.observe_with_options(Some(capture_width), skip_elements)
            })
            .await
            {
                latest = Some((f, e));
            }
            let now = self.started_at.elapsed().as_secs_f64();
            let frames = self
                .frame_ring
                .lock()
                .map(|r| r.all())
                .unwrap_or_default();
            if !real_changes(&frames, since_t, churn).is_empty() {
                saw_real_change = true;
            }
            let table_ref = latest.as_ref().map(|(_, e)| e);
            let decision = evaluate_settle(&frames, since_t, now, churn, table_ref, QUIET_S);

            if saw_real_change {
                if decision == SettleDecision::Settled || now >= since_t + cap_s {
                    break;
                }
            } else if now >= since_t + react_s {
                break;
            }

            let wait_ms = match decision {
                SettleDecision::Changing { until } => {
                    (((until - now).max(0.12) * 1000.0) as u64).min(240)
                }
                SettleDecision::Loading | SettleDecision::Opening => 220,
                SettleDecision::Settled => 180,
            };
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
            }
        }
        (saw_real_change, latest)
    }

    async fn verify_done_visually(
        &self,
        provider: &ResolvedProvider,
        task: &str,
        summary: &str,
        frame: &CapturedFrame,
    ) -> Option<(bool, f64, String)> {
        let s = self.settings();
        let b64 = BASE64_STD.encode(&frame.jpeg_bytes);

        if let Some(ref spec) = s.decider_override {
            if !spec.eq_ignore_ascii_case("local") {
                if let Ok(prov) = ResolvedProvider::from_spec(spec) {
                    if let Some(profile) = prov.profile {
                        if profile.provider != wuming_protocol::ProviderKind::Demo {
                            let dec = ModelDecider {
                                ai: &self.ai,
                                model: profile,
                                api_key: prov.api_key,
                                official_auth: prov.official_auth,
                            };
                            return Some(dec.check_step_done(task, summary, &b64).await);
                        }
                    }
                }
            }
        }

        let profile = provider.profile.clone()?;
        if profile.provider == wuming_protocol::ProviderKind::Demo {
            return None;
        }
        let dec = ModelDecider {
            ai: &self.ai,
            model: profile,
            api_key: provider.api_key.clone(),
            official_auth: provider.official_auth.clone(),
        };
        Some(dec.check_step_done(task, summary, &b64).await)
    }

    /// Wait patiently for a loading/installing screen to finish changing and settle (used by `wait screen`).
    async fn wait_for_screen_long(
        &self,
        since_t: f64,
        churn: &[[i64; 4]],
        cancel: &CancellationToken,
    ) -> (bool, Option<(CapturedFrame, ElementTable)>) {
        let max_wait_s = 25.0;
        let mut latest: Option<(CapturedFrame, ElementTable)> = None;
        let mut saw_real_change = false;
        let start = Instant::now();

        while start.elapsed().as_secs_f64() < max_wait_s {
            if cancel.is_cancelled() {
                return (false, None);
            }
            tokio::select! {
                _ = cancel.cancelled() => return (false, None),
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            let rt_obs = self.clone();
            if let Ok(Ok((f, e, _))) = tokio::task::spawn_blocking(move || rt_obs.observe()).await {
                latest = Some((f, e));
            }
            let now = self.started_at.elapsed().as_secs_f64();
            let frames = self
                .frame_ring
                .lock()
                .map(|r| r.all())
                .unwrap_or_default();
            if !real_changes(&frames, since_t, churn).is_empty() {
                saw_real_change = true;
            }
            let table_ref = latest.as_ref().map(|(_, e)| e);
            let decision = evaluate_settle(&frames, since_t, now, churn, table_ref, 0.55);
            if saw_real_change && decision == SettleDecision::Settled {
                break;
            }
        }
        (saw_real_change, latest)
    }

    fn format_earlier_tasks(&self) -> Option<String> {
        let guard = self.past_tasks.lock().ok()?;
        let now = Instant::now();
        let valid: Vec<&PastTaskSummary> = guard
            .iter()
            .filter(|p| now.saturating_duration_since(p.finished_at) < Duration::from_secs(7200))
            .collect();
        if valid.is_empty() {
            return None;
        }
        let mut lines = vec![
            "Earlier tasks in this session (newest last; helpful for follow-up requests):".to_string(),
        ];
        for p in valid {
            let ago = now.saturating_duration_since(p.finished_at).as_secs();
            lines.push(format!("- ({ago}s ago) Goal: {} [{}]", p.request, p.ending));
            for n in p.notes.iter().rev().take(3).rev() {
                lines.push(format!("    note: {n}"));
            }
            for st in p.recent_steps.iter().rev().take(3).rev() {
                lines.push(format!("    step: {st}"));
            }
        }
        Some(lines.join("\n"))
    }

    fn record_past_task(
        &self,
        request: &str,
        notes: &[String],
        history: &[String],
        ending: &str,
    ) {
        if request.trim().is_empty() {
            return;
        }
        if let Ok(mut guard) = self.past_tasks.lock() {
            guard.push_back(PastTaskSummary {
                request: request.chars().take(160).collect(),
                notes: notes.iter().rev().take(6).rev().cloned().collect(),
                recent_steps: history.iter().rev().take(6).rev().cloned().collect(),
                ending: ending.to_string(),
                finished_at: Instant::now(),
            });
            while guard.len() > 5 {
                guard.pop_front();
            }
        }
    }

    fn reject_pending_confirmations(&self, task_filter: Option<u64>) {
        let drained = if let Ok(mut pending) = self.pending_confirms.lock() {
            let ids: Vec<String> = pending
                .iter()
                .filter(|(_, item)| task_filter.is_none_or(|id| item.task_id == id))
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| pending.remove(&id).map(|item| (id, item)))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        for (confirm_id, item) in drained {
            let _ = item.responder.send(false);
            let _ = self.event_tx.send(PiDiveEvent::ConfirmResolved {
                confirm_id,
                approved: false,
            });
        }
    }

    fn generation_is_current(&self, expected: u64) -> bool {
        action_generation_matches(self.action_generation.load(Ordering::Acquire), expected)
    }

    fn sync_active_scratch(
        &self,
        task_id: u64,
        request: &str,
        history: &[String],
        scratch_notes: &[String],
        conversation: &[ChatMessage],
    ) {
        if let Ok(mut sc) = self.active_scratch.lock() {
            *sc = Some(ActiveTaskScratch {
                task_id,
                request: request.to_string(),
                history: history.to_vec(),
                scratch_notes: scratch_notes.to_vec(),
                conversation: conversation.to_vec(),
            });
        }
    }

    async fn request_user_confirmation(
        &self,
        cmd: &Command,
        reason: String,
        risk: f64,
        frame: &CapturedFrame,
        hit: Option<&AxElement>,
        task_id: u64,
        expected_generation: u64,
    ) -> bool {
        let confirm_id = uuid::Uuid::new_v4().to_string();
        let timeout_s = self.settings().confirm_timeout_s.max(5);
        let target = hit.map(|el| {
            let (cx, cy) = el.center();
            crate::protocol::Target {
                x: cx as f64,
                y: cy as f64,
                display: Some(frame.display_id),
            }
        });
        let req = ConfirmRequest {
            confirm_id: confirm_id.clone(),
            cmd_id: format!("cmd-{task_id}-{}", cmd.index),
            line: if matches!(cmd.verb.as_str(), "type" | "el_type") {
                typed_summary(cmd.str_arg("text").unwrap_or(""), &reason)
            } else {
                cmd.raw.clone()
            },
            reason: reason.clone(),
            risk,
            timeout_s,
            target,
        };

        let (tx, rx) = oneshot::channel::<bool>();
        if let Ok(mut map) = self.pending_confirms.lock() {
            map.insert(
                confirm_id.clone(),
                PendingConfirm {
                    task_id,
                    request: req.clone(),
                    responder: tx,
                },
            );
        }
        if let Ok(mut ov) = self.overlay.lock() {
            ov.state = CompanionVisualState::Paused;
            ov.confirm_banner = Some(format!(
                "高危操作等待确认 ({timeout_s}s): {} — {}",
                req.line, req.reason
            ));
            self.backend.update_overlay(&ov);
        }
        self.set_task_state(task_id, "waiting_confirm");
        let _ = self.event_tx.send(PiDiveEvent::ConfirmRequested { request: req });

        let approved = match tokio::time::timeout(Duration::from_secs(timeout_s as u64), rx).await {
            Ok(Ok(true)) => true,
            _ => false,
        };
        if let Ok(mut map) = self.pending_confirms.lock() {
            map.remove(&confirm_id);
        }
        if let Ok(mut ov) = self.overlay.lock() {
            if self
                .active_task_id
                .lock()
                .ok()
                .is_some_and(|g| *g == Some(task_id))
            {
                ov.confirm_banner = None;
                self.backend.update_overlay(&ov);
            }
        }
        let still_current = self.generation_is_current(expected_generation);
        if approved && still_current {
            self.set_task_state(task_id, "running");
        }
        approved && still_current
    }

    /// Poll live accessibility controls for `press "Name"` / `press role "Name"` (Freefall `_resolve_named` parity).
    async fn resolve_named_press(
        &self,
        cmd: &Command,
        binding: Option<TargetBinding>,
        frame: &CapturedFrame,
        elements: &mut ElementTable,
        seen_layers: &BTreeSet<String>,
        cancel: &CancellationToken,
    ) -> Result<u32, String> {
        let name = cmd.str_arg("name").unwrap_or("");
        let role = cmd.str_arg("role");
        let start = Instant::now();
        let mut res = named_press::resolve(Some(elements), name, role, Some(seen_layers));
        if let Some(n) = res.n {
            return Ok(n);
        }

        loop {
            if cancel.is_cancelled() {
                return Err("cancelled".into());
            }
            let elapsed = start.elapsed().as_secs_f64();
            let limit = match res.kind {
                named_press::ResolveKind::Missing | named_press::ResolveKind::Disabled => {
                    named_press::NAMED_WAIT_S
                }
                _ => named_press::NAMED_SEEN_S,
            };
            if elapsed >= limit {
                return Err(named_press::refusal(&cmd.raw, &res, elapsed));
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err("cancelled".into()),
                _ = tokio::time::sleep(Duration::from_millis(160)) => {}
            }
            let rt_ax = self.clone();
            let reg = frame.region;
            let sz = [frame.width, frame.height];
            let seq = frame.seq;
            if let Ok(fresh) = tokio::task::spawn_blocking(move || {
                rt_ax.backend.read_elements(binding, reg, sz, seq)
            })
            .await
            {
                *elements = fresh;
            }
            res = named_press::resolve(Some(elements), name, role, Some(seen_layers));
            if let Some(n) = res.n {
                let quiet_ms = if res.by_start {
                    (named_press::RESULTS_QUIET_S * 1000.0) as u64
                } else {
                    (named_press::NAMED_QUIET_S * 1000.0) as u64
                };
                tokio::select! {
                    _ = cancel.cancelled() => return Err("cancelled".into()),
                    _ = tokio::time::sleep(Duration::from_millis(quiet_ms)) => {}
                }
                let rt_ax2 = self.clone();
                if let Ok(fresh2) = tokio::task::spawn_blocking(move || {
                    rt_ax2.backend.read_elements(binding, reg, sz, seq)
                })
                .await
                {
                    *elements = fresh2;
                    let recheck = named_press::resolve(Some(elements), name, role, Some(seen_layers));
                    if let Some(n2) = recheck.n {
                        return Ok(n2);
                    }
                    res = recheck;
                    continue;
                }
                return Ok(n);
            }
        }
    }

    /// Freefall per-step Act-Then-Read-Back: checks live accessibility state & pixels after a step.
    #[allow(clippy::too_many_arguments)]
    async fn run_step_readback(
        &self,
        cmd: &Command,
        rb_kind: readback::ReadbackKind,
        target_el: Option<&AxElement>,
        binding: Option<TargetBinding>,
        frame: &CapturedFrame,
        before_table: &ElementTable,
        before_jpeg: Option<&[u8]>,
        before_front_hwnd: u64,
        secure: bool,
        cancel: &CancellationToken,
    ) -> (readback::ReadbackResult, ElementTable) {
        let start = Instant::now();
        tokio::select! {
            _ = cancel.cancelled() => return (readback::ReadbackResult::unread(rb_kind), before_table.clone()),
            _ = tokio::time::sleep(Duration::from_millis(readback::FIRST_READ_MS)) => {}
        }

        let s_snap = self.settings();
        let typed_text = cmd.str_arg("text").unwrap_or("");
        let target_is_toggle = target_el.is_some_and(|e| {
            matches!(
                readback::role_key(&e.role).as_str(),
                "checkbox" | "switch" | "radiobutton"
            )
        });
        let mut latest_table = before_table.clone();

        loop {
            if cancel.is_cancelled() {
                return (readback::ReadbackResult::unread(rb_kind), latest_table);
            }
            let rt_ax = self.clone();
            let reg = frame.region;
            let sz = [frame.width, frame.height];
            let seq = frame.seq;
            if let Ok(fresh) = tokio::task::spawn_blocking(move || {
                rt_ax.backend.read_elements(binding, reg, sz, seq)
            })
            .await
            {
                latest_table = fresh;
            }

            let live_fg = self.backend.frontmost_window_id();
            let front_changed = before_front_hwnd != 0 && live_fg != 0 && live_fg != before_front_hwnd;

            let res = if matches!(cmd.verb.as_str(), "el_press" | "el_named") && target_is_toggle {
                let after_el = target_el.and_then(|t| readback::find_matching(&latest_table, t));
                readback::judge_toggle(&cmd.raw, target_el, after_el, true)
            } else if matches!(cmd.verb.as_str(), "el_press" | "el_named") {
                if let Some(relab) = target_el.and_then(|t| readback::check_relabeled(&cmd.raw, t, &latest_table)) {
                    relab
                } else {
                    let mut moved = front_changed;
                    if !moved {
                        if let Some(pre_jpg) = before_jpeg {
                            let rt_p = self.clone();
                            let s_p = s_snap.clone();
                            let max_w = frame.width;
                            if let Ok(Some((_, post_jpg))) = tokio::task::spawn_blocking(move || {
                                let (scope, _) = rt_p.resolve_scope(&s_p).ok()?;
                                rt_p.backend.peek_frame_jpeg(&scope, s_p.hide_password_managers, max_w)
                            })
                            .await
                            {
                                moved = frames_visibly_differ(
                                    pre_jpg,
                                    &post_jpg,
                                    target_el.map(|e| e.center()),
                                );
                            }
                        }
                    }
                    readback::evaluate_readback(
                        rb_kind,
                        &cmd.raw,
                        typed_text,
                        target_el,
                        before_table,
                        &latest_table,
                        moved,
                        true,
                        secure,
                    )
                }
            } else {
                let mut moved = front_changed;
                if !moved && rb_kind == readback::ReadbackKind::Change {
                    if let Some(pre_jpg) = before_jpeg {
                        let rt_p = self.clone();
                        let s_p = s_snap.clone();
                        let max_w = frame.width;
                        let pt = if matches!(cmd.verb.as_str(), "click" | "double") {
                            Some((cmd.int("x"), cmd.int("y")))
                        } else {
                            target_el.map(|e| e.center())
                        };
                        if let Ok(Some((_, post_jpg))) = tokio::task::spawn_blocking(move || {
                            let (scope, _) = rt_p.resolve_scope(&s_p).ok()?;
                            rt_p.backend.peek_frame_jpeg(&scope, s_p.hide_password_managers, max_w)
                        })
                        .await
                        {
                            moved = frames_visibly_differ(pre_jpg, &post_jpg, pt);
                        }
                    }
                }
                readback::evaluate_readback(
                    rb_kind,
                    &cmd.raw,
                    typed_text,
                    target_el,
                    before_table,
                    &latest_table,
                    moved,
                    true,
                    secure,
                )
            };

            if !res.failed() || start.elapsed() >= Duration::from_millis(readback::READBACK_WAIT_MS) {
                return (res, latest_table);
            }
            tokio::select! {
                _ = cancel.cancelled() => return (readback::ReadbackResult::unread(rb_kind), latest_table),
                _ = tokio::time::sleep(Duration::from_millis(readback::POLL_MS)) => {}
            }
        }
    }

    /// Freefall `setting_value.py` parity: verify a Settings/toggle task against live UIA rows.
    async fn verify_setting_state(
        &self,
        provider: &ResolvedProvider,
        task: &str,
        table: &ElementTable,
    ) -> Option<String> {
        let rows = done_check::setting_control_rows(table);
        if rows.is_empty() {
            return None;
        }
        let s = self.settings();
        let saved_gemini = self.current_live_api_key(false);

        // 1. Dedicated non-local decider override
        if let Some(ref spec) = s.decider_override {
            if !spec.eq_ignore_ascii_case("local") {
                if let Ok(prov) =
                    ResolvedProvider::from_spec_with_gemini_key(spec, saved_gemini.clone())
                {
                    if let Some(profile) = prov.profile {
                        if profile.provider != wuming_protocol::ProviderKind::Demo {
                            let dec = ModelDecider {
                                ai: &self.ai,
                                model: profile,
                                api_key: prov.api_key,
                                official_auth: prov.official_auth,
                            };
                            if let Ok(why) = dec.verify_setting_rows(task, &rows).await {
                                return why;
                            }
                        }
                    }
                }
            }
        }

        // 2. Fast direct Gemini decider if user has a saved Gemini key
        if let Some(ref gkey) = saved_gemini {
            let listing: String = rows
                .iter()
                .enumerate()
                .map(|(i, (_, row))| format!("{}. {row}", i + 1))
                .collect::<Vec<_>>()
                .join("\n");
            let mut opts: Vec<String> = (1..=rows.len()).map(|i| i.to_string()).collect();
            opts.push("not listed".into());
            let pick_q = vec![DecisionQuestion {
                name: "control_row".into(),
                kind: crate::decider::DecisionKind::Choice,
                instructions: format!(
                    "Task: {task}\nControls read from the app:\n{listing}\nWhich number is the control whose state the task asks to set? Answer \"not listed\" if none."
                ),
                options: Some(opts),
                levels: None,
            }];
            if let Ok(pick_ans) = decide_with_gemini_key(gkey, &pick_q, None).await {
                let pick_str = pick_ans
                    .first()
                    .and_then(|a| a.value.as_str())
                    .unwrap_or("not listed")
                    .trim();
                if let Ok(idx) = pick_str.parse::<usize>() {
                    if let Some((el_n, row_desc)) = rows.get(idx.saturating_sub(1)) {
                        let state_q = vec![DecisionQuestion {
                            name: "control_state".into(),
                            kind: crate::decider::DecisionKind::Predicate,
                            instructions: format!(
                                "Task: {task}\nControl: {row_desc}\nFor a switch or checkbox 1 means on and 0 means off; for a radio button 1 means selected. Is this control now in the state the task asks for?"
                            ),
                            options: None,
                            levels: None,
                        }];
                        if let Ok(state_ans) = decide_with_gemini_key(gkey, &state_q, None).await {
                            let ok = state_ans
                                .first()
                                .and_then(|a| a.value.as_bool())
                                .unwrap_or(true);
                            if !ok {
                                return Some(format!(
                                    "#{el_n} {row_desc} is not in the state the task asks for"
                                ));
                            }
                            return None;
                        }
                    }
                }
            }
        }

        // 3. Fallback to active non-Demo planner profile
        if let Some(ref profile) = provider.profile {
            if profile.provider != wuming_protocol::ProviderKind::Demo {
                let dec = ModelDecider {
                    ai: &self.ai,
                    model: profile.clone(),
                    api_key: provider.api_key.clone(),
                    official_auth: provider.official_auth.clone(),
                };
                if let Ok(why) = dec.verify_setting_rows(task, &rows).await {
                    return why;
                }
            }
        }
        None
    }

    async fn execute_task_loop(
        &self,
        task_id: u64,
        request: String,
        mode: Mode,
        provider: ResolvedProvider,
        backup_wuming_provider: Option<ResolvedProvider>,
        think_first: bool,
        cancel: CancellationToken,
        task_generation: u64,
    ) {
        /// RAII guard guaranteeing Sayhand's floating top Stop Pill & AI pointer always clean up on exit.
        struct TaskChromeGuard {
            backend: Arc<dyn DesktopBackend>,
            show_chrome: bool,
        }
        impl Drop for TaskChromeGuard {
            fn drop(&mut self) {
                if self.show_chrome {
                    self.backend.set_status_pill(None, false);
                    self.backend.dismiss_assistant_pointer();
                }
            }
        }

        let show_chrome = !provider.is_demo && matches!(mode, Mode::Drive | Mode::Background);
        let pill_title: String = redact_secrets(&request).chars().take(20).collect();
        if show_chrome {
            self.backend.set_status_pill(Some(&pill_title), true);
        }
        let _chrome_guard = TaskChromeGuard {
            backend: self.backend.clone(),
            show_chrome,
        };

        // Freefall Multi-Task List Queue (`tasks/queue.py` parity):
        // Splits numbered/bulleted/Markdown checklists (`- [ ]`, `任务清单：`) into independent
        // sequential runs with fresh planner context per item and `keep going if one fails` support!
        if mode != Mode::Guide && !is_resume_phrase(&request) {
            if let Some(list) = task_queue::split_task_list(&request) {
                if list.items.is_empty() {
                    self.finish_task(
                        task_id,
                        "done",
                        "completed",
                        task_queue::ALL_CHECKED.into(),
                        Some(task_queue::ALL_CHECKED.into()),
                        None,
                    );
                    return;
                }
                let total = list.items.len();
                let mut summary = task_queue::ListSummary::default();
                if !list.checked.is_empty() {
                    self.append_task_step(
                        task_id,
                        format!("任务清单：已跳过 {} 个已完成勾选项，开始依次执行 {} 项任务", list.checked.len(), total),
                    );
                } else {
                    self.append_task_step(
                        task_id,
                        format!("任务清单：开始依次执行共 {total} 项任务"),
                    );
                }
                let mut last_answer: Option<String> = None;
                for (idx, item) in list.items.iter().enumerate() {
                    if cancel.is_cancelled() {
                        return;
                    }
                    self.append_task_step(
                        task_id,
                        format!("▶ 清单第 {}/{total} 项：{item}", idx + 1),
                    );
                    let Some(res) = self
                        .execute_single_task(
                            task_id,
                            item.clone(),
                            mode,
                            provider.clone(),
                            backup_wuming_provider.clone(),
                            think_first,
                            cancel.clone(),
                            task_generation,
                            false,
                        )
                        .await
                    else {
                        return;
                    };
                    if let Some(ans) = res.answer {
                        last_answer = Some(ans);
                    }
                    let item_done = res.state == "done" && res.outcome == "completed";
                    summary.ran.push((
                        item.clone(),
                        if item_done {
                            "done".into()
                        } else {
                            res.outcome.clone()
                        },
                    ));
                    let hard_halt = matches!(
                        res.outcome.as_str(),
                        "stopped" | "paused" | "needs_input" | "needs_drive"
                    );
                    if !item_done && (hard_halt || !list.keep_going) {
                        summary.why = if res.outcome == "stopped" {
                            "stopped".into()
                        } else {
                            format!("第 {} 项未完成（{}）", idx + 1, res.summary)
                        };
                        summary.not_run = list.items[idx + 1..].to_vec();
                        break;
                    }
                }
                let report = summary.format_report(total);
                let all_ok = summary.not_run.is_empty()
                    && summary.ran.iter().all(|(_, st)| st == "done");
                self.finish_task(
                    task_id,
                    if all_ok { "done" } else { "failed" },
                    if all_ok { "completed" } else { "partial" },
                    report,
                    last_answer,
                    None,
                );
                return;
            }
        }

        if let Some(res) = self
            .execute_single_task(
                task_id,
                request,
                mode,
                provider,
                backup_wuming_provider,
                think_first,
                cancel,
                task_generation,
                true,
            )
            .await
        {
            self.finish_task(
                task_id,
                &res.state,
                &res.outcome,
                res.summary,
                res.answer,
                res.routine_candidate,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_single_task(
        &self,
        task_id: u64,
        request: String,
        mode: Mode,
        provider: ResolvedProvider,
        backup_wuming_provider: Option<ResolvedProvider>,
        think_first: bool,
        cancel: CancellationToken,
        task_generation: u64,
        allow_resume: bool,
    ) -> Option<SingleTaskOutcome> {
        let task_start = Instant::now();
        let s = self.settings();
        // Warm Sayhand's continuous 20 FPS background DXGI FrameStore right away
        let sayhand_store = if !provider.is_demo {
            self.backend.background_frame_store()
        } else {
            None
        };
        self.set_visual(
            CompanionVisualState::Thinking,
            &format!("思考中: {}", redact_secrets(&request)),
            None,
            None,
        );

        // In full-desktop Drive mode, hand OS focus back from our own Jarvis HUD / Pi-Wm window
        // to the real app underneath (e.g. Chrome) so clicks & keyboard shortcuts land on the user's app.
        if mode == Mode::Drive && s.private_app.is_none() {
            let _ = self.backend.focus_last_external_window();
        }

        // 1. Check Saved Routine (`run <name>`)
        if let Some(routine_name) = request
            .strip_prefix("run ")
            .or_else(|| request.strip_prefix("运行流程 "))
        {
            let found = self
                .routines
                .lock()
                .ok()
                .and_then(|r| r.get(routine_name).cloned());
            if let Some(routine) = found {
                if let Ok((frame, elements, _)) = self.observe() {
                    let (_, binding) = self
                        .resolve_scope(&s)
                        .unwrap_or((CaptureScope::FullScreen { display: 1 }, None));
                    let mut all_ok = true;
                    for step in &routine.steps {
                        if cancel.is_cancelled() {
                            return None;
                        }
                        if let Some(cmd) = step.resolve(&elements, &request) {
                            let res = self
                                .dispatch_single_command(
                                    &cmd,
                                    mode,
                                    binding,
                                    &frame,
                                    &elements,
                                    task_id,
                                    1,
                                    task_generation,
                                )
                                .await;
                            self.append_task_step(task_id, res.clone());
                            if res.starts_with("denied") || res.starts_with("error") {
                                all_ok = false;
                                break;
                            }
                        } else {
                            all_ok = false;
                            break;
                        }
                    }
                    if all_ok {
                        return Some(SingleTaskOutcome {
                            state: "done".into(),
                            outcome: "completed".into(),
                            summary: format!("已回放常用流程 '{}'", routine.name),
                            answer: None,
                            routine_candidate: None,
                        });
                    }
                }
            }
        }

        // 2. Instant local command fast-path (<1ms, zero LLM call!)
        // Includes Freefall named-control instant press (`press Save` / `点击 确认`),
        // accurate HiDPI `pointer_in_frame`, and curated website fallback (`open_sites.rs`)!
        let front = self.backend.frontmost_app();
        let active_app = s.private_app.as_deref().or(front.as_deref());
        let last_scroll = self.last_scroll.lock().ok().and_then(|g| *g);
        let now_s = self.started_at.elapsed().as_secs_f64();
        let mut pre_observed: Option<(CapturedFrame, ElementTable)> = None;
        if mode != Mode::Guide && !think_first {
            let mut instant_match =
                match_instant(&request, self.backend.platform(), active_app, last_scroll, now_s);
            if instant_match.is_none() && crate::instant::button_name(&request).is_some() {
                let rt_obs = self.clone();
                if let Ok(Ok((f, e))) =
                    tokio::task::spawn_blocking(move || rt_obs.observe_fast()).await
                {
                    instant_match = match_instant_named(&request, Some(&e));
                    pre_observed = Some((f, e));
                }
            }
            if let Some(intent) = instant_match {
                let (frame, elements) = if let Some(pair) = pre_observed.take() {
                    pair
                } else {
                    let rt_obs = self.clone();
                    match tokio::task::spawn_blocking(move || rt_obs.observe_fast()).await {
                        Ok(Ok((f, e))) => (f, e),
                        Ok(Err(err)) => {
                            return Some(SingleTaskOutcome {
                                state: "failed".into(),
                                outcome: "failed".into(),
                                summary: err,
                                answer: None,
                                routine_candidate: None,
                            });
                        }
                        Err(e) => {
                            return Some(SingleTaskOutcome {
                                state: "failed".into(),
                                outcome: "failed".into(),
                                summary: format!("observe task error: {e}"),
                                answer: None,
                                routine_candidate: None,
                            });
                        }
                    }
                };
                let ptr = self.backend.pointer_position();
                let mapped_ptr =
                    pointer_in_frame(ptr.x, ptr.y, frame.region, [frame.width, frame.height]);
                if let Some(line) = intent.to_command_line(
                    mapped_ptr,
                    frame.width as i64,
                    frame.height as i64,
                    last_scroll,
                    now_s,
                ) {
                    let (_, binding) = self
                        .resolve_scope(&s)
                        .unwrap_or((CaptureScope::FullScreen { display: 1 }, None));
                    if let Some(Parsed::Command(cmd)) = parse_line(
                        &line,
                        frame.width as i64,
                        frame.height as i64,
                        CoordinateSpace::Pixels,
                        Some(&elements),
                        0,
                    ) {
                        let mut out = self
                            .dispatch_single_command(
                                &cmd,
                                mode,
                                binding,
                                &frame,
                                &elements,
                                task_id,
                                0,
                                task_generation,
                            )
                            .await;
                        // Freefall `open_sites` fallback: if `open <name>` found no local app/folder
                        // (and wasn't `switch to`), open the curated HTTPS root directly!
                        if out.starts_with("error") {
                            if let InstantIntent::Open { ref target, switch: false } = intent {
                                if let Some(url) = fallback_site_for_open(target) {
                                    let site_line = format!("open {}", crate::commands::quote(url));
                                    if let Some(Parsed::Command(site_cmd)) = parse_line(
                                        &site_line,
                                        frame.width as i64,
                                        frame.height as i64,
                                        CoordinateSpace::Pixels,
                                        Some(&elements),
                                        0,
                                    ) {
                                        let site_out = self
                                            .dispatch_single_command(
                                                &site_cmd,
                                                mode,
                                                binding,
                                                &frame,
                                                &elements,
                                                task_id,
                                                0,
                                                task_generation,
                                            )
                                            .await;
                                        if !site_out.starts_with("error") {
                                            out = site_out;
                                        }
                                    }
                                }
                            }
                        }
                        if !out.starts_with("error") {
                            let elapsed_ms = task_start.elapsed().as_millis();
                            self.record_task_step_quiet(
                                task_id,
                                format!("本地即时口令 ({elapsed_ms}ms): {out}"),
                            );
                            let ok = !out.starts_with("denied");
                            let summary = format_instant_reply(
                                &intent,
                                mode,
                                &out,
                                &s.voice.stt_language,
                                &request,
                            );
                            return Some(SingleTaskOutcome {
                                state: if ok { "done".into() } else { "stopped".into() },
                                outcome: if ok { "completed".into() } else { "stopped".into() },
                                summary,
                                answer: None,
                                routine_candidate: None,
                            });
                        }
                        self.append_task_step(
                            task_id,
                            format!("本地快捷直达未命中，自动转交视觉大模型看屏执行 ({out})"),
                        );
                    }
                }
            }
        }

        // 3. Multi-turn streaming visual planner loop (Freefall full intelligence + Sayhand speed)
        let mut history: Vec<String> = Vec::new();
        let mut scratch_notes: Vec<String> = Vec::new();
        let mut conversation: Vec<ChatMessage> = Vec::new();
        let mut effective_request = request.clone();

        // Check if the user is resuming a recently paused task (within 10 minutes).
        if allow_resume {
            if let Some(paused) = self
                .paused_session
                .lock()
                .ok()
                .and_then(|mut g| g.take())
                .filter(|p| p.paused_at.elapsed() < Duration::from_secs(600))
            {
                if is_resume_phrase(&request) {
                    effective_request = paused.request;
                    history = paused.history;
                    scratch_notes = paused.scratch_notes;
                    conversation = paused.conversation;
                    history.push(
                        "Resumed after user pause. Inspect the latest screenshot carefully and continue from the current screen state."
                            .into(),
                    );
                    self.append_task_step(
                        task_id,
                        format!("已从上次暂停处继续任务：{effective_request}"),
                    );
                } else {
                    self.record_past_task(
                        &paused.request,
                        &paused.scratch_notes,
                        &paused.history,
                        "paused",
                    );
                }
            }
        }

        let mut final_answer: Option<String> = None;
        let mut recorder = s
            .private_app
            .as_deref()
            .map(|tgt| RoutineRecorder::start(&effective_request, tgt));

        let max_turns = if mode == Mode::Guide {
            3
        } else if mode == Mode::DryRun {
            1
        } else {
            s.max_turns.max(1)
        };
        let mut prev_turn_sig = String::new();
        let mut same_sig_streak: u32 = 0;
        let mut refused_turns_in_row: u32 = 0;
        let mut win_bg_blocked_count: u32 = 0;
        let mut no_change_streak: u32 = 0;
        let mut ever_acted = false;
        let mut ever_said_or_answered = false;
        let mut total_mutating_actions: u32 = 0;
        let mut compound_guard_used = false;
        let mut pending_inspect: Option<(i64, i64, i64, i64, u32, u32)> = None;
        let mut pending_sharp_frame = false;
        let mut pending_look_back: Vec<u32> = Vec::new();
        let mut pending_press_zoom: Option<(i64, i64, u32, u32)> = None;
        let mut click_counts: Vec<(i64, i64, u32)> = Vec::new();
        let mut insist_next_click = false;
        let mut prev_turn_had_rejected = false;
        let mut history_archived_len: usize = history.len();
        let mut carried_obs: Option<(CapturedFrame, ElementTable)> = pre_observed;
        let earlier_tasks_summary = self.format_earlier_tasks();

        // Freefall intelligence state tracked across turns
        let mut subtasks: Vec<(u32, String, bool, bool)> = Vec::new(); // (id, title, active, done)
        let mut ran_records: Vec<RanRecord> = Vec::new();
        let mut start_url: Option<String> = None;
        let mut start_table: Option<ElementTable> = None;
        let mut given_tips: BTreeSet<String> = BTreeSet::new();
        let mut recover_engine = recover::Recover::new(mode == Mode::Background);
        let mut say_narration_retried = false;
        let mut done_sent_back: u32 = 0;

        self.sync_active_scratch(
            task_id,
            &effective_request,
            &history,
            &scratch_notes,
            &conversation,
        );

        // Re-enabled UIA in Drive mode! Hardware `SendInput` still drives clicks/keys (avoiding
        // Win11 UIA Invoke silent no-op), while UIA gives exact `#N` coordinates, live toggle
        // states (`= 1`/`= 0`), `(focused)`, open layers, `press "Name"`, readback, and done checks!
        let skip_uia = false;

        for turn in 1..=max_turns {
            if cancel.is_cancelled() {
                return None;
            }
            let obs_t0 = Instant::now();
            let want_sharp = std::mem::take(&mut pending_sharp_frame);
            let need_sharp_now = want_sharp
                || (turn == 1 && think_first)
                || no_change_streak > 0
                || pending_inspect.is_some()
                || pending_press_zoom.is_some();
            let turn_cap_w = if need_sharp_now {
                s.max_width.clamp(1280, 1920)
            } else {
                s.max_width.clamp(640, 1088)
            };
            let carried_ok = carried_obs.as_ref().is_some_and(|(f, _)| {
                if need_sharp_now {
                    f.width >= 1400 || f.width >= f.region[2].round() as u32
                } else {
                    f.width <= turn_cap_w + 48
                }
            });
            let (frame, mut live_elements) = if carried_ok {
                carried_obs.take().unwrap()
            } else {
                carried_obs = None;
                let rt_obs = self.clone();
                let obs_res = tokio::task::spawn_blocking(move || {
                    if turn == 1 {
                        rt_obs.observe_fast_with_options(turn_cap_w, skip_uia)
                    } else {
                        rt_obs
                            .observe_with_options(Some(turn_cap_w), skip_uia)
                            .map(|(f, e, _)| (f, e))
                    }
                })
                .await;
                match obs_res {
                    Ok(Ok((f, e))) => (f, e),
                    Ok(Err(err)) => {
                        return Some(SingleTaskOutcome {
                            state: "failed".into(),
                            outcome: "failed".into(),
                            summary: err,
                            answer: final_answer,
                            routine_candidate: None,
                        });
                    }
                    Err(e) => {
                        return Some(SingleTaskOutcome {
                            state: "failed".into(),
                            outcome: "failed".into(),
                            summary: format!("observe task error: {e}"),
                            answer: final_answer,
                            routine_candidate: None,
                        });
                    }
                }
            };
            if turn == 1 {
                start_url = done_check::page_url(&live_elements);
                start_table = Some(live_elements.clone());
            }
            let turn_start_elements = live_elements.clone();
            let seen_layers = live_elements.open_layers();
            let obs_ms = obs_t0.elapsed().as_millis() as u64;
            let (_, binding) = self
                .resolve_scope(&s)
                .unwrap_or((CaptureScope::FullScreen { display: 1 }, None));

            let pre_turn_t = self.started_at.elapsed().as_secs_f64();
            let turn_front_hwnd = self.backend.frontmost_window_id();
            let turn_raw_frame = sayhand_store.as_ref().and_then(|st| st.latest());
            let turn_gen = self.action_generation.load(Ordering::Relaxed);
            let turn_churn = self
                .frame_ring
                .lock()
                .map(|r| churn_areas(&r.all(), pre_turn_t))
                .unwrap_or_default();

            let mut extra_images: Vec<ExtraImage> = Vec::new();
            if let Some((px, py, src_w, src_h)) = pending_press_zoom.take() {
                let rx = ((px as f64 / src_w.max(1) as f64) * frame.width as f64).round() as i64;
                let ry = ((py as f64 / src_h.max(1) as f64) * frame.height as f64).round() as i64;
                if let Ok(extra) =
                    build_press_zoom_in_space(&frame.jpeg_bytes, rx, ry, provider.coordinate_space)
                {
                    extra_images.push(extra);
                }
            }
            if let Some((ix, iy, iw, ih, src_w, src_h)) = pending_inspect.take() {
                let sx = frame.width as f64 / src_w.max(1) as f64;
                let sy = frame.height as f64 / src_h.max(1) as f64;
                if let Ok(extra) = build_inspect_zoom_in_space(
                    &frame.jpeg_bytes,
                    (ix as f64 * sx).round() as i64,
                    (iy as f64 * sy).round() as i64,
                    (iw as f64 * sx).round().max(1.0) as i64,
                    (ih as f64 * sy).round().max(1.0) as i64,
                    provider.coordinate_space,
                ) {
                    extra_images.push(extra);
                }
            }
            if !pending_look_back.is_empty() {
                let ids = std::mem::take(&mut pending_look_back);
                if let Ok(hist) = self.frame_history.lock() {
                    for pid in ids.into_iter().take(4) {
                        if let Some(page) = hist.get(pid) {
                            extra_images.push(ExtraImage {
                                jpeg_bytes: page.jpeg_bytes.clone(),
                                caption: format!(
                                    "Earlier screen #{}: \"{}\" ({}x{}, read-only reference; always output coordinates for Image 1).",
                                    page.id, page.title, page.width, page.height
                                ),
                                one_shot: true,
                            });
                        }
                    }
                }
            }

            let front_now = self.backend.frontmost_app();
            let displays_layout =
                format_displays_layout(&self.backend.displays(), frame.display_id);
            let history_pages_listing = self
                .frame_history
                .lock()
                .ok()
                .map(|h| h.format_listing(frame.display_id, &frame.jpeg_bytes))
                .filter(|s| !s.is_empty());
            let extra_captions: Vec<String> = extra_images.iter().map(|e| e.caption.clone()).collect();
            let app_notes = self
                .app_notes
                .lock()
                .map(|n| n.notes_for(s.private_app.as_deref().or(front_now.as_deref())))
                .unwrap_or_default();

            let due_tips = done_check::due_tips(
                &effective_request,
                &live_elements,
                &ran_records,
                &mut given_tips,
            );
            let cursor_in_space = {
                let ptr = self.backend.pointer_position();
                pointer_in_frame(ptr.x, ptr.y, frame.region, [frame.width, frame.height]).map(
                    |(px, py)| match provider.coordinate_space {
                        CoordinateSpace::Pixels => (px, py),
                        CoordinateSpace::Norm1000 => (
                            ((px as f64 / frame.width.max(1) as f64) * 1000.0).round() as i64,
                            ((py as f64 / frame.height.max(1) as f64) * 1000.0).round() as i64,
                        ),
                    },
                )
            };
            let held_modifiers: Vec<String> = self
                .gate
                .lock()
                .map(|g| g.held.iter().cloned().collect())
                .unwrap_or_default();
            let active_tasks_text = format_subtasks(&subtasks);

            let sys_prompt = build_system_prompt(&PromptOptions {
                platform: self.backend.platform(),
                mode,
                space: provider.coordinate_space,
                has_elements: true,
                draw_enabled: true,
                draw_visible: false,
                pointer_lane: !provider.is_demo && mode != Mode::Guide,
                language: &s.voice.stt_language,
            });
            let mut turn_history_for_ctx = history.clone();
            if turn >= 10 && turn % 8 == 0 {
                turn_history_for_ctx.push(format!(
                    "[Progress check: you are on turn {turn}/{max_turns} ({:.0}s elapsed). Stay focused on the goal or switch strategy if stuck.]",
                    task_start.elapsed().as_secs_f64()
                ));
            }
            let user_ctx = build_turn_context_full(
                &effective_request,
                frame.width,
                frame.height,
                provider.coordinate_space,
                front_now.as_deref(),
                s.private_app.as_deref(),
                &app_notes,
                (!live_elements.elements.is_empty()).then_some(&live_elements),
                &turn_history_for_ctx,
                &scratch_notes,
                displays_layout.as_deref(),
                history_pages_listing.as_deref(),
                &extra_captions,
                if turn == 1 {
                    earlier_tasks_summary.as_deref()
                } else {
                    None
                },
                &TurnContextExtras {
                    cursor: cursor_in_space,
                    held_modifiers: &held_modifiers,
                    active_tasks: active_tasks_text.as_deref(),
                    turn_progress: Some((turn, max_turns)),
                    due_tips: &due_tips,
                },
            );

            let full_caption = match provider.coordinate_space {
                CoordinateSpace::Pixels => format!(
                    "Current FULL SCREEN now ({}x{} pixels). Output ALL X Y coordinates in this {}x{} pixel space:",
                    frame.width, frame.height, frame.width, frame.height
                ),
                CoordinateSpace::Norm1000 => format!(
                    "Current FULL SCREEN now ({}x{}). Output ALL X Y coordinates on the 0-1000 normalized grid (0 0 = top-left, 1000 1000 = bottom-right):",
                    frame.width, frame.height
                ),
            };
            let mut turn_images: Vec<ImageAttachment> = Vec::with_capacity(extra_images.len() + 1);
            for ex in &extra_images {
                turn_images.push(ImageAttachment::with_caption_and_detail(
                    "image/jpeg",
                    BASE64_STD.encode(&ex.jpeg_bytes),
                    ex.caption.clone(),
                    "high",
                ));
            }
            let full_b64 = BASE64_STD.encode(&frame.jpeg_bytes);
            turn_images.push(ImageAttachment::with_caption_and_detail(
                "image/jpeg",
                full_b64.clone(),
                full_caption.clone(),
                "high",
            ));

            let mut request_messages = conversation.clone();
            request_messages.push(ChatMessage::UserWithImages {
                content: user_ctx,
                images: turn_images,
            });

            let new_outcomes_slice = if history_archived_len <= history.len() {
                &history[history_archived_len..]
            } else {
                &[]
            };
            let archived_text = build_archived_turn_summary(
                turn,
                frame.width,
                frame.height,
                front_now.as_deref(),
                new_outcomes_slice,
            );
            history_archived_len = history.len();
            let mut kept_images: Vec<ImageAttachment> = Vec::new();
            for ex in &extra_images {
                if !ex.one_shot {
                    kept_images.push(ImageAttachment::with_caption_and_detail(
                        "image/jpeg",
                        BASE64_STD.encode(&ex.jpeg_bytes),
                        ex.caption.clone(),
                        "high",
                    ));
                }
            }
            kept_images.push(ImageAttachment::with_caption_and_detail(
                "image/jpeg",
                full_b64,
                full_caption,
                "high",
            ));
            conversation.push(ChatMessage::UserWithImages {
                content: archived_text,
                images: kept_images,
            });

            let think_hard = (turn == 1 && think_first)
                || no_change_streak > 0
                || refused_turns_in_row > 0
                || prev_turn_had_rejected
                || (turn >= 4 && !extra_images.is_empty());

            let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<String>();
            let ai = self.ai.clone();
            let prov_clone = provider.clone();
            let fallback_provider = if provider.vendor != "gemini" && !provider.is_demo {
                self.gemini_fallback_provider()
            } else if provider.vendor == "gemini" {
                backup_wuming_provider.clone()
            } else {
                None
            };
            let hedge_enabled = provider.vendor != "gemini" && fallback_provider.is_some();
            let cancel_stream = cancel.clone();
            let fw = frame.width;
            let fh = frame.height;
            let guide = mode == Mode::Guide;
            let cache_session_id = format!("pi-dive-task-{task_id}");
            let inf_t0 = Instant::now();

            let mut stream_task = Some(tokio::spawn(async move {
                let (p_tx, mut p_rx) = mpsc::unbounded_channel::<String>();
                let p_cancel = cancel_stream.child_token();
                let fwd_tx = chunk_tx.clone();
                let got_any = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let got_any_fwd = got_any.clone();
                let fwd_handle = tokio::spawn(async move {
                    while let Some(c) = p_rx.recv().await {
                        if !c.is_empty() {
                            got_any_fwd.store(true, Ordering::SeqCst);
                        }
                        if fwd_tx.send(c).is_err() {
                            break;
                        }
                    }
                });

                // Hedge when a non-Gemini relay stalls >9s with ZERO bytes (plenty of room for
                // healthy 4-5s models, fast rescue to Gemini Vision if a relay hangs!).
                let hedge_dur = if !think_hard && hedge_enabled {
                    Some(Duration::from_millis(9_000))
                } else {
                    None
                };
                let primary_fut = stream_planner_conversation(
                    &ai,
                    &prov_clone,
                    &sys_prompt,
                    &request_messages,
                    fw,
                    fh,
                    guide,
                    think_hard,
                    Some(cache_session_id.as_str()),
                    p_tx,
                    p_cancel.clone(),
                );
                let primary_res = if let Some(dur) = hedge_dur {
                    tokio::pin!(primary_fut);
                    let mut hedged = false;
                    let sleep = tokio::time::sleep(dur);
                    tokio::pin!(sleep);
                    loop {
                        tokio::select! {
                            res = &mut primary_fut => break res,
                            _ = &mut sleep, if !hedged => {
                                hedged = true;
                                if !got_any.load(Ordering::SeqCst) {
                                    p_cancel.cancel();
                                    break Err("primary model stalled >9s with zero tokens (hedged to Gemini)".into());
                                }
                            }
                        }
                    }
                } else {
                    primary_fut.await
                };
                let _ = fwd_handle.await;

                if primary_res.is_err()
                    && !cancel_stream.is_cancelled()
                    && !got_any.load(Ordering::SeqCst)
                {
                    if let Some(mut fb) = fallback_provider {
                        fb.coordinate_space = prov_clone.coordinate_space;
                        return stream_planner_conversation(
                            &ai,
                            &fb,
                            &sys_prompt,
                            &request_messages,
                            fw,
                            fh,
                            guide,
                            think_hard,
                            Some(cache_session_id.as_str()),
                            chunk_tx,
                            cancel_stream,
                        )
                        .await;
                    }
                }
                primary_res
            }));

            let mut stream_guard = StreamGuard::new();
            let mut parser =
                LineParser::new(frame.width as i64, frame.height as i64, provider.coordinate_space);
            let mut aim_line_buf = String::new();
            let mut aimed_this_turn = false;
            let mut turn_done = false;
            let mut done_summary = String::new();
            let mut needs_input = false;
            let mut turn_saids: Vec<String> = Vec::new();
            let mut any_acted = false;
            let mut any_opened = false;
            let mut turn_steps_executed: u32 = 0;
            let mut turn_opened_front_hwnd: Option<u64> = None;
            let mut turn_wait_screen = false;
            let mut turn_expect_change = false;
            let mut turn_mutating_failed = false;
            let mut turn_stop_stream = false;
            let mut turn_drifted_abort = false;
            let mut turn_win_bg_limitation = false;
            let mut turn_had_draw = false;
            let mut turn_all_scrolls = true;
            let mut turn_cmds_sig: Vec<String> = Vec::new();
            let mut turn_all_refused = true;
            let mut turn_had_cmd = false;
            let mut turn_had_rejected = false;
            let mut turn_last_click_pt: Option<(i64, i64)> = None;
            let mut turn_last_row_rect: Option<[i64; 4]> = None;
            let mut turn_act_start_t: Option<f64> = None;
            let mut turn_act_instant: Option<Instant> = None;
            let mut before_act_jpeg: Option<Vec<u8>> = None;
            let mut raw_turn_text = String::new();
            let mut first_line_ms: Option<u64> = None;
            let mut executed_lines_for_assistant: Vec<String> = Vec::new();
            let mut turn_insist_used = false;
            let mut turn_outcome = recover::TurnOutcome {
                front: front_now.clone(),
                ..Default::default()
            };

            let mut stream_closed = false;
            while !stream_closed {
                let parsed_batch = if let Some(chunk) = chunk_rx.recv().await {
                    if cancel.is_cancelled() {
                        return None;
                    }
                    let safe_chunk = stream_guard.feed_plain(&chunk);
                    if let Some(why) = stream_guard.diverged.clone() {
                        if let Some(handle) = stream_task.take() {
                            handle.abort();
                        }
                        return Some(SingleTaskOutcome {
                            state: "failed".into(),
                            outcome: "failed".into(),
                            summary: format!("模型流式输出异常中断：{why}"),
                            answer: final_answer,
                            routine_candidate: None,
                        });
                    }
                    raw_turn_text.push_str(&safe_chunk);
                    if !aimed_this_turn && mode == Mode::Drive && !provider.is_demo {
                        aim_line_buf.push_str(&safe_chunk);
                        let active_slice = aim_line_buf
                            .rsplit('\n')
                            .next()
                            .unwrap_or(&aim_line_buf);
                        if let Some((ax, ay)) = sayhand_phrases::extract_streaming_aim_point(
                            active_slice,
                            fw as i64,
                            fh as i64,
                            provider.coordinate_space,
                        ) {
                            aimed_this_turn = true;
                            let gx = (frame.region[0]
                                + (ax as f64 / frame.width.max(1) as f64) * frame.region[2])
                                .round() as i32;
                            let gy = (frame.region[1]
                                + (ay as f64 / frame.height.max(1) as f64) * frame.region[3])
                                .round() as i32;
                            let backend_aim = self.backend.clone();
                            let gen_arc = self.action_generation.clone();
                            let _ = std::thread::Builder::new()
                                .name("pi-dive-pre-aim".into())
                                .spawn(move || {
                                    backend_aim.pre_aim_pointer(gx, gy, Some((&gen_arc, turn_gen)));
                                });
                        }
                    }
                    parser.feed(&safe_chunk, Some(&live_elements))
                } else {
                    stream_closed = true;
                    if let Some(handle) = stream_task.take() {
                        let stream_res = handle.await;
                        if cancel.is_cancelled() {
                            return None;
                        }
                        if let Ok(Err(err)) = stream_res {
                            if err.to_ascii_lowercase().contains("cancel") {
                                return None;
                            }
                            let safe_err = redact_secrets(&err);
                            self.clock.record(&ActionClock {
                                ts: chrono::Utc::now().timestamp_millis(),
                                task_id,
                                turn,
                                cmd_id: format!("t{task_id}-{turn}-err"),
                                verb: "planner_error".into(),
                                mode: mode.as_str().into(),
                                ok: false,
                                observation_ms: obs_ms,
                                transport_ms: 0,
                                inference_ms: inf_t0.elapsed().as_millis() as u64,
                                dispatch_ms: 0,
                                app_response_ms: 0,
                                feedback_ms: obs_ms + inf_t0.elapsed().as_millis() as u64,
                                note: Some(safe_err.chars().take(160).collect()),
                            });
                            let friendly =
                                friendly_planner_error(&provider.display_name, &safe_err);
                            return Some(SingleTaskOutcome {
                                state: "failed".into(),
                                outcome: "failed".into(),
                                summary: friendly,
                                answer: final_answer,
                                routine_candidate: None,
                            });
                        }
                    }
                    if turn_done || turn_mutating_failed || turn_stop_stream {
                        Vec::new()
                    } else {
                        parser.flush(Some(&live_elements))
                    }
                };

                for (batch_idx, parsed) in parsed_batch.iter().enumerate() {
                    if cancel.is_cancelled() {
                        return None;
                    }
                    let inf_ms =
                        *first_line_ms.get_or_insert_with(|| inf_t0.elapsed().as_millis() as u64);
                    match parsed {
                        Parsed::Rejected(rej) => {
                            turn_had_rejected = true;
                            let hint = usage_hint_for_line(&rej.raw);
                            let line_log = format!(
                                "Turn {turn}: syntax rejected '{}' ({}) — valid form: {}",
                                rej.raw, rej.reason, hint
                            );
                            history.push(line_log.clone());
                            self.append_task_step(task_id, line_log);
                        }
                        Parsed::Command(cmd) => {
                            let cmd = cmd.clone();
                            turn_had_cmd = true;
                            executed_lines_for_assistant.push(cmd.raw.clone());

                            if cmd.verb == "done" {
                                turn_done = true;
                                done_summary =
                                    cmd.str_arg("text").unwrap_or("任务已完成").to_string();
                                break;
                            }
                            if cmd.verb == "note" {
                                if let Some(nt) = cmd.str_arg("text") {
                                    let clean_note = redact_secrets(nt);
                                    scratch_notes.push(clean_note.clone());
                                    if scratch_notes.len() > 24 {
                                        scratch_notes.remove(0);
                                    }
                                    self.record_task_step_quiet(
                                        task_id,
                                        format!("笔记：{clean_note}"),
                                    );
                                }
                                turn_all_refused = false;
                                continue;
                            }
                            if cmd.verb == "task" {
                                let op = cmd.str_arg("op").unwrap_or("");
                                let msg = match op {
                                    "add" => {
                                        let title = cmd.str_arg("text").unwrap_or("").trim().to_string();
                                        if title.is_empty() {
                                            "task add -> error: empty text".into()
                                        } else {
                                            let next_id = subtasks.iter().map(|t| t.0).max().unwrap_or(0) + 1;
                                            let make_active = !subtasks.iter().any(|t| t.2 && !t.3);
                                            subtasks.push((next_id, title.clone(), make_active, false));
                                            format!("task add -> ok (#{next_id}: {title})")
                                        }
                                    }
                                    "activate" => {
                                        let id = cmd.int("id").max(0) as u32;
                                        let mut found = false;
                                        for t in &mut subtasks {
                                            t.2 = t.0 == id && !t.3;
                                            if t.0 == id {
                                                found = true;
                                            }
                                        }
                                        if found {
                                            format!("task activate {id} -> ok")
                                        } else {
                                            format!("task activate {id} -> error: unknown task id")
                                        }
                                    }
                                    "done" => {
                                        let id = cmd.int("id").max(0) as u32;
                                        let mut found = false;
                                        for t in &mut subtasks {
                                            if t.0 == id {
                                                t.3 = true;
                                                t.2 = false;
                                                found = true;
                                            }
                                        }
                                        if found && !subtasks.iter().any(|t| t.2 && !t.3) {
                                            if let Some(next) = subtasks.iter_mut().find(|t| !t.3) {
                                                next.2 = true;
                                            }
                                        }
                                        if found {
                                            format!("task done {id} -> ok")
                                        } else {
                                            format!("task done {id} -> error: unknown task id")
                                        }
                                    }
                                    _ => format!("task {op} -> error: unknown op"),
                                };
                                history.push(msg.clone());
                                self.record_task_step_quiet(task_id, msg);
                                turn_all_refused = false;
                                continue;
                            }
                            if cmd.verb == "inspect" {
                                let (ix, iy, iw, ih) =
                                    (cmd.int("x"), cmd.int("y"), cmd.int("w"), cmd.int("h"));
                                pending_inspect = Some((ix, iy, iw, ih, frame.width, frame.height));
                                if let Some(full_txt) = live_elements
                                    .extract_inspect_text(ix, iy, ix + iw, iy + ih)
                                {
                                    history.push(full_txt);
                                }
                                let step_msg = format!(
                                    "{} -> ok (will attach enlarged close-up alongside next full screenshot)",
                                    cmd.raw
                                );
                                history.push(step_msg.clone());
                                self.append_task_step(task_id, step_msg);
                                turn_all_refused = false;
                                continue;
                            }
                            if cmd.verb == "look_closer" {
                                pending_sharp_frame = true;
                                let step_msg =
                                    "look_closer -> ok (next screenshot will be captured at sharp 1920px)"
                                        .to_string();
                                history.push(step_msg.clone());
                                self.append_task_step(task_id, step_msg);
                                turn_all_refused = false;
                                continue;
                            }
                            if cmd.verb == "look_back" {
                                let pages: Vec<u32> = cmd
                                    .args
                                    .get("pages")
                                    .and_then(Value::as_array)
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(Value::as_u64)
                                            .map(|n| n as u32)
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                pending_look_back = pages.clone();
                                let step_msg = format!(
                                    "look_back {:?} -> ok (will attach earlier screen(s) next turn)",
                                    pages
                                );
                                history.push(step_msg.clone());
                                self.append_task_step(task_id, step_msg);
                                turn_all_refused = false;
                                continue;
                            }
                            if cmd.verb == "switch_display" {
                                let target_disp = cmd.int("screen").max(1) as u32;
                                let total_displays = self.backend.displays().len().max(1) as u32;
                                if target_disp <= total_displays {
                                    if let Ok(mut ov) = self.active_display_override.lock() {
                                        *ov = Some(target_disp);
                                    }
                                    let step_msg = format!(
                                        "switch_display {target_disp} -> ok (next screenshot will show display #{target_disp})"
                                    );
                                    history.push(step_msg.clone());
                                    self.append_task_step(task_id, step_msg);
                                    turn_all_refused = false;
                                } else {
                                    let step_msg = format!(
                                        "switch_display {target_disp} -> error: only {total_displays} display(s) available"
                                    );
                                    history.push(step_msg.clone());
                                    self.append_task_step(task_id, step_msg);
                                }
                                turn_mutating_failed = true;
                                break;
                            }
                            if cmd.verb == "wait_screen" {
                                turn_wait_screen = true;
                                turn_all_refused = false;
                                let step_msg =
                                    "wait screen -> waiting for screen loading/change to settle"
                                        .to_string();
                                history.push(step_msg.clone());
                                self.append_task_step(task_id, step_msg);
                                break;
                            }

                            // After `open`, stop before running blind coordinate clicks/types
                            // (while allowing `open "App"` -> `press "Name"` or `wait`!).
                            if any_opened
                                && open_blocks_followup(&cmd)
                                && !provider.is_demo
                                && !matches!(mode, Mode::DryRun | Mode::Guide)
                            {
                                history.push(format!(
                                    "Stopped turn before '{}' so you can inspect the newly opened window first (use `press \"Name\"` right after `open` if you want to chain a named control).",
                                    cmd.raw
                                ));
                                turn_stop_stream = true;
                                break;
                            }

                            // Cap confident mutating steps per turn at MAX_STEPS_PER_TURN (6)
                            if (cmd.is_mutating() || cmd.verb == "open")
                                && turn_steps_executed >= MAX_STEPS_PER_TURN
                                && !provider.is_demo
                                && !matches!(mode, Mode::DryRun | Mode::Guide)
                            {
                                turn_stop_stream = true;
                                break;
                            }

                            // Recover dead-line blocker: skip commands proven to do nothing in prior turns
                            let rec_keys = if cmd.verb == "press" {
                                Some(cmd.keys_arg())
                            } else {
                                None
                            };
                            let rec_key = recover::line_key(&cmd.verb, &cmd.raw, rec_keys.as_deref());
                            if (cmd.is_mutating() || cmd.verb == "open")
                                && recover_engine.blocks(&cmd.verb, &rec_key)
                                && !provider.is_demo
                                && !matches!(mode, Mode::DryRun | Mode::Guide)
                            {
                                turn_outcome.acts.push(rec_key.clone());
                                turn_outcome.verbs.push(cmd.verb.clone());
                                turn_outcome.not_run.insert(rec_key);
                                turn_outcome.skipped_here += 1;
                                let skip_msg = format!(
                                    "{} -> skipped (unchanged in recent turns; try another approach)",
                                    cmd.raw
                                );
                                history.push(skip_msg.clone());
                                self.append_task_step(task_id, skip_msg);
                                continue;
                            }

                            if cmd.verb != "scroll" {
                                turn_all_scrolls = false;
                            }
                            turn_cmds_sig.push(cmd.raw.clone());
                            if cmd.draw.is_some() {
                                turn_had_draw = true;
                            }

                            // Mail reply Subject guard (`mail_subject.py` parity)
                            if matches!(cmd.verb.as_str(), "type" | "el_type") {
                                let target_el = self
                                    .resolve_hit_element(&cmd, &live_elements)
                                    .or_else(|| live_elements.focused_element().map(|(_, e)| e));
                                if done_check::is_kept_reply_subject(target_el, &effective_request) {
                                    let why = "That is the reply's Subject field (starts with Re:/Fwd:); do not overwrite it unless asked. Press Tab to move into the message body first.";
                                    history.push(format!("{} -> denied: {why}", cmd.raw));
                                    self.append_task_step(task_id, format!("{} -> 拦截：{why}", cmd.raw));
                                    turn_mutating_failed = true;
                                    break;
                                }
                            }

                            // Freefall `StartLaunch` up-front confirmation before `press win` + `type` + `press return`
                            if cmd.verb == "press"
                                && mode == Mode::Drive
                                && s.confirm_risky
                                && !s.full_trust_mode
                                && !provider.is_demo
                            {
                                let upcoming: Vec<Command> = parsed_batch[batch_idx + 1..]
                                    .iter()
                                    .filter_map(|p| match p {
                                        Parsed::Command(c) => Some(c.clone()),
                                        _ => None,
                                    })
                                    .collect();
                                if let Some(launch_text) = planned_start_launch_text(&cmd, &upcoming) {
                                    let approved = self
                                        .request_user_confirmation(
                                            &cmd,
                                            format!("通过开始菜单搜索并启动「{launch_text}」"),
                                            0.75,
                                            &frame,
                                            None,
                                            task_id,
                                            task_generation,
                                        )
                                        .await;
                                    if !approved {
                                        let why = format!("user did not confirm Start launch '{launch_text}'");
                                        history.push(format!("{} -> denied: {why}", cmd.raw));
                                        self.append_task_step(task_id, format!("已取消开始菜单启动：{launch_text}"));
                                        turn_mutating_failed = true;
                                        break;
                                    }
                                }
                            }

                            // Handle `point "Click the Apply button"` pointer-lane command
                            if cmd.verb == "point" {
                                let desc = cmd.str_arg("text").unwrap_or("").trim().to_string();
                                let wuming_for_point = provider.profile.clone().map(|p| {
                                    (p, provider.api_key.clone(), provider.official_auth.clone())
                                });
                                let pt_res = self
                                    .point_instruction_with_model(&desc, wuming_for_point)
                                    .await;
                                match pt_res {
                                    Ok(lines_out) => {
                                        let joined = lines_out.join("; ");
                                        let log = format!("{} -> ok ({joined})", cmd.raw);
                                        history.push(log.clone());
                                        self.append_task_step(task_id, log);
                                        any_acted = true;
                                        ever_acted = true;
                                        total_mutating_actions = total_mutating_actions.saturating_add(1);
                                        turn_steps_executed += 1;
                                        turn_expect_change = true;
                                        turn_all_refused = false;
                                        turn_outcome.acts.push(rec_key);
                                        turn_outcome.verbs.push("point".into());
                                    }
                                    Err(err) => {
                                        let log = format!("{} -> error: {err}", cmd.raw);
                                        history.push(log.clone());
                                        self.append_task_step(task_id, log);
                                        turn_outcome.refused.insert(rec_key, err);
                                        turn_mutating_failed = true;
                                        break;
                                    }
                                }
                                continue;
                            }

                            if let Some(prev_fg) = turn_opened_front_hwnd.take() {
                                if matches!(cmd.verb.as_str(), "type" | "el_type" | "press" | "el_named")
                                    && !provider.is_demo
                                    && mode == Mode::Drive
                                {
                                    let wait_t0 = Instant::now();
                                    while wait_t0.elapsed() < Duration::from_secs(4) {
                                        if cancel.is_cancelled() {
                                            return None;
                                        }
                                        let cur_fg = self.backend.frontmost_window_id();
                                        if cur_fg != 0 && cur_fg != prev_fg {
                                            tokio::time::sleep(Duration::from_millis(180)).await;
                                            break;
                                        }
                                        tokio::time::sleep(Duration::from_millis(60)).await;
                                    }
                                }
                            }

                            if cmd.verb == "open" {
                                any_opened = true;
                                turn_opened_front_hwnd = Some(self.backend.frontmost_window_id());
                            }
                            if cmd.verb == "answer" {
                                if let Some(ans) = cmd.str_arg("text") {
                                    final_answer = Some(ans.to_string());
                                    ever_said_or_answered = true;
                                }
                            }
                            if cmd.verb == "say" {
                                if let Some(said) = cmd.str_arg("text") {
                                    if !said.trim().is_empty() {
                                        turn_saids.push(said.to_string());
                                        ever_said_or_answered = true;
                                        if final_answer.is_none() {
                                            final_answer = Some(said.to_string());
                                        }
                                    }
                                }
                                if !any_acted && mode != Mode::Guide {
                                    needs_input = true;
                                }
                            }

                            // Resolve `press "Name"` / `press role "Name"` against live UIA (up to 6s wait)
                            let mut exec_cmd = cmd.clone();
                            if cmd.verb == "el_named" {
                                match self
                                    .resolve_named_press(
                                        &cmd,
                                        binding,
                                        &frame,
                                        &mut live_elements,
                                        &seen_layers,
                                        &cancel,
                                    )
                                    .await
                                {
                                    Ok(n) => {
                                        let mut m = serde_json::Map::new();
                                        m.insert("n".into(), json!(n));
                                        exec_cmd = Command {
                                            verb: "el_press".into(),
                                            args: m,
                                            raw: cmd.raw.clone(),
                                            index: cmd.index,
                                            source: cmd.source.clone(),
                                            draw: None,
                                        };
                                    }
                                    Err(refusal_msg) => {
                                        if cancel.is_cancelled() {
                                            return None;
                                        }
                                        history.push(refusal_msg.clone());
                                        self.append_task_step(task_id, refusal_msg.clone());
                                        turn_outcome.acts.push(rec_key.clone());
                                        turn_outcome.verbs.push("el_named".into());
                                        turn_outcome.refused.insert(rec_key, refusal_msg);
                                        turn_mutating_failed = true;
                                        break;
                                    }
                                }
                            }

                            // Pre-action freshness/drift guard (only for the first action of the turn;
                            // later steps in a multi-step chain naturally act on the UI updated by step 1!)
                            let mut drift_points: Vec<(i64, i64)> = Vec::new();
                            match exec_cmd.verb.as_str() {
                                "click" | "double" | "scroll" | "move" | "point_at" => {
                                    drift_points.push((exec_cmd.int("x"), exec_cmd.int("y")));
                                }
                                "drag" => {
                                    drift_points.push((exec_cmd.int("x1"), exec_cmd.int("y1")));
                                    drift_points.push((exec_cmd.int("x2"), exec_cmd.int("y2")));
                                }
                                "el_press" | "el_type" | "el_focus" => {
                                    if let Some(n) = exec_cmd.args.get("n").and_then(Value::as_u64) {
                                        if let Some(el) = live_elements.get(n as u32) {
                                            drift_points.push(el.center());
                                        }
                                    }
                                }
                                _ => {}
                            }
                            let needs_fresh_guard = !any_acted
                                && exec_cmd.is_mutating()
                                && !matches!(
                                    exec_cmd.verb.as_str(),
                                    "point_at" | "copy" | "hold" | "release"
                                )
                                && !provider.is_demo
                                && !matches!(mode, Mode::DryRun | Mode::Guide);
                            if needs_fresh_guard {
                                let mut stale_reason: Option<String> = None;
                                if turn_front_hwnd != 0 {
                                    let live_fg = self.backend.frontmost_window_id();
                                    if live_fg != 0 && live_fg != turn_front_hwnd {
                                        stale_reason = Some(
                                            "another window came to the front after your screenshot; inspect the fresh screen before acting"
                                                .into(),
                                        );
                                    }
                                }
                                if stale_reason.is_none()
                                    && !drift_points.is_empty()
                                    && !insist_next_click
                                {
                                    if let (Some(ref st), Some(ref before_raw)) =
                                        (&sayhand_store, &turn_raw_frame)
                                    {
                                        if let Some(now_raw) = st.latest() {
                                            if now_raw.display_id != before_raw.display_id {
                                                stale_reason = Some(
                                                    "the active display changed after your screenshot".into(),
                                                );
                                            } else {
                                                for (px, py) in drift_points.iter().copied() {
                                                    let gx = (frame.region[0]
                                                        + (px as f64 / frame.width.max(1) as f64)
                                                            * frame.region[2])
                                                        .round() as i32;
                                                    let gy = (frame.region[1]
                                                        + (py as f64 / frame.height.max(1) as f64)
                                                            * frame.region[3])
                                                        .round() as i32;
                                                    if matches!(
                                                        st.drift(
                                                            before_raw,
                                                            &now_raw,
                                                            FrameRect::around(gx, gy, 60, 40),
                                                        ),
                                                        Drift::Changed
                                                    ) {
                                                        stale_reason = Some(
                                                            "the target area changed after your screenshot (aborted action to avoid mis-targeting)".into(),
                                                        );
                                                        insist_next_click = true;
                                                        turn_insist_used = true;
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        let rt_chk = self.clone();
                                        let s_chk = s.clone();
                                        let max_w = frame.width;
                                        if let Ok(Some((live_disp, live_jpeg))) =
                                            tokio::task::spawn_blocking(move || {
                                                let (scope, _) = rt_chk.resolve_scope(&s_chk).ok()?;
                                                rt_chk.backend.peek_frame_jpeg(
                                                    &scope,
                                                    s_chk.hide_password_managers,
                                                    max_w,
                                                )
                                            })
                                            .await
                                        {
                                            if live_disp != frame.display_id {
                                                stale_reason = Some(
                                                    "the active display changed after your screenshot".into(),
                                                );
                                            } else {
                                                for (px, py) in drift_points.iter().copied() {
                                                    if region_drifted(
                                                        &frame.jpeg_bytes,
                                                        &live_jpeg,
                                                        px,
                                                        py,
                                                    )
                                                    .unwrap_or(false)
                                                    {
                                                        stale_reason = Some(
                                                            "the target area changed after your screenshot (aborted action to avoid mis-targeting)".into(),
                                                        );
                                                        insist_next_click = true;
                                                        turn_insist_used = true;
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(why) = stale_reason {
                                    let log_line = format!("{} -> skipped: {}", cmd.raw, why);
                                    history.push(log_line.clone());
                                    self.append_task_step(
                                        task_id,
                                        format!("防误操作拦截：{}（{why}）", cmd.raw),
                                    );
                                    turn_mutating_failed = true;
                                    turn_drifted_abort = true;
                                    turn_all_refused = false;
                                    break;
                                }
                            }

                            // Capture exact pre-action baseline before the first mutating action
                            if (exec_cmd.is_mutating() || exec_cmd.verb == "open")
                                && turn_act_start_t.is_none()
                            {
                                turn_act_start_t = Some(self.started_at.elapsed().as_secs_f64());
                                turn_act_instant = Some(Instant::now());
                                if !provider.is_demo && !matches!(mode, Mode::DryRun | Mode::Guide) {
                                    let rt_pre = self.clone();
                                    let s_pre = s.clone();
                                    let max_w = frame.width;
                                    let peeked = tokio::task::spawn_blocking(move || {
                                        let (scope, _) = rt_pre.resolve_scope(&s_pre).ok()?;
                                        rt_pre
                                            .backend
                                            .peek_frame_jpeg(&scope, s_pre.hide_password_managers, max_w)
                                            .map(|(_, bytes)| bytes)
                                    })
                                    .await
                                    .ok()
                                    .flatten();
                                    before_act_jpeg =
                                        Some(peeked.unwrap_or_else(|| frame.jpeg_bytes.clone()));
                                }
                            }

                            let step_before_table = live_elements.clone();
                            let step_before_fg = self.backend.frontmost_window_id();
                            let step_target_el = self
                                .resolve_hit_element(&exec_cmd, &live_elements)
                                .cloned()
                                .or_else(|| {
                                    matches!(exec_cmd.verb.as_str(), "type" | "press")
                                        .then(|| live_elements.focused_element().map(|(_, e)| e.clone()))
                                        .flatten()
                                });

                            // Freefall `system_items` + `permission_prompts` guard: block unrequested OS power/session
                            // controls (Shut Down / Restart / Sign Out / Lock) and UAC/permission prompts!
                            if exec_cmd.is_mutating() && !provider.is_demo && mode != Mode::Guide {
                                let live_front_name = self.backend.frontmost_app();
                                if let Some(sys_verdict) = crate::safety::check_system_or_permission(
                                    live_front_name.as_deref(),
                                    step_target_el.as_ref(),
                                    &effective_request,
                                ) {
                                    match sys_verdict.action {
                                        SafetyAction::Deny => {
                                            let msg = format!("denied: {}", sys_verdict.reason);
                                            history.push(format!("{} -> {msg}", cmd.raw));
                                            self.append_task_step(task_id, format!("安全拦截：{}", sys_verdict.reason));
                                            turn_outcome.refused.insert(rec_key, msg);
                                            turn_mutating_failed = true;
                                            break;
                                        }
                                        SafetyAction::Confirm => {
                                            let approved = self
                                                .request_user_confirmation(
                                                    &exec_cmd,
                                                    sys_verdict.reason.clone(),
                                                    sys_verdict.risk,
                                                    &frame,
                                                    step_target_el.as_ref(),
                                                    task_id,
                                                    task_generation,
                                                )
                                                .await;
                                            if !approved {
                                                let msg = format!("denied: user did not confirm ({})", sys_verdict.reason);
                                                history.push(format!("{} -> {msg}", cmd.raw));
                                                self.append_task_step(task_id, format!("已取消：{}", sys_verdict.reason));
                                                turn_outcome.refused.insert(rec_key, msg);
                                                turn_mutating_failed = true;
                                                break;
                                            }
                                        }
                                        SafetyAction::Allow => {}
                                    }
                                }
                            }

                            let disp_t0 = Instant::now();
                            let outcome = self
                                .dispatch_single_command(
                                    &exec_cmd,
                                    mode,
                                    binding,
                                    &frame,
                                    &live_elements,
                                    task_id,
                                    turn,
                                    task_generation,
                                )
                                .await;
                            let disp_ms = disp_t0.elapsed().as_millis() as u64;
                            let cmd_ok =
                                !outcome.starts_with("denied") && !outcome.starts_with("error");
                            let trace_note = {
                                let raw_safe = if matches!(exec_cmd.verb.as_str(), "type" | "el_type") {
                                    format!(
                                        "{} [len={}]",
                                        exec_cmd.verb,
                                        exec_cmd
                                            .str_arg("text")
                                            .map(|t| t.chars().count())
                                            .unwrap_or(0)
                                    )
                                } else {
                                    redact_secrets(&cmd.raw)
                                };
                                let out_short: String =
                                    redact_secrets(&outcome).chars().take(120).collect();
                                Some(format!("{raw_safe} -> {out_short}"))
                            };
                            self.clock.record(&ActionClock {
                                ts: chrono::Utc::now().timestamp_millis(),
                                task_id,
                                turn,
                                cmd_id: format!("t{task_id}-{turn}-{}", cmd.index),
                                verb: cmd.verb.clone(),
                                mode: mode.as_str().into(),
                                ok: cmd_ok,
                                observation_ms: obs_ms,
                                transport_ms: 0,
                                inference_ms: inf_ms,
                                dispatch_ms: disp_ms,
                                app_response_ms: 0,
                                feedback_ms: obs_ms + inf_ms + disp_ms,
                                note: trace_note,
                            });

                            let mut repeat_click_note = String::new();
                            if cmd_ok && matches!(exec_cmd.verb.as_str(), "click" | "double") {
                                let pt = (exec_cmd.int("x"), exec_cmd.int("y"));
                                turn_last_click_pt = Some(pt);
                                let times = if let Some(entry) = click_counts
                                    .iter_mut()
                                    .find(|e| close_click_point((e.0, e.1), pt))
                                {
                                    entry.2 += 1;
                                    entry.2
                                } else {
                                    click_counts.push((pt.0, pt.1, 1));
                                    1
                                };
                                if times > 1 {
                                    repeat_click_note = format!(
                                        " [note: clicked this same spot {times} times now; if nothing happens, try `press #N`, `press \"Name\"`, a shortcut, or different approach]"
                                    );
                                }
                            } else if cmd_ok && exec_cmd.verb == "el_press" {
                                if let Some(ref hit) = step_target_el {
                                    turn_last_click_pt = Some(hit.center());
                                    let rk = readback::role_key(&hit.role);
                                    if matches!(rk.as_str(), "statictext" | "text" | "label")
                                        && hit.w > 0
                                        && hit.h > 0
                                    {
                                        turn_last_row_rect = Some([hit.x, hit.y, hit.w, hit.h]);
                                    }
                                }
                            }

                            let is_sensitive_type = matches!(exec_cmd.verb.as_str(), "type" | "el_type")
                                && (step_target_el.as_ref().is_some_and(|e| e.is_password())
                                    || outcome.contains("secure_field")
                                    || outcome.contains("password")
                                    || outcome.contains("credential")
                                    || outcome.contains("payment"));

                            let safe_log = if matches!(exec_cmd.verb.as_str(), "type" | "el_type") {
                                if is_sensitive_type {
                                    format!(
                                        "{} -> {}",
                                        typed_summary(exec_cmd.str_arg("text").unwrap_or(""), &outcome),
                                        outcome
                                    )
                                } else {
                                    format!("{} -> {}", redact_secrets(&cmd.raw), outcome)
                                }
                            } else {
                                format!("{} -> {}{}", cmd.raw, outcome, repeat_click_note)
                            };
                            if cmd_ok {
                                turn_all_refused = false;
                            }
                            history.push(safe_log.clone());
                            self.append_task_step(task_id, safe_log);

                            if exec_cmd.is_mutating() || exec_cmd.verb == "open" {
                                turn_outcome.acts.push(rec_key.clone());
                                turn_outcome.verbs.push(cmd.verb.clone());
                                ran_records.push(RanRecord {
                                    turn,
                                    verb: cmd.verb.clone(),
                                    ok: cmd_ok,
                                    asked: outcome.contains("confirm"),
                                    element: step_target_el.clone(),
                                    text: if is_sensitive_type {
                                        String::new()
                                    } else {
                                        exec_cmd.str_arg("text").unwrap_or("").to_string()
                                    },
                                    keys: if exec_cmd.verb == "press" {
                                        exec_cmd.keys_arg()
                                    } else {
                                        Vec::new()
                                    },
                                    table: (turn == 1 && ran_records.is_empty())
                                        .then(|| turn_start_elements.clone()),
                                });

                                if cmd_ok {
                                    any_acted = true;
                                    ever_acted = true;
                                    total_mutating_actions = total_mutating_actions.saturating_add(1);
                                    turn_steps_executed += 1;
                                    if matches!(
                                        exec_cmd.verb.as_str(),
                                        "click"
                                            | "double"
                                            | "el_press"
                                            | "open"
                                            | "type"
                                            | "el_type"
                                    ) || (exec_cmd.verb == "press"
                                        && exec_cmd.keys_arg().iter().any(|k| k == "return"))
                                    {
                                        turn_expect_change = true;
                                    }
                                    if let Some(ref mut rec) = recorder {
                                        rec.acknowledge(&exec_cmd, step_target_el.as_ref());
                                    }

                                    // Freefall Per-Step Act-Then-Read-Back (`readback.py` parity)
                                    if s.per_step_readback
                                        && !provider.is_demo
                                        && !matches!(mode, Mode::DryRun | Mode::Guide)
                                    {
                                        let focus_before = step_before_table
                                            .focused_element()
                                            .map(|(_, e)| e);
                                        if let Some(rb_kind) = readback::kind_of(&exec_cmd, focus_before) {
                                            let (rb_res, fresh_tbl) = self
                                                .run_step_readback(
                                                    &exec_cmd,
                                                    rb_kind,
                                                    step_target_el.as_ref(),
                                                    binding,
                                                    &frame,
                                                    &step_before_table,
                                                    before_act_jpeg.as_deref(),
                                                    step_before_fg,
                                                    is_sensitive_type,
                                                    &cancel,
                                                )
                                                .await;
                                            live_elements = fresh_tbl;
                                            if !rb_res.feedback.is_empty() {
                                                history.push(rb_res.feedback.clone());
                                                self.record_task_step_quiet(
                                                    task_id,
                                                    format!("回读反馈：{}", rb_res.feedback),
                                                );
                                            }
                                            if rb_res.failed() {
                                                turn_mutating_failed = true;
                                                break;
                                            }
                                        }
                                    }
                                } else {
                                    turn_outcome.refused.insert(rec_key, outcome.clone());
                                    turn_mutating_failed = true;
                                    let low_out = outcome.to_ascii_lowercase();
                                    if self.backend.platform() == Platform::Windows
                                        && mode == Mode::Background
                                        && (low_out.contains("need drive mode")
                                            || low_out.contains("type_not_delivered")
                                            || low_out.contains("background_focus"))
                                    {
                                        turn_win_bg_limitation = true;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
                if turn_done || turn_mutating_failed || turn_wait_screen || turn_stop_stream {
                    if let Some(handle) = stream_task.take() {
                        handle.abort();
                    }
                    break;
                }
            }

            if !turn_insist_used {
                insist_next_click = false;
            }
            prev_turn_had_rejected = turn_had_rejected;

            let assistant_turn_text = if !executed_lines_for_assistant.is_empty() {
                executed_lines_for_assistant.join("\n")
            } else {
                strip_think_and_fences(&raw_turn_text)
            };
            if !assistant_turn_text.trim().is_empty() {
                conversation.push(ChatMessage::Assistant {
                    content: assistant_turn_text,
                    reasoning: None,
                    reasoning_signature: None,
                    tool_calls: Vec::new(),
                });
            }
            if history.len() > 60 {
                let drop_n = history.len() - 60;
                history.drain(0..drop_n);
                history_archived_len = history_archived_len.saturating_sub(drop_n);
            }
            self.sync_active_scratch(
                task_id,
                &effective_request,
                &history,
                &scratch_notes,
                &conversation,
            );

            if cancel.is_cancelled() {
                return None;
            }

            let eff_act_start_t =
                turn_act_start_t.unwrap_or_else(|| self.started_at.elapsed().as_secs_f64());

            if turn_wait_screen && !provider.is_demo && !matches!(mode, Mode::DryRun | Mode::Guide) {
                let (changed, settled) = self
                    .wait_for_screen_long(eff_act_start_t, &turn_churn, &cancel)
                    .await;
                if cancel.is_cancelled() {
                    return None;
                }
                carried_obs = settled;
                no_change_streak = 0;
                if !changed {
                    history.push(
                        "wait screen timed out (25s) with no major screen change; check the latest screenshot to decide next step."
                            .into(),
                    );
                }
                continue;
            }

            if turn_drifted_abort {
                continue;
            }

            if turn_win_bg_limitation {
                win_bg_blocked_count += 1;
                if win_bg_blocked_count >= 2 || turn == max_turns {
                    let msg = "当前处于「后台默默干」模式，Windows 限制后台模式无法向浏览器/网页发送组合快捷键或打字。请点击悬浮球下方切换到「驾驶接管」模式后再试，就能直接帮你操作啦！".to_string();
                    self.record_past_task(&effective_request, &scratch_notes, &history, "needs_drive");
                    return Some(SingleTaskOutcome {
                        state: "failed".into(),
                        outcome: "needs_drive".into(),
                        summary: msg,
                        answer: final_answer,
                        routine_candidate: None,
                    });
                }
            }

            // Smart screen settle + row-band redraw check + direct before/after pixel diff + Red-Ring Press Zoom
            let mut screen_changed = true;
            if any_acted && !provider.is_demo && !matches!(mode, Mode::DryRun | Mode::Guide) {
                let eff_act_instant = turn_act_instant.unwrap_or_else(Instant::now);
                let next_cap_w = s.max_width.clamp(640, 1088);
                let (ring_changed, mut settled) = self
                    .wait_for_screen_settle(
                        eff_act_start_t,
                        eff_act_instant,
                        &turn_churn,
                        any_opened,
                        next_cap_w,
                        skip_uia,
                        &cancel,
                    )
                    .await;
                if cancel.is_cancelled() {
                    return None;
                }
                // Freefall `redraw.py` parity: when clicking a static-text row inside a menu/popover,
                // wait briefly up to REDRAW_WAIT_MS if the checkbox/checkmark band hasn't repainted yet.
                if let (Some(row_rect), Some(pre_jpg)) = (turn_last_row_rect, before_act_jpeg.as_deref()) {
                    let already_repainted = settled.as_ref().is_some_and(|(pf, _)| {
                        redraw::band_changed(pre_jpg, &pf.jpeg_bytes, row_rect, turn_last_click_pt)
                    });
                    if !already_repainted {
                        tokio::select! {
                            _ = cancel.cancelled() => return None,
                            _ = tokio::time::sleep(Duration::from_millis(redraw::REDRAW_QUIET_MS)) => {}
                        }
                        let rt_rd = self.clone();
                        if let Ok(Ok((f2, e2, _))) = tokio::task::spawn_blocking(move || {
                            rt_rd.observe_with_options(Some(next_cap_w), skip_uia)
                        })
                        .await
                        {
                            settled = Some((f2, e2));
                        }
                    }
                }

                let direct_changed = match (before_act_jpeg.as_deref(), settled.as_ref()) {
                    (Some(pre_jpg), Some((post_f, _)))
                        if post_f.width == frame.width && post_f.height == frame.height =>
                    {
                        frames_visibly_differ(pre_jpg, &post_f.jpeg_bytes, turn_last_click_pt)
                    }
                    _ => ring_changed,
                };
                let ax_changed = settled.as_ref().is_some_and(|(_, post_e)| {
                    !turn_start_elements.elements.is_empty()
                        && !post_e.elements.is_empty()
                        && readback::table_signature(&turn_start_elements)
                            != readback::table_signature(post_e)
                });
                screen_changed = direct_changed || ax_changed;
                carried_obs = settled;

                if turn_expect_change && !screen_changed {
                    no_change_streak += 1;
                    if let Some(pt) = turn_last_click_pt {
                        pending_press_zoom = Some((pt.0, pt.1, frame.width, frame.height));
                    }
                    let warn = if turn_last_click_pt.is_some() {
                        format!(
                            "WARNING: Screen did NOT visibly change after your last click (streak {no_change_streak}/4). An enlarged RED-RING close-up of your exact click spot is attached next turn — inspect whether you missed by a few pixels, hit an inactive area, or should try `press #N` / `press \"Name\"` / keyboard shortcut."
                        )
                    } else {
                        format!(
                            "WARNING: Screen did NOT visibly change after the last action(s) (streak {no_change_streak}/4). Do NOT claim done; try another approach (e.g. `press \"Name\"`, keyboard shortcut, scrolling, or `open \"https://...\"`)."
                        )
                    };
                    history.push(warn);
                    if turn_done {
                        turn_done = false;
                        self.append_task_step(
                            task_id,
                            "校验拦截：动作执行后屏幕画面没有任何变化，已附带红圈放大图重新核查".into(),
                        );
                    }
                    if no_change_streak >= 4 {
                        let msg = if self.backend.platform() == Platform::Windows
                            && mode == Mode::Background
                        {
                            "操作已发出，但目标窗口画面连续没有变化（Windows 后台模式对浏览器网页输入有限制）。请点击悬浮球下方切换到「驾驶接管」模式再试。".to_string()
                        } else {
                            "连续 4 轮操作后屏幕画面都没有发生变化，未能完成该操作，请检查目标窗口是否在前台或换一种说法再试。".to_string()
                        };
                        self.record_past_task(&effective_request, &scratch_notes, &history, "no_change");
                        return Some(SingleTaskOutcome {
                            state: "failed".into(),
                            outcome: "no_change".into(),
                            summary: msg,
                            answer: final_answer,
                            routine_candidate: None,
                        });
                    }
                } else {
                    no_change_streak = 0;
                }
            }

            // Freefall Recover engine: detect stuck loops, track dead lines, and inject recovery guidance
            if !turn_outcome.acts.is_empty() || !turn_outcome.refused.is_empty() {
                turn_outcome.changed = screen_changed;
                let verdict = recover_engine.end_turn(turn_outcome);
                for fb in verdict.feedback {
                    history.push(fb);
                }
                if let Some(stuck_why) = verdict.stuck {
                    if !turn_done {
                        let msg = format!("检测到操作陷入原地循环（{stuck_why}），已自动停止。");
                        self.record_past_task(&effective_request, &scratch_notes, &history, "stuck");
                        return Some(SingleTaskOutcome {
                            state: "failed".into(),
                            outcome: "stuck".into(),
                            summary: msg,
                            answer: final_answer,
                            routine_candidate: None,
                        });
                    }
                }
            }

            // Freefall `table_proof` fast verified early-done (saves an entire extra LLM turn on pure searches & pause!)
            if !turn_done
                && any_acted
                && !turn_mutating_failed
                && !provider.is_demo
                && !matches!(mode, Mode::DryRun | Mode::Guide)
                && !done_check::risky_task(&effective_request)
                && !done_check::has_pending_plan_words(&raw_turn_text)
                && !done_check::retyped_same_append(&ran_records)
            {
                if let Some((_, ref post_el)) = carried_obs {
                    if done_check::pause_proved(&effective_request, &ran_records, post_el) {
                        self.record_past_task(&effective_request, &scratch_notes, &history, "completed");
                        return Some(SingleTaskOutcome {
                            state: "done".into(),
                            outcome: "completed".into(),
                            summary: "已暂停播放".into(),
                            answer: final_answer,
                            routine_candidate: None,
                        });
                    }
                    if done_check::search_proved(
                        &effective_request,
                        &ran_records,
                        post_el,
                        start_table.as_ref(),
                    ) {
                        self.record_past_task(&effective_request, &scratch_notes, &history, "completed");
                        return Some(SingleTaskOutcome {
                            state: "done".into(),
                            outcome: "completed".into(),
                            summary: "已完成搜索并显示结果页".into(),
                            answer: final_answer,
                            routine_candidate: None,
                        });
                    }
                }
            }

            // Anti-hallucination & Freefall Done Verification suite before accepting `done`:
            if turn_done {
                if mode != Mode::Guide && !ever_acted && !ever_said_or_answered && turn_had_draw {
                    turn_done = false;
                    history.push(
                        "Refused done: you only drew overlay annotations without performing the requested action. Execute the action or explain with say.".into(),
                    );
                }
            }

            if turn_done
                && any_acted
                && turn_expect_change
                && !provider.is_demo
                && !matches!(mode, Mode::DryRun | Mode::Guide)
                && turn < max_turns
            {
                turn_done = false;
                history.push(
                    "Do not write `done` on the same turn right after an action: inspect this fresh post-action screenshot to confirm the goal actually succeeded, and if so write `done \"...\"` now."
                        .into(),
                );
            }

            if turn_done
                && !compound_guard_used
                && total_mutating_actions <= 1
                && sayhand_phrases::is_compound_multi_step_request(&effective_request)
                && !provider.is_demo
                && !matches!(mode, Mode::DryRun | Mode::Guide)
                && turn < max_turns
            {
                compound_guard_used = true;
                turn_done = false;
                history.push(format!(
                    "HOLD ON: \"{effective_request}\" is a MULTI-STEP request, and you have only executed {total_mutating_actions} action so far! Inspect the current screenshot carefully and complete ALL remaining step(s) (e.g. the '然后 / 再...' part) before writing `done`."
                ));
                self.append_task_step(
                    task_id,
                    "多步任务校验：检测到复合指令仅执行了第一步，自动核查并继续后续步骤".into(),
                );
            }

            // Freefall `done_state` + `done_proof` + `done_recheck` + `setting_value` verification (bounded to 2 send-backs)
            if turn_done
                && !provider.is_demo
                && !matches!(mode, Mode::DryRun | Mode::Guide)
                && done_sent_back < 2
                && turn < max_turns
            {
                let check_table = carried_obs
                    .as_ref()
                    .map(|(_, e)| e)
                    .unwrap_or(&live_elements);
                let mut reject_fb: Option<String> = None;
                if let Some((_why, fb)) =
                    done_check::check_done_state(&effective_request, start_url.as_deref(), check_table)
                {
                    reject_fb = Some(fb);
                } else if let Some(fb) = done_check::check_done_contradictions(
                    &effective_request,
                    &done_summary,
                    &ran_records,
                    check_table,
                ) {
                    reject_fb = Some(fb);
                } else if done_check::is_setting_task_heuristic(&effective_request) {
                    if let Some(why) = self
                        .verify_setting_state(&provider, &effective_request, check_table)
                        .await
                    {
                        reject_fb = Some(format!(
                            "You wrote done, but the live control state contradicts it: {why}. Check the element list value (= 1 on, = 0 off) and set the control to the requested state before writing done."
                        ));
                    }
                }
                if let Some(fb) = reject_fb {
                    done_sent_back += 1;
                    turn_done = false;
                    history.push(fb.clone());
                    self.append_task_step(
                        task_id,
                        format!("完成核验未通过（第 {done_sent_back} 次）：已打回继续修正"),
                    );
                }
            }

            let has_dedicated_decider = s
                .decider_override
                .as_deref()
                .is_some_and(|d| !d.trim().is_empty() && !d.eq_ignore_ascii_case("local"));
            if turn_done
                && has_dedicated_decider
                && !provider.is_demo
                && !matches!(mode, Mode::DryRun | Mode::Guide)
                && (ever_acted || (!ever_said_or_answered && final_answer.is_none()))
            {
                let verify_frame = if let Some((ref f, _)) = carried_obs {
                    Some(f.clone())
                } else {
                    self.observe().ok().map(|(f, e, _)| {
                        carried_obs = Some((f.clone(), e));
                        f
                    })
                };
                if let Some(vf) = verify_frame {
                    let recent_summary = history
                        .iter()
                        .rev()
                        .take(5)
                        .rev()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; ");
                    let rich_summary = if recent_summary.is_empty() {
                        done_summary.clone()
                    } else {
                        format!("{done_summary} (recent steps: {recent_summary})")
                    };
                    if let Some((verified, conf, reason)) = self
                        .verify_done_visually(&provider, &effective_request, &rich_summary, &vf)
                        .await
                    {
                        if cancel.is_cancelled() {
                            return None;
                        }
                        if !verified && conf >= 0.75 {
                            let note = format!(
                                "Verification rejected done (confidence {conf:.2}): {reason}. Look carefully at the current screenshot and finish the remaining step(s) before writing done."
                            );
                            history.push(note);
                            self.append_task_step(
                                task_id,
                                format!("画面核验未通过（{reason}），继续执行下一步"),
                            );
                            if turn < max_turns {
                                turn_done = false;
                            } else {
                                let msg = format!(
                                    "未能确认任务已完成（当前屏幕显示：{reason}）。"
                                );
                                self.record_past_task(&effective_request, &scratch_notes, &history, "unverified");
                                return Some(SingleTaskOutcome {
                                    state: "failed".into(),
                                    outcome: "unverified".into(),
                                    summary: msg,
                                    answer: final_answer,
                                    routine_candidate: None,
                                });
                            }
                        }
                    }
                }
            }

            if turn_done {
                let candidate = recorder
                    .as_ref()
                    .and_then(|r| r.finish("done", &effective_request))
                    .and_then(|r| serde_json::to_value(r).ok());
                self.record_past_task(&effective_request, &scratch_notes, &history, "completed");
                return Some(SingleTaskOutcome {
                    state: "done".into(),
                    outcome: "completed".into(),
                    summary: done_summary,
                    answer: final_answer,
                    routine_candidate: candidate,
                });
            }

            if !turn_had_cmd && !turn_had_rejected && final_answer.is_none() {
                let natural = strip_think_and_fences(&raw_turn_text);
                if !natural.is_empty() {
                    let _ = self.event_tx.send(PiDiveEvent::Say {
                        text: natural.clone(),
                    });
                    self.record_past_task(&effective_request, &scratch_notes, &history, "replied");
                    return Some(SingleTaskOutcome {
                        state: "done".into(),
                        outcome: "completed".into(),
                        summary: natural.clone(),
                        answer: Some(natural),
                        routine_candidate: None,
                    });
                }
            }

            // Freefall `say_turn.py` parity: distinguish confirmation ask vs progress narration vs genuine user question!
            if needs_input && !any_acted && mode != Mode::Guide {
                if let Some(ask_line) = done_check::said_confirm_ask(&turn_saids, &effective_request) {
                    let synth_cmd = Command {
                        verb: "say".into(),
                        args: serde_json::Map::new(),
                        raw: ask_line.clone(),
                        index: 0,
                        source: None,
                        draw: None,
                    };
                    let approved = self
                        .request_user_confirmation(
                            &synth_cmd,
                            ask_line,
                            0.85,
                            &frame,
                            None,
                            task_id,
                            task_generation,
                        )
                        .await;
                    if approved {
                        history.push(
                            "The user confirmed your question — proceed with the requested action now."
                                .into(),
                        );
                        self.append_task_step(task_id, "用户已确认，继续执行后续操作".into());
                        continue;
                    } else {
                        self.record_past_task(&effective_request, &scratch_notes, &history, "stopped");
                        return Some(SingleTaskOutcome {
                            state: "stopped".into(),
                            outcome: "stopped".into(),
                            summary: "用户取消了该操作".into(),
                            answer: final_answer,
                            routine_candidate: None,
                        });
                    }
                }
                if done_check::is_narration_only(&turn_saids, &effective_request)
                    && !say_narration_retried
                    && turn < max_turns
                {
                    say_narration_retried = true;
                    history.push(done_check::SAY_ONLY_FEEDBACK.into());
                    self.record_task_step_quiet(
                        task_id,
                        "检测到仅口头播报未执行动作，自动提醒模型立即下发操作指令".into(),
                    );
                    continue;
                }
                let summary = final_answer
                    .clone()
                    .unwrap_or_else(|| "需要你补充信息或确认后再继续".into());
                self.record_past_task(&effective_request, &scratch_notes, &history, "needs_input");
                return Some(SingleTaskOutcome {
                    state: "done".into(),
                    outcome: "needs_input".into(),
                    summary,
                    answer: final_answer,
                    routine_candidate: None,
                });
            }

            if mode == Mode::Guide {
                let summary = final_answer
                    .clone()
                    .unwrap_or_else(|| "已在屏幕上标注说明，等待你的下一步操作".into());
                self.record_past_task(&effective_request, &scratch_notes, &history, "completed");
                return Some(SingleTaskOutcome {
                    state: "done".into(),
                    outcome: "completed".into(),
                    summary,
                    answer: final_answer,
                    routine_candidate: None,
                });
            }

            if mode == Mode::DryRun {
                let summary = final_answer.clone().unwrap_or_else(|| {
                    if turn_cmds_sig.is_empty() && turn_had_rejected {
                        "试跑规划未生成有效动作（模型输出语法异常），请重试或切换视觉模型".into()
                    } else {
                        format!("试跑规划完成（共 {} 步，未真实操作键鼠）", turn_cmds_sig.len())
                    }
                });
                return Some(SingleTaskOutcome {
                    state: "done".into(),
                    outcome: "completed".into(),
                    summary,
                    answer: final_answer,
                    routine_candidate: None,
                });
            }

            let cur_sig = turn_cmds_sig.join(" | ");
            if !cur_sig.is_empty()
                && !turn_all_scrolls
                && cur_sig == prev_turn_sig
                && pending_inspect.is_none()
                && pending_press_zoom.is_none()
                && !pending_sharp_frame
            {
                same_sig_streak += 1;
                if same_sig_streak >= 2 && (!screen_changed || turn_mutating_failed) {
                    let summary = "连续多轮重复执行相同动作但画面未产生预期变化，已自动停止，避免空转。".to_string();
                    self.record_past_task(&effective_request, &scratch_notes, &history, "stuck");
                    return Some(SingleTaskOutcome {
                        state: "failed".into(),
                        outcome: "stuck".into(),
                        summary,
                        answer: final_answer,
                        routine_candidate: None,
                    });
                }
            } else {
                same_sig_streak = 0;
            }
            prev_turn_sig = cur_sig;

            if (turn_had_cmd && turn_all_refused) || (turn_had_rejected && !turn_had_cmd) {
                refused_turns_in_row += 1;
                if refused_turns_in_row >= 4 {
                    self.record_past_task(&effective_request, &scratch_notes, &history, "stopped");
                    return Some(SingleTaskOutcome {
                        state: "stopped".into(),
                        outcome: "stopped".into(),
                        summary: "连续 4 轮操作被安全门禁拒绝或执行失败，已自动停止".into(),
                        answer: final_answer,
                        routine_candidate: None,
                    });
                }
            } else {
                refused_turns_in_row = 0;
            }

            if !any_acted || provider.is_demo {
                let settle_ms = if any_opened { 1200 } else { 200 };
                tokio::time::sleep(Duration::from_millis(settle_ms)).await;
            }
        }

        self.record_past_task(&effective_request, &scratch_notes, &history, "max_turns");
        Some(SingleTaskOutcome {
            state: "failed".into(),
            outcome: "max_turns".into(),
            summary: format!("已达到最大轮次 ({max_turns}) 仍未确认完成，已自动停止"),
            answer: final_answer,
            routine_candidate: None,
        })
    }

    fn resolve_hit_element<'a>(
        &self,
        cmd: &Command,
        elements: &'a ElementTable,
    ) -> Option<&'a AxElement> {
        if let Some(n) = cmd.args.get("n").and_then(Value::as_u64) {
            return elements.get(n as u32);
        }
        if matches!(cmd.verb.as_str(), "click" | "double") {
            return elements.hit_test(cmd.int("x"), cmd.int("y"));
        }
        None
    }

    async fn dispatch_single_command(
        &self,
        cmd: &Command,
        mode: Mode,
        binding: Option<TargetBinding>,
        frame: &CapturedFrame,
        elements: &ElementTable,
        task_id: u64,
        _turn: u32,
        expected_generation: u64,
    ) -> String {
        if !self.generation_is_current(expected_generation) {
            return "denied: action cancelled or superseded by newer task".into();
        }
        // 1. Handle drawing overlay & say commands directly.
        if let Some(ref shape) = cmd.draw {
            self.apply_draw_shape(shape.clone(), frame.region, [frame.width, frame.height]);
            return format!("overlay: {}", cmd.verb);
        }
        if cmd.verb == "say" {
            let msg = cmd.str_arg("text").unwrap_or("").to_string();
            self.set_visual(CompanionVisualState::Working, &msg, None, None);
            let _ = self.event_tx.send(PiDiveEvent::Say { text: msg.clone() });
            if self.settings().voice.speak_replies {
                self.speak_reply(&msg);
            }
            return format!("said: {msg}");
        }

        // 1b. Handle `copy X Y W H` (crop screenshot region & write PNG to OS clipboard)
        if cmd.verb == "copy" {
            if mode == Mode::Guide {
                return "denied: guide mode does not write to clipboard".into();
            }
            if mode == Mode::DryRun {
                return "ok (dry-run would copy screenshot region to clipboard)".into();
            }
            let Ok(img) = image::load_from_memory(&frame.jpeg_bytes) else {
                return "error: failed to decode frame for copy".into();
            };
            let cx = cmd.int("x").clamp(0, frame.width.saturating_sub(1) as i64) as u32;
            let cy = cmd.int("y").clamp(0, frame.height.saturating_sub(1) as i64) as u32;
            let cw = (cmd.int("w").max(1) as u32)
                .min(frame.width.saturating_sub(cx))
                .max(1);
            let ch = (cmd.int("h").max(1) as u32)
                .min(frame.height.saturating_sub(cy))
                .max(1);
            let cropped = img.crop_imm(cx, cy, cw, ch);
            let mut png = std::io::Cursor::new(Vec::new());
            if let Err(e) = cropped.write_to(&mut png, image::ImageFormat::Png) {
                return format!("error: encode clipboard png: {e}");
            }
            return match self.backend.copy_image_to_clipboard(&png.into_inner()) {
                Ok(()) => format!("ok (copied {cw}x{ch} region to clipboard)"),
                Err(e) => format!("error: {e}"),
            };
        }

        // 1c. Freefall `open_again` guard: block re-opening the exact same URL within 30s
        if cmd.verb == "open" && !matches!(mode, Mode::DryRun | Mode::Guide) {
            let target_raw = cmd.str_arg("target").unwrap_or("").trim();
            let key = target_raw.to_ascii_lowercase();
            if key.starts_with("http://") || key.starts_with("https://") {
                if let Ok(mut opens) = self.recent_opens.lock() {
                    opens.retain(|_, ts| ts.elapsed() <= Duration::from_secs(30));
                    if opens.contains_key(&key) {
                        return "error: already_opened: already opened this URL seconds ago — inspect the open browser tab instead".into();
                    }
                }
            }
        }

        // 2. Run SafetyGate evaluation
        let hit = self.resolve_hit_element(cmd, elements);
        let verdict = self
            .gate
            .lock()
            .map(|g| g.evaluate(cmd, mode, hit))
            .unwrap_or_else(|_| crate::safety::SafetyVerdict::deny("safety gate lock poisoned"));

        let mut confirmed = false;
        match verdict.action {
            SafetyAction::Deny => {
                self.set_visual(CompanionVisualState::Error, &verdict.reason, None, None);
                return format!("denied: {}", verdict.reason);
            }
            SafetyAction::Confirm => {
                let approved = self
                    .request_user_confirmation(
                        cmd,
                        verdict.reason.clone(),
                        verdict.risk,
                        frame,
                        hit,
                        task_id,
                        expected_generation,
                    )
                    .await;
                if !approved {
                    return format!("denied: user did not confirm ({})", verdict.reason);
                }
                if !self.generation_is_current(expected_generation) {
                    return "denied: action cancelled or superseded by newer task".into();
                }
                confirmed = true;
            }
            SafetyAction::Allow => {}
        }
        if !self.generation_is_current(expected_generation) {
            return "denied: action cancelled or superseded by newer task".into();
        }

        // 3. Visual companion flies to target position
        let tx = cmd
            .args
            .get("x")
            .and_then(Value::as_i64)
            .or_else(|| hit.map(|e| e.center().0));
        let ty = cmd
            .args
            .get("y")
            .and_then(Value::as_i64)
            .or_else(|| hit.map(|e| e.center().1));
        self.set_visual(
            CompanionVisualState::Working,
            &format!("[{}] {}", mode.as_str(), cmd.verb),
            tx,
            ty,
        );

        // 4. Execute on native OS backend (with Freefall automatic `secure_field` confirmation retry!)
        let mut exec_res = self.backend.execute_command(
            cmd,
            mode,
            binding,
            frame.region,
            [frame.width, frame.height],
            hit,
            confirmed,
        );
        if !self.generation_is_current(expected_generation) {
            return "denied: action cancelled or superseded by newer task".into();
        }

        if let Err(ref err) = exec_res {
            if err.starts_with("secure_field") && !confirmed {
                let approved = self
                    .request_user_confirmation(
                        cmd,
                        "当前焦点位于密码框，必须经过你明确确认才能输入".into(),
                        1.0,
                        frame,
                        hit,
                        task_id,
                        expected_generation,
                    )
                    .await;
                if !approved {
                    return "denied: user did not confirm (secure_field)".into();
                }
                if !self.generation_is_current(expected_generation) {
                    return "denied: action cancelled or superseded by newer task".into();
                }
                exec_res = self.backend.execute_command(
                    cmd,
                    mode,
                    binding,
                    frame.region,
                    [frame.width, frame.height],
                    hit,
                    true,
                );
            }
        }

        match exec_res {
            Ok(msg) => {
                if let Ok(mut g) = self.gate.lock() {
                    g.update_held(cmd);
                }
                if cmd.verb == "open" && !matches!(mode, Mode::DryRun | Mode::Guide) {
                    let key = cmd.str_arg("target").unwrap_or("").trim().to_ascii_lowercase();
                    if key.starts_with("http://") || key.starts_with("https://") {
                        if let Ok(mut opens) = self.recent_opens.lock() {
                            opens.insert(key, Instant::now());
                        }
                    }
                }
                if cmd.verb == "scroll" {
                    if let Ok(mut ls) = self.last_scroll.lock() {
                        *ls = Some((
                            self.started_at.elapsed().as_secs_f64(),
                            cmd.int("dx"),
                            cmd.int("dy"),
                        ));
                    }
                }
                format!("ok ({msg})")
            }
            Err(err) => {
                self.set_visual(CompanionVisualState::Error, &err, tx, ty);
                format!("error: {err}")
            }
        }
    }

    fn record_task_step_quiet(&self, task_id: u64, step: String) {
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(t) = map.get_mut(&task_id) {
                t.steps.push(step);
                t.updated_at = chrono::Utc::now().timestamp_millis();
            }
        }
    }

    fn append_task_step(&self, task_id: u64, step: String) {
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(t) = map.get_mut(&task_id) {
                t.steps.push(step);
                t.updated_at = chrono::Utc::now().timestamp_millis();
                let cloned = t.clone();
                drop(map);
                let _ = self.event_tx.send(PiDiveEvent::TaskUpdated { task: cloned });
            }
        }
    }

    fn set_task_state(&self, task_id: u64, state: &str) {
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(t) = map.get_mut(&task_id) {
                t.state = state.to_string();
                t.updated_at = chrono::Utc::now().timestamp_millis();
                let cloned = t.clone();
                drop(map);
                let _ = self.event_tx.send(PiDiveEvent::TaskUpdated { task: cloned });
            }
        }
    }

    fn finish_task(
        &self,
        task_id: u64,
        state: &str,
        outcome: &str,
        summary: String,
        answer: Option<String>,
        routine_candidate: Option<Value>,
    ) {
        let owns_active_task = self
            .active_task_id
            .lock()
            .ok()
            .is_some_and(|g| *g == Some(task_id));
        if owns_active_task {
            if let Ok(mut guard) = self.active_cancel.lock() {
                *guard = None;
            }
            if let Ok(mut active_id) = self.active_task_id.lock() {
                if *active_id == Some(task_id) {
                    *active_id = None;
                }
            }
        }
        if let Ok(mut sc) = self.active_scratch.lock() {
            if sc.as_ref().is_some_and(|s| s.task_id == task_id) {
                *sc = None;
            }
        }
        if owns_active_task {
            if let Ok(mut ov) = self.active_display_override.lock() {
                *ov = None;
            }
        }

        // Guard against race: if stop_all() or pause_active_task() already handled this task,
        // never overwrite it with "failed / request cancelled" and never reopen the overlay!
        let mut task_mode = Mode::Background;
        let mut already_spoke = false;
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(t) = map.get_mut(&task_id) {
                if t.state == "stopped" || t.state == "paused" || t.state == "superseded" {
                    return;
                }
                task_mode = t.mode;
                already_spoke = t.steps.iter().any(|st| st.contains("-> said:"));
                t.state = state.to_string();
                t.outcome = Some(outcome.to_string());
                t.summary = Some(summary.clone());
                t.answer = answer.clone();
                t.routine_candidate = routine_candidate;
                t.updated_at = chrono::Utc::now().timestamp_millis();
                let cloned = t.clone();
                drop(map);
                let _ = self.event_tx.send(PiDiveEvent::TaskUpdated { task: cloned });
            }
        }

        // Speak reply aloud when enabled (skip silent dry-run practice & avoid double-speaking after `say`).
        if state == "done"
            && task_mode != Mode::DryRun
            && !already_spoke
            && self.settings().voice.speak_replies
        {
            let raw_spoken = answer
                .as_deref()
                .filter(|a| !a.trim().is_empty())
                .unwrap_or(&summary);
            let spoken = sanitize_speech_text(raw_spoken);
            if !spoken.is_empty() {
                self.speak_reply(&spoken);
            }
        }

        let visual = if state == "done" {
            CompanionVisualState::Done
        } else if state == "failed" {
            CompanionVisualState::Error
        } else {
            CompanionVisualState::Paused
        };
        let short_label: String = summary.chars().take(120).collect();
        self.set_visual(visual, &short_label, None, None);

        // Auto-dismiss top-left status dot & transient label after 5 seconds when idle.
        let rt_dismiss = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let still_idle = rt_dismiss
                    .active_cancel
                    .lock()
                    .map(|g| g.is_none())
                    .unwrap_or(false);
                if still_idle {
                    if let Ok(mut ov) = rt_dismiss.overlay.lock() {
                        if matches!(
                            ov.state,
                            CompanionVisualState::Done
                                | CompanionVisualState::Error
                                | CompanionVisualState::Paused
                        ) {
                            ov.state = CompanionVisualState::Idle;
                            ov.label.clear();
                            let cloned = ov.clone();
                            drop(ov);
                            rt_dismiss.backend.update_overlay(&cloned);
                        }
                    }
                }
            });
        }
    }

    fn current_stt_api_key(&self) -> Option<String> {
        self.voice_secrets
            .lock()
            .ok()
            .and_then(|g| g.effective_stt_key())
    }

    pub fn current_live_api_key(&self, want_openai: bool) -> Option<String> {
        self.voice_secrets
            .lock()
            .ok()
            .and_then(|g| g.effective_live_key(want_openai))
    }

    pub fn save_live_api_key(&self, raw_key: &str) {
        let trimmed = raw_key.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Ok(mut sec) = self.voice_secrets.lock() {
            sec.live_api_key = trimmed.to_string();
            let _ = sec.save(&self.data_dir.join("pi-dive").join("voice-secrets.json"));
        }
    }

    pub async fn discover_live_models(
        &self,
        explicit_key: Option<&str>,
    ) -> Result<Vec<DiscoveredLiveModel>, String> {
        if let Some(raw) = explicit_key.map(str::trim).filter(|k| !k.is_empty()) {
            self.save_live_api_key(raw);
        }
        let key = explicit_key
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(ToString::to_string)
            .or_else(|| self.current_live_api_key(false))
            .ok_or_else(|| "请先填入 Google AI Studio 免费 API 密钥（以 AIza 开头）".to_string())?;
        discover_gemini_live_models(&key).await
    }

    /// Speak a reply in the background using the configured neural voice (Edge TTS / SiliconFlow / local fallback).
    /// Automatically silenced while a Full-Duplex Live voice call is active so two voices never talk over each other
    /// or feed Edge TTS back into the live microphone!
    pub fn speak_reply(&self, text: &str) {
        let live_connected = self
            .live_handle
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|h| h.state == "connected" || h.state == "reconnecting"))
            .unwrap_or(false);
        if live_connected {
            return;
        }
        let cfg = self.settings().voice;
        let key = self.current_stt_api_key();
        speak_with_config_background(text.to_string(), cfg, key);
    }

    /// Trigger a quick voice check using the configured neural voice (fire-and-forget).
    pub fn speak_test(&self, text: &str) {
        let msg = if text.trim().is_empty() {
            "你好，我是贾维斯，语音播报已经准备好啦。"
        } else {
            text.trim()
        };
        self.speak_reply(msg);
    }

    /// Synthesize and play a test utterance, awaiting synthesis so the UI knows the exact voice & engine used.
    pub async fn speak_test_async(&self, text: &str, extra_sf_key: Option<&str>) -> SpeakOutcome {
        let msg = if text.trim().is_empty() {
            "你好，我是贾维斯，现在换上了全新的自然音色，听起来还不错吧？"
        } else {
            text.trim()
        };
        let cfg = self.settings().voice;
        let key = self
            .current_stt_api_key()
            .or_else(|| extra_sf_key.map(ToString::to_string));
        speak_with_config(msg, &cfg, key.as_deref()).await
    }

    /// Verify connectivity for a SiliconFlow or Groq STT API key (and persist it when explicit_key is provided).
    pub async fn verify_stt_key(
        &self,
        explicit_key: Option<&str>,
        extra_sf_key: Option<&str>,
    ) -> Result<String, String> {
        let s = self.settings();
        if let Some(raw) = explicit_key.map(str::trim).filter(|k| !k.is_empty()) {
            if let Ok(mut sec) = self.voice_secrets.lock() {
                sec.stt_api_key = raw.to_string();
                let _ = sec.save(&self.data_dir.join("pi-dive").join("voice-secrets.json"));
            }
        }
        let key = explicit_key
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(ToString::to_string)
            .or_else(|| self.current_stt_api_key())
            .or_else(|| extra_sf_key.map(ToString::to_string))
            .ok_or_else(|| "请先填入硅基流动的免费 API 密钥（以 sk- 开头）".to_string())?;
        verify_stt_api_key(&s.voice.stt_provider, &key, &s.voice.stt_base_url).await
    }

    /// Transcribe push-to-talk WAV audio and immediately run it (or stop everything if spoken stop word).
    /// Returns `(transcript, optional_task, optional_friendly_warning)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_voice_wav(
        &self,
        wav_bytes: &[u8],
        siliconflow_fallback_key: Option<&str>,
        openai_key: Option<&str>,
        gemini_key: Option<&str>,
        deepseek_key: Option<&str>,
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
    ) -> Result<(String, Option<TaskRecord>, Option<String>), String> {
        let s = self.settings();
        self.set_visual(CompanionVisualState::Thinking, "正在识别语音...", None, None);
        let (fallback_base, fallback_key) = match &wuming_model {
            Some((profile, key, _)) if profile.provider != wuming_protocol::ProviderKind::Demo => (
                Some(profile.base_url.as_str()),
                key.as_deref(),
            ),
            _ => (None, None),
        };
        let saved_stt_key = self.current_stt_api_key();
        let effective_openai_key = openai_key.or(fallback_key);
        let transcript = match transcribe_wav(
            wav_bytes,
            &s.voice,
            saved_stt_key.as_deref(),
            siliconflow_fallback_key,
            fallback_base,
            effective_openai_key,
            gemini_key,
            deepseek_key,
        )
        .await
        {
            Ok(t) => t,
            Err(e) => {
                self.set_visual(CompanionVisualState::Idle, "", None, None);
                return Err(e);
            }
        };
        let trimmed = transcript.trim().to_string();
        if trimmed.is_empty() {
            self.set_visual(CompanionVisualState::Idle, "", None, None);
            return Ok((
                String::new(),
                None,
                Some("没有识别到清晰人声，请靠近麦克风说完整一句话再试（或在「模型与语音」中测试麦克风音量）。".into()),
            ));
        }
        if is_spoken_stop(&trimmed) {
            self.stop_all(&format!("听到语音停词「{trimmed}」，已停止"));
            return Ok((trimmed, None, None));
        }
        let (addressed, _) = LocalDecider.is_addressed_and_complete(&trimmed);
        if !addressed {
            self.set_visual(CompanionVisualState::Idle, "", None, None);
            return Ok((trimmed, None, None));
        }
        if !s.enabled && s.mode != Mode::DryRun && s.mode != Mode::Guide {
            self.set_visual(CompanionVisualState::Idle, "", None, None);
            return Ok((
                trimmed,
                None,
                Some("已听清你的指令并填入输入框！打开右上角 Pi-Dive 开关后就会自动看屏执行。".into()),
            ));
        }
        let task = self.start_task(trimmed.clone(), None, None, wuming_model).await?;
        Ok((trimmed, Some(task), None))
    }

    /// Directly listen from the OS default microphone (Windows native SAPI fallback) and run the spoken task.
    pub async fn listen_native_voice(
        &self,
        timeout_secs: u64,
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
    ) -> Result<(String, Option<TaskRecord>), String> {
        let s = self.settings();
        let transcript = crate::audio::listen_windows_sapi_mic(&s.voice.stt_language, timeout_secs).await?;
        let trimmed = transcript.trim().to_string();
        if trimmed.is_empty() {
            return Ok((String::new(), None));
        }
        if is_spoken_stop(&trimmed) {
            self.stop_all(&format!("听到语音停词「{trimmed}」，已停止"));
            return Ok((trimmed, None));
        }
        let (addressed, _) = LocalDecider.is_addressed_and_complete(&trimmed);
        if !addressed {
            return Ok((trimmed, None));
        }
        let task = self.start_task(trimmed.clone(), None, None, wuming_model).await?;
        Ok((trimmed, Some(task)))
    }

    // ---- Live mode lifecycle ----

    fn append_live_trace(path: &Path, entry: Value) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
            use std::io::Write;
            let _ = writeln!(f, "{}", entry);
        }
    }

    fn capture_live_frame_jpeg(&self, max_width: u32) -> Result<Vec<u8>, String> {
        let s = self.settings();
        let (scope, _) = self.resolve_scope(&s)?;
        let seq = self.frame_seq.fetch_add(1, Ordering::SeqCst);
        let frame = self
            .backend
            .capture_frame(&scope, seq, s.hide_password_managers, max_width)?;
        Ok(frame.jpeg_bytes)
    }

    pub async fn start_live_mode(
        &self,
        api_key: String,
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
    ) -> Result<Value, String> {
        let s = self.settings();
        if s.voice.voice_local_only {
            return Err("当前已开启「语音仅留在本机」，实时云端语音模式已被隐私策略禁用".into());
        }
        if !s.enabled {
            return Err("请先打开右上角 Pi-Dive 总开关，再启动实时语音模式".into());
        }
        let key_trimmed = api_key.trim().to_string();
        if key_trimmed.is_empty() {
            return Err("请先填入 Google Gemini（AQ. / AIza...）或 OpenAI 实时接口密钥".into());
        }
        self.save_live_api_key(&key_trimmed);
        self.stop_live_mode();
        if let Ok(mut le) = self.live_last_error.lock() {
            *le = None;
        }

        let trace_path = self
            .data_dir
            .join("pi-dive")
            .join("runs")
            .join("live-latest.jsonl");
        let _ = fs::create_dir_all(trace_path.parent().unwrap_or(&self.data_dir));
        let _ = fs::write(&trace_path, "");
        Self::append_live_trace(
            &trace_path,
            json!({
                "ts": chrono::Utc::now().timestamp_millis(),
                "event": "session_starting",
                "provider": s.live.provider,
                "mode": s.mode.as_str(),
            }),
        );

        let (inb_tx, inb_rx) = mpsc::unbounded_channel::<LiveInbound>();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<LiveEvent>();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<String, String>>();
        let cancel = CancellationToken::new();

        // Warm Sayhand's continuous 20 FPS background DXGI FrameStore right when Live opens
        let _ = self.backend.background_frame_store();
        let sayhand_brain = s.live.sayhand_brain;
        let live_cfg = s.live.clone();
        let is_gemini_live = !live_cfg.provider.starts_with("openai");
        let gemini_ground_key = if is_gemini_live {
            Some(key_trimmed.clone())
        } else {
            None
        };
        let platform = self.backend.platform();
        let c_net = cancel.clone();
        let key_for_session = key_trimmed.clone();
        tokio::spawn(async move {
            let _ = run_live_session(
                live_cfg,
                platform,
                key_for_session,
                inb_rx,
                ev_tx,
                ready_tx,
                c_net,
            )
            .await;
        });

        if let Ok(mut guard) = self.live_handle.lock() {
            *guard = Some(LiveHandle {
                inbound_tx: inb_tx.clone(),
                cancel: cancel.clone(),
                state: "connecting".into(),
                active_model: String::new(),
                reconnect_count: 0,
            });
        }

        // Per-session Live tool state: @tN refs, call_id dedup, serialized act lock, trace path
        let tool_state = Arc::new(LiveToolRuntimeState::new(trace_path.clone()));

        // Bridge LiveEvents -> accurate LiveHandle state + PiDiveEvent + Sayhand Dual-Brain speech engine
        let rt = self.clone();
        let tx_for_tools = inb_tx.clone();
        let c_ev = cancel.clone();
        let delegated_model = wuming_model.clone();
        let ts_ev = tool_state.clone();
        tokio::spawn(async move {
            let mut user_utterance = String::new();
            let mut last_user_heard: Option<Instant> = None;
            let mut last_tool_call_at: Option<Instant> = None;
            let mut utterance_dispatched = false;
            let mut echo_guard = crate::live_echo::TranscriptEcho::default();
            let mut watchdog_tick = tokio::time::interval(Duration::from_millis(200));
            watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    _ = c_ev.cancelled() => break,
                    _ = watchdog_tick.tick() => {
                        // Sayhand Speech-Pause Auto-Dispatch Watchdog (1800ms):
                        // Gives Gemini Live plenty of headroom (normally 300-900ms) to call `operate`/`open_app`
                        // first so we NEVER double-launch, and suppresses watchdog for 2.5s after any Live tool call.
                        // If Live still forgot to act after 1.8s of silence, automatically dispatch to Vision Brain!
                        let recently_called = last_tool_call_at
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(2500));
                        if sayhand_brain
                            && !utterance_dispatched
                            && !recently_called
                            && last_user_heard.is_some_and(|t| t.elapsed() >= Duration::from_millis(1800))
                        {
                            let spoken = user_utterance.trim().to_string();
                            utterance_dispatched = true;
                            user_utterance.clear();
                            if sayhand_phrases::looks_like_computer_request(&spoken)
                                && ts_ev
                                    .should_dedup_operate(&spoken, rt.is_task_active())
                                    .is_none()
                            {
                                Self::append_live_trace(
                                    &ts_ev.trace_path,
                                    json!({
                                        "ts": chrono::Utc::now().timestamp_millis(),
                                        "event": "sayhand_watchdog_dispatch",
                                        "spoken": spoken,
                                    }),
                                );
                                let rt_wd = rt.clone();
                                let tx_wd = tx_for_tools.clone();
                                let model_wd = delegated_model.clone();
                                let st_wd = ts_ev.clone();
                                let c_wd = c_ev.clone();
                                let g_key_wd = gemini_ground_key.clone();
                                tokio::spawn(async move {
                                    if let Some(app) = sayhand_phrases::extract_simple_open_app(&spoken) {
                                        st_wd.record_dispatch(0, app.clone(), true);
                                        let _guard = st_wd.act_lock.lock().await;
                                        let line = format!("open {}", crate::commands::quote(&app));
                                        let res = rt_wd.act_lines_with_context(&[line], None, None).await;
                                        st_wd.frame_kick.notify_one();
                                        let note = match res {
                                            Ok(r) => format!("[双手快捷打开] 已打开「{app}」：{}", r.join("; ")),
                                            Err(e) => format!("[双手快捷打开失败] {e}"),
                                        };
                                        let _ = tx_wd.send(LiveInbound::SystemNote(note));
                                    } else {
                                        let _ = rt_wd.event_tx.send(PiDiveEvent::LiveEvent {
                                            event: LiveEvent::ToolCall {
                                                call_id: format!("sayhand_auto_{}", chrono::Utc::now().timestamp_millis()),
                                                name: "operate".into(),
                                                arguments: json!({ "goal": spoken }),
                                            },
                                        });
                                        let s_now = rt_wd.settings();
                                        let has_user_model = model_wd
                                            .as_ref()
                                            .is_some_and(|(p, _, _)| p.provider != wuming_protocol::ProviderKind::Demo);
                                        // Respect the user's explicitly chosen model (e.g. gpt-6.3-astra)!
                                        // Only default to `gemini:auto` if neither providerOverride nor a Pi-Wm model is configured.
                                        let pref_spec = if s_now
                                            .provider_override
                                            .as_deref()
                                            .map(str::trim)
                                            .unwrap_or("")
                                            .is_empty()
                                            && !has_user_model
                                            && g_key_wd.as_deref().is_some_and(|k| !k.trim().is_empty())
                                        {
                                            Some("gemini:auto".to_string())
                                        } else {
                                            None
                                        };
                                        if let Ok(t) = rt_wd
                                            .start_task_with_think(
                                                spoken.clone(),
                                                None,
                                                pref_spec,
                                                model_wd,
                                                false,
                                            )
                                            .await
                                        {
                                            st_wd.record_dispatch(t.id, spoken.clone(), false);
                                            Self::append_live_trace(
                                                &st_wd.trace_path,
                                                json!({
                                                    "ts": chrono::Utc::now().timestamp_millis(),
                                                    "event": "task_started",
                                                    "taskId": t.id,
                                                    "via": "watchdog",
                                                    "goal": spoken,
                                                }),
                                            );
                                            let _ = tx_wd.send(LiveInbound::SystemNote(format!(
                                                "[双手已接管] 视觉大脑正在执行「{spoken}」（任务 #{}），完成后会汇报结果。",
                                                t.id
                                            )));
                                            rt_wd.spawn_live_task_watcher(
                                                t.id,
                                                tx_wd,
                                                st_wd,
                                                c_wd,
                                            );
                                        }
                                    }
                                });
                            }
                        }
                    }
                    maybe_ev = ev_rx.recv() => {
                        let Some(ev) = maybe_ev else { break };
                        match &ev {
                            LiveEvent::State { state, detail } => {
                                Self::append_live_trace(
                                    &ts_ev.trace_path,
                                    json!({
                                        "ts": chrono::Utc::now().timestamp_millis(),
                                        "event": "state",
                                        "state": state,
                                        "detail": detail,
                                    }),
                                );
                                let should_broadcast = match state.as_str() {
                                    "connected" => {
                                        if let Ok(mut g) = rt.live_handle.lock() {
                                            if let Some(h) = g.as_mut() {
                                                h.state = "connected".into();
                                                if let Some(d) = detail {
                                                    h.active_model = d.clone();
                                                }
                                            }
                                        }
                                        if let Ok(mut le) = rt.live_last_error.lock() {
                                            *le = None;
                                        }
                                        true
                                    }
                                    "reconnecting" => {
                                        if let Ok(mut g) = rt.live_handle.lock() {
                                            if let Some(h) = g.as_mut() {
                                                h.state = "reconnecting".into();
                                                h.reconnect_count = h.reconnect_count.saturating_add(1);
                                            }
                                        }
                                        true
                                    }
                                    "stopped" => {
                                        if let Ok(mut g) = rt.live_handle.lock() {
                                            *g = None;
                                        }
                                        c_ev.cancel();
                                        true
                                    }
                                    _ => false,
                                };
                                if should_broadcast {
                                    let cur = rt.settings();
                                    let _ = rt.event_tx.send(PiDiveEvent::StateChanged {
                                        enabled: cur.enabled,
                                        mode: cur.mode,
                                        visual_state: CompanionVisualState::Idle,
                                        label: detail.clone().unwrap_or_default(),
                                    });
                                }
                            }
                            LiveEvent::Error { message } => {
                                Self::append_live_trace(
                                    &ts_ev.trace_path,
                                    json!({
                                        "ts": chrono::Utc::now().timestamp_millis(),
                                        "event": "error",
                                        "message": message,
                                    }),
                                );
                                if let Ok(mut le) = rt.live_last_error.lock() {
                                    *le = Some(message.clone());
                                }
                            }
                            LiveEvent::Transcript { role, text, r#final } => {
                                if !text.trim().is_empty() {
                                    let now_s = rt.started_at.elapsed().as_secs_f64();
                                    Self::append_live_trace(
                                        &ts_ev.trace_path,
                                        json!({
                                            "ts": chrono::Utc::now().timestamp_millis(),
                                            "event": "transcript",
                                            "role": role,
                                            "text": text,
                                            "final": r#final,
                                        }),
                                    );
                                    if role == "assistant" {
                                        echo_guard.note(text, now_s, true);
                                    } else if role == "user" {
                                        // Freefall `live/echo.py` parity: drop speaker-to-mic echoes and question tails
                                        // BEFORE watchdog dispatch or turnaround (stop words are never dropped!).
                                        let piece_verdict = echo_guard.verdict(text, now_s);
                                        if piece_verdict != crate::live_echo::EchoVerdict::User {
                                            Self::append_live_trace(
                                                &ts_ev.trace_path,
                                                json!({
                                                    "ts": chrono::Utc::now().timestamp_millis(),
                                                    "event": "live_echo_suppressed",
                                                    "verdict": format!("{piece_verdict:?}"),
                                                    "text": text,
                                                }),
                                            );
                                            continue;
                                        }
                                        let now = Instant::now();
                                        if last_user_heard.is_some_and(|t| now.saturating_duration_since(t) > Duration::from_millis(1600)) {
                                            user_utterance.clear();
                                            utterance_dispatched = false;
                                        }
                                        let added_bytes = if *r#final && text.len() >= user_utterance.len() {
                                            let diff = text.len().saturating_sub(user_utterance.len());
                                            user_utterance = text.clone();
                                            diff.max(text.len())
                                        } else {
                                            user_utterance.push_str(text);
                                            text.len()
                                        };
                                        let full_verdict = echo_guard.verdict(&user_utterance, now_s);
                                        if full_verdict != crate::live_echo::EchoVerdict::User {
                                            Self::append_live_trace(
                                                &ts_ev.trace_path,
                                                json!({
                                                    "ts": chrono::Utc::now().timestamp_millis(),
                                                    "event": "live_echo_suppressed",
                                                    "verdict": format!("{full_verdict:?}"),
                                                    "text": user_utterance,
                                                }),
                                            );
                                            user_utterance.clear();
                                            utterance_dispatched = true;
                                            continue;
                                        }
                                        last_user_heard = Some(now);
                                        if !sayhand_phrases::is_tail(text) {
                                            utterance_dispatched = false;
                                            ts_ev.mark_user_speech(now);
                                        }
                                        // 0 ms Sayhand instant voice confirmation / stop / mid-task turnaround!
                                        if rt.has_pending_confirmation() {
                                            if sayhand_phrases::is_confirm(&user_utterance) {
                                                rt.resolve_latest_confirmation(true);
                                                utterance_dispatched = true;
                                                user_utterance.clear();
                                            } else if sayhand_phrases::is_refusal(&user_utterance) {
                                                rt.resolve_latest_confirmation(false);
                                                utterance_dispatched = true;
                                                user_utterance.clear();
                                            }
                                        } else if sayhand_phrases::is_stop(&user_utterance) {
                                            ts_ev.clear_dispatch_if(None);
                                            rt.stop_all_tasks_only("听到停止指令，已立即中止");
                                            utterance_dispatched = true;
                                            user_utterance.clear();
                                        } else if rt.is_task_active()
                                            && sayhand_phrases::turned_around(&user_utterance, added_bytes)
                                        {
                                            ts_ev.clear_dispatch_if(None);
                                            rt.stop_all_tasks_only("听到改口，已中止当前操作等待新指令");
                                        }
                                    }
                                }
                            }
                            LiveEvent::BargedIn => {
                                Self::append_live_trace(
                                    &ts_ev.trace_path,
                                    json!({
                                        "ts": chrono::Utc::now().timestamp_millis(),
                                        "event": "barged_in",
                                    }),
                                );
                                // Only interrupt active desktop work on barge-in if user is speaking a stop/correction;
                                // in Sayhand Dual-Brain mode, speaking a follow-up while Brain works is handled smoothly!
                                if !sayhand_brain {
                                    rt.stop_all_tasks_only("实时模式检测到插话，已打断当前动作");
                                }
                            }
                            LiveEvent::ToolCall { call_id, name, arguments } => {
                                ts_ev.trigger_burst();
                                if matches!(
                                    name.as_str(),
                                    "operate" | "open_app" | "control" | "act" | "task" | "draw"
                                ) {
                                    last_tool_call_at = Some(Instant::now());
                                    utterance_dispatched = true;
                                    user_utterance.clear();
                                }
                                // Dedup repeated tool calls after a reconnect
                                if !call_id.is_empty() {
                                    if let Ok(ans) = ts_ev.answered.lock() {
                                        if let Some(prev_out) = ans.get(call_id) {
                                            let _ = tx_for_tools.send(LiveInbound::ToolResult {
                                                call_id: call_id.clone(),
                                                name: name.clone(),
                                                output: prev_out.clone(),
                                            });
                                            let _ = rt.event_tx.send(PiDiveEvent::LiveEvent { event: ev });
                                            continue;
                                        }
                                    }
                                }
                                // Broadcast ToolCall to UI immediately BEFORE executing so user sees action live!
                                let _ = rt.event_tx.send(PiDiveEvent::LiveEvent { event: ev.clone() });
                                let rt_tool = rt.clone();
                                let tx_reply = tx_for_tools.clone();
                                let cid = call_id.clone();
                                let tname = name.clone();
                                let targs = arguments.clone();
                                let model_opt = delegated_model.clone();
                                let g_key = gemini_ground_key.clone();
                                let st = ts_ev.clone();
                                let c_tool = c_ev.clone();
                                tokio::spawn(async move {
                                    let t0 = Instant::now();
                                    Self::append_live_trace(
                                        &st.trace_path,
                                        json!({
                                            "ts": chrono::Utc::now().timestamp_millis(),
                                            "event": "tool_call",
                                            "callId": cid,
                                            "name": tname,
                                            "args": targs,
                                        }),
                                    );
                                    let out = rt_tool
                                        .handle_live_tool(
                                            &tname,
                                            &targs,
                                            g_key.as_deref(),
                                            model_opt,
                                            st.clone(),
                                            tx_reply.clone(),
                                            c_tool,
                                        )
                                        .await;
                                    Self::append_live_trace(
                                        &st.trace_path,
                                        json!({
                                            "ts": chrono::Utc::now().timestamp_millis(),
                                            "event": "tool_result",
                                            "callId": cid,
                                            "name": tname,
                                            "ms": t0.elapsed().as_millis() as u64,
                                            "result": out,
                                        }),
                                    );
                                    if !cid.is_empty() {
                                        if let Ok(mut ans) = st.answered.lock() {
                                            if ans.len() >= 64 {
                                                ans.clear();
                                            }
                                            ans.insert(cid.clone(), out.clone());
                                        }
                                    }
                                    let _ = tx_reply.send(LiveInbound::ToolResult {
                                        call_id: cid,
                                        name: tname,
                                        output: out,
                                    });
                                });
                                continue;
                            }
                            _ => {}
                        }
                        let _ = rt.event_tx.send(PiDiveEvent::LiveEvent { event: ev });
                    }
                }
            }
        });

        // Wait synchronously for the real WebSocket + setupComplete handshake!
        let resolved_model = match tokio::time::timeout(Duration::from_secs(20), ready_rx).await {
            Ok(Ok(Ok(model))) => model,
            Ok(Ok(Err(err))) => {
                cancel.cancel();
                if let Ok(mut g) = self.live_handle.lock() {
                    *g = None;
                }
                if let Ok(mut le) = self.live_last_error.lock() {
                    *le = Some(err.clone());
                }
                return Err(err);
            }
            Ok(Err(_)) => {
                cancel.cancel();
                if let Ok(mut g) = self.live_handle.lock() {
                    *g = None;
                }
                let err = "实时语音会话在握手完成前异常终止，请检查密钥与网络代理".to_string();
                if let Ok(mut le) = self.live_last_error.lock() {
                    *le = Some(err.clone());
                }
                return Err(err);
            }
            Err(_) => {
                cancel.cancel();
                if let Ok(mut g) = self.live_handle.lock() {
                    *g = None;
                }
                let err = "连接实时语音服务器超时（20 秒），国内访问 Google 请确认代理已开启且节点支持 Gemini".to_string();
                if let Ok(mut le) = self.live_last_error.lock() {
                    *le = Some(err.clone());
                }
                return Err(err);
            }
        };

        if let Ok(mut guard) = self.live_handle.lock() {
            if let Some(h) = guard.as_mut() {
                h.state = "connected".into();
                h.active_model = resolved_model.clone();
            }
        }

        // Adaptive Freefall-parity screen frame feeder:
        // 500ms burst for 2.2s after tool calls -> 1000ms active -> 3000ms idle -> 60s keepalive (1024px wide).
        let rt_cap = self.clone();
        let tx_frames = inb_tx;
        let c_cap = cancel;
        let trace_cap = trace_path;
        let state_cap = tool_state.clone();
        let kick_cap = tool_state.frame_kick.clone();
        tokio::spawn(async move {
            let mut prev: Option<image::DynamicImage> = None;
            let mut last_sent = Instant::now() - Duration::from_secs(120);
            loop {
                let cadence = state_cap.frame_cadence();
                let forced_kick = tokio::select! {
                    _ = c_cap.cancelled() => break,
                    _ = kick_cap.notified() => true,
                    _ = tokio::time::sleep(cadence) => false,
                };
                if forced_kick && last_sent.elapsed() < Duration::from_millis(280) {
                    tokio::time::sleep(Duration::from_millis(220)).await;
                }
                let rt_inner = rt_cap.clone();
                let cap_res = tokio::task::spawn_blocking(move || rt_inner.capture_live_frame_jpeg(1024)).await;
                if let Ok(Ok(jpeg_bytes)) = cap_res {
                    if let Ok(img) = image::load_from_memory(&jpeg_bytes) {
                        let changed = crate::live::frame_diff_fraction(prev.as_ref(), &img) >= 0.012;
                        let keepalive_due = last_sent.elapsed() >= Duration::from_secs(60);
                        if prev.is_none() || changed || keepalive_due || (forced_kick && last_sent.elapsed() >= Duration::from_millis(400)) {
                            let kb = jpeg_bytes.len() / 1024;
                            if tx_frames.send(LiveInbound::ScreenJpeg(jpeg_bytes)).is_ok() {
                                last_sent = Instant::now();
                                if prev.is_none() {
                                    Self::append_live_trace(
                                        &trace_cap,
                                        json!({
                                            "ts": chrono::Utc::now().timestamp_millis(),
                                            "event": "initial_frame_sent",
                                            "kb": kb,
                                        }),
                                    );
                                }
                                prev = Some(img);
                            }
                        }
                    }
                }
            }
        });

        let cur = self.settings();
        let _ = self.event_tx.send(PiDiveEvent::StateChanged {
            enabled: cur.enabled,
            mode: cur.mode,
            visual_state: CompanionVisualState::Listening,
            label: format!("实时通话已接通 ({resolved_model})"),
        });

        Ok(json!({
            "live": true,
            "provider": s.live.provider,
            "activeModel": resolved_model,
        }))
    }

    /// Cancel active automation tasks without hanging up an active full-duplex Live call!
    fn stop_all_tasks_only(&self, reason: &str) {
        self.action_generation.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut active) = self.active_cancel.lock() {
            if let Some(tok) = active.take() {
                tok.cancel();
            }
        }
        if let Ok(mut pending) = self.pending_confirms.lock() {
            for (cid, p) in pending.drain() {
                let _ = p.responder.send(false);
                let _ = self.event_tx.send(PiDiveEvent::ConfirmResolved {
                    confirm_id: cid,
                    approved: false,
                });
            }
        }
        self.backend.release_all_inputs();
        self.backend.set_status_pill(None, false);
        self.backend.dismiss_assistant_pointer();
        silence_speech();
        self.clear_drawings();
        let _ = self.event_tx.send(PiDiveEvent::Say {
            text: reason.to_string(),
        });
    }

    fn is_task_active(&self) -> bool {
        self.active_cancel
            .lock()
            .ok()
            .is_some_and(|g| g.is_some())
    }

    fn has_pending_confirmation(&self) -> bool {
        self.pending_confirms
            .lock()
            .ok()
            .is_some_and(|g| !g.is_empty())
    }

    fn resolve_latest_confirmation(&self, approved: bool) -> bool {
        let first_id = self
            .pending_confirms
            .lock()
            .ok()
            .and_then(|g| g.keys().next().cloned());
        if let Some(cid) = first_id {
            self.resolve_confirmation(&cid, approved).is_ok()
        } else {
            false
        }
    }

    fn spawn_live_task_watcher(
        &self,
        tid: u64,
        tx_note: mpsc::UnboundedSender<LiveInbound>,
        state: Arc<LiveToolRuntimeState>,
        c_watch: CancellationToken,
    ) {
        let rt_watch = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(350));
            let deadline = Instant::now() + Duration::from_secs(300);
            loop {
                tokio::select! {
                    _ = c_watch.cancelled() => break,
                    _ = ticker.tick() => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        if let Some(cur) = rt_watch.get_task(tid) {
                            if matches!(cur.state.as_str(), "done" | "failed" | "stopped" | "paused") {
                                state.clear_dispatch_if(Some(tid));
                                state.frame_kick.notify_one();
                                let summary = cur
                                    .answer
                                    .or(cur.summary)
                                    .unwrap_or_else(|| cur.state.clone());
                                Self::append_live_trace(
                                    &state.trace_path,
                                    json!({
                                        "ts": chrono::Utc::now().timestamp_millis(),
                                        "event": "task_finished",
                                        "taskId": tid,
                                        "state": cur.state,
                                        "outcome": cur.outcome,
                                        "summary": summary,
                                    }),
                                );
                                let status_zh = match cur.outcome.as_deref() {
                                    Some("needs_input") => {
                                        "双手向用户提问，尚未执行任何动作，请直接转达该问题并等待用户回答"
                                    }
                                    Some("needs_drive") => "需要切换驾驶模式，尚未执行",
                                    Some("partial") => "任务清单部分完成",
                                    _ => match cur.state.as_str() {
                                        "done" => "双手已完成",
                                        "failed" => "双手执行失败",
                                        "paused" => "双手已暂停",
                                        _ => "双手已停止",
                                    },
                                };
                                let note = format!(
                                    "[{status_zh}] 任务 #{tid}：{summary}"
                                );
                                let _ = tx_note.send(LiveInbound::SystemNote(note));
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
            }
        });
    }

    pub fn stop_live_mode(&self) {
        if let Ok(mut guard) = self.live_handle.lock() {
            if let Some(h) = guard.take() {
                h.cancel.cancel();
            }
        }
        let cur = self.settings();
        let _ = self.event_tx.send(PiDiveEvent::StateChanged {
            enabled: cur.enabled,
            mode: cur.mode,
            visual_state: CompanionVisualState::Idle,
            label: String::new(),
        });
    }

    pub fn send_live_audio_pcm16(&self, pcm: Vec<u8>) -> Result<(), String> {
        let guard = self.live_handle.lock().map_err(|_| "live lock poisoned")?;
        let Some(h) = guard.as_ref() else {
            return Err("实时语音模式未启动".into());
        };
        h.inbound_tx
            .send(LiveInbound::MicPcm16(pcm))
            .map_err(|_| "live channel closed".into())
    }

    /// Three-tier Freefall-parity target resolver for Live mode (`live/resolve.py` parity):
    /// Tier 1: Accessibility tree fuzzy match (`ax`, 0ms, with brief retry if freshly navigating)
    /// Tier 2: Text-only Decider choice over numbered UIA rows (`ax+choice`, ~250ms, zero pixel upload!)
    /// Tier 3: Fast Vision Grounding via Gemini Flash (`gemini-grounder`) or active vision model (`model-grounder`).
    /// Also returns `(frame, elements)` so `act` can execute immediately without a duplicate `observe()`.
    async fn resolve_live_target(
        &self,
        target: &str,
        gemini_key: Option<&str>,
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
        state: &LiveToolRuntimeState,
    ) -> Result<Option<(String, i64, i64, String, String, CapturedFrame, ElementTable)>, String> {
        let clean = target.trim();
        if clean.is_empty() {
            return Ok(None);
        }
        let (mut frame, mut elements, _) = self.observe()?;
        if elements.elements.is_empty() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Ok((f2, e2, _)) = self.observe() {
                frame = f2;
                elements = e2;
            }
        }

        // Tier 1: Accessibility / UIA match (free, instant)
        if let Some((_, el)) = elements.find_by_description(clean) {
            let (cx, cy) = el.center();
            let label = el.display_name().unwrap_or(clean).to_string();
            let ref_id = state.remember_ref(cx, cy, label.clone());
            return Ok(Some((ref_id, cx, cy, label, "ax".into(), frame, elements)));
        }

        // Tier 2: Freefall `ax+choice` — text-only Decider chooses among live UIA controls (no image upload!)
        if !elements.elements.is_empty() {
            if let Some(ref gkey) = gemini_key.filter(|k| !k.trim().is_empty()) {
                let mut usable: Vec<(u32, &AxElement)> = elements
                    .elements
                    .iter()
                    .filter(|(_, el)| el.w > 0 && el.h > 0 && !el.is_password())
                    .map(|(&n, el)| (n, el))
                    .collect();
                usable.sort_by_key(|(_, el)| (el.y / 8, el.x));
                usable.truncate(40);
                if !usable.is_empty() {
                    let mut options: Vec<String> = usable
                        .iter()
                        .enumerate()
                        .map(|(idx, (_, el))| {
                            let name = el.display_name().unwrap_or("");
                            format!("{}. {} '{}'", idx + 1, el.role, name.chars().take(48).collect::<String>())
                        })
                        .collect();
                    options.push("none of these".into());
                    let q = vec![DecisionQuestion {
                        name: "target".into(),
                        kind: crate::decider::DecisionKind::Choice,
                        instructions: format!(
                            "Elements on screen in reading order. Which option best matches what the user means by \"{clean}\"? Pick \"none of these\" if none match."
                        ),
                        options: Some(options.clone()),
                        levels: None,
                    }];
                    if let Ok(ans) = decide_with_gemini_key(gkey, &q, None).await {
                        if let Some(a) = ans.first() {
                            if a.confidence >= 0.45 {
                                if let Some(choice) = a.value.as_str() {
                                    if !choice.eq_ignore_ascii_case("none of these") {
                                        let picked = options
                                            .iter()
                                            .position(|o| o == choice)
                                            .and_then(|pos| usable.get(pos).copied())
                                            .or_else(|| {
                                                choice
                                                    .trim()
                                                    .parse::<usize>()
                                                    .ok()
                                                    .and_then(|n| usable.get(n.saturating_sub(1)).copied())
                                            });
                                        if let Some((_, el)) = picked {
                                            let (cx, cy) = el.center();
                                            let label = el.display_name().unwrap_or(clean).to_string();
                                            let ref_id = state.remember_ref(cx, cy, label.clone());
                                            return Ok(Some((
                                                ref_id,
                                                cx,
                                                cy,
                                                label,
                                                "ax+choice".into(),
                                                frame,
                                                elements,
                                            )));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else if let Some((ref profile, ref key, ref auth)) = wuming_model {
                if profile.provider != wuming_protocol::ProviderKind::Demo {
                    let dec = ModelDecider {
                        ai: &self.ai,
                        model: profile.clone(),
                        api_key: key.clone(),
                        official_auth: auth.clone(),
                    };
                    if let Some((_, el)) = dec.choose_element(clean, &elements, 40).await {
                        let (cx, cy) = el.center();
                        let label = el.display_name().unwrap_or(clean).to_string();
                        let ref_id = state.remember_ref(cx, cy, label.clone());
                        return Ok(Some((
                            ref_id,
                            cx,
                            cy,
                            label,
                            "ax+choice".into(),
                            frame,
                            elements,
                        )));
                    }
                }
            }
        }

        // Tier 3: Gemini Flash visual grounding on the newest screenshot (free tier, ~0.5s, 0-1000 grid)
        if let Some(gkey) = gemini_key.filter(|k| !k.trim().is_empty()) {
            match ground_target_with_gemini(
                gkey,
                clean,
                &frame.jpeg_bytes,
                frame.width as i64,
                frame.height as i64,
            )
            .await
            {
                Ok(Some((x, y))) => {
                    let ref_id = state.remember_ref(x, y, clean.to_string());
                    return Ok(Some((
                        ref_id,
                        x,
                        y,
                        clean.to_string(),
                        "gemini-grounder".into(),
                        frame,
                        elements,
                    )));
                }
                Ok(None) => {}
                Err(e) => {
                    Self::append_live_trace(
                        &state.trace_path,
                        json!({
                            "ts": chrono::Utc::now().timestamp_millis(),
                            "event": "grounder_error",
                            "target": clean,
                            "error": e,
                        }),
                    );
                }
            }
        }

        // Tier 3: Fallback to user's configured Pi-Dive vision model (capped at 6s so nothing ever stalls 18s!)
        if let Ok(provider) = self.resolve_provider(None, wuming_model) {
            if let Some(mut profile) = provider.profile {
                profile.max_output_tokens = profile.max_output_tokens.min(48).max(24);
                let b64 = BASE64_STD.encode(&frame.jpeg_bytes);
                let req = wuming_ai::CompletionRequest {
                    model: profile,
                    api_key: provider.api_key,
                    official_auth: provider.official_auth,
                    system_prompt: "You are a precise UI visual grounding pointer. Reply ONLY with two space-separated pixel integers `X Y` for the center of the requested UI target, or `NOT_FOUND` if not visible.".into(),
                    messages: vec![wuming_ai::ChatMessage::UserWithImages {
                        content: format!(
                            "Find the pixel center of \"{clean}\" in this {}x{} screenshot.",
                            frame.width, frame.height
                        ),
                        images: vec![ImageAttachment::with_caption_and_detail(
                            "image/jpeg",
                            b64,
                            format!("Current screen ({}x{} pixels):", frame.width, frame.height),
                            "high",
                        )],
                    }],
                    tools: Vec::new(),
                    thinking_level: wuming_protocol::ThinkingLevel::Off,
                    temperature: Some(0.0),
                    session_id: None,
                };
                let (delta_tx, _delta_rx) = mpsc::unbounded_channel();
                if let Ok(Ok(resp)) = tokio::time::timeout(
                    Duration::from_secs(6),
                    self.ai
                        .complete_stream(&req, delta_tx, CancellationToken::new()),
                )
                .await
                {
                    let upper = resp.text.to_ascii_uppercase();
                    if !upper.contains("NOT_FOUND") && !upper.contains("NONE") {
                        let nums: Vec<i64> = resp
                            .text
                            .split(|c: char| !c.is_ascii_digit())
                            .filter(|s| !s.is_empty())
                            .filter_map(|s| s.parse::<i64>().ok())
                            .collect();
                        if nums.len() >= 2
                            && nums[0] >= 0
                            && nums[0] <= frame.width as i64
                            && nums[1] >= 0
                            && nums[1] <= frame.height as i64
                        {
                            let (x, y) = (nums[0], nums[1]);
                            let ref_id = state.remember_ref(x, y, clean.to_string());
                            return Ok(Some((
                                ref_id,
                                x,
                                y,
                                clean.to_string(),
                                "model-grounder".into(),
                                frame,
                                elements,
                            )));
                        }
                    }
                }
            }
        }

        Ok(None)
    }

    /// Replace `@"target"`, `@'target'`, `@tN` (and forgiving `click "target"`) in a Live command
    /// line with exact resolved screen pixel coordinates (Freefall `LiveAgent._resolve_line` parity).
    /// Returns `(resolved_line, optional_fresh_frame_and_elements)` so execution skips duplicate `observe()`.
    async fn resolve_live_command_line(
        &self,
        raw_line: &str,
        gemini_key: Option<&str>,
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
        state: &LiveToolRuntimeState,
    ) -> Result<(String, Option<(CapturedFrame, ElementTable)>), String> {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return Ok((String::new(), None));
        }

        // Forgiving normalization: if model wrote `click "搜索框"` / `double "微信"` without `@`, rewrite to `@"..."`
        let normalized = normalize_missing_at_pointer_target(trimmed);
        let is_scroll = normalized
            .split_whitespace()
            .next()
            .is_some_and(|v| v.eq_ignore_ascii_case("scroll"));

        let refs = extract_live_ref_spans(&normalized);
        if refs.is_empty() {
            return Ok((normalized, None));
        }

        let mut out = String::with_capacity(normalized.len() + 16);
        let mut cursor = 0usize;
        let mut captured: Option<(CapturedFrame, ElementTable)> = None;
        for span in refs {
            out.push_str(&normalized[cursor..span.start]);
            match span.kind {
                LiveRefToken::Description(desc) => {
                    // Zero-latency shortcut for generic scroll targets like `scroll @"网页" 0 5` / `scroll @"身体" 0 5`
                    if is_scroll && is_generic_scroll_area(&desc) {
                        let s = self.settings();
                        let (f, e) = self.lightweight_frame_and_elements(&s);
                        let (cx, cy) = ((f.width / 2) as i64, (f.height / 2) as i64);
                        out.push_str(&format!("{cx} {cy}"));
                        captured = Some((f, e));
                    } else {
                        match self
                            .resolve_live_target(&desc, gemini_key, wuming_model.clone(), state)
                            .await?
                        {
                            Some((_rid, x, y, _lbl, _via, f, e)) => {
                                out.push_str(&format!("{x} {y}"));
                                captured = Some((f, e));
                            }
                            None if is_scroll => {
                                // Graceful fallback for scroll @"评论区" etc.: scroll active screen center instead of erroring
                                let s = self.settings();
                                let (f, e) = self.lightweight_frame_and_elements(&s);
                                let (cx, cy) = ((f.width / 2) as i64, (f.height / 2) as i64);
                                out.push_str(&format!("{cx} {cy}"));
                                captured = Some((f, e));
                            }
                            None => {
                                return Err(format!("在当前屏幕上没有找到「{desc}」"));
                            }
                        }
                    }
                }
                LiveRefToken::RefId(rid) => match state.lookup_ref(&rid) {
                    Some((x, y)) => {
                        out.push_str(&format!("{x} {y}"));
                    }
                    None => {
                        return Err(format!("未知的元素编号 @{rid}，请先用 find 或直接写 @\"描述\""));
                    }
                },
            }
            cursor = span.end;
        }
        out.push_str(&normalized[cursor..]);
        if is_scroll {
            out = scale_small_live_scroll_notches(&out);
        }
        Ok((out, captured))
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_live_tool(
        &self,
        name: &str,
        args: &Value,
        gemini_key: Option<&str>,
        wuming_model: Option<(ModelProfile, Option<String>, Option<OfficialAuth>)>,
        state: Arc<LiveToolRuntimeState>,
        inbound_tx: mpsc::UnboundedSender<LiveInbound>,
        session_cancel: CancellationToken,
    ) -> Value {
        let kick_frame = |kick: Arc<tokio::sync::Notify>| {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(140)).await;
                kick.notify_one();
            });
        };
        match name {
            // Sayhand Dual-Brain primary tool: delegate desktop control to the High-IQ Vision Brain + Pre-Aiming Hands!
            "operate" => {
                let goal = args
                    .get("goal")
                    .or_else(|| args.get("text"))
                    .or_else(|| args.get("instruction"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let think = args
                    .get("think")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if goal.is_empty() {
                    return json!({ "ok": false, "error": "operate 需要提供明确的任务目标 goal" });
                }
                // Anti-Duplicate Dispatch Lock:
                // Never let a redundant second `operate` call in the same speech turn kill an active Vision Brain!
                if let Some((active_tid, reason)) =
                    state.should_dedup_operate(&goal, self.is_task_active())
                {
                    Self::append_live_trace(
                        &state.trace_path,
                        json!({
                            "ts": chrono::Utc::now().timestamp_millis(),
                            "event": "sayhand_operate_dedup",
                            "blockedGoal": goal,
                            "activeTaskId": active_tid,
                            "reason": reason,
                        }),
                    );
                    return json!({
                        "ok": true,
                        "already_running": true,
                        "task_id": active_tid,
                        "note": "上一个视觉大脑任务正在全力执行，已自动去重，请勿重复调用 operate，等待完成通知即可"
                    });
                }
                // Fast-path (<0.3s) if the goal is purely opening a single app
                if !think {
                    if let Some(simple_app) = sayhand_phrases::extract_simple_open_app(&goal) {
                        state.record_dispatch(0, simple_app.clone(), true);
                        let _guard = state.act_lock.lock().await;
                        let line = format!("open {}", crate::commands::quote(&simple_app));
                        if let Ok(res) = self.act_lines_with_context(&[line], None, None).await {
                            let status = res.last().cloned().unwrap_or_default();
                            if !live_status_failed(&status) {
                                kick_frame(state.frame_kick.clone());
                                return json!({
                                    "ok": true,
                                    "fast_opened": simple_app,
                                    "done": res
                                });
                            }
                        }
                    }
                }
                // Respect the user's explicitly selected model (e.g. gpt-6.3-astra / official model)!
                // Never silently hijack it: only auto-route to `gemini:auto` if neither providerOverride
                // nor a non-Demo Pi-Wm model profile is configured. (Slow/failing models still get
                // automatic 6.5s first-token failover to verified 0.9s Gemini Flash Lite inside execute_task_loop!)
                let s_now = self.settings();
                let has_user_model = wuming_model
                    .as_ref()
                    .is_some_and(|(p, _, _)| p.provider != wuming_protocol::ProviderKind::Demo);
                let preferred_spec = if s_now
                    .provider_override
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                    && !has_user_model
                    && gemini_key.is_some_and(|k| !k.trim().is_empty())
                {
                    Some("gemini:auto".to_string())
                } else {
                    None
                };
                match self
                    .start_task_with_think(goal.clone(), None, preferred_spec.clone(), wuming_model, think)
                    .await
                {
                    Ok(t) => {
                        let tid = t.id;
                        Self::append_live_trace(
                            &state.trace_path,
                            json!({
                                "ts": chrono::Utc::now().timestamp_millis(),
                                "event": "task_started",
                                "taskId": tid,
                                "via": "operate",
                                "goal": goal,
                                "providerOverride": s_now.provider_override,
                                "modelProfileId": s_now.model_profile_id,
                                "preferredSpec": preferred_spec,
                            }),
                        );
                        state.record_dispatch(tid, goal, false);
                        self.spawn_live_task_watcher(
                            tid,
                            inbound_tx,
                            state,
                            session_cancel,
                        );
                        json!({
                            "ok": true,
                            "task_id": tid,
                            "engine": "sayhand-vision-brain",
                            "note": "Sayhand 高智商视觉大脑已接手并用预瞄鼠标执行，请勿重复调用 operate，完成后会自动汇报结果"
                        })
                    }
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
            "control" => {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                match action.as_str() {
                    "stop" => {
                        state.clear_dispatch_if(None);
                        self.stop_all_tasks_only("实时会话叫停当前任务");
                        json!({ "ok": true, "stopped": true })
                    }
                    "confirm" => {
                        let resolved = self.resolve_latest_confirmation(true);
                        json!({ "ok": true, "confirmed": resolved })
                    }
                    "cancel" => {
                        let resolved = self.resolve_latest_confirmation(false);
                        json!({ "ok": true, "cancelled": resolved })
                    }
                    _ => json!({ "ok": false, "error": format!("unknown control action '{action}'") }),
                }
            }
            "open_app" => {
                let target = args
                    .get("target")
                    .or_else(|| args.get("app"))
                    .or_else(|| args.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if target.is_empty() {
                    return json!({ "ok": false, "error": "open_app 需要提供软件名或网址 target" });
                }
                if state.should_dedup_open_app(target) {
                    Self::append_live_trace(
                        &state.trace_path,
                        json!({
                            "ts": chrono::Utc::now().timestamp_millis(),
                            "event": "sayhand_open_app_dedup",
                            "target": target,
                        }),
                    );
                    return json!({
                        "ok": true,
                        "already_handled": true,
                        "target": target,
                        "note": "该软件刚刚已经打开，已自动去重避免双开"
                    });
                }
                state.record_dispatch(0, target.to_string(), true);
                let _guard = state.act_lock.lock().await;
                let line = format!("open {}", crate::commands::quote(target));
                match self.act_lines_with_context(&[line], None, None).await {
                    Ok(mut res) => {
                        let mut status = res.last().cloned().unwrap_or_else(|| "no result".into());
                        if status.starts_with("error") {
                            if let Some(url) = fallback_site_for_open(target) {
                                let site_line = format!("open {}", crate::commands::quote(url));
                                if let Ok(site_res) = self.act_lines_with_context(&[site_line], None, None).await {
                                    let site_st = site_res.last().cloned().unwrap_or_default();
                                    if !live_status_failed(&site_st) {
                                        res = site_res;
                                        status = site_st;
                                    }
                                }
                            }
                        }
                        if status.starts_with("denied") {
                            state.note_denial();
                        }
                        kick_frame(state.frame_kick.clone());
                        if live_status_failed(&status) {
                            json!({ "ok": false, "done": res, "error": status })
                        } else {
                            json!({ "ok": true, "done": res })
                        }
                    }
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
            "act" | "draw" => {
                let raw_lines = extract_lines_arg(args);
                if raw_lines.is_empty() {
                    return json!({ "ok": false, "error": "no lines provided" });
                }
                if raw_lines.len() > MAX_ACT_LINES {
                    return json!({
                        "ok": false,
                        "error": format!("act/draw 每次最多 {MAX_ACT_LINES} 条指令，当前传入 {} 条", raw_lines.len())
                    });
                }
                if name == "act" && state.has_denials() {
                    return json!({
                        "ok": false,
                        "error": "skipped: an earlier action in this turn was denied"
                    });
                }
                let mode = if name == "draw" { Some(Mode::Guide) } else { None };
                let _guard = state.act_lock.lock().await;
                let mut done: Vec<String> = Vec::new();
                for raw_line in raw_lines {
                    if session_cancel.is_cancelled() {
                        return json!({ "ok": false, "done": done, "error": "stopped: Live session ended" });
                    }
                    let (resolved, cached_ctx) = match self
                        .resolve_live_command_line(&raw_line, gemini_key, wuming_model.clone(), &state)
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            return json!({ "ok": false, "done": done, "error": e });
                        }
                    };
                    if resolved.trim().is_empty() {
                        continue;
                    }
                    match self.act_lines_with_context(&[resolved], mode, cached_ctx).await {
                        Ok(res) => {
                            let status = res.last().cloned().unwrap_or_else(|| "no result".into());
                            done.push(status.clone());
                            if status.starts_with("denied") {
                                state.note_denial();
                            }
                            if live_status_failed(&status) {
                                return json!({ "ok": false, "done": done, "error": status });
                            }
                        }
                        Err(e) => {
                            return json!({ "ok": false, "done": done, "error": e });
                        }
                    }
                }
                kick_frame(state.frame_kick.clone());
                json!({ "ok": true, "done": done })
            }
            "find" => {
                let target = args.get("target").and_then(Value::as_str).unwrap_or("").trim();
                if target.is_empty() {
                    return json!({ "ok": false, "found": false, "error": "missing target" });
                }
                match self
                    .resolve_live_target(target, gemini_key, wuming_model, &state)
                    .await
                {
                    Ok(Some((ref_id, x, y, label, via, f, e))) => {
                        // Briefly show a visual blue ring where we found the target (Freefall parity)
                        let _ = self
                            .act_lines_with_context(
                                &[format!("circle {x} {y} 22 color=blue")],
                                Some(Mode::Guide),
                                Some((f, e)),
                            )
                            .await;
                        json!({
                            "ok": true,
                            "found": true,
                            "ref": ref_id,
                            "label": label,
                            "via": via,
                            "center": [x, y]
                        })
                    }
                    Ok(None) => json!({ "ok": true, "found": false, "target": target }),
                    Err(e) => json!({ "ok": false, "found": false, "error": e }),
                }
            }
            "say" => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                let _ = self.event_tx.send(PiDiveEvent::Say { text: text.to_string() });
                json!({ "ok": true })
            }
            "check" => {
                let q = args.get("question").and_then(Value::as_str).unwrap_or("");
                let ans = self
                    .decide(
                        &[DecisionQuestion {
                            name: "check".into(),
                            kind: crate::decider::DecisionKind::Predicate,
                            instructions: q.to_string(),
                            options: None,
                            levels: None,
                        }],
                        wuming_model,
                    )
                    .await;
                match ans {
                    Ok(a) => json!({ "ok": true, "answers": a }),
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
            "task" => match args.get("op").and_then(Value::as_str).unwrap_or("") {
                "stop" => {
                    self.stop_all_tasks_only("实时会话取消任务");
                    json!({ "ok": true, "stopped": true })
                }
                "status" => json!({ "ok": true, "tasks": self.list_tasks() }),
                "delegate" | "add" => {
                    let text = args
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if text.is_empty() {
                        return json!({ "ok": false, "error": "delegate 需要提供任务描述 text" });
                    }
                    match self.start_task(text, None, None, wuming_model).await {
                        Ok(t) => {
                            let tid = t.id;
                            self.spawn_live_task_watcher(
                                tid,
                                inbound_tx,
                                state,
                                session_cancel,
                            );
                            json!({
                                "ok": true,
                                "task_id": tid,
                                "state": t.state,
                                "note": "后台视觉规划引擎已接手执行，完成后会自动发回执通知你"
                            })
                        }
                        Err(e) => json!({ "ok": false, "error": e }),
                    }
                }
                _ => json!({ "ok": false, "error": "unknown task op" }),
            },
            _ => json!({ "ok": false, "error": format!("unknown live tool {name}") }),
        }
    }

    // ---- App Notes & Saved Routines management ----

    pub fn add_app_note(&self, app: &str, note: &str) -> Result<AppNotesStore, String> {
        let mut guard = self.app_notes.lock().map_err(|_| "notes lock poisoned")?;
        guard.add(app, note)?;
        guard.save(&self.data_dir.join("pi-dive").join("app-notes.json"))?;
        Ok(guard.clone())
    }

    pub fn remove_app_note(&self, app: &str) -> Result<AppNotesStore, String> {
        let mut guard = self.app_notes.lock().map_err(|_| "notes lock poisoned")?;
        guard.remove_app(app);
        guard.save(&self.data_dir.join("pi-dive").join("app-notes.json"))?;
        Ok(guard.clone())
    }

    pub fn clear_app_notes(&self) -> Result<AppNotesStore, String> {
        let mut guard = self.app_notes.lock().map_err(|_| "notes lock poisoned")?;
        guard.clear();
        guard.save(&self.data_dir.join("pi-dive").join("app-notes.json"))?;
        Ok(guard.clone())
    }

    pub fn list_app_notes(&self) -> AppNotesStore {
        self.app_notes.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn save_routine(&self, routine: SavedRoutine) -> Result<Vec<SavedRoutine>, String> {
        let mut guard = self.routines.lock().map_err(|_| "routines lock poisoned")?;
        guard.upsert(routine);
        guard.save(&self.data_dir.join("pi-dive").join("routines.json"))?;
        Ok(guard.routines.values().cloned().collect())
    }

    pub fn remove_routine(&self, name: &str) -> Result<Vec<SavedRoutine>, String> {
        let mut guard = self.routines.lock().map_err(|_| "routines lock poisoned")?;
        guard.remove(name);
        guard.save(&self.data_dir.join("pi-dive").join("routines.json"))?;
        Ok(guard.routines.values().cloned().collect())
    }

    pub fn list_routines(&self) -> Vec<SavedRoutine> {
        self.routines
            .lock()
            .map(|g| g.routines.values().cloned().collect())
            .unwrap_or_default()
    }
}

fn strip_think_and_fences(raw: &str) -> String {
    let mut s = raw.to_string();
    while let Some(start) = s.find("<think>") {
        if let Some(end_rel) = s[start + 7..].find("</think>") {
            let end = start + 7 + end_rel + 8;
            s.replace_range(start..end, "");
        } else {
            s.truncate(start);
            break;
        }
    }
    let lines: Vec<&str> = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("```") && !l.starts_with("~~~"))
        .collect();
    lines.join("\n")
}

fn friendly_planner_error(model_name: &str, raw_err: &str) -> String {
    let low = raw_err.to_ascii_lowercase();
    if low.contains("503") || low.contains("502") || low.contains("service temporarily unavailable") {
        return format!(
            "当前模型「{model_name}」服务端暂时不可用 (503)，请在「Pi-Dive → 模型与语音」中切换到其他已登录的官方直登模型或自定义模型。"
        );
    }
    if low.contains("401") || low.contains("403") || low.contains("unauthorized") || low.contains("invalid_api_key") {
        return format!(
            "当前模型「{model_name}」登录已过期或密钥无效，请在「官方直登」重新授权，或在「Pi-Dive → 模型与语音」换一个模型。"
        );
    }
    if low.contains("429") || low.contains("rate limit") {
        return format!(
            "当前模型「{model_name}」触发了限流 (429)，请稍等几秒再试，或在「模型与语音」切换其他模型。"
        );
    }
    raw_err.to_string()
}

fn prefer_english_reply(request: &str, stt_language: &str) -> bool {
    let has_cjk = request
        .chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
    if has_cjk {
        return false;
    }
    stt_language.trim().to_ascii_lowercase().starts_with("en")
}

fn friendly_target_name(raw: &str, en: bool) -> String {
    let trimmed = raw.trim().trim_matches(['"', '\'', '“', '”']);
    if trimmed.is_empty() {
        return if en { "target".into() } else { "目标应用".into() };
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        if let Ok(parsed) = url::Url::parse(trimmed) {
            if let Some(host) = parsed.host_str() {
                return host.strip_prefix("www.").unwrap_or(host).to_string();
            }
        }
        return if en { "webpage".into() } else { "网页".into() };
    }
    if lower.starts_with("mailto:") {
        return if en { "mail draft".into() } else { "邮件草稿".into() };
    }
    if trimmed.contains('\\') || trimmed.starts_with('/') {
        let last = trimmed
            .rsplit(['\\', '/'])
            .find(|seg| !seg.is_empty())
            .unwrap_or(trimmed);
        let cleaned = strip_launcher_ext(last);
        if !en {
            match cleaned.to_ascii_lowercase().as_str() {
                "desktop" => return "桌面".into(),
                "downloads" => return "下载".into(),
                "documents" => return "文档".into(),
                _ => {}
            }
        }
        return cleaned.to_string();
    }
    strip_launcher_ext(trimmed).to_string()
}

fn strip_launcher_ext(name: &str) -> &str {
    for ext in [".lnk", ".LNK", ".url", ".URL", ".exe", ".EXE", ".app", ".APP"] {
        if let Some(stem) = name.strip_suffix(ext) {
            if !stem.is_empty() {
                return stem;
            }
        }
    }
    name
}

fn looks_like_technical_detail(detail: &str) -> bool {
    let d = detail.trim();
    let low = d.to_ascii_lowercase();
    d.contains(":\\")
        || d.contains("://")
        || d.starts_with('/')
        || low.starts_with("ms-")
        || low.starts_with("mailto:")
        || low.ends_with(".exe")
        || low.ends_with(".lnk")
        || low.ends_with(".url")
        || low.ends_with(".app")
}

fn strip_trailing_technical_paren(rest: &str) -> &str {
    if !rest.ends_with(')') {
        return rest;
    }
    let mut depth = 0usize;
    let mut open_idx = None;
    for (idx, ch) in rest.char_indices().rev() {
        if ch == ')' {
            depth += 1;
        } else if ch == '(' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                open_idx = Some(idx);
                break;
            }
        }
    }
    if let Some(idx) = open_idx {
        let detail = &rest[idx + 1..rest.len() - 1];
        if looks_like_technical_detail(detail) {
            return rest[..idx].trim();
        }
    }
    rest
}

fn extract_open_outcome(target: &str, out: &str, en: bool) -> (bool, String) {
    let inner = out
        .strip_prefix("ok (")
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(out)
        .trim();

    if let Some(title) = inner.strip_prefix("focused running app ") {
        let title = title.trim();
        let display = if !title.is_empty() && title.chars().count() <= 24 {
            title.to_string()
        } else {
            friendly_target_name(target, en)
        };
        return (true, display);
    }

    if let Some(folder_path) = inner.strip_prefix("opened folder ") {
        let fallback = friendly_target_name(folder_path, en);
        let req_clean = target.trim();
        let display = if !req_clean.is_empty() && !req_clean.contains(['\\', '/']) {
            req_clean.to_string()
        } else {
            fallback
        };
        return (false, display);
    }

    if let Some(rest) = inner.strip_prefix("opened ") {
        let without_detail = strip_trailing_technical_paren(rest.trim());
        return (false, friendly_target_name(without_detail, en));
    }

    (false, friendly_target_name(target, en))
}

fn format_instant_reply(
    intent: &InstantIntent,
    mode: Mode,
    out: &str,
    stt_language: &str,
    request: &str,
) -> String {
    let en = prefer_english_reply(request, stt_language);
    if out.starts_with("denied") {
        return if out.contains("user did not confirm") {
            if en {
                "Action canceled".into()
            } else {
                "已取消操作".into()
            }
        } else if en {
            "Action blocked by safety gate".into()
        } else {
            "操作被安全策略拦截".into()
        };
    }

    let dry = mode == Mode::DryRun;
    match intent {
        InstantIntent::Open { target, switch } => {
            let (focused, name) = extract_open_outcome(target, out, en);
            if dry {
                return if en {
                    format!("Dry-run preview: {} {name}", if *switch { "switch to" } else { "open" })
                } else {
                    format!("试跑预览：{} {name}", if *switch { "切换到" } else { "打开" })
                };
            }
            if focused || *switch {
                if en {
                    format!("Switched to {name}")
                } else {
                    format!("已切换到 {name}")
                }
            } else if en {
                format!("Opened {name}")
            } else {
                format!("已打开 {name}")
            }
        }
        InstantIntent::Element { name, .. } => {
            if dry {
                if en {
                    format!("Dry-run preview: press {name}")
                } else {
                    format!("试跑预览：点击 {name}")
                }
            } else if en {
                format!("Pressed {name}")
            } else {
                format!("已点击 {name}")
            }
        }
        InstantIntent::Scroll { dx, dy, pages } => {
            let (zh_action, en_action, zh_done, en_done) = if *pages > 0.0 {
                ("向下翻页", "page down", "已向下翻页", "Paged down")
            } else if *pages < 0.0 {
                ("向上翻页", "page up", "已向上翻页", "Paged up")
            } else if *dy > 0 {
                ("向下滚动", "scroll down", "已向下滚动", "Scrolled down")
            } else if *dy < 0 {
                ("向上滚动", "scroll up", "已向上滚动", "Scrolled up")
            } else if *dx > 0 {
                ("向右滚动", "scroll right", "已向右滚动", "Scrolled right")
            } else if *dx < 0 {
                ("向左滚动", "scroll left", "已向左滚动", "Scrolled left")
            } else {
                ("滚动页面", "scroll", "已滚动页面", "Scrolled")
            };
            if dry {
                if en {
                    format!("Dry-run preview: {en_action}")
                } else {
                    format!("试跑预览：{zh_action}")
                }
            } else if en {
                en_done.into()
            } else {
                zh_done.into()
            }
        }
        InstantIntent::RepeatScroll { .. } => {
            if dry {
                if en {
                    "Dry-run preview: continue scrolling".into()
                } else {
                    "试跑预览：继续滚动".into()
                }
            } else if en {
                "Scrolled more".into()
            } else {
                "已继续滚动".into()
            }
        }
        InstantIntent::Press(keys) => {
            let norm: Vec<String> = keys.iter().map(|k| k.to_ascii_lowercase()).collect();
            let refs: Vec<&str> = norm.iter().map(String::as_str).collect();
            let (zh_act, en_act, zh_done, en_done) = match refs.as_slice() {
                ["control", "tab"] => (
                    "切换到下一个标签页",
                    "next tab",
                    "已切换到下一个标签页",
                    "Switched to next tab",
                ),
                ["control", "shift", "tab"] => (
                    "切换到上一个标签页",
                    "previous tab",
                    "已切换到上一个标签页",
                    "Switched to previous tab",
                ),
                ["cmd" | "control", "="] => ("放大页面", "zoom in", "已放大页面", "Zoomed in"),
                ["cmd" | "control", "-"] => ("缩小页面", "zoom out", "已缩小页面", "Zoomed out"),
                ["cmd" | "control", "z"] => ("撤销", "undo", "已撤销", "Undone"),
                ["cmd" | "control", "r"] => ("刷新页面", "refresh page", "已刷新页面", "Refreshed page"),
                ["cmd" | "control", "t"] => ("新建标签页", "new tab", "已新建标签页", "Opened new tab"),
                ["cmd" | "control", "f"] => ("打开页面查找", "open find bar", "已打开查找", "Opened find bar"),
                ["cmd", "["] | ["option", "left"] => ("返回上一页", "go back", "已返回上一页", "Went back"),
                ["cmd", "]"] | ["option", "right"] => ("前进到下一页", "go forward", "已前进", "Went forward"),
                _ => ("执行快捷键", "press shortcut", "已执行快捷键", "Pressed shortcut"),
            };
            if dry {
                if en {
                    format!("Dry-run preview: {en_act}")
                } else {
                    format!("试跑预览：{zh_act}")
                }
            } else if en {
                en_done.into()
            } else {
                zh_done.into()
            }
        }
        InstantIntent::Click { button, count } => {
            let (zh_act, en_act, zh_done, en_done) = if *count == 2 && button == "left" {
                ("双击当前位置", "double click", "已双击", "Double-clicked")
            } else if button == "right" {
                ("点击右键", "right click", "已点击右键", "Right-clicked")
            } else if button == "middle" {
                ("点击中键", "middle click", "已点击中键", "Middle-clicked")
            } else {
                ("点击当前位置", "click", "已点击", "Clicked")
            };
            if dry {
                if en {
                    format!("Dry-run preview: {en_act}")
                } else {
                    format!("试跑预览：{zh_act}")
                }
            } else if en {
                en_done.into()
            } else {
                zh_done.into()
            }
        }
        InstantIntent::Type(_) => {
            if dry {
                if en {
                    "Dry-run preview: type text".into()
                } else {
                    "试跑预览：输入内容".into()
                }
            } else if en {
                "Typed text".into()
            } else {
                "已输入完成".into()
            }
        }
    }
}

#[cfg(test)]
mod instant_reply_tests {
    use super::*;

    #[test]
    fn formats_instant_open_without_paths_or_debug_prefixes() {
        let out = r"ok (opened QQ游戏 (C:\Users\Administrator\Desktop\QQ游戏.lnk))";
        let reply = format_instant_reply(
            &InstantIntent::Open {
                target: "QQ游戏".into(),
                switch: false,
            },
            Mode::Background,
            out,
            "zh",
            "打开QQ游戏",
        );
        assert_eq!(reply, "已打开 QQ游戏");

        let sys_out = "ok (opened 记事本 (notepad.exe))";
        assert_eq!(
            format_instant_reply(
                &InstantIntent::Open {
                    target: "记事本".into(),
                    switch: false,
                },
                Mode::Drive,
                sys_out,
                "zh",
                "打开记事本",
            ),
            "已打开 记事本"
        );

        let folder_out = r"ok (opened folder C:\Users\Administrator\Desktop)";
        assert_eq!(
            format_instant_reply(
                &InstantIntent::Open {
                    target: "桌面".into(),
                    switch: false,
                },
                Mode::Drive,
                folder_out,
                "zh",
                "打开桌面",
            ),
            "已打开 桌面"
        );

        let url_out = "ok (opened https://github.com/trending)";
        assert_eq!(
            format_instant_reply(
                &InstantIntent::Open {
                    target: "https://github.com/trending".into(),
                    switch: false,
                },
                Mode::Drive,
                url_out,
                "zh",
                "打开 github.com/trending",
            ),
            "已打开 github.com"
        );

        let focus_out = "ok (focused running app QQ游戏)";
        assert_eq!(
            format_instant_reply(
                &InstantIntent::Open {
                    target: "QQ游戏".into(),
                    switch: false,
                },
                Mode::Drive,
                focus_out,
                "zh",
                "打开QQ游戏",
            ),
            "已切换到 QQ游戏"
        );

        let paren_app = r"ok (opened Photoshop (Beta) (C:\Users\Admin\Desktop\Photoshop (Beta).lnk))";
        assert_eq!(
            format_instant_reply(
                &InstantIntent::Open {
                    target: "Photoshop".into(),
                    switch: false,
                },
                Mode::Drive,
                paren_app,
                "zh",
                "打开Photoshop",
            ),
            "已打开 Photoshop (Beta)"
        );

        assert_eq!(
            format_instant_reply(
                &InstantIntent::Element {
                    element: 3,
                    name: "保存".into(),
                },
                Mode::Drive,
                "ok (send_input: click)",
                "zh",
                "点保存",
            ),
            "已点击 保存"
        );
    }

    #[test]
    fn formats_instant_scroll_press_click_and_english_replies() {
        assert_eq!(
            format_instant_reply(
                &InstantIntent::Scroll {
                    dx: 0,
                    dy: 360,
                    pages: 0.0
                },
                Mode::Drive,
                "ok (send_input: scroll)",
                "zh",
                "往下滚",
            ),
            "已向下滚动"
        );
        assert_eq!(
            format_instant_reply(
                &InstantIntent::Scroll {
                    dx: 0,
                    dy: 360,
                    pages: 0.0
                },
                Mode::DryRun,
                "ok (dry-run planned: scroll 640 360 0 360)",
                "zh",
                "scroll down",
            ),
            "试跑预览：向下滚动"
        );
        assert_eq!(
            format_instant_reply(
                &InstantIntent::Press(vec!["control".into(), "r".into()]),
                Mode::Drive,
                "ok (send_input: press)",
                "zh",
                "刷新",
            ),
            "已刷新页面"
        );
        assert_eq!(
            format_instant_reply(
                &InstantIntent::Open {
                    target: "Safari".into(),
                    switch: false,
                },
                Mode::Drive,
                "ok (opened Safari)",
                "en",
                "open Safari",
            ),
            "Opened Safari"
        );
    }

    #[test]
    fn resume_phrases_default_turns_and_pause_preservation_work() {
        assert!(is_resume_phrase("继续"));
        assert!(is_resume_phrase("接着刚才那个"));
        assert!(is_resume_phrase("continue!"));
        assert!(!is_resume_phrase("打开记事本"));
        assert_eq!(PiDiveSettings::default().max_turns, 24);

        let dir = tempfile::TempDir::new().unwrap();
        let fake = Arc::new(crate::platform::FakeDesktopBackend::new());
        let rt = PiDiveRuntime::with_backend(dir.path(), AiClient::new(), fake);
        // Simulate an active task with progress, then soft-pause on user click/key takeover
        let task_id = 42u64;
        let now = chrono::Utc::now().timestamp_millis();
        rt.tasks.lock().unwrap().insert(
            task_id,
            TaskRecord {
                id: task_id,
                text: "比较三家价格并填表".into(),
                mode: Mode::Drive,
                state: "running".into(),
                outcome: None,
                summary: None,
                notes: Vec::new(),
                steps: Vec::new(),
                answer: None,
                routine_candidate: None,
                created_at: now,
                updated_at: now,
            },
        );
        rt.sync_active_scratch(
            task_id,
            "比较三家价格并填表",
            &["open \"Chrome\" -> ok".into()],
            &["第一家 299 元".into()],
            &[],
        );
        rt.pause_active_task("已暂停让位");
        assert_eq!(rt.get_task(task_id).unwrap().state, "paused");
        let saved = rt.paused_session.lock().unwrap().clone().expect("paused snapshot saved");
        assert_eq!(saved.request, "比较三家价格并填表");
        assert_eq!(saved.scratch_notes, vec!["第一家 299 元".to_string()]);
    }

    #[test]
    fn live_ref_parser_handles_chinese_quotes_refs_and_missing_at() {
        let spans = extract_live_ref_spans(r#"click @"百度搜索框""#);
        assert_eq!(spans.len(), 1);
        assert_eq!(
            spans[0].kind,
            LiveRefToken::Description("百度搜索框".to_string())
        );

        let spans2 = extract_live_ref_spans("drag @t1 @t2");
        assert_eq!(spans2.len(), 2);
        assert_eq!(spans2[0].kind, LiveRefToken::RefId("t1".into()));
        assert_eq!(spans2[1].kind, LiveRefToken::RefId("t2".into()));

        assert_eq!(
            normalize_missing_at_pointer_target(r#"click "发送按钮""#),
            r#"click @"发送按钮""#
        );
        assert_eq!(
            normalize_missing_at_pointer_target("double t3"),
            "double @t3"
        );
        assert_eq!(
            normalize_missing_at_pointer_target(r#"type "hello""#),
            r#"type "hello""#
        );

        assert!(live_status_failed("click @\"x\" (rejected: invalid click coordinates)"));
        assert!(live_status_failed("denied: risk 1.00"));
        assert!(!live_status_failed("ok (hid-events: click)"));
        assert_eq!(
            scale_small_live_scroll_notches("scroll 500 400 0 5"),
            "scroll 500 400 0 600"
        );
        assert_eq!(
            scale_small_live_scroll_notches("scroll 500 400 0 480"),
            "scroll 500 400 0 480"
        );
        assert!(is_generic_scroll_area("网页"));
        assert!(is_generic_scroll_area("body"));
        assert!(!is_generic_scroll_area("评论区"));
    }

    #[tokio::test]
    async fn live_tools_resolve_targets_and_execute_actions_end_to_end() {
        let dir = tempfile::TempDir::new().unwrap();
        let fake = Arc::new(crate::platform::FakeDesktopBackend::new());
        let rt = PiDiveRuntime::with_backend(dir.path(), AiClient::new(), fake);
        let _ = rt.set_enabled(true, Some(vec!["test".into()]));
        let _ = rt.set_mode(Mode::DryRun, Some(true));

        let st = Arc::new(LiveToolRuntimeState::new(dir.path().join("live.jsonl")));
        let (tx, _rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        // 1. find locates a UIA element ("Search" in FakeDesktopBackend) and stores @t1
        let find_res = rt
            .handle_live_tool(
                "find",
                &json!({ "target": "Search" }),
                None,
                None,
                st.clone(),
                tx.clone(),
                cancel.clone(),
            )
            .await;
        assert_eq!(find_res["ok"], json!(true));
        assert_eq!(find_res["found"], json!(true));
        let ref_id = find_res["ref"].as_str().unwrap().to_string();
        assert!(ref_id.starts_with('t'));

        // 2. act resolves BOTH @"Search" and @t1 into pixel coordinates and executes cleanly!
        let act_res = rt
            .handle_live_tool(
                "act",
                &json!({ "lines": [r#"click @"Search""#, format!("double @{ref_id}"), r#"type "hello""#] }),
                None,
                None,
                st.clone(),
                tx.clone(),
                cancel.clone(),
            )
            .await;
        assert_eq!(act_res["ok"], json!(true), "act_res={act_res}");
        assert_eq!(act_res["done"].as_array().unwrap().len(), 3);

        // 3. Unknown element returns honest ok=false (never fakes ok=true!)
        let miss_res = rt
            .handle_live_tool(
                "act",
                &json!({ "lines": [r#"click @"不存在的神秘按钮XYZ""#] }),
                None,
                None,
                st.clone(),
                tx.clone(),
                cancel.clone(),
            )
            .await;
        assert_eq!(miss_res["ok"], json!(false));

        // 4. Sayhand Dual-Brain `operate` dispatches cleanly to the Vision Brain & `control("stop")` stops it
        let op_res = rt
            .handle_live_tool(
                "operate",
                &json!({ "goal": "往下滚一页", "think": false }),
                None,
                None,
                st.clone(),
                tx.clone(),
                cancel.clone(),
            )
            .await;
        assert_eq!(op_res["ok"], json!(true), "op_res={op_res}");
        assert_eq!(op_res["engine"], json!("sayhand-vision-brain"));
        let stop_res = rt
            .handle_live_tool(
                "control",
                &json!({ "action": "stop" }),
                None,
                None,
                st.clone(),
                tx.clone(),
                cancel.clone(),
            )
            .await;
        assert_eq!(stop_res["ok"], json!(true));
        assert_eq!(stop_res["stopped"], json!(true));

        // 5. Anti-duplicate lock blocks back-to-back `operate` for same user turn, but allows genuine new speech
        let t_speech = Instant::now();
        st.mark_user_speech(t_speech);
        st.record_dispatch(77, "在收藏夹菜单中继续向下滚动找到中转站栏目".into(), false);
        assert_eq!(
            st.should_dedup_operate("在收藏夹菜单中继续向下滚动", true),
            Some((77, "same_turn_no_new_speech"))
        );
        // Simulate genuine new user speech arriving AFTER dispatch -> must NOT block a real new correction!
        std::thread::sleep(Duration::from_millis(5));
        st.mark_user_speech(Instant::now());
        assert_eq!(st.should_dedup_operate("返回上一页", true), None);

        // 6. Watchdog/Live mutual exclusion prevents double-opening the same app
        let t_open = Instant::now();
        st.mark_user_speech(t_open);
        st.record_dispatch(0, "QQ游戏".into(), true);
        assert!(st.should_dedup_open_app("QQ游戏"));
        std::thread::sleep(Duration::from_millis(5));
        st.mark_user_speech(Instant::now());
        assert!(!st.should_dedup_open_app("Edge"));
    }
}
