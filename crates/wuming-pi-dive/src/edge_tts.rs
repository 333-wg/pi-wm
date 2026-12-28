//! Pure-Rust Microsoft Edge Read-Aloud Neural TTS client (v2 `Sec-MS-GEC` DRM protocol)
//! + native non-blocking MP3 playback with instant interruption/stop support.
//!
//! Zero API key, zero registration, zero Python required.
//! Supports clock-skew auto-recovery from HTTP 403 `Date` headers so synthesis stays
//! reliable even when the local machine's wall-clock differs from Microsoft's servers.

use chrono::DateTime;
use futures::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

const BASE_URL: &str = "speech.platform.bing.com/consumer/speech/synthesize/readaloud";
const TRUSTED_CLIENT_TOKEN: &str = "6A5AA1D4EAFF4E9FB37E23D68491D6F4";
const CHROMIUM_MAJOR_VERSION: &str = "143";
const SEC_MS_GEC_VERSION: &str = "2-143.0.3650.75";

const WIN_EPOCH: i64 = 11_644_473_600;

/// Cached clock-skew correction (server_unix_secs - local_unix_secs).
static CLOCK_SKEW_SECS: AtomicI64 = AtomicI64::new(0);

/// Monotonic generation counter for active TTS playback so new speech or `stop_all`
/// cancels any in-flight utterance immediately without overlapping audio.
static SPEECH_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Curated list of pleasant Chinese & English Microsoft Edge Neural voices.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TtsVoicePreset {
    pub id: &'static str,
    pub label: &'static str,
    pub style: &'static str,
    pub gender: &'static str,
    pub lang: &'static str,
}

pub const EDGE_VOICE_PRESETS: &[TtsVoicePreset] = &[
    TtsVoicePreset {
        id: "zh-CN-YunjianNeural",
        label: "云健（沉稳磁性男声 · 贾维斯管家风）",
        style: "沉稳大气、播音质感",
        gender: "male",
        lang: "zh-CN",
    },
    TtsVoicePreset {
        id: "zh-CN-YunyangNeural",
        label: "云扬（温和专业男声 · 清晰干练）",
        style: "专业新闻、温和沉着",
        gender: "male",
        lang: "zh-CN",
    },
    TtsVoicePreset {
        id: "zh-CN-YunxiNeural",
        label: "云希（年轻清爽男声 · 自然活泼）",
        style: "阳光自然、像朋友聊天",
        gender: "male",
        lang: "zh-CN",
    },
    TtsVoicePreset {
        id: "zh-CN-YunzeNeural",
        label: "云泽（低沉成熟男声 · 稳重有力）",
        style: "低沉厚实、霸气稳重",
        gender: "male",
        lang: "zh-CN",
    },
    TtsVoicePreset {
        id: "zh-CN-XiaoxiaoNeural",
        label: "晓晓（温柔自然女声 · 亲切耐听）",
        style: "温暖自然、真人感强",
        gender: "female",
        lang: "zh-CN",
    },
    TtsVoicePreset {
        id: "zh-CN-XiaoyiNeural",
        label: "晓伊（灵动甜美女声 · 轻松活泼）",
        style: "活泼轻快、甜美自然",
        gender: "female",
        lang: "zh-CN",
    },
    TtsVoicePreset {
        id: "zh-CN-XiaochenNeural",
        label: "晓辰（知性优雅女声 · 清晰舒适）",
        style: "知性大方、舒缓清晰",
        gender: "female",
        lang: "zh-CN",
    },
    TtsVoicePreset {
        id: "zh-HK-WanLungNeural",
        label: "云龙（粤语沉稳男声）",
        style: "港风粤语、沉稳清晰",
        gender: "male",
        lang: "zh-HK",
    },
    TtsVoicePreset {
        id: "zh-TW-YunJheNeural",
        label: "云哲（台湾腔温和男声）",
        style: "温和舒缓、自然亲和",
        gender: "male",
        lang: "zh-TW",
    },
    TtsVoicePreset {
        id: "en-GB-RyanNeural",
        label: "Ryan（英伦绅士男声 · 电影原版贾维斯风）",
        style: "British English gentleman",
        gender: "male",
        lang: "en-GB",
    },
    TtsVoicePreset {
        id: "en-US-AndrewMultilingualNeural",
        label: "Andrew（自然中英双语男声）",
        style: "Multilingual warm male",
        gender: "male",
        lang: "en-US",
    },
    TtsVoicePreset {
        id: "en-US-EmmaMultilingualNeural",
        label: "Emma（自然中英双语女声）",
        style: "Multilingual clear female",
        gender: "female",
        lang: "en-US",
    },
];

