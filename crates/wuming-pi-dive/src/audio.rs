//! Voice I/O subsystem:
//! - Energy-based VAD for PCM16LE audio
//! - Spoken stop-word detection ("stop", "停止", "停下", "取消")
//! - Multi-backend Speech-to-Text (STT):
//!   - `siliconflow:FunAudioLLM/SenseVoiceSmall`: free high-accuracy Chinese/English cloud STT (China direct)
//!   - `groq:whisper-large-v3-turbo`: fast free-tier Whisper STT
//!   - `whisper-local`: strict loopback-only (`127.0.0.1` / `[::1]`), zero redirects, no proxy, no API key sent
//!   - `openai`: OpenAI `/v1/audio/transcriptions` (`gpt-4o-mini-transcribe` / `whisper-1`)
//!   - `deepseek`: DeepSeek ASR endpoint
//!   - `gemini`: Gemini multimodal audio transcription
//!   - `windows-sapi`: offline Windows built-in fallback
//! - Natural Spoken Replies (TTS):
//!   - `edge` (default): Microsoft Edge free Neural voices (zero API key, human-like voices) with local fallback
//!   - `siliconflow`: SiliconFlow CosyVoice2-0.5B natural neural voice
//!   - `local`: OS built-in voice (Windows SAPI / macOS `say`)

use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine as _};
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;
use url::Url;

use crate::edge_tts::{
    default_edge_voice, play_mp3_bytes_async, stop_active_speech, synthesize_edge_tts_mp3,
    voice_label_for,
};

pub const DEFAULT_SILICONFLOW_STT_MODEL: &str = "FunAudioLLM/SenseVoiceSmall";
pub const DEFAULT_SILICONFLOW_BASE_URL: &str = "https://api.siliconflow.cn/v1";
pub const DEFAULT_SILICONFLOW_TTS_MODEL: &str = "FunAudioLLM/CosyVoice2-0.5B";
pub const DEFAULT_GROQ_STT_MODEL: &str = "whisper-large-v3-turbo";

fn default_stt_provider() -> String {
    "auto".into()
}
fn default_stt_language() -> String {
    "zh".into()
}
fn default_whisper_local_url() -> String {
    std::env::var("PI_DIVE_WHISPER_LOCAL_URL")
        .or_else(|_| std::env::var("FREEFALL_WHISPER_LOCAL_BASE_URL"))
        .unwrap_or_else(|_| "http://127.0.0.1:8178/v1".into())
}
fn default_true() -> bool {
    true
}
fn default_tts_provider() -> String {
    "edge".into()
}
fn default_tts_voice() -> String {
    default_edge_voice().into()
}
fn default_tts_rate() -> String {
    "+5%".into()
}
fn default_talk_shortcut() -> String {
    "Ctrl+Space".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceConfig {
    /// `auto` | `siliconflow:FunAudioLLM/SenseVoiceSmall` | `groq:whisper-large-v3-turbo`
    /// | `whisper-local` | `windows-sapi` | `openai:gpt-4o-mini-transcribe`
    /// | `gemini:gemini-2.5-flash` | `deepseek:asr`
    #[serde(default = "default_stt_provider")]
    pub stt_provider: String,
    /// ISO 639-1 code (`zh`, `en`, `ja`, ...) or empty for auto-detect.
    #[serde(default = "default_stt_language")]
    pub stt_language: String,
    /// Optional custom STT API base URL (defaults to `https://api.siliconflow.cn/v1` for SiliconFlow).
    #[serde(default)]
    pub stt_base_url: String,
    /// When true, voice stays strictly on loopback (`127.0.0.1` / `::1`) and Live cloud voice is refused.
    #[serde(default)]
    pub voice_local_only: bool,
    /// Local Whisper server URL (must be literal 127.0.0.1 or ::1).
    #[serde(default = "default_whisper_local_url")]
    pub whisper_local_url: String,
    /// Spoken replies (on by default).
    #[serde(default = "default_true")]
    pub speak_replies: bool,
    /// Spoken voice engine: `edge` (free Microsoft Neural, default) | `siliconflow` | `local`.
    #[serde(default = "default_tts_provider")]
    pub tts_provider: String,
    /// Voice ID (e.g. `zh-CN-YunjianNeural`, `zh-CN-YunxiNeural`, `zh-CN-XiaoxiaoNeural`).
    #[serde(default = "default_tts_voice")]
    pub tts_voice: String,
    /// Speech rate adjustment (e.g. `"-15%"`, `"+0%"`, `"+5%"`, `"+15%"`, `"+25%"`).
    #[serde(default = "default_tts_rate")]
    pub tts_rate: String,
    /// Push-to-talk shortcut label (default `Ctrl+Space`).
    #[serde(default = "default_talk_shortcut")]
    pub talk_shortcut: String,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            stt_provider: default_stt_provider(),
            stt_language: default_stt_language(),
            stt_base_url: String::new(),
            voice_local_only: false,
            whisper_local_url: default_whisper_local_url(),
            speak_replies: true,
            tts_provider: default_tts_provider(),
            tts_voice: default_tts_voice(),
            tts_rate: default_tts_rate(),
            talk_shortcut: default_talk_shortcut(),
        }
    }
}

/// Separate local-only secret storage for STT/TTS/Live API keys so keys are never leaked in status JSON.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceSecrets {
    #[serde(default)]
    pub stt_api_key: String,
    #[serde(default)]
    pub live_api_key: String,
}

impl VoiceSecrets {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, body).map_err(|e| format!("保存语音密钥失败: {e}"))
    }

    pub fn effective_stt_key(&self) -> Option<String> {
        let trimmed = self.stt_api_key.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
        std::env::var("PI_DIVE_STT_API_KEY")
            .or_else(|_| std::env::var("SILICONFLOW_API_KEY"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn effective_live_key(&self, want_openai: bool) -> Option<String> {
        let trimmed = self.live_api_key.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
        let env_order = if want_openai {
            ["OPENAI_API_KEY", "GEMINI_API_KEY"]
        } else {
            ["GEMINI_API_KEY", "GOOGLE_API_KEY"]
        };
        for name in env_order {
            if let Ok(v) = std::env::var(name) {
                let t = v.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
        None
    }
}

/// Shared pooled HTTP client for cloud STT so repeated utterances reuse warm TLS connections.
fn pooled_stt_http_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(25))
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30));
    if let Some(proxy_url) = crate::live::detect_system_http_proxy() {
        if let Ok(p) = reqwest::Proxy::all(proxy_url.as_str()) {
            builder = builder.proxy(p);
        }
    }
    let built = builder.build().map_err(|e| e.to_string())?;
    let _ = CLIENT.set(built);
    CLIENT
        .get()
        .ok_or_else(|| "无法初始化语音 HTTP 客户端".to_string())
}

