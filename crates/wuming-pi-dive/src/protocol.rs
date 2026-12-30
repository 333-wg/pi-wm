//! Pi-Dive client <-> brain wire contract (v1), compatible with Freefall's protocol.
//!
//! Each text frame is a JSON envelope `{type, id, session, ts, data}`.
//! Binary frames carry media (JPEG screen frame or PCM16LE audio chunk) with a
//! 13-byte big-endian header:
//! - byte 0: media kind (`1` = JPEG frame, `2` = mic PCM16LE audio, `3` = agent voice PCM16LE)
//! - bytes 1..5: sequence number (u32 BE)
//! - bytes 5..13: session timestamp in milliseconds (u64 BE)

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SESSION_PATH: &str = "/v1/pi-dive/session";
pub const LEGACY_SESSION_PATH: &str = "/v1/session";
pub const DEFAULT_BRAIN_URL: &str = "ws://127.0.0.1:8765/v1/session";
pub const MEDIA_HEADER_LEN: usize = 13;

pub mod media_kind {
    pub const JPEG_FRAME: u8 = 1;
    pub const MIC_PCM16: u8 = 2;
    pub const AGENT_VOICE_PCM16: u8 = 3;
}

pub mod ev {
    // client -> brain
    pub const SESSION_CREATE: &str = "session.create";
    pub const INPUT_TEXT_APPEND: &str = "input.text.append";
    pub const INPUT_AUDIO_END: &str = "input.audio.end";
    pub const COMMAND_RESULTS: &str = "computer.command.results";
    pub const INPUT_NACK: &str = "computer.input.nack";
    pub const TASK_ACTIVATE: &str = "task.activate";
    pub const TASK_DISMISS: &str = "task.dismiss";
    pub const TASK_FINISH: &str = "task.finish";
    pub const CONFIRM_REPLY: &str = "confirm.reply";
    pub const CLIENT_STATE: &str = "client.state";
    pub const FRAME_META: &str = "media.frame.meta";
    pub const LIVE_START: &str = "live.start";
    pub const LIVE_STOP: &str = "live.stop";
    pub const AX_RESULT: &str = "ax.result";
    pub const AX_ELEMENTS: &str = "ax.elements";
    pub const MEMORY_SET: &str = "memory.set";
    pub const ROUTINES_SET: &str = "routines.set";
    pub const ANSWER_INSERT: &str = "answer.insert";
    pub const DRAW_EVENT: &str = "draw.event";

    // brain -> client
    pub const SESSION_CREATED: &str = "session.created";
    pub const LABEL_UPDATED: &str = "computer.label.updated";
    pub const COMMANDS: &str = "computer.commands";
    pub const SAFETY_STARTED: &str = "computer.safety.started";
    pub const SAFETY_FINISHED: &str = "computer.safety.finished";
    pub const CONFIRM_REQUEST: &str = "confirm.request";
    pub const INK_DRAW: &str = "ink.draw";
    pub const SAY: &str = "say";
    pub const TASK_UPDATED: &str = "task.updated";
    pub const CLOCK_REPORT: &str = "clock.report";
    pub const ERROR: &str = "error";
    pub const LIVE_STATE: &str = "live.state";
    pub const LIVE_TRANSCRIPT: &str = "live.transcript";
    pub const LIVE_ACTIVITY: &str = "live.activity";
    pub const AX_QUERY: &str = "ax.query";
}

pub const CLIENT_TO_BRAIN: &[&str] = &[
    ev::SESSION_CREATE,
    ev::INPUT_TEXT_APPEND,
    ev::INPUT_AUDIO_END,
    ev::COMMAND_RESULTS,
    ev::INPUT_NACK,
    ev::TASK_ACTIVATE,
    ev::TASK_DISMISS,
    ev::TASK_FINISH,
    ev::CONFIRM_REPLY,
    ev::CLIENT_STATE,
    ev::FRAME_META,
    ev::LIVE_START,
    ev::LIVE_STOP,
    ev::AX_RESULT,
    ev::AX_ELEMENTS,
    ev::MEMORY_SET,
    ev::ROUTINES_SET,
    ev::ANSWER_INSERT,
    ev::DRAW_EVENT,
];