pub fn default_edge_voice() -> &'static str {
    "zh-CN-YunjianNeural"
}

pub fn voice_label_for(voice_id: &str) -> &str {
    EDGE_VOICE_PRESETS
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(voice_id))
        .map(|p| p.label)
        .unwrap_or(voice_id)
}

// ============================================================================
// Exact v2 `Sec-MS-GEC` DRM implementation (ported from rany2/edge-tts drm.py)
// ============================================================================

const SHA256_INITIAL: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];
const SHA256_STATE: [u32; 8] = [
    0xFD9FBEA2, 0x91243CE7, 0xBE499094, 0xCD2E1E0A, 0x6C006F49, 0x04BD35AB, 0xFEB0A7E4, 0x03EFFBD2,
];
const SHA256_SCHEDULE: [u32; 14] = [
    0xEB24BF9E, 0x1558691F, 0xA0C09EE2, 0x0CFA32BA, 0xA622EE8C, 0xD1DD9491, 0xC0DD25A0, 0xF9E70AB6,
    0xF0C31573, 0x7058CE4E, 0x7188E606, 0x00E5AB33, 0xD258B060, 0x72766564,
];
const SHA256_ROUND_CONSTANTS: [u32; 64] = [
    0x428A2F98, 0x71374491, 0xB5C0FBCF, 0xE9B5DBA5, 0x3956C25B, 0x59F111F1, 0x923F82A4, 0xAB1C5ED5,
    0xD807AA98, 0x12835B01, 0x243185BE, 0x550C7DC3, 0x72BE5D74, 0x80DEB1FE, 0x9BDC06A7, 0xC19BF174,
    0xE49B69C1, 0xEFBE4786, 0x0FC19DC6, 0x240CA1CC, 0x2DE92C6F, 0x4A7484AA, 0x5CB0A9DC, 0x76F988DA,
    0x983E5152, 0xA831C66D, 0xB00327C8, 0xBF597FC7, 0xC6E00BF3, 0xD5A79147, 0x06CA6351, 0x14292967,
    0x27B70A85, 0x2E1B2138, 0x4D2C6DFC, 0x53380D13, 0x650A7354, 0x766A0ABB, 0x81C2C92E, 0x92722C85,
    0xA2BFE8A1, 0xA81A664B, 0xC24B8B70, 0xC76C51A3, 0xD192E819, 0xD6990624, 0xF40E3585, 0x106AA070,
    0x19A4C116, 0x1E376C08, 0x2748774C, 0x34B0BCB5, 0x391C0CB3, 0x4ED8AA4A, 0x5B9CCA4F, 0x682E6FF3,
    0x748F82EE, 0x78A5636F, 0x84C87814, 0x8CC70208, 0x90BEFFFA, 0xA4506CEB, 0xBEF9A3F7, 0xC67178F2,
];
const SHA256_ADJUSTMENT: u32 = 0xC9DC06A7;
const SHA256_SIGMA0_ADJUSTMENT: u32 = 0x059C0B80;
const SHA256_SIGMA1_ADJUSTMENT: u32 = 0x000B92C0;

const CS64_COEFFICIENTS: [(u32, u32); 14] = [
    (0xE82E91B1, 0xB32700D0),
    (0x44DE24C6, 0x88DFF51D),
    (0x3BEB65BC, 0x29514038),
    (0xC89C5933, 0xB328CBDF),
    (0x8D1EC211, 0xD405B4D5),
    (0x314EF5D5, 0x26E55F3C),
    (0xE92491B1, 0x607801C6),
    (0xF0A5B9D5, 0x82B2C1FB),
    (0x06064CF3, 0xFA51A3DA),
    (0xDA79FA60, 0x207CC464),
    (0xBED20560, 0x3C3C74F3),
    (0x89F9C9F8, 0xD2D14B61),
    (0x35FA38C6, 0xBB04A2C1),
    (0xCB49E3C6, 0xC5626167),
];
const CS64_FACTOR: u32 = 0x82893933;
const CS64_ADJUSTMENT0: u32 = 0xF2F90B1A;
const CS64_ADJUSTMENT1: u32 = 0x0B1A0000;