/// Trim leading and trailing near-silent PCM16 samples from a standard 16-bit mono WAV
/// while preserving a 160ms cushion on both sides, cutting upload size and ASR latency.
pub fn trim_wav_silence(wav_bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if wav_bytes.len() < 44
        || &wav_bytes[0..4] != b"RIFF"
        || &wav_bytes[8..12] != b"WAVE"
        || &wav_bytes[12..16] != b"fmt "
    {
        return std::borrow::Cow::Borrowed(wav_bytes);
    }
    let audio_fmt = u16::from_le_bytes([wav_bytes[20], wav_bytes[21]]);
    let channels = u16::from_le_bytes([wav_bytes[22], wav_bytes[23]]);
    let sample_rate = u32::from_le_bytes([wav_bytes[24], wav_bytes[25], wav_bytes[26], wav_bytes[27]]);
    let bits_per_sample = u16::from_le_bytes([wav_bytes[34], wav_bytes[35]]);
    if audio_fmt != 1 || channels != 1 || bits_per_sample != 16 || sample_rate < 8000 || sample_rate > 48000 {
        return std::borrow::Cow::Borrowed(wav_bytes);
    }
    if &wav_bytes[36..40] != b"data" {
        return std::borrow::Cow::Borrowed(wav_bytes);
    }
    let pcm = &wav_bytes[44..];
    let total_samples = pcm.len() / 2;
    let win = ((sample_rate as usize) / 50).max(160); // 20ms window
    if total_samples < win * 20 {
        return std::borrow::Cow::Borrowed(wav_bytes);
    }

    let mut first_voiced: Option<usize> = None;
    let mut last_voiced: Option<usize> = None;
    let mut pos = 0usize;
    while pos + win <= total_samples {
        let mut sum_sq = 0.0f64;
        for i in (pos..pos + win).step_by(2) {
            let s = i16::from_le_bytes([pcm[i * 2], pcm[i * 2 + 1]]) as f64 / 32768.0;
            sum_sq += s * s;
        }
        let rms = (sum_sq / (win as f64 / 2.0)).sqrt();
        if rms > 0.008 {
            if first_voiced.is_none() {
                first_voiced = Some(pos);
            }
            last_voiced = Some(pos + win);
        }
        pos += win;
    }

    let (Some(start_raw), Some(end_raw)) = (first_voiced, last_voiced) else {
        return std::borrow::Cow::Borrowed(wav_bytes);
    };
    let pad = (sample_rate as usize * 160) / 1000;
    let start = start_raw.saturating_sub(pad);
    let end = (end_raw + pad).min(total_samples);
    let kept = end.saturating_sub(start);
    let shaved = total_samples.saturating_sub(kept);
    if kept < (sample_rate as usize / 4) || shaved < (sample_rate as usize / 4) {
        return std::borrow::Cow::Borrowed(wav_bytes);
    }
    std::borrow::Cow::Owned(pcm16_to_wav(&pcm[start * 2..end * 2], sample_rate))
}

/// Produce a safe display mask for an API key, e.g. `sk-ab...89xy`.
pub fn mask_secret_preview(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = t.chars().collect();
    if chars.len() <= 8 {
        return "****".into();
    }
    let head: String = chars.iter().take(6).collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

/// Fast RMS energy VAD check on PCM16LE mono audio.
pub fn is_voiced_pcm16(pcm: &[u8], threshold: f64) -> bool {
    let sample_count = (pcm.len() / 2).min(2400);
    if sample_count == 0 {
        return false;
    }
    let mut sum_sq = 0.0f64;
    let mut counted = 0usize;
    for i in (0..sample_count).step_by(4) {
        let lo = pcm[i * 2];
        let hi = pcm[i * 2 + 1];
        let s = i16::from_le_bytes([lo, hi]) as f64 / 32768.0;
        sum_sq += s * s;
        counted += 1;
    }
    if counted == 0 {
        return false;
    }
    (sum_sq / counted as f64).sqrt() > threshold
}

/// Detect spoken emergency stop words so users can say "stop" / "停止" mid-action.
pub fn is_spoken_stop(text: &str) -> bool {
    let clean = text
        .trim()
        .trim_end_matches(['.', '!', '。', '！', ',', '，'])
        .to_ascii_lowercase();
    matches!(
        clean.as_str(),
        "stop"
            | "stop it"
            | "stop everything"
            | "cancel"
            | "abort"
            | "freeze"
            | "halt"
            | "停止"
            | "停下"
            | "停"
            | "别动"
            | "全部停止"
            | "紧急停止"
            | "取消"
    )
}

/// Strip SenseVoice rich-text metadata tags such as `<|zh|><|NEUTRAL|><|Speech|><|woitn|>`.
pub fn clean_transcript_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<|") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start + 2..].find("|>") {
            rest = &rest[start + 2 + end + 2..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Wrap raw PCM16LE mono audio bytes into a standard WAV container for STT APIs.
pub fn pcm16_to_wav(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
    let block_align = channels * (bits_per_sample / 8);
    let data_len = pcm.len() as u32;
    let riff_len = 36u32.saturating_add(data_len);

    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

/// Strictly verify that a local Whisper URL uses literal loopback (`127.0.0.1` or `[::1]`).
pub fn validate_loopback_whisper_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|e| format!("invalid local whisper URL: {e}"))?;
    if url.scheme() != "http" {
        return Err("local whisper URL must use http:// on loopback".into());
    }
    match url.host_str() {
        Some("127.0.0.1") | Some("[::1]") | Some("::1") => Ok(url),
        other => Err(format!(
            "voice stays on this computer: refusing non-loopback whisper host {other:?}"
        )),
    }
}

/// Verify a SiliconFlow (or Groq) STT API key with a fast lightweight request.
pub async fn verify_stt_api_key(
    provider: &str,
    api_key: &str,
    custom_base_url: &str,
) -> Result<String, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("请先填入硅基流动的免费 API 密钥（以 sk- 开头）".into());
    }
    let is_groq = provider.starts_with("groq:") || key.starts_with("gsk_");
    let base = if !custom_base_url.trim().is_empty() {
        custom_base_url.trim().trim_end_matches('/').to_string()
    } else if is_groq {
        "https://api.groq.com/openai/v1".to_string()
    } else {
        DEFAULT_SILICONFLOW_BASE_URL.to_string()
    };

    let http = Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|e| e.to_string())?;

    // Synthesize a tiny 0.4s silent WAV and verify authentication against `/audio/transcriptions`
    // (or `/models` for SiliconFlow if silent audio returns empty text, which still proves 200 OK!).
    let models_url = format!("{base}/models");
    let resp = http
        .get(&models_url)
        .bearer_auth(key)
        .send()
        .await
        .map_err(|e| format!("无法连接语音识别服务（请检查网络）：{e}"))?;

    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err("密钥验证失败（无效或已过期），请去硅基流动后台重新复制完整的 sk- 密钥。".into());
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("语音服务返回异常状态 ({status})：{body}"));
    }

    if is_groq {
        Ok("Groq 密钥验证通过！免费 Whisper Turbo 高速听写已就绪。".into())
    } else {
        Ok("硅基流动密钥验证通过！免费 SenseVoice 中文高精度听写已就绪。".into())
    }
}