pub const BRAIN_TO_CLIENT: &[&str] = &[
    ev::SESSION_CREATED,
    ev::LABEL_UPDATED,
    ev::COMMANDS,
    ev::SAFETY_STARTED,
    ev::SAFETY_FINISHED,
    ev::CONFIRM_REQUEST,
    ev::INK_DRAW,
    ev::SAY,
    ev::TASK_UPDATED,
    ev::CLOCK_REPORT,
    ev::ERROR,
    ev::LIVE_STATE,
    ev::LIVE_TRANSCRIPT,
    ev::LIVE_ACTIVITY,
    ev::AX_QUERY,
];

/// Operating modes matching Freefall's four modes.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Plan every event and preview target, post nothing.
    #[default]
    DryRun,
    /// Act inside the bound target app through accessibility/window messages without moving the pointer.
    Background,
    /// Real mouse and keyboard takeover; requires explicit opt-in consent.
    Drive,
    /// Patient teacher: explains, points, and draws on screen; refuses all acting commands.
    Guide,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::DryRun => "dry-run",
            Mode::Background => "background",
            Mode::Drive => "drive",
            Mode::Guide => "guide",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dry-run" | "dry_run" | "dryrun" => Some(Mode::DryRun),
            "background" | "bg" => Some(Mode::Background),
            "drive" => Some(Mode::Drive),
            "guide" => Some(Mode::Guide),
            _ => None,
        }
    }

    pub fn posts_nothing(self) -> bool {
        matches!(self, Mode::DryRun | Mode::Guide)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Macos,
    Windows,
    Linux,
}