#[inline]
fn rol16(v: u32) -> u32 {
    v.rotate_left(16)
}

#[inline]
fn sigma0(v: u32) -> u32 {
    v.rotate_right(7) ^ v.rotate_right(18) ^ (v >> 3)
}

#[inline]
fn sigma1(v: u32) -> u32 {
    v.rotate_right(17) ^ v.rotate_right(19) ^ (v >> 10)
}

fn sha256_rounds(mut state: [u32; 8], words: &[u32; 64], first_round: usize) -> [u32; 8] {
    let mut constants = SHA256_ROUND_CONSTANTS;
    if first_round == 14 {
        constants[14] = SHA256_ADJUSTMENT;
    }
    for i in first_round..64 {
        let [a, b, c, d, e, f, g, h] = state;
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = g ^ (e & (f ^ g));
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(constants[i])
            .wrapping_add(words[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) | (c & (a | b));
        let t2 = s0.wrapping_add(maj);
        state = [
            t1.wrapping_add(t2),
            a,
            b,
            c,
            d.wrapping_add(t1),
            e,
            f,
            g,
        ];
    }
    state
}

fn expand_sha256_schedule(words: &mut [u32; 64], first_word: usize) {
    for i in first_word..64 {
        words[i] = sigma1(words[i - 2])
            .wrapping_add(words[i - 7])
            .wrapping_add(sigma0(words[i - 15]))
            .wrapping_add(words[i - 16]);
    }
}

fn sha256_init(prefix7: &[u8]) -> [u32; 8] {
    let mut words = [0u32; 64];
    words[14] = ((prefix7[0] as u32) << 16) | ((prefix7[1] as u32) << 8) | (prefix7[2] as u32);
    words[15] = u32::from_be_bytes([prefix7[3], prefix7[4], prefix7[5], prefix7[6]]);
    for i in 16..30 {
        let mut val = SHA256_SCHEDULE[i - 16];
        if i - 2 >= 14 {
            let s1 = if i == 16 {
                sigma1(words[i - 2]) ^ SHA256_SIGMA1_ADJUSTMENT
            } else {
                sigma1(words[i - 2])
            };
            val = val.wrapping_add(s1);
        }
        if i - 7 >= 14 {
            val = val.wrapping_add(words[i - 7]);
        }
        if i - 15 >= 14 {
            let s0 = if i == 29 {
                sigma0(words[i - 15]) ^ SHA256_SIGMA0_ADJUSTMENT
            } else {
                sigma0(words[i - 15])
            };
            val = val.wrapping_add(s0);
        }
        words[i] = val;
    }
    words[30] = sigma1(words[28])
        .wrapping_add(words[23])
        .wrapping_add(sigma0(words[15]))
        .wrapping_add(words[14])
        .wrapping_add(SHA256_ADJUSTMENT)
        .wrapping_sub(SHA256_ROUND_CONSTANTS[14]);
    expand_sha256_schedule(&mut words, 31);
    let working = sha256_rounds(SHA256_STATE, &words, 14);
    let mut out = [0u32; 8];
    for i in 0..8 {
        out[i] = SHA256_INITIAL[i].wrapping_add(working[i]);
    }
    out
}

fn token_sha256_digest(data: &[u8]) -> [u8; 32] {
    let length = 57usize + data.len();
    let pad_zeros = (55isize - (length as isize)).rem_euclid(64) as usize;
    let mut padded = Vec::with_capacity(data.len() - 7 + 1 + pad_zeros + 8);
    padded.extend_from_slice(&data[7..]);
    padded.push(0x80);
    padded.resize(padded.len() + pad_zeros, 0);
    padded.extend_from_slice(&((length as u64) * 8).to_be_bytes());

    let mut state = sha256_init(&data[..7]);
    for chunk in padded.chunks_exact(64) {
        let mut words = [0u32; 64];
        for i in 0..16 {
            words[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        expand_sha256_schedule(&mut words, 16);
        let working = sha256_rounds(state, &words, 0);
        for i in 0..8 {
            state[i] = state[i].wrapping_add(working[i]);
        }
    }
    let mut digest = [0u8; 32];
    for i in 0..8 {
        digest[i * 4..i * 4 + 4].copy_from_slice(&state[i].to_be_bytes());
    }
    digest
}

fn words_le4_even(data: &[u8]) -> Vec<u32> {
    let pad = (4 - (data.len() % 4)) % 4;
    let mut buf = Vec::with_capacity(data.len() + pad);
    buf.extend_from_slice(data);
    buf.resize(data.len() + pad, 0);
    let mut words: Vec<u32> = buf
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if words.len() % 2 != 0 {
        words.push(0);
    }
    words
}

fn cs64_digest(data: &[u8], digest: &[u8; 32]) -> (u32, u32) {
    let key_a = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) | 1;
    let key_b = u32::from_le_bytes([digest[4], digest[5], digest[6], digest[7]]) | 1;
    let factors = [
        key_a.wrapping_mul(CS64_FACTOR),
        key_b.wrapping_mul(CS64_FACTOR),
    ];

    let mut terms = Vec::with_capacity(CS64_COEFFICIENTS.len() + 24);
    let mut offsets = Vec::with_capacity(CS64_COEFFICIENTS.len() + 24);
    for (idx, &(coeff, off)) in CS64_COEFFICIENTS.iter().enumerate() {
        terms.push(coeff.wrapping_mul(factors[idx % 2]));
        offsets.push(off);
    }

    let mut prefixed = Vec::with_capacity(1 + data.len());
    prefixed.push(0u8);
    prefixed.extend_from_slice(data);
    for (idx, word) in words_le4_even(&prefixed).into_iter().enumerate() {
        let mut term = word.wrapping_mul(if idx % 2 == 0 { key_a } else { key_b });
        let mut offset = rol16(word).wrapping_mul(if idx % 2 == 0 { 0xEF0569FB } else { 0xC31713DB });
        if idx == 0 {
            term = term.wrapping_add(CS64_ADJUSTMENT0.wrapping_mul(factors[0]));
            offset = offset.wrapping_add(CS64_ADJUSTMENT1);
        }
        terms.push(term);
        offsets.push(offset);
    }

    let mut swap_acc: u32 = 0;
    let mut swap_last: u32 = 0;
    let mut state: u32 = 0;
    let mut acc: u32 = 0;
    for pair in (0..terms.len()).step_by(2) {
        let x = terms[pair];
        let y = terms[pair + 1];

        let t = rol16(offsets[pair].wrapping_add(x));
        let q = t.wrapping_mul(0x76F50F34);
        swap_acc = swap_acc.wrapping_add(rol16(q).wrapping_mul(0xC3EFEA97).wrapping_add(q));

        let t = rol16(offsets[pair + 1].wrapping_add(y));
        let q = t.wrapping_mul(0x1881CE3C);
        swap_last = rol16(q).wrapping_mul(0x35BD1EC9).wrapping_add(q);
        swap_acc = swap_acc.wrapping_add(swap_last);

        state = state.wrapping_mul(key_a).wrapping_add(x);
        state = rol16(state).wrapping_mul(0xCF98B111);
        state = rol16(state).wrapping_mul(0x87085B9F);
        state = rol16(state).wrapping_mul(0x12CEB96D);
        state = rol16(state).wrapping_mul(0x257E1D83);
        acc = acc.wrapping_add(state);

        let t = state.wrapping_mul(key_b).wrapping_add(y);
        let t = rol16(t).wrapping_mul(0xA27416F5);
        let t = rol16(t).wrapping_mul(0xD38396FF);
        state = rol16(rol16(t).wrapping_mul(0x7C932B89)).wrapping_mul(0xBFA49F69);
        acc = acc.wrapping_add(state);
    }
    (swap_last ^ state, swap_acc ^ acc)
}

/// Generate the v2 `Sec-MS-GEC` security token (`<16 hex>-<64 hex>`).
pub fn generate_sec_ms_gec_v2(unix_timestamp_secs: i64) -> String {
    let mut ticks = unix_timestamp_secs + WIN_EPOCH;
    ticks -= ticks.rem_euclid(300);
    // 1 second = 10,000,000 Windows FILETIME ticks (100ns units).
    let filetime_ticks: i128 = (ticks as i128) * 10_000_000;
    let payload = format!("{filetime_ticks}{TRUSTED_CLIENT_TOKEN}");
    let bytes = payload.as_bytes();
    let digest = token_sha256_digest(bytes);
    let (w0, w1) = cs64_digest(bytes, &digest);
    let mut cs_bytes = [0u8; 8];
    cs_bytes[0..4].copy_from_slice(&w0.to_le_bytes());
    cs_bytes[4..8].copy_from_slice(&w1.to_le_bytes());
    format!(
        "{}-{}",
        hex::encode_upper(cs_bytes),
        hex::encode_upper(digest)
    )
}

fn current_adjusted_unix_secs() -> i64 {
    let local = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    local + CLOCK_SKEW_SECS.load(Ordering::Relaxed)
}

fn js_utc_timestamp(unix_secs: i64) -> String {
    let dt = DateTime::from_timestamp(unix_secs, 0).unwrap_or_else(chrono::Utc::now);
    dt.format("%a %b %d %Y %H:%M:%S GMT+0000 (Coordinated Universal Time)")
        .to_string()
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&apos;"),
            '"' => out.push_str("&quot;"),
            c if c.is_control() && c != '\n' && c != '\r' && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

fn sanitize_rate(rate: &str) -> String {
    let t = rate.trim();
    if t.is_empty() {
        return "+0%".into();
    }
    if (t.starts_with('+') || t.starts_with('-')) && t.ends_with('%') {
        if let Ok(num) = t[1..t.len() - 1].parse::<i32>() {
            if num <= 100 {
                return t.to_string();
            }
        }
    }
    "+0%".into()
}

fn sanitize_voice(voice: &str) -> String {
    let t = voice.trim();
    if t.is_empty() || !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        default_edge_voice().to_string()
    } else {
        t.to_string()
    }
}

/// Synthesize natural human-like MP3 audio bytes using Microsoft Edge's free Neural TTS service.
/// Automatically recovers from local clock skew if Microsoft returns HTTP 403 with a `Date` header.
pub async fn synthesize_edge_tts_mp3(
    text: &str,
    voice: &str,
    rate: &str,
) -> Result<Vec<u8>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("待朗读文本为空".into());
    }
    let clean_voice = sanitize_voice(voice);
    let clean_rate = sanitize_rate(rate);

    match synthesize_once(trimmed, &clean_voice, &clean_rate).await {
        Ok(bytes) => Ok(bytes),
        Err(EdgeErr::ClockSkewRetry) => synthesize_once(trimmed, &clean_voice, &clean_rate)
            .await
            .map_err(|e| e.into_string()),
        Err(other) => Err(other.into_string()),
    }
}