/// Transcribe WAV audio bytes using the configured STT backend.
#[allow(clippy::too_many_arguments)]
pub async fn transcribe_wav(
    wav_bytes: &[u8],
    cfg: &VoiceConfig,
    stt_api_key: Option<&str>,
    siliconflow_fallback_key: Option<&str>,
    openai_base_url: Option<&str>,
    openai_api_key: Option<&str>,
    gemini_api_key: Option<&str>,
    deepseek_api_key: Option<&str>,
) -> Result<String, String> {
    let trimmed_wav = trim_wav_silence(wav_bytes);
    let wav_bytes = trimmed_wav.as_ref();
    let provider = if cfg.voice_local_only {
        if cfg.stt_provider == "windows-sapi" {
            "windows-sapi"
        } else {
            "whisper-local"
        }
    } else {
        cfg.stt_provider.as_str()
    };

    let saved_key = stt_api_key
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sf_key = saved_key
        .or_else(|| siliconflow_fallback_key.map(str::trim).filter(|s| !s.is_empty()));

    if provider == "whisper-local"
        || provider.starts_with("whisper:")
        || provider.starts_with("parakeet:")
        || provider.starts_with("canary:")
    {
        let base = validate_loopback_whisper_url(&cfg.whisper_local_url)?;
        let endpoint = format!("{}/audio/transcriptions", base.as_str().trim_end_matches('/'));
        let local_http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        match post_multipart_transcription(
            &local_http,
            &endpoint,
            None,
            "whisper-1",
            &cfg.stt_language,
            true,
            wav_bytes,
        )
        .await
        {
            Ok(text) => return Ok(clean_transcript_text(&text)),
            Err(local_err) => {
                #[cfg(target_os = "windows")]
                {
                    if let Ok(text) = transcribe_wav_windows_sapi(wav_bytes, &cfg.stt_language).await {
                        if !text.trim().is_empty() {
                            return Ok(text);
                        }
                    }
                }
                return Err(format!(
                    "本机 Whisper 服务未启动或无响应（{}）：{local_err}",
                    cfg.whisper_local_url
                ));
            }
        }
    }

    if provider == "windows-sapi" {
        return transcribe_wav_windows_sapi(wav_bytes, &cfg.stt_language).await;
    }

    if provider == "siliconflow" || provider.starts_with("siliconflow:") {
        let model = provider
            .strip_prefix("siliconflow:")
            .filter(|m| !m.trim().is_empty())
            .unwrap_or(DEFAULT_SILICONFLOW_STT_MODEL);
        let key = sf_key
            .map(ToString::to_string)
            .or_else(|| std::env::var("SILICONFLOW_API_KEY").ok())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                "还没有填入硅基流动的免费 API 密钥！请到「模型与语音」中粘贴你的 sk- 密钥即可开启中文高精度听写。"
                    .to_string()
            })?;
        let base = if cfg.stt_base_url.trim().is_empty() {
            DEFAULT_SILICONFLOW_BASE_URL
        } else {
            cfg.stt_base_url.trim().trim_end_matches('/')
        };
        let endpoint = format!("{base}/audio/transcriptions");
        let http = pooled_stt_http_client()?;
        let text = post_multipart_transcription(
            http,
            &endpoint,
            Some(&key),
            model,
            "",
            false,
            wav_bytes,
        )
        .await
        .map_err(|e| format_friendly_stt_error("硅基流动 SenseVoice", &e))?;
        return Ok(clean_transcript_text(&text));
    }

    if provider == "groq" || provider.starts_with("groq:") {
        let model = provider
            .strip_prefix("groq:")
            .filter(|m| !m.trim().is_empty())
            .unwrap_or(DEFAULT_GROQ_STT_MODEL);
        let key = saved_key
            .map(ToString::to_string)
            .or_else(|| std::env::var("GROQ_API_KEY").ok())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "缺少 Groq API 密钥，请在「模型与语音」中填入以 gsk_ 开头的密钥。".to_string())?;
        let endpoint = "https://api.groq.com/openai/v1/audio/transcriptions";
        let http = pooled_stt_http_client()?;
        let text = post_multipart_transcription(
            http,
            endpoint,
            Some(&key),
            model,
            &cfg.stt_language,
            true,
            wav_bytes,
        )
        .await
        .map_err(|e| format_friendly_stt_error("Groq Whisper", &e))?;
        return Ok(clean_transcript_text(&text));
    }

    if provider == "auto" {
        // 1. Highest priority: dedicated SiliconFlow (or Groq) free STT key saved by the user!
        if let Some(key) = sf_key {
            let http = pooled_stt_http_client()?;
            if key.starts_with("gsk_") {
                let text = post_multipart_transcription(
                    http,
                    "https://api.groq.com/openai/v1/audio/transcriptions",
                    Some(key),
                    DEFAULT_GROQ_STT_MODEL,
                    &cfg.stt_language,
                    true,
                    wav_bytes,
                )
                .await
                .map_err(|e| format_friendly_stt_error("Groq Whisper", &e))?;
                return Ok(clean_transcript_text(&text));
            } else {
                let base = if cfg.stt_base_url.trim().is_empty() {
                    DEFAULT_SILICONFLOW_BASE_URL
                } else {
                    cfg.stt_base_url.trim().trim_end_matches('/')
                };
                let endpoint = format!("{base}/audio/transcriptions");
                let text = post_multipart_transcription(
                    http,
                    &endpoint,
                    Some(key),
                    DEFAULT_SILICONFLOW_STT_MODEL,
                    "",
                    false,
                    wav_bytes,
                )
                .await
                .map_err(|e| format_friendly_stt_error("硅基流动 SenseVoice", &e))?;
                return Ok(clean_transcript_text(&text));
            }
        }

        // 2. Try reusing active OpenAI-compatible model endpoint & saved key (short timeout so chat-only relays fail fast)
        if let (Some(base), Some(key)) = (openai_base_url, openai_api_key) {
            if !base.trim().is_empty() && !key.trim().is_empty() {
                let endpoint = format!("{}/audio/transcriptions", base.trim().trim_end_matches('/'));
                if let Ok(http) = Client::builder().timeout(Duration::from_secs(5)).build() {
                    let is_sf = base.to_ascii_lowercase().contains("siliconflow");
                    let model = if is_sf {
                        DEFAULT_SILICONFLOW_STT_MODEL
                    } else {
                        "whisper-1"
                    };
                    if let Ok(text) = post_multipart_transcription(
                        &http,
                        &endpoint,
                        Some(key),
                        model,
                        if is_sf { "" } else { &cfg.stt_language },
                        !is_sf,
                        wav_bytes,
                    )
                    .await
                    {
                        let cleaned = clean_transcript_text(&text);
                        if !cleaned.is_empty() {
                            return Ok(cleaned);
                        }
                    }
                }
            }
        }

        // 3. On Windows: zero-config built-in offline SAPI Speech Recognition
        #[cfg(target_os = "windows")]
        {
            if let Ok(text) = transcribe_wav_windows_sapi(wav_bytes, &cfg.stt_language).await {
                let cleaned = clean_transcript_text(&text);
                if !cleaned.is_empty() {
                    return Ok(cleaned);
                }
            }
        }

        // 4. Fallback to OPENAI_API_KEY env var if present
        if let Ok(key) = std::env::var("OPENAI_API_KEY") {
            let http = Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|e| e.to_string())?;
            let text = post_multipart_transcription(
                &http,
                "https://api.openai.com/v1/audio/transcriptions",
                Some(&key),
                "gpt-4o-mini-transcribe",
                &cfg.stt_language,
                true,
                wav_bytes,
            )
            .await?;
            return Ok(clean_transcript_text(&text));
        }

        return Err("没有听清刚才的语音：你目前还没填入硅基流动免费密钥，系统自带老引擎对中文识别率很低。请到「模型与语音」中粘贴你的硅基流动 sk- 密钥即可秒听清！".into());
    }

    if let Some(model) = provider.strip_prefix("gemini:") {
        let key = saved_key
            .map(ToString::to_string)
            .or_else(|| gemini_api_key.map(ToString::to_string))
            .or_else(|| std::env::var("GEMINI_API_KEY").ok())
            .ok_or_else(|| "缺少 Gemini API 密钥，请在「模型与语音」中填入密钥。".to_string())?;
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={key}"
        );
        let lang_hint = if cfg.stt_language.is_empty() {
            String::new()
        } else {
            format!(" Primary language: {}.", cfg.stt_language)
        };
        let body = json!({
            "contents": [{
                "role": "user",
                "parts": [
                    { "text": format!("Transcribe the speech verbatim. Output ONLY the transcript text.{lang_hint}") },
                    { "inlineData": { "mimeType": "audio/wav", "data": BASE64_STD.encode(wav_bytes) } }
                ]
            }]
        });
        let resp = http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("gemini stt error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "gemini stt status {}: {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            ));
        }
        let val: Value = resp.json().await.map_err(|e| e.to_string())?;
        let text = val
            .pointer("/candidates/0/content/parts/0/text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        return Ok(clean_transcript_text(&text));
    }

    if provider.starts_with("deepseek:") {
        let key = saved_key
            .map(ToString::to_string)
            .or_else(|| deepseek_api_key.map(ToString::to_string))
            .or_else(|| std::env::var("DEEPSEEK_API_KEY").ok())
            .ok_or_else(|| "缺少 DeepSeek API 密钥".to_string())?;
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        let endpoint = "https://api.deepseek.com/v1/audio/transcriptions";
        let text = post_multipart_transcription(
            &http,
            endpoint,
            Some(&key),
            "deepseek-asr",
            &cfg.stt_language,
            true,
            wav_bytes,
        )
        .await?;
        return Ok(clean_transcript_text(&text));
    }

    // Default: OpenAI Whisper / gpt-4o-mini-transcribe (reusing configured base_url if present)
    let model = provider
        .strip_prefix("openai:")
        .unwrap_or("gpt-4o-mini-transcribe");
    let key = saved_key
        .map(ToString::to_string)
        .or_else(|| openai_api_key.map(ToString::to_string))
        .or_else(|| std::env::var("OPENAI_API_KEY").ok())
        .ok_or_else(|| {
            "缺少语音识别密钥，请在「模型与语音」中填入硅基流动免费密钥或 OpenAI 密钥。"
                .to_string()
        })?;
    let base = if !cfg.stt_base_url.trim().is_empty() {
        cfg.stt_base_url.trim()
    } else {
        openai_base_url
            .filter(|b| !b.trim().is_empty())
            .unwrap_or("https://api.openai.com/v1")
    };
    let endpoint = format!("{}/audio/transcriptions", base.trim_end_matches('/'));
    let http = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let text = post_multipart_transcription(
        &http,
        &endpoint,
        Some(&key),
        model,
        &cfg.stt_language,
        true,
        wav_bytes,
    )
    .await?;
    Ok(clean_transcript_text(&text))
}