impl Platform {
    pub fn host() -> Self {
        if cfg!(target_os = "windows") {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::Macos
        } else {
            Platform::Linux
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Macos => "macos",
            Platform::Windows => "windows",
            Platform::Linux => "linux",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "macos" | "darwin" | "mac" => Some(Platform::Macos),
            "windows" | "win32" | "win" => Some(Platform::Windows),
            "linux" => Some(Platform::Linux),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Platform::Macos => "macOS",
            Platform::Windows => "Windows",
            Platform::Linux => "Linux",
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Envelope {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default)]
    pub ts: f64,
    pub data: Value,
}

impl Envelope {
    pub fn new(kind: impl Into<String>, session: Option<String>, ts: f64, data: Value) -> Self {
        Self {
            kind: kind.into(),
            id: Some(uuid::Uuid::new_v4().to_string()),
            session,
            ts,
            data,
        }
    }
}

/// Encode a 13-byte binary media frame header + payload.
pub fn encode_media_frame(kind: u8, seq: u32, ts_ms: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(MEDIA_HEADER_LEN + payload.len());
    out.push(kind);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&ts_ms.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Decode a 13-byte binary media frame header + payload slice.
pub fn decode_media_frame(buf: &[u8]) -> Option<(u8, u32, u64, &[u8])> {
    if buf.len() < MEDIA_HEADER_LEN {
        return None;
    }
    let kind = buf[0];
    let seq = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
    let ts_ms = u64::from_be_bytes([
        buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11], buf[12],
    ]);
    Some((kind, seq, ts_ms, &buf[MEDIA_HEADER_LEN..]))
}

// ------------------------------------------------------------------ client -> brain

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub width_pt: f64,
    pub height_pt: f64,
    pub scale: f64,
    pub origin: [f64; 2],
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SessionCreate {
    pub client: String,
    pub displays: Vec<DisplayInfo>,
    pub modes: Vec<Mode>,
    pub mode: Mode,
    pub input_backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_app: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_consent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_proof: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct FrameMeta {
    pub seq: u32,
    pub width: u32,
    pub height: u32,
    pub display: u32,
    pub scale: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_rect: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<[f64; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured: Option<f64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandResult {
    pub cmd_id: String,
    pub ok: bool,
    pub at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Value>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandResults {
    pub results: Vec<CommandResult>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NackScope {
    UserInput,
    Escape,
    Permission,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct InputNack {
    pub scope: NackScope,
    pub cmd_ids: Vec<String>,
    pub released: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfirmReply {
    pub confirm_id: String,
    pub approved: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ClientState {
    pub held: Vec<String>,
    pub frontmost_app: Option<String>,
    pub pointer: Point,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_consent: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct AxElement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offscreen: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient: Option<String>,
    /// Process identity captured with the accessibility snapshot. Used only for
    /// last-moment stale-target checks; omitted by older clients/backends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

impl AxElement {
    pub fn display_name(&self) -> Option<&str> {
        for candidate in [
            self.title.as_deref(),
            self.label.as_deref(),
            self.placeholder.as_deref(),
            self.id.as_deref(),
        ] {
            if let Some(s) = candidate {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
        None
    }

    pub fn center(&self) -> (i64, i64) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }

    pub fn is_password(&self) -> bool {
        matches!(
            self.role.as_str(),
            "password" | "AXSecureTextField" | "secure_field"
        )
    }

    pub fn is_text_role(&self) -> bool {
        matches!(
            self.role.as_str(),
            "AXTextField"
                | "AXTextArea"
                | "AXSearchField"
                | "AXComboBox"
                | "AXSecureTextField"
                | "field"
                | "combobox"
                | "password"
        )
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AxElements {
    pub table: String,
    pub frame_seq: u32,
    pub frame: [u32; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elements: Option<Vec<AxElement>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unchanged: Option<bool>,
}

// ------------------------------------------------------------------ brain -> client

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SessionCreated {
    pub session: String,
    pub brain: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub decider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_local: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_proof: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routines: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Target {
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub display: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ElementRef {
    pub table: String,
    pub n: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WireCommand {
    pub cmd_id: String,
    pub line: String,
    #[serde(default)]
    pub seq: Option<u32>,
    #[serde(default)]
    pub frame_seq: Option<u32>,
    #[serde(default)]
    pub mode: Option<Mode>,
    #[serde(default)]
    pub target: Option<Target>,
    #[serde(default)]
    pub element: Option<ElementRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ax_only: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfirmRequest {
    pub confirm_id: String,
    pub cmd_id: String,
    pub line: String,
    pub reason: String,
    pub risk: f64,
    #[serde(default)]
    pub timeout_s: u32,
    #[serde(default)]
    pub target: Option<Target>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompanionVisualState {
    Idle,
    Listening,
    Thinking,
    Working,
    Paused,
    Error,
    Done,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TaskRecord {
    pub id: u64,
    pub text: String,
    pub mode: Mode,
    pub state: String, // queued | running | waiting_confirm | done | stopped | failed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>, // completed | needs_input | stopped | failed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine_candidate: Option<Value>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_frame_round_trip() {
        let payload = b"hello-jpeg";
        let wire = encode_media_frame(media_kind::JPEG_FRAME, 42, 123_456, payload);
        let (kind, seq, ts_ms, decoded) = decode_media_frame(&wire).unwrap();
        assert_eq!(kind, media_kind::JPEG_FRAME);
        assert_eq!(seq, 42);
        assert_eq!(ts_ms, 123_456);
        assert_eq!(decoded, payload);
    }

    #[test]
    fn mode_parsing_and_no_post() {
        assert_eq!(Mode::parse("dry-run"), Some(Mode::DryRun));
        assert_eq!(Mode::parse("background"), Some(Mode::Background));
        assert_eq!(Mode::parse("drive"), Some(Mode::Drive));
        assert_eq!(Mode::parse("guide"), Some(Mode::Guide));
        assert!(Mode::DryRun.posts_nothing());
        assert!(Mode::Guide.posts_nothing());
        assert!(!Mode::Background.posts_nothing());
        assert!(!Mode::Drive.posts_nothing());
    }
}