enum EdgeErr {
    ClockSkewRetry,
    Message(String),
}

impl EdgeErr {
    fn into_string(self) -> String {
        match self {
            EdgeErr::ClockSkewRetry => "微软语音服务时钟校验重试失败".into(),
            EdgeErr::Message(m) => m,
        }
    }
}

async fn synthesize_once(text: &str, voice: &str, rate: &str) -> Result<Vec<u8>, EdgeErr> {
    let unix_secs = current_adjusted_unix_secs();
    let conn_id = uuid::Uuid::new_v4().simple().to_string();
    let gec = generate_sec_ms_gec_v2(unix_secs);
    let muid = uuid::Uuid::new_v4().simple().to_string().to_ascii_uppercase();

    let url = format!(
        "wss://{BASE_URL}/edge/v1?TrustedClientToken={TRUSTED_CLIENT_TOKEN}&ConnectionId={conn_id}&Sec-MS-GEC={gec}&Sec-MS-GEC-Version={SEC_MS_GEC_VERSION}"
    );

    let mut req = url
        .into_client_request()
        .map_err(|e| EdgeErr::Message(format!("Edge TTS URL 构建失败: {e}")))?;
    let headers = req.headers_mut();
    let ua = format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{CHROMIUM_MAJOR_VERSION}.0.0.0 Safari/537.36 Edg/{CHROMIUM_MAJOR_VERSION}.0.0.0"
    );
    let _ = headers.insert("Pragma", HeaderValue::from_static("no-cache"));
    let _ = headers.insert("Cache-Control", HeaderValue::from_static("no-cache"));
    let _ = headers.insert(
        "Origin",
        HeaderValue::from_static("chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold"),
    );
    if let Ok(v) = HeaderValue::from_str(&ua) {
        let _ = headers.insert("User-Agent", v);
    }
    let _ = headers.insert("Accept-Language", HeaderValue::from_static("zh-CN,zh;q=0.9,en-US;q=0.8"));
    if let Ok(v) = HeaderValue::from_str(&format!("muid={muid};")) {
        let _ = headers.insert("Cookie", v);
    }

    let connect_fut = tokio_tungstenite::connect_async(req);
    let (ws, _) = match tokio::time::timeout(Duration::from_secs(8), connect_fut).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(resp))) => {
            let status = resp.status().as_u16();
            if status == 403 {
                if let Some(date_val) = resp.headers().get("date").and_then(|v| v.to_str().ok()) {
                    if let Ok(server_dt) = DateTime::parse_from_rfc2822(date_val) {
                        let local_now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs() as i64;
                        let new_skew = server_dt.timestamp() - local_now;
                        CLOCK_SKEW_SECS.store(new_skew, Ordering::Relaxed);
                        return Err(EdgeErr::ClockSkewRetry);
                    }
                }
            }
            return Err(EdgeErr::Message(format!(
                "微软免费语音服务握手被拒 (HTTP {status})"
            )));
        }
        Ok(Err(e)) => {
            return Err(EdgeErr::Message(format!("连接微软免费语音服务失败: {e}")));
        }
        Err(_) => {
            return Err(EdgeErr::Message("连接微软免费语音服务超时".into()));
        }
    };

    let (mut write, mut read) = ws.split();
    let ts = js_utc_timestamp(unix_secs);

    let config_msg = format!(
        "X-Timestamp:{ts}\r\n\
         Content-Type:application/json; charset=utf-8\r\n\
         Path:speech.config\r\n\r\n\
         {{\"context\":{{\"synthesis\":{{\"audio\":{{\"metadataoptions\":{{\"sentenceBoundaryEnabled\":\"false\",\"wordBoundaryEnabled\":\"false\"}},\"outputFormat\":\"audio-24khz-48kbitrate-mono-mp3\"}}}}}}}}\r\n"
    );
    write
        .send(Message::Text(config_msg.into()))
        .await
        .map_err(|e| EdgeErr::Message(format!("发送语音配置失败: {e}")))?;

    let req_id = uuid::Uuid::new_v4().simple().to_string();
    let escaped = xml_escape(text);
    let lang = voice.split('-').take(2).collect::<Vec<_>>().join("-");
    let xml_lang = if lang.is_empty() { "zh-CN" } else { &lang };
    let ssml = format!(
        "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='{xml_lang}'>\
         <voice name='{voice}'>\
         <prosody pitch='+0Hz' rate='{rate}' volume='+0%'>{escaped}</prosody>\
         </voice></speak>"
    );
    let ssml_msg = format!(
        "X-RequestId:{req_id}\r\n\
         Content-Type:application/ssml+xml\r\n\
         X-Timestamp:{ts}Z\r\n\
         Path:ssml\r\n\r\n\
         {ssml}"
    );
    write
        .send(Message::Text(ssml_msg.into()))
        .await
        .map_err(|e| EdgeErr::Message(format!("发送语音合成请求失败: {e}")))?;

    let mut mp3_bytes: Vec<u8> = Vec::with_capacity(16 * 1024);
    let mut turn_ended = false;

    let read_result = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(frame) = read.next().await {
            match frame {
                Ok(Message::Binary(bin)) => {
                    if bin.len() < 2 {
                        continue;
                    }
                    let hdr_len = u16::from_be_bytes([bin[0], bin[1]]) as usize;
                    if 2 + hdr_len > bin.len() {
                        continue;
                    }
                    let hdr = String::from_utf8_lossy(&bin[2..2 + hdr_len]);
                    if hdr.contains("Path:audio") {
                        let audio_slice = &bin[2 + hdr_len..];
                        if !audio_slice.is_empty() {
                            mp3_bytes.extend_from_slice(audio_slice);
                        }
                    }
                }
                Ok(Message::Text(txt)) => {
                    if txt.contains("Path:turn.end") {
                        turn_ended = true;
                        break;
                    }
                }
                Ok(Message::Close(_)) => break,
                Err(e) => {
                    return Err(EdgeErr::Message(format!("接收语音流中断: {e}")));
                }
                _ => {}
            }
        }
        Ok(())
    })
    .await;

    let _ = write.close().await;

    match read_result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(EdgeErr::Message("接收微软语音流超时".into())),
    }

    if mp3_bytes.is_empty() {
        return Err(EdgeErr::Message(if turn_ended {
            "微软语音服务未返回音频数据".into()
        } else {
            "微软语音连接提前关闭，未收到音频".into()
        }));
    }
    Ok(mp3_bytes)
}