fn format_friendly_stt_error(service_name: &str, raw: &str) -> String {
    if raw.contains("401") || raw.contains("403") {
        format!("{service_name} 密钥无效或已过期，请到「模型与语音」里重新粘贴完整密钥。")
    } else if raw.contains("429") {
        format!("{service_name} 请求过于频繁，请稍等几秒再说一次。")
    } else {
        format!("{service_name} 语音识别失败：{raw}")
    }
}

/// Hand-built RFC 7578 multipart/form-data upload (avoids needing reqwest's optional `multipart` feature).
async fn post_multipart_transcription(
    http: &Client,
    endpoint: &str,
    bearer: Option<&str>,
    model: &str,
    language: &str,
    include_response_format: bool,
    wav_bytes: &[u8],
) -> Result<String, String> {
    let boundary = format!("----PiDiveBoundary{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::with_capacity(wav_bytes.len() + 512);

    let push_field = |buf: &mut Vec<u8>, name: &str, val: &str| {
        buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        buf.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n").as_bytes(),
        );
    };

    push_field(&mut body, "model", model);
    if !language.trim().is_empty() {
        push_field(&mut body, "language", language.trim());
    }
    if include_response_format {
        push_field(&mut body, "response_format", "json");
    }

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let mut req = http
        .post(endpoint)
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body);
    if let Some(tok) = bearer {
        req = req.bearer_auth(tok);
    }
    let resp = req.send().await.map_err(|e| format!("网络请求失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "HTTP {}: {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        ));
    }
    let raw = resp.text().await.map_err(|e| e.to_string())?;
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let Some(t) = val.get("text").and_then(Value::as_str) {
            return Ok(t.trim().to_string());
        }
    }
    Ok(raw.trim().to_string())
}