// ============================================================================
// Native non-blocking MP3 playback (zero popup, instant cancel via generation)
// ============================================================================

/// Immediately silence any currently playing TTS audio.
pub fn stop_active_speech() {
    SPEECH_GENERATION.fetch_add(1, Ordering::SeqCst);
}

/// Play MP3 bytes asynchronously through the OS speakers, cancelling any previous utterance.
pub fn play_mp3_bytes_async(mp3_bytes: Vec<u8>) {
    if mp3_bytes.is_empty() {
        return;
    }
    let gen = SPEECH_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        play_mp3_bytes_blocking(&mp3_bytes, gen);
    });
}

fn play_mp3_bytes_blocking(mp3_bytes: &[u8], my_gen: u64) {
    let tmp_path = std::env::temp_dir().join(format!(
        "pi-dive-tts-{}-{}.mp3",
        my_gen,
        uuid::Uuid::new_v4().simple()
    ));
    if std::fs::write(&tmp_path, mp3_bytes).is_err() {
        return;
    }

    #[cfg(target_os = "windows")]
    {
        if !play_mp3_winmm(&tmp_path, my_gen) {
            play_mp3_wpf_fallback(&tmp_path, my_gen);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(mut child) = std::process::Command::new("afplay").arg(&tmp_path).spawn() {
            loop {
                if SPEECH_GENERATION.load(Ordering::SeqCst) != my_gen {
                    let _ = child.kill();
                    break;
                }
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(60)),
                }
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = my_gen;
        let _ = std::process::Command::new("ffplay")
            .args(["-nodisp", "-autoexit", "-loglevel", "quiet"])
            .arg(&tmp_path)
            .status();
    }

    let _ = std::fs::remove_file(&tmp_path);
}

#[cfg(target_os = "windows")]
fn play_mp3_winmm(path: &std::path::Path, my_gen: u64) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "winmm")]
    extern "system" {
        fn mciSendStringW(
            lpsz_command: *const u16,
            lpsz_return_string: *mut u16,
            cch_return: u32,
            hwnd_callback: isize,
        ) -> u32;
    }

    fn send_mci(cmd: &str) -> (u32, String) {
        let wide: Vec<u16> = OsStr::new(cmd).encode_wide().chain(Some(0)).collect();
        let mut buf = [0u16; 128];
        let code = unsafe { mciSendStringW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, 0) };
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        (code, String::from_utf16_lossy(&buf[..end]))
    }

    let alias = format!("pidive_tts_{my_gen}");
    let path_str = path.to_string_lossy();
    let (open_err, _) = send_mci(&format!("open \"{path_str}\" type mpegvideo alias {alias}"));
    if open_err != 0 {
        return false;
    }
    let (play_err, _) = send_mci(&format!("play {alias}"));
    if play_err != 0 {
        let _ = send_mci(&format!("close {alias}"));
        return false;
    }

    let started = std::time::Instant::now();
    loop {
        if SPEECH_GENERATION.load(Ordering::SeqCst) != my_gen {
            break;
        }
        if started.elapsed() > Duration::from_secs(60) {
            break;
        }
        let (st_err, mode) = send_mci(&format!("status {alias} mode"));
        if st_err != 0 || !mode.trim().eq_ignore_ascii_case("playing") {
            break;
        }
        std::thread::sleep(Duration::from_millis(60));
    }

    let _ = send_mci(&format!("stop {alias}"));
    let _ = send_mci(&format!("close {alias}"));
    true
}