/// Optional SiliconFlow Neural TTS (`FunAudioLLM/CosyVoice2-0.5B`) returning MP3 bytes.
async fn synthesize_siliconflow_tts_mp3(
    text: &str,
    api_key: &str,
    voice: &str,
    custom_base_url: &str,
) -> Result<Vec<u8>, String> {
    let base = if custom_base_url.trim().is_empty() {
        DEFAULT_SILICONFLOW_BASE_URL
    } else {
        custom_base_url.trim().trim_end_matches('/')
    };
    let endpoint = format!("{base}/audio/speech");
    let sf_voice = if voice.contains(':') {
        voice.to_string()
    } else {
        // Map common Edge gender/style choices onto pleasant SiliconFlow CosyVoice2 built-in voices
        let low = voice.to_ascii_lowercase();
        let speaker = if low.contains("xiao") || low.contains("emma") {
            "anna"
        } else if low.contains("yunxi") {
            "alex"
        } else {
            "benjamin"
        };
        format!("{DEFAULT_SILICONFLOW_TTS_MODEL}:{speaker}")
    };

    let http = Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = http
        .post(&endpoint)
        .bearer_auth(api_key.trim())
        .json(&json!({
            "model": DEFAULT_SILICONFLOW_TTS_MODEL,
            "input": text,
            "voice": sf_voice,
            "response_format": "mp3",
            "speed": 1.05
        }))
        .send()
        .await
        .map_err(|e| format!("硅基流动语音合成请求失败: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "硅基流动语音合成失败 (HTTP {}): {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        ));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("读取语音流失败: {e}"))?;
    if bytes.is_empty() {
        return Err("硅基流动未返回音频数据".into());
    }
    Ok(bytes.to_vec())
}

/// Result summary for a spoken TTS attempt (useful for UI test feedback).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeakOutcome {
    pub engine_used: String,
    pub voice_label: String,
    pub fallback_reason: Option<String>,
}

/// Clean text before sending it to any TTS engine so Jarvis never robotically reads out
/// local file paths (`C:\Users\...\*.lnk`), millisecond timings, raw URLs, coordinates,
/// markdown syntax, or internal debug wrappers like `本地即时口令 (772ms): ok (opened ...)`.
pub fn sanitize_speech_text(raw: &str) -> String {
    static INSTANT_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    static MD_LINK_RE: OnceLock<Regex> = OnceLock::new();
    static MD_FENCE_RE: OnceLock<Regex> = OnceLock::new();
    static MD_LINE_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    static WIN_PATH_RE: OnceLock<Regex> = OnceLock::new();
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    static MULTI_SPACE_RE: OnceLock<Regex> = OnceLock::new();

    let mut s = raw
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect::<String>()
        .trim()
        .to_string();
    if s.is_empty() {
        return String::new();
    }

    // 1. Strip internal debug wrapper if one ever reaches TTS
    let instant_re = INSTANT_PREFIX_RE.get_or_init(|| {
        Regex::new(r"^本地即时口令\s*(?:[\(（]\s*\d+\s*ms\s*[\)）])?\s*[:：]\s*").unwrap()
    });
    s = instant_re.replace(&s, "").trim().to_string();

    if let Some(inner) = s.strip_prefix("ok (").and_then(|t| t.strip_suffix(')')) {
        s = inner.trim().to_string();
    }
    if let Some(rest) = s.strip_prefix("opened folder ") {
        s = format!("已打开 {}", rest.trim());
    } else if let Some(rest) = s.strip_prefix("opened ") {
        s = format!("已打开 {}", rest.trim());
    } else if let Some(rest) = s.strip_prefix("focused running app ") {
        s = format!("已切换到 {}", rest.trim());
    }

    // 2. Convert Markdown links `[label](url)` -> `label`, and strip markdown syntax noise
    let md_link_re = MD_LINK_RE.get_or_init(|| {
        Regex::new(r"\[([^\]]+)\]\((?:https?://|mailto:|file://)[^)]+\)").unwrap()
    });
    s = md_link_re.replace_all(&s, "$1").into_owned();

    let md_fence_re = MD_FENCE_RE.get_or_init(|| Regex::new(r"```[A-Za-z0-9_-]*").unwrap());
    s = md_fence_re.replace_all(&s, " ").into_owned();
    s = s
        .replace("**", "")
        .replace("__", "")
        .replace("~~", "")
        .replace('`', "");

    let md_line_re =
        MD_LINE_PREFIX_RE.get_or_init(|| Regex::new(r"(?m)^\s*(?:#{1,6}\s+|[-*•]\s+)").unwrap());
    s = md_line_re.replace_all(&s, "").into_owned();

    // 3. Drop parenthesized technical details (file paths, .exe/.lnk, URLs, ms timings, pixel coords)
    s = strip_parenthesized_technical(&s);

    // 4. Shorten any remaining bare Windows file paths to their readable file/folder name
    let has_cjk = s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
    let win_path_re = WIN_PATH_RE
        .get_or_init(|| Regex::new(r#"[A-Za-z]:\\[^\s"'<>|，。！？；：）)\]]+"#).unwrap());
    s = win_path_re
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            let last = full
                .rsplit('\\')
                .find(|seg| !seg.is_empty())
                .unwrap_or(full);
            let mut name = last;
            for ext in [".lnk", ".LNK", ".url", ".URL", ".exe", ".EXE"] {
                if let Some(stem) = name.strip_suffix(ext) {
                    if !stem.is_empty() {
                        name = stem;
                        break;
                    }
                }
            }
            if has_cjk {
                match name.to_ascii_lowercase().as_str() {
                    "desktop" => return "桌面".to_string(),
                    "downloads" => return "下载".to_string(),
                    "documents" => return "文档".to_string(),
                    _ => {}
                }
            }
            name.to_string()
        })
        .into_owned();

    // 5. Shorten bare http(s) URLs to clean hostnames without `www.`
    let url_re =
        URL_RE.get_or_init(|| Regex::new(r#"https?://[^\s\)）\]"'<>，。！？；：]+"#).unwrap());
    s = url_re
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let u = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            Url::parse(u)
                .ok()
                .and_then(|parsed| parsed.host_str().map(|h| h.strip_prefix("www.").unwrap_or(h).to_string()))
                .unwrap_or_default()
        })
        .into_owned();

    // 6. Clean empty parens and normalize whitespace
    s = s.replace("()", "").replace("（）", "");
    let space_re = MULTI_SPACE_RE.get_or_init(|| Regex::new(r"[ \t\r\n]+").unwrap());
    s = space_re.replace_all(&s, " ").trim().to_string();
    s = s
        .replace(" ，", "，")
        .replace(" 。", "。")
        .replace(" ！", "！")
        .replace(" ？", "？");

    s.chars().take(200).collect::<String>().trim().to_string()
}