#[cfg(target_os = "windows")]
fn play_mp3_wpf_fallback(path: &std::path::Path, my_gen: u64) {
    use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine as _};
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let escaped = path.to_string_lossy().replace('\'', "''");
    let script = format!(
        r#"Add-Type -AssemblyName presentationCore
$p = New-Object System.Windows.Media.MediaPlayer
$p.Open([Uri]::new('{escaped}'))
$p.Volume = 1.0
$p.Play()
Start-Sleep -Milliseconds 300
$max = 450
while ($max -gt 0 -and (-not $p.NaturalDuration.HasTimeSpan -or $p.Position -lt $p.NaturalDuration.TimeSpan)) {{
    Start-Sleep -Milliseconds 100
    $max--
}}
$p.Stop()
$p.Close()"#
    );
    let utf16le: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let encoded = BASE64_STD.encode(utf16le);
    if let Ok(mut child) = std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-EncodedCommand", &encoded])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        loop {
            if SPEECH_GENERATION.load(Ordering::SeqCst) != my_gen {
                let _ = child.kill();
                break;
            }
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(60)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_well_formed_v2_sec_ms_gec_token() {
        let tok = generate_sec_ms_gec_v2(1_700_000_000);
        let parts: Vec<&str> = tok.split('-').collect();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].len(), 16);
        assert_eq!(parts[1].len(), 64);
        assert!(parts[0].chars().all(|c| c.is_ascii_hexdigit()));
        assert!(parts[1].chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[tokio::test]
    #[ignore]
    async fn live_edge_tts_synthesizes_valid_mp3() {
        let mp3 = synthesize_edge_tts_mp3(
            "你好，我是贾维斯，现在换上了全新自然男声。",
            "zh-CN-YunjianNeural",
            "+5%",
        )
        .await
        .expect("Edge TTS live synthesis should succeed");
        println!("Edge TTS synthesized {} bytes of MP3!", mp3.len());
        assert!(mp3.len() > 2000, "expected real MP3 audio, got {} bytes", mp3.len());
        // MP3 frames start with 0xFF 0xE0..0xFF sync word or ID3 header
        assert!(
            (mp3[0] == 0xFF && (mp3[1] & 0xE0) == 0xE0) || &mp3[0..3] == b"ID3",
            "unexpected MP3 header: {:02X?}",
            &mp3[..8.min(mp3.len())]
        );
        #[cfg(target_os = "windows")]
        {
            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "winmm")]
            extern "system" {
                fn mciSendStringW(
                    lpsz_command: *const u16,
                    lpsz_return_string: *mut u16,
                    cch_return: u32,
                    hwnd_callback: isize,
                ) -> u32;
            }
            let send = |cmd: &str| -> (u32, String) {
                let wide: Vec<u16> = OsStr::new(cmd).encode_wide().chain(Some(0)).collect();
                let mut buf = [0u16; 128];
                let code = unsafe { mciSendStringW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, 0) };
                let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                (code, String::from_utf16_lossy(&buf[..end]))
            };
            let tmp = std::env::temp_dir().join("pi-dive-mci-decode-test.mp3");
            std::fs::write(&tmp, &mp3).unwrap();
            let (open_err, _) = send(&format!("open \"{}\" type mpegvideo alias pidive_mci_test", tmp.to_string_lossy()));
            let (len_err, len_ms) = send("status pidive_mci_test length");
            let _ = send("close pidive_mci_test");
            let _ = std::fs::remove_file(&tmp);
            println!("winmm MCI open_err={open_err}, len_err={len_err}, duration_ms={len_ms}");
            assert_eq!(open_err, 0, "winmm MCI should open Edge TTS MP3 cleanly");
            assert_eq!(len_err, 0, "winmm MCI should report duration cleanly");
            assert!(len_ms.trim().parse::<u64>().unwrap_or(0) > 1000, "expected >1s duration, got {len_ms}");
        }
    }
}