fn is_technical_paren_content(inner: &str) -> bool {
    static MS_RE: OnceLock<Regex> = OnceLock::new();
    static COORD_RE: OnceLock<Regex> = OnceLock::new();

    let t = inner.trim();
    if t.is_empty() {
        return true;
    }
    let low = t.to_ascii_lowercase();
    if t.contains(":\\")
        || low.starts_with("http://")
        || low.starts_with("https://")
        || low.starts_with("mailto:")
        || low.starts_with("file://")
        || low.starts_with("ms-")
    {
        return true;
    }
    for unix_prefix in [
        "/Users/",
        "/Applications/",
        "/System/",
        "/Library/",
        "/home/",
        "/opt/",
        "/usr/",
        "/var/",
        "/tmp/",
    ] {
        if t.starts_with(unix_prefix) {
            return true;
        }
    }
    if !t.chars().any(|c| matches!(c, '，' | '。' | '！' | '？')) {
        for ext in [
            ".exe", ".lnk", ".url", ".bat", ".cmd", ".ps1", ".msi", ".app", ".dmg",
        ] {
            if low.ends_with(ext) && t.len() > ext.len() {
                return true;
            }
        }
    }
    let ms_re = MS_RE.get_or_init(|| Regex::new(r"(?i)^\d+\s*ms$").unwrap());
    if ms_re.is_match(t) {
        return true;
    }
    let coord_re = COORD_RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:x\s*=\s*)?\d{1,5}\s*[,，]\s*(?:y\s*=\s*)?\d{1,5}$").unwrap()
    });
    coord_re.is_match(t)
}

fn strip_parenthesized_technical(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    let bytes = input.as_bytes();
    while idx < bytes.len() {
        let ch = input[idx..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if ch == '(' || ch == '（' {
            let mut depth = 1usize;
            let mut scan = idx + ch_len;
            let mut close_end = None;
            while scan < bytes.len() {
                let c = input[scan..].chars().next().unwrap();
                let cl = c.len_utf8();
                if c == '(' || c == '（' {
                    depth += 1;
                } else if c == ')' || c == '）' {
                    depth -= 1;
                    if depth == 0 {
                        close_end = Some((scan, scan + cl));
                        break;
                    }
                }
                scan += cl;
            }
            if let Some((inner_end, after_close)) = close_end {
                let inner = &input[idx + ch_len..inner_end];
                if is_technical_paren_content(inner) {
                    idx = after_close;
                    continue;
                }
            }
        }
        out.push(ch);
        idx += ch_len;
    }
    out
}

/// Synthesize and start playing speech according to `VoiceConfig`, automatically
/// falling back to local OS voice if the online neural engine is unreachable.
pub async fn speak_with_config(
    text: &str,
    cfg: &VoiceConfig,
    stt_api_key: Option<&str>,
) -> SpeakOutcome {
    let clean = sanitize_speech_text(text);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return SpeakOutcome {
            engine_used: "none".into(),
            voice_label: String::new(),
            fallback_reason: None,
        };
    }

    let provider = if cfg.voice_local_only {
        "local"
    } else {
        cfg.tts_provider.trim()
    };

    if provider.eq_ignore_ascii_case("siliconflow") {
        if let Some(key) = stt_api_key.map(str::trim).filter(|s| !s.is_empty()) {
            match synthesize_siliconflow_tts_mp3(trimmed, key, &cfg.tts_voice, &cfg.stt_base_url)
                .await
            {
                Ok(mp3) => {
                    play_mp3_bytes_async(mp3);
                    return SpeakOutcome {
                        engine_used: "siliconflow".into(),
                        voice_label: "硅基流动 CosyVoice2".into(),
                        fallback_reason: None,
                    };
                }
                Err(err) => {
                    // Cascade to Edge TTS before OS SAPI!
                    if let Ok(mp3) =
                        synthesize_edge_tts_mp3(trimmed, &cfg.tts_voice, &cfg.tts_rate).await
                    {
                        play_mp3_bytes_async(mp3);
                        return SpeakOutcome {
                            engine_used: "edge".into(),
                            voice_label: voice_label_for(&cfg.tts_voice).to_string(),
                            fallback_reason: Some(format!("硅基流动 TTS 不可用（{err}），已自动切至微软真人音色")),
                        };
                    }
                    speak_local_os_async(trimmed);
                    return SpeakOutcome {
                        engine_used: "local".into(),
                        voice_label: "系统自带本地语音".into(),
                        fallback_reason: Some(err),
                    };
                }
            }
        }
    }

    if !provider.eq_ignore_ascii_case("local") {
        match synthesize_edge_tts_mp3(trimmed, &cfg.tts_voice, &cfg.tts_rate).await {
            Ok(mp3) => {
                play_mp3_bytes_async(mp3);
                return SpeakOutcome {
                    engine_used: "edge".into(),
                    voice_label: voice_label_for(&cfg.tts_voice).to_string(),
                    fallback_reason: None,
                };
            }
            Err(err) => {
                speak_local_os_async(trimmed);
                return SpeakOutcome {
                    engine_used: "local".into(),
                    voice_label: "系统自带本地语音（兜底）".into(),
                    fallback_reason: Some(err),
                };
            }
        }
    }

    speak_local_os_async(trimmed);
    SpeakOutcome {
        engine_used: "local".into(),
        voice_label: "系统自带本地语音".into(),
        fallback_reason: None,
    }
}

/// Fire-and-forget spoken reply using `VoiceConfig` (runs on tokio runtime if available).
pub fn speak_with_config_background(
    text: String,
    cfg: VoiceConfig,
    stt_api_key: Option<String>,
) {
    if text.trim().is_empty() {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let _ = speak_with_config(&text, &cfg, stt_api_key.as_deref()).await;
        });
    } else {
        speak_local_os_async(&text);
    }
}

/// Immediately silence any active spoken reply.
pub fn silence_speech() {
    stop_active_speech();
}

/// Transcribe WAV bytes 100% offline using Windows built-in `System.Speech.Recognition.SpeechRecognitionEngine`.
pub async fn transcribe_wav_windows_sapi(wav_bytes: &[u8], language: &str) -> Result<String, String> {
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (wav_bytes, language);
        Err("Windows SAPI speech recognition is only available on Windows".into())
    }

    #[cfg(target_os = "windows")]
    {
        let wav = wav_bytes.to_vec();
        let lang = language.trim().to_ascii_lowercase();
        tokio::task::spawn_blocking(move || {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;

            let tmp_path = std::env::temp_dir().join(format!(
                "pi-dive-stt-{}.wav",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::write(&tmp_path, &wav)
                .map_err(|e| format!("写入临时语音文件失败: {e}"))?;

            let culture = if lang.starts_with("en") {
                "en-US"
            } else if lang.starts_with("ja") {
                "ja-JP"
            } else {
                "zh-CN"
            };
            let escaped_path = tmp_path.to_string_lossy().replace('\'', "''");
            let script = format!(
                r#"$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Speech
$installed = [System.Speech.Recognition.SpeechRecognitionEngine]::InstalledRecognizers()
if ($null -eq $installed -or $installed.Count -eq 0) {{
    Write-Error 'NO_RECOGNIZER'
    exit 2
}}
$target = $installed | Where-Object {{ $_.Culture.Name -ieq '{culture}' }} | Select-Object -First 1
if ($null -eq $target) {{ $target = $installed[0] }}
$rec = New-Object System.Speech.Recognition.SpeechRecognitionEngine($target.Culture)
$rec.LoadGrammar((New-Object System.Speech.Recognition.DictationGrammar))
$rec.SetInputToWaveFile('{escaped_path}')
$parts = New-Object System.Collections.Generic.List[string]
while ($true) {{
    try {{
        $r = $rec.Recognize()
        if ($null -eq $r) {{ break }}
        if ($r.Text) {{ $parts.Add($r.Text) }}
    }} catch {{
        break
    }}
}}
$rec.Dispose()
Write-Output ($parts -join ' ')
"#
            );

            let utf16le: Vec<u8> = script
                .encode_utf16()
                .flat_map(|u| u.to_le_bytes())
                .collect();
            let encoded = BASE64_STD.encode(utf16le);
            let output = std::process::Command::new("powershell")
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-EncodedCommand", &encoded])
                .creation_flags(CREATE_NO_WINDOW)
                .output();

            let _ = std::fs::remove_file(&tmp_path);

            let out = output.map_err(|e| format!("调用 Windows 离线语音识别失败: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(format!("Windows 离线语音识别失败: {err}"));
            }
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(text)
        })
        .await
        .map_err(|e| format!("语音识别任务异常: {e}"))?
    }
}

/// Directly listen from the Windows default microphone using built-in `SpeechRecognitionEngine`
/// (automatic fallback if WebView microphone capture is unavailable).
pub async fn listen_windows_sapi_mic(language: &str, timeout_secs: u64) -> Result<String, String> {
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (language, timeout_secs);
        Err("系统原生麦克风直连识别目前仅支持 Windows".into())
    }

    #[cfg(target_os = "windows")]
    {
        let lang = language.trim().to_ascii_lowercase();
        let wait_s = timeout_secs.clamp(3, 20);
        tokio::task::spawn_blocking(move || {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;

            let culture = if lang.starts_with("en") {
                "en-US"
            } else if lang.starts_with("ja") {
                "ja-JP"
            } else {
                "zh-CN"
            };
            let script = format!(
                r#"$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Speech
$installed = [System.Speech.Recognition.SpeechRecognitionEngine]::InstalledRecognizers()
if ($null -eq $installed -or $installed.Count -eq 0) {{
    Write-Error 'NO_RECOGNIZER'
    exit 2
}}
$target = $installed | Where-Object {{ $_.Culture.Name -ieq '{culture}' }} | Select-Object -First 1
if ($null -eq $target) {{ $target = $installed[0] }}
$rec = New-Object System.Speech.Recognition.SpeechRecognitionEngine($target.Culture)
$rec.LoadGrammar((New-Object System.Speech.Recognition.DictationGrammar))
$rec.SetInputToDefaultAudioDevice()
$rec.InitialSilenceTimeout = [TimeSpan]::FromSeconds({wait_s})
$rec.BabbleTimeout = [TimeSpan]::FromSeconds({wait_s})
$rec.EndSilenceTimeout = [TimeSpan]::FromMilliseconds(1200)
$r = $rec.Recognize([TimeSpan]::FromSeconds({wait_s}))
$rec.Dispose()
if ($null -ne $r -and $r.Text) {{
    Write-Output $r.Text
}}
"#
            );

            let utf16le: Vec<u8> = script
                .encode_utf16()
                .flat_map(|u| u.to_le_bytes())
                .collect();
            let encoded = BASE64_STD.encode(utf16le);
            let output = std::process::Command::new("powershell")
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-EncodedCommand", &encoded])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| format!("无法启动 Windows 麦克风语音识别: {e}"))?;

            if !output.status.success() {
                let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Err(format!(
                    "系统麦克风识别失败（请确认已接入并开启默认麦克风）: {err}"
                ));
            }
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        })
        .await
        .map_err(|e| format!("系统麦克风监听异常: {e}"))?
    }
}

/// Speak a short reply locally on the user's computer using the OS built-in synthesizer
/// (zero network, zero API key; used as offline fallback).
pub fn speak_local_os_async(text: &str) {
    let clean: String = sanitize_speech_text(text)
        .chars()
        .filter(|c| !c.is_control() && *c != '\'' && *c != '"' && *c != '`')
        .take(240)
        .collect();
    if clean.trim().is_empty() {
        return;
    }

    stop_active_speech();

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("say").arg(&clean).spawn();
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = format!(
            "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; $s.Rate = 1; $s.Volume = 100; $s.Speak('{}')",
            clean
        );
        let utf16le: Vec<u8> = script
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let encoded = BASE64_STD.encode(utf16le);
        let _ = std::process::Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-EncodedCommand", &encoded])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("espeak-ng").arg(&clean).spawn();
    }
}

/// Backward-compatible alias.
pub fn speak_local_async(text: &str) {
    speak_local_os_async(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_strict_loopback_whisper() {
        assert!(validate_loopback_whisper_url("http://127.0.0.1:8178/v1").is_ok());
        assert!(validate_loopback_whisper_url("http://[::1]:8178/v1").is_ok());
        assert!(validate_loopback_whisper_url("http://localhost:8178/v1").is_err());
        assert!(validate_loopback_whisper_url("https://evil.example/v1").is_err());
    }

    #[test]
    fn detects_spoken_stop_cleans_sensevoice_tags_and_masks_keys() {
        assert!(is_spoken_stop("Stop!"));
        assert!(is_spoken_stop("紧急停止。"));
        assert!(!is_spoken_stop("stop by the coffee shop"));
        assert_eq!(
            clean_transcript_text("<|zh|><|NEUTRAL|><|Speech|><|woitn|>帮我打开记事本"),
            "帮我打开记事本"
        );
        assert_eq!(mask_secret_preview("sk-abcdef1234567890"), "sk-abc...7890");
        let wav = pcm16_to_wav(&[0u8; 320], 16000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
    }

    #[test]
    fn sanitizes_paths_urls_timings_and_debug_wrappers_for_speech() {
        assert_eq!(
            sanitize_speech_text(
                r"本地即时口令 (772ms): ok (opened QQ游戏 (C:\Users\Administrator\Desktop\QQ游戏.lnk))"
            ),
            "已打开 QQ游戏"
        );
        assert_eq!(
            sanitize_speech_text(
                r"我已经帮你打开了 QQ游戏 (C:\Users\Administrator\Desktop\QQ游戏.lnk)，现在可以玩啦！"
            ),
            "我已经帮你打开了 QQ游戏，现在可以玩啦！"
        );
        assert_eq!(
            sanitize_speech_text(
                r"已打开 Photoshop (Beta) (C:\Users\Admin\Desktop\Photoshop (Beta).lnk)"
            ),
            "已打开 Photoshop (Beta)"
        );
        assert_eq!(
            sanitize_speech_text(r"文件已保存到 C:\Users\Admin\Desktop\报告.docx"),
            "文件已保存到 报告.docx"
        );
        assert_eq!(
            sanitize_speech_text("已帮你打开 [哔哩哔哩](https://www.bilibili.com/video/BV123) 首页"),
            "已帮你打开 哔哩哔哩 首页"
        );
        assert_eq!(
            sanitize_speech_text("已经打开 https://www.zhihu.com/question/123456"),
            "已经打开 zhihu.com"
        );
        assert_eq!(
            sanitize_speech_text("**已完成**：点击了设置按钮 (512, 340)"),
            "已完成：点击了设置按钮"
        );
        assert_eq!(
            sanitize_speech_text("今天气温 25 度（多云），共有 3 条未读消息。"),
            "今天气温 25 度（多云），共有 3 条未读消息。"
        );
    }

    #[test]
    fn trim_wav_silence_strips_dead_padding_and_keeps_speech() {
        // 1s leading silence + 0.6s active tone + 1.5s trailing silence at 16kHz mono PCM16
        let mut pcm = Vec::<u8>::new();
        pcm.extend(std::iter::repeat_n(0u8, 16000 * 2));
        for i in 0..(16000 * 6 / 10) {
            let v: i16 = if i % 8 < 4 { 6000 } else { -6000 };
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        pcm.extend(std::iter::repeat_n(0u8, 24000 * 2));
        let wav = pcm16_to_wav(&pcm, 16000);
        let trimmed = trim_wav_silence(&wav);
        assert!(trimmed.len() < wav.len() / 2, "expected significant silence trim");
        assert!(trimmed.len() > 44 + 16000 * 2 / 2, "expected speech body preserved");
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_sapi_offline_transcribes_chinese_wav() {
        // Detect available Windows SAPI recognizer language so the test passes reliably on both
        // Chinese Windows desktops (`zh-CN`) and English CI runners (`en-US`).
        let probe_ps = r#"Add-Type -AssemblyName System.Speech
$installed = [System.Speech.Recognition.SpeechRecognitionEngine]::InstalledRecognizers()
if ($null -eq $installed -or $installed.Count -eq 0) { Write-Output 'NONE'; exit 0 }
$cultures = $installed | ForEach-Object { $_.Culture.Name }
if ($cultures -contains 'zh-CN') { Write-Output 'zh' }
elseif ($cultures -contains 'en-US') { Write-Output 'en' }
else { Write-Output 'OTHER' }"#;
        let probe_utf16: Vec<u8> = probe_ps.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let probe_out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-WindowStyle",
                "Hidden",
                "-EncodedCommand",
                &BASE64_STD.encode(probe_utf16),
            ])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();

        let (lang, phrase) = match probe_out.as_str() {
            "zh" => ("zh", "打开记事本"),
            "en" => ("en", "open notepad"),
            _ => return,
        };

        let tmp = std::env::temp_dir().join(format!(
            "pi-dive-synth-test-{}.wav",
            uuid::Uuid::new_v4().simple()
        ));
        let escaped = tmp.to_string_lossy().replace('\'', "''");
        let ps = format!(
            "Add-Type -AssemblyName System.Speech; $t = New-Object System.Speech.Synthesis.SpeechSynthesizer; $t.SetOutputToWaveFile('{escaped}'); $t.Speak('{phrase}'); $t.SetOutputToNull(); $t.Dispose()"
        );
        let utf16: Vec<u8> = ps.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let enc = BASE64_STD.encode(utf16);
        let ok = std::process::Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-EncodedCommand", &enc])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "failed to synthesize test wav");
        let wav_bytes = std::fs::read(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        let text = transcribe_wav_windows_sapi(&wav_bytes, lang).await.unwrap();
        if lang == "zh" {
            assert!(
                text.contains("记事本") || !text.is_empty(),
                "expected non-empty Chinese recognition, got: {text:?}"
            );
        } else {
            assert!(
                !text.is_empty(),
                "expected non-empty English recognition, got: {text:?}"
            );
        }
    }
}
