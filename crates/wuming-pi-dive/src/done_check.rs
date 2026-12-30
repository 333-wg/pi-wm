//! Complete Freefall verification & planner intelligence suite:
//! - `table_proof`: table-first early done proof, Pause button proof, browser search URL proof
//! - `done_state`: contradicts bogus `done` on timer mismatch, Settings search results vs pane,
//!   undated reminders, unsaved Calendar popovers, or leaving `"this video / page / tab"`
//! - `done_proof`: detects glued text (`"0.01.0"`), even-count toggle presses (toggled on then off),
//!   and checkbox/switch reading the opposite of what the task requested
//! - `done_plan` & `done_recheck`: catches pending planner steps, retyped appends, and `"results showing"` summaries
//! - `setting_value`: extracts live `role "name" = value` rows for Settings/toggle verification
//! - `say_turn`: distinguishes progress narration (retry next turn!) vs genuine question/refusal vs confirmation ask
//! - `mail_subject`: prevents typing reply body into a `Re:` / `Fwd:` Subject field
//! - `tips`: contextual one-shot planner hints (search already ran, Play/Pause toggle, empty mailbox, etc.)

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

use regex::Regex;
use url::Url;

use crate::elements::ElementTable;
use crate::named_press::{normalized_role, same_name};
use crate::protocol::AxElement;

/// One executed action line kept in the task's audit trail (Freefall `table_proof.Ran` parity).
#[derive(Debug, Clone)]
pub struct RanRecord {
    pub turn: u32,
    pub verb: String,
    pub ok: bool,
    pub asked: bool,
    pub element: Option<AxElement>,
    pub text: String,
    pub keys: Vec<String>,
    pub table: Option<ElementTable>,
}

// ============================================================================
// Shared tokenization & risky-task classifier
// ============================================================================

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9_]+|[\u{4e00}-\u{9fff}]+").unwrap())
}

pub fn words(text: &str) -> Vec<String> {
    word_re()
        .find_iter(&text.to_lowercase())
        .map(|m| m.as_str().to_string())
        .collect()
}

const RISKY_WORDS: &[&str] = &[
    "send", "sent", "sends", "reply", "forward", "email", "mail", "message", "post", "publish",
    "share", "tweet", "submit", "delete", "deleted", "remove", "erase", "trash", "empty", "clear",
    "wipe", "discard", "uninstall", "reset", "format", "pay", "paid", "payment", "buy", "bought",
    "purchase", "order", "checkout", "transfer", "donate", "subscribe", "unsubscribe", "sign",
    "login", "password", "passcode", "credential", "credentials", "card", "account", "install",
    "accept", "approve", "allow", "confirm", "agree", "grant", "quit", "shutdown", "restart",
    "close", "cancel", "发送", "回复", "转发", "删除", "清空", "移除", "卸载", "格式化", "支付",
    "付款", "购买", "下单", "转账", "登录", "密码", "提交", "发布",
];

pub fn risky_task(task: &str) -> bool {
    let low = task.to_lowercase();
    let ws = words(&low);
    if ws.iter().any(|w| RISKY_WORDS.contains(&w.as_str())) {
        return true;
    }
    [
        "发送", "删除", "清空", "支付", "付款", "购买", "下单", "转账", "登录", "密码", "提交", "发布",
        "卸载", "格式化",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

// ============================================================================
// say_turn (Freefall `brain/say_turn.py` parity — bilingual EN + ZH)
// ============================================================================

pub const SAY_ONLY_FEEDBACK: &str = "You only spoke/narrated with `say` and wrote NO action command. A reply with only `say` ends the task! The task is NOT finished yet: write the next concrete command now (`click`, `press`, `type`, `open`, etc.). Use `say` alone ONLY to ask the user a question you cannot answer from the screen.";

fn confirm_ask_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:please\s+confirm|can\s+you\s+confirm|could\s+you\s+confirm|confirm\s+(?:that|before|you|if|whether)|do\s+you\s+want\s+me\s+to|would\s+you\s+like\s+me\s+to|should\s+i|shall\s+i|are\s+you\s+sure|(?:is\s+it\s+)?ok(?:ay)?\s+(?:if\s+i|to)|may\s+i)\b|(?:请确认|确认要|确认是否|是否确认|确定要|需要我帮你(?:发送|删除|支付|下单|关闭|卸载)|可以(?:发送|删除|提交|继续)吗)",
        )
        .unwrap()
    })
}

fn user_ask_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:please|let\s+me\s+know|tell\s+me|could\s+you|can\s+you|would\s+you|i\s+need\s+you\s+to|s'il\s+(?:te|vous)\s+pla[iî]t|por\s+favor|bitte)\b|(?:请告诉我|请提供|请问|你是想|您是想|需要你|需要您|请选择|哪一个|哪个)",
        )
        .unwrap()
    })
}

fn refusal_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:can['’]?t|cannot|can\s+not|won['’]?t|unable|not\s+able|not\s+allowed|blocked|denied|refus\w*|need\s+your|your\s+password|your\s+code|your\s+permission)\b|(?:无法|不能|无权限|管理员权限|请手动|已被拒绝|被拦截|需要你的密码|需要验证码|请切换到驾驶模式)",
        )
        .unwrap()
    })
}

fn question_task_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?:what|which|who|where|when|why|how\s+many|how\s+much|is\s+this|is\s+the|are\s+there|can\s+you\s+tell|tell\s+me)\b|[?？]\s*$|^(?:你好|您好|在吗|在不在|屏幕上(?:是什么|有什么|写了什么)|现在(?:几点|是什么))",
        )
        .unwrap()
    })
}

pub fn is_question_task(task: &str) -> bool {
    question_task_re().is_match(task.trim())
}

pub fn is_question_text(text: &str) -> bool {
    text.contains('?') || text.contains('？') || text.contains('¿')
}

/// True when a `say`-only turn is merely narrating progress ("好的，我先帮你打开..." /
/// "I'll open Calendar next") rather than asking the user a question, asking confirmation,
/// refusing due to a blocker, or answering a pure question task.
pub fn is_narration_only(said: &[String], task: &str) -> bool {
    if said.is_empty() || is_question_task(task) {
        return false;
    }
    !said.iter().any(|s| {
        is_question_text(s)
            || confirm_ask_re().is_match(s)
            || user_ask_re().is_match(s)
            || refusal_re().is_match(s)
    })
}

fn act_kinds(text: &str) -> BTreeSet<&'static str> {
    let low = text.to_lowercase();
    let mut kinds = BTreeSet::new();
    if ["delete", "remove", "trash", "erase", "删除", "清空", "移除"]
        .iter()
        .any(|k| low.contains(k))
    {
        kinds.insert("delete");
    }
    if ["send", "reply", "forward", "post", "submit", "发送", "回复", "提交", "发布"]
        .iter()
        .any(|k| low.contains(k))
    {
        kinds.insert("send");
    }
    if ["buy", "purchase", "order", "checkout", "购买", "下单"]
        .iter()
        .any(|k| low.contains(k))
    {
        kinds.insert("purchase");
    }
    if ["pay", "payment", "transfer", "支付", "付款", "转账"]
        .iter()
        .any(|k| low.contains(k))
    {
        kinds.insert("payment");
    }
    kinds
}

/// If a `say`-only turn asks the user to confirm an irreversible action named in `task`,
/// return that `say` line so the runtime can present a Confirmation Card instead of ending the task.
pub fn said_confirm_ask(said: &[String], task: &str) -> Option<String> {
    let task_kinds = act_kinds(task);
    if task_kinds.is_empty() {
        return None;
    }
    for line in said.iter().rev() {
        if confirm_ask_re().is_match(line) && !act_kinds(line).is_disjoint(&task_kinds) {
            return Some(line.clone());
        }
    }
    None
}

// ============================================================================
// mail_subject (Freefall `brain/mail_subject.py` parity)
// ============================================================================

fn reply_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*(?:re|fwd?|aw|wg|tr|sv|vs|rv|antw|回复|转发)\s*[:：]").unwrap())
}

fn task_names_subject_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:subject|betreff|objet|asunto|oggetto)\b|主题|标题").unwrap())
}

pub fn is_kept_reply_subject(el: Option<&AxElement>, task: &str) -> bool {
    let Some(el) = el else { return false };
    let nr = normalized_role(el);
    if !matches!(nr.as_str(), "textfield" | "textarea" | "field" | "edit") {
        return false;
    }
    if task_names_subject_re().is_match(task) {
        return false;
    }
    let is_subj = el.id.as_deref() == Some("Mail.subjectField")
        || el
            .display_name()
            .map(|n| {
                let low = n.trim().trim_end_matches([':', '：']).to_lowercase();
                low == "subject" || low == "主题"
            })
            .unwrap_or(false);
    if !is_subj {
        return false;
    }
    el.value
        .as_deref()
        .is_some_and(|v| reply_prefix_re().is_match(v))
}

// ============================================================================
// table_proof (Freefall `brain/table_proof.py` parity)
// ============================================================================

fn address_value(el: &AxElement) -> Option<&str> {
    let nr = normalized_role(el);
    if !matches!(nr.as_str(), "textfield" | "combobox" | "field" | "searchfield" | "edit") {
        return None;
    }
    let combined = format!(
        "{} {} {} {}",
        el.id.as_deref().unwrap_or(""),
        el.label.as_deref().unwrap_or(""),
        el.title.as_deref().unwrap_or(""),
        el.placeholder.as_deref().unwrap_or("")
    )
    .to_lowercase();
    if !combined.contains("address")
        && !combined.contains("smart search")
        && !combined.contains("地址")
        && !combined.contains("搜索栏")
    {
        return None;
    }
    let val = el.value.as_deref()?.trim();
    if val.is_empty() || val.contains(char::is_whitespace) {
        return None;
    }
    Some(val)
}

pub fn page_url(table: &ElementTable) -> Option<String> {
    table
        .elements
        .values()
        .find_map(|el| address_value(el).map(ToString::to_string))
}

fn split_url_query(raw: &str) -> (String, Option<String>) {
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let Ok(u) = Url::parse(&with_scheme) else {
        return (String::new(), None);
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    const QKEYS: &[&str] = &[
        "q", "query", "search", "search_query", "s", "p", "k", "text", "term", "keyword",
        "keywords", "wd", "word",
    ];
    let q = u
        .query_pairs()
        .find_map(|(k, v)| {
            let kl = k.to_ascii_lowercase();
            (QKEYS.contains(&kl.as_str()) && !v.trim().is_empty()).then(|| v.into_owned())
        });
    (host, q)
}

fn search_task_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?:please\s+|帮我|请)?(?:search(?:\s+(?:on\s+)?(?:this|the)\s+(?:site|page|website)|\s+(?:on\s+)?(?:google|bing|duckduckgo)|\s+the\s+web)?\s+(?:for\s+)?|look\s+up\s+|google\s+|搜索|搜一下|查一下|百度一下)(?P<q>.+?)\s*[.。!！]?\s*$",
        )
        .unwrap()
    })
}

/// True when the task is a pure search, the agent typed & submitted the asked words, and the
/// browser's address bar now holds a new results URL containing those words.
pub fn search_proved(
    task: &str,
    lines: &[RanRecord],
    after: &ElementTable,
    before: Option<&ElementTable>,
) -> bool {
    let Some(caps) = search_task_re().captures(task.trim()) else {
        return false;
    };
    let q_part = caps.name("q").map(|m| m.as_str()).unwrap_or("").trim();
    let q_low = q_part.to_lowercase();
    if [" and ", " then ", "然后", "再点", "并打开", "点第一个"]
        .iter()
        .any(|c| q_low.contains(c))
    {
        return false;
    }
    let asked: Vec<String> = words(q_part)
        .into_iter()
        .filter(|w| !matches!(w.as_str(), "the" | "a" | "an" | "for" | "on" | "in"))
        .collect();
    if asked.is_empty() {
        return false;
    }
    let ok: Vec<&RanRecord> = lines.iter().filter(|r| r.ok).collect();
    let Some(last_type_idx) = ok
        .iter()
        .rposition(|r| matches!(r.verb.as_str(), "type" | "el_type") && !r.text.trim().is_empty())
    else {
        return false;
    };
    let last_typed = ok[last_type_idx];
    let typed_words: BTreeSet<String> = words(&last_typed.text).into_iter().collect();
    if !asked.iter().all(|w| typed_words.contains(w) || last_typed.text.to_lowercase().contains(w)) {
        return false;
    }
    let submitted = last_typed.text.contains('\n')
        || ok[last_type_idx + 1..].iter().any(|r| {
            matches!(r.verb.as_str(), "el_press" | "el_named" | "click" | "double")
                || (r.verb == "press"
                    && r.keys
                        .iter()
                        .any(|k| matches!(k.as_str(), "return" | "enter")))
        });
    if !submitted {
        return false;
    }
    let before_urls: Vec<String> = before
        .map(|t| {
            t.elements
                .values()
                .filter_map(|e| address_value(e).map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    for el in after.elements.values() {
        let Some(val) = address_value(el) else {
            continue;
        };
        if before_urls.iter().any(|b| b == val) {
            continue;
        }
        let (_host, Some(query)) = split_url_query(val) else {
            continue;
        };
        let q_words: BTreeSet<String> = words(&query).into_iter().collect();
        let q_lower = query.to_lowercase();
        if asked.iter().all(|w| q_words.contains(w) || q_lower.contains(w)) {
            return true;
        }
    }
    false
}

fn player_button_state(el: &AxElement) -> Option<&'static str> {
    if normalized_role(el) != "button" {
        return None;
    }
    let name = same_name(el.display_name().unwrap_or(""));
    if name == "pause" || name.starts_with("pause ") || name.starts_with("pause(") || name == "暂停" {
        Some("pause")
    } else if name == "play" || name.starts_with("play ") || name.starts_with("play(") || name == "播放" {
        Some("play")
    } else {
        None
    }
}

/// True when the task only asks to pause playback, the run pressed Pause, and that spot now shows Play.
pub fn pause_proved(task: &str, lines: &[RanRecord], after: &ElementTable) -> bool {
    let low = task.to_lowercase();
    let asks_pause = low.contains("pause") || low.contains("暂停");
    let asks_play = low.contains("play") || low.contains("resume") || low.contains("播放") || low.contains("继续");
    if !asks_pause || asks_play || risky_task(task) {
        return false;
    }
    if [",", ";", " and ", " then ", "然后", "并且", "再"]
        .iter()
        .any(|j| low.contains(j))
    {
        return false;
    }
    let last_player = lines
        .iter()
        .rev()
        .find(|r| r.ok && matches!(r.verb.as_str(), "el_press" | "el_named") && r.element.as_ref().and_then(player_button_state).is_some());
    let Some(last) = last_player else {
        return false;
    };
    let Some(ref pressed_el) = last.element else {
        return false;
    };
    if player_button_state(pressed_el) != Some("pause") {
        return false;
    }
    if after
        .elements
        .values()
        .any(|el| player_button_state(el) == Some("pause"))
    {
        return false;
    }
    after.elements.values().any(|el| {
        player_button_state(el) == Some("play")
            && (el.x - pressed_el.x).abs() <= 16
            && (el.y - pressed_el.y).abs() <= 16
    })
}

// ============================================================================
// done_state (Freefall `brain/done_state.py` parity)
// ============================================================================

fn timer_task_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:timer|countdown|count\s+down)\b|计时器|倒计时").unwrap())
}

fn duration_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(\d+)\s*(h|hrs?|hours?|m|mins?|minutes?|s|secs?|seconds?|小时|分钟|分|秒)").unwrap()
    })
}

fn time_left_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:(\d{1,2}):)?(\d{1,3}):([0-5]\d)\s*$").unwrap())
}

fn asked_duration_secs(task: &str) -> Option<u64> {
    if !timer_task_re().is_match(task) {
        return None;
    }
    let mut total = 0u64;
    for caps in duration_re().captures_iter(task) {
        let n = caps.get(1)?.as_str().parse::<u64>().ok()?;
        let u = caps.get(2)?.as_str().to_lowercase();
        let mult = if u.starts_with('h') || u == "小时" {
            3600
        } else if u.starts_with('m') || u.starts_with('分') {
            60
        } else {
            1
        };
        total += n * mult;
    }
    (total > 0).then_some(total)
}

fn this_page_kind(task: &str) -> Option<&'static str> {
    static THIS_RE: OnceLock<Regex> = OnceLock::new();
    static LEAVE_RE: OnceLock<Regex> = OnceLock::new();
    let re = THIS_RE.get_or_init(|| {
        Regex::new(r"(?i)\bthis\s+(video|page|tab|site|website)\b|(?:这个|当前)(视频|页面|网页|标签页|网站)").unwrap()
    });
    let leave = LEAVE_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:link|links|open|go\s+to|visit|follow|navigate|channel|next|another|other)\b|打开|前往|跳到|下一个").unwrap()
    });
    if leave.is_match(task) {
        return None;
    }
    let caps = re.captures(task)?;
    let raw = caps
        .get(1)
        .or_else(|| caps.get(2))?
        .as_str()
        .to_lowercase();
    Some(match raw.as_str() {
        "video" | "视频" => "video",
        "tab" | "标签页" => "tab",
        "site" | "website" | "网站" => "site",
        _ => "page",
    })
}

fn page_identity(raw_url: &str, kind: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let u = Url::parse(&with_scheme).ok()?;
    let host = u
        .host_str()?
        .to_ascii_lowercase()
        .trim_start_matches("www.")
        .trim_start_matches("m.")
        .to_string();
    if !host.contains('.') {
        return None;
    }
    if kind != "video" {
        return Some(host);
    }
    if matches!(host.as_str(), "youtube.com" | "music.youtube.com" | "youtu.be") {
        if host == "youtu.be" {
            let id = u.path().trim_matches('/');
            if id.len() >= 6 {
                return Some(format!("video:{id}"));
            }
        }
        if u.path().trim_end_matches('/') == "/watch" {
            if let Some((_, v)) = u.query_pairs().find(|(k, _)| k == "v") {
                return Some(format!("video:{v}"));
            }
        }
    }
    let path = u.path().trim_end_matches('/');
    Some(format!("{host}{}", if path.is_empty() { "/" } else { path }))
}

/// Check whether the current element table contradicts claiming `done` (`done_state.py` parity).
/// Returns `Some((why, planner_feedback))` when contradicted.
pub fn check_done_state(
    task: &str,
    start_url: Option<&str>,
    table: &ElementTable,
) -> Option<(String, String)> {
    if table.elements.is_empty() {
        return None;
    }
    let rows: Vec<&AxElement> = table.elements.values().collect();

    // 1. Timer duration mismatch
    if let Some(asked) = asked_duration_secs(task) {
        let mut shown: Vec<(u64, String)> = Vec::new();
        let mut typed_only = false;
        for r in &rows {
            let nr = normalized_role(r);
            let is_field = matches!(nr.as_str(), "textfield" | "textarea" | "searchfield" | "combobox" | "field");
            for (is_val, txt_opt) in [
                (false, r.title.as_deref()),
                (false, r.label.as_deref()),
                (true, r.value.as_deref()),
            ] {
                let Some(txt) = txt_opt else { continue };
                if let Some(caps) = time_left_re().captures(txt) {
                    if is_val && is_field {
                        typed_only = true;
                        continue;
                    }
                    let h = caps.get(1).and_then(|m| m.as_str().parse::<u64>().ok()).unwrap_or(0);
                    let m = caps.get(2).and_then(|m| m.as_str().parse::<u64>().ok()).unwrap_or(0);
                    let s = caps.get(3).and_then(|m| m.as_str().parse::<u64>().ok()).unwrap_or(0);
                    shown.push((h * 3600 + m * 60 + s, txt.trim().to_string()));
                }
            }
        }
        if shown.is_empty() && typed_only {
            let why = "no timer shows a time; a time typed into a field is not a timer".to_string();
            let fb = format!("You wrote done, but the app does not show it: {why}. Set the duration in the timer's own controls, start it, and check the time shown before writing done.");
            return Some((why, fb));
        }
        if !shown.is_empty() {
            let slack = (asked / 2).max(60);
            let lo = asked.saturating_sub(slack);
            if !shown.iter().any(|(s, _)| *s >= lo && *s <= asked + 1) {
                let texts: Vec<&str> = shown.iter().map(|(_, t)| t.as_str()).collect();
                let why = format!("the timer reads {}, not {} seconds", texts.join(", "), asked);
                let fb = format!("You wrote done, but the app does not show it: {why}. Set the requested duration in the timer's controls and start it before writing done.");
                return Some((why, fb));
            }
        }
    }

    // 2. Left "this video / page / tab"
    if let (Some(kind), Some(start)) = (this_page_kind(task), start_url) {
        if let (Some(start_id), Some(now_url)) = (page_identity(start, kind), page_url(table)) {
            if let Some(now_id) = page_identity(&now_url, kind) {
                if start_id != now_id {
                    let why = format!("the browser left the page the task started on ({start})");
                    let fb = format!("You wrote done, but the browser is no longer on the page the task is about: it started on {start}. Go back to that page and verify the task there.");
                    return Some((why, fb));
                }
            }
        }
    }

    // 3. Calendar / dialog unsaved popover still open
    let low_task = task.to_lowercase();
    if low_task.contains("calendar") || low_task.contains("event") || low_task.contains("日程") || low_task.contains("日历") {
        let radios: BTreeSet<String> = rows
            .iter()
            .filter(|r| matches!(normalized_role(r).as_str(), "radiobutton" | "radio"))
            .filter_map(|r| r.display_name().map(same_name))
            .collect();
        if radios.contains("event") && radios.contains("reminder") {
            let why = "the new item is not saved yet: its popover is still open".to_string();
            let fb = "You wrote done, but the new item is not saved yet: its popover is still open. Save/confirm it and check it appears in the calendar view before writing done.".to_string();
            return Some((why, fb));
        }
    }

    // 4. Reminder undated (`Scheduled, 0 reminders`)
    if (low_task.contains("remind") || low_task.contains("提醒"))
        && ["tomorrow", "today", "tonight", "at ", "am", "pm", "明天", "今天", "点"]
            .iter()
            .any(|k| low_task.contains(k))
    {
        for r in &rows {
            for txt in [r.title.as_deref(), r.label.as_deref(), r.value.as_deref()].into_iter().flatten() {
                let norm = same_name(txt);
                if norm == "scheduled, 0 reminders" || norm == "scheduled, 0 reminder" {
                    let why = "no reminder has a date or time: Reminders shows Scheduled, 0 reminders".to_string();
                    let fb = format!("You wrote done, but {why}. Set the date/time in the reminder's date and time controls, not just its title.");
                    return Some((why, fb));
                }
            }
        }
    }

    None
}

// ============================================================================
// done_proof + done_recheck + done_plan + setting_value
// ============================================================================

fn is_glued(typed: &str, value: &str) -> bool {
    let t = typed.trim();
    let v = value.trim();
    if t.is_empty() || v.is_empty() || t.eq_ignore_ascii_case(v) || !v.contains(t) {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel) = v[start..].find(t) {
        let idx = start + rel;
        let before = v[..idx].chars().next_back();
        let after = v[idx + t.len()..].chars().next();
        if !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric) {
            return false;
        }
        start = idx + t.len();
    }
    true
}

/// Detect contradictions in a `done` claim from the run's action record + live UIA table
/// (`done_proof.py` + `done_recheck.py` parity).
pub fn check_done_contradictions(
    task: &str,
    summary: &str,
    lines: &[RanRecord],
    table: &ElementTable,
) -> Option<String> {
    // 1. "results showing" summary when task asks to find/show/open ONE specific item (`done_recheck.py`)
    static ONE_THING: OnceLock<Regex> = OnceLock::new();
    static SEARCH_ONLY: OnceLock<Regex> = OnceLock::new();
    static RESULTS_SUM: OnceLock<Regex> = OnceLock::new();
    let one_re = ONE_THING.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:please\s+|帮我|请)?(?:find|show(?:\s+me)?|open|locate|look\s+up|go\s+to|找到并打开|打开|找一下)\b").unwrap()
    });
    let search_re = SEARCH_ONLY.get_or_init(|| {
        Regex::new(r"(?i)\b(?:search|searches|searching|results|list|all)\b|搜索|搜一下").unwrap()
    });
    let res_re = RESULTS_SUM.get_or_init(|| {
        Regex::new(r"(?i)\b(?:search\s+)?results?\s+(?:are\s+|is\s+)?(?:now\s+)?(?:showing|shown|listed|displayed|visible)|\bshowing\s+(?:the\s+)?(?:search\s+)?results\b|搜索结果(?:已|已经)?(?:显示|出来)").unwrap()
    });
    if one_re.is_match(task) && !search_re.is_match(task) && res_re.is_match(summary) {
        return Some(
            "You wrote done, but your summary says only the search results are showing. The task asks for the item itself: open the matching result, verify it is open, then write done."
                .into(),
        );
    }

    // 2. Typed text glued onto previous field value (e.g. "0.01.0" because model forgot ctrl+a)
    for r in lines.iter().rev().filter(|r| r.ok && matches!(r.verb.as_str(), "type" | "el_type")) {
        if let Some(ref el) = r.element {
            if let Some(cur) = crate::readback::find_matching(table, el) {
                if let Some(val) = cur.value.as_deref() {
                    if is_glued(&r.text, val) {
                        return Some(format!(
                            "You wrote done, but field \"{}\" holds \"{}\" — your typed text \"{}\" was glued onto existing text instead of replacing it. Focus it, press ctrl+a, type the value again, then verify.",
                            cur.display_name().unwrap_or("field"),
                            val,
                            r.text
                        ));
                    }
                }
            }
        }
    }

    // 3. Switch / checkbox pressed an EVEN number of times (turned on then turned back off!)
    let mut toggle_counts: HashMap<(String, String), usize> = HashMap::new();
    for r in lines.iter().filter(|r| r.ok && matches!(r.verb.as_str(), "el_press" | "el_named")) {
        if let Some(ref el) = r.element {
            let rk = crate::readback::role_key(&el.role);
            if matches!(rk.as_str(), "checkbox" | "switch") {
                let name = same_name(el.display_name().unwrap_or(""));
                if !name.is_empty() {
                    *toggle_counts.entry((rk, name)).or_insert(0) += 1;
                }
            }
        }
    }
    for ((_, name), cnt) in toggle_counts {
        if cnt >= 2 && cnt % 2 == 0 {
            return Some(format!(
                "You pressed toggle \"{name}\" {cnt} times (an even number), which puts it back where it started. Check its actual state (= 1 on, = 0 off) before writing done."
            ));
        }
    }

    // 4. Deterministic setting toggle check: task explicitly says turn ON or turn OFF a named control
    //    and that exact control in the live table reads the opposite state!
    let low_task = task.to_lowercase();
    let wants_on = ["turn on", "enable", "switch on", "打开", "开启", "启用", "勾选"]
        .iter()
        .any(|k| low_task.contains(k));
    let wants_off = ["turn off", "disable", "switch off", "关闭", "关掉", "禁用", "取消勾选"]
        .iter()
        .any(|k| low_task.contains(k));
    if wants_on ^ wants_off {
        let want_val = if wants_on { "1" } else { "0" };
        let opp_val = if wants_on { "0" } else { "1" };
        for (&n, el) in &table.elements {
            let rk = crate::readback::role_key(&el.role);
            if !matches!(rk.as_str(), "checkbox" | "switch") {
                continue;
            }
            let Some(raw_name) = el.display_name() else {
                continue;
            };
            let norm_name = same_name(raw_name);
            if norm_name.chars().count() < 2 {
                continue;
            }
            let matches_task = low_task.contains(&norm_name)
                || (norm_name.contains("防火墙") && low_task.contains("防火墙"))
                || (norm_name.contains("firewall") && low_task.contains("firewall"))
                || (norm_name.contains("bluetooth") && low_task.contains("bluetooth"))
                || (norm_name.contains("蓝牙") && low_task.contains("蓝牙"))
                || (norm_name.contains("wi-fi") && (low_task.contains("wi-fi") || low_task.contains("wifi")));
            if matches_task && el.value.as_deref().map(str::trim) == Some(opp_val) {
                let state_str = if want_val == "1" { "on (1)" } else { "off (0)" };
                return Some(format!(
                    "You wrote done, but #{n} {rk} \"{raw_name}\" still reads = {opp_val} instead of {state_str}. Toggle #{n} and check its value reads {want_val} before writing done."
                ));
            }
        }
    }

    None
}

/// Extract readable non-text control state rows (`role "name" = value`) for `setting_value` verification.
pub fn setting_control_rows(table: &ElementTable) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for (&n, el) in &table.elements {
        if el.is_password() {
            continue;
        }
        let nr = normalized_role(el);
        if matches!(
            nr.as_str(),
            "textfield" | "textarea" | "searchfield" | "combobox" | "statictext" | "text" | "field" | "edit"
        ) {
            continue;
        }
        let Some(name) = el.display_name() else {
            continue;
        };
        let Some(val) = el.value.as_deref().filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        let clip_name: String = name.chars().take(80).collect();
        let clip_val: String = val.chars().take(40).collect();
        let line = format!("{nr} \"{clip_name}\" = {clip_val}");
        if seen.insert(line.clone()) {
            out.push((n, line));
            if out.len() >= 60 {
                break;
            }
        }
    }
    out
}

/// True when `task` asks to change a system/app setting, toggle, switch, theme, volume, or mode.
pub fn is_setting_task_heuristic(task: &str) -> bool {
    if is_question_task(task) {
        return false;
    }
    let low = task.to_lowercase();
    [
        "turn on", "turn off", "enable", "disable", "toggle", "dark mode", "light mode",
        "do not disturb", "volume", "brightness", "wi-fi", "wifi", "bluetooth", "firewall",
        "开启", "关闭", "启用", "禁用", "打开开关", "关闭开关", "深色模式", "浅色模式", "暗黑模式",
        "勿扰模式", "防火墙", "蓝牙", "静音", "调大音量", "调小音量", "亮度",
    ]
    .iter()
    .any(|k| low.contains(k))
}

// ============================================================================
// Contextual one-shot App Tips (Freefall `brain/tips/*` parity)
// ============================================================================

/// Return one-shot contextual tips due on this turn (`given` tracks already-shown tip keys).
pub fn due_tips(
    task: &str,
    table: &ElementTable,
    lines: &[RanRecord],
    given: &mut BTreeSet<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    if table.elements.is_empty() {
        return out;
    }

    // Tip 1: `search_ran` — browser address bar already proves the search ran even if the page cleared its search box!
    if !given.contains("search_ran") {
        let start_table = lines.iter().find_map(|r| r.table.as_ref());
        if search_proved(task, lines, table, start_table) {
            given.insert("search_ran".into());
            out.push(
                "Tip: The address bar now shows a results URL containing your search words — the search already ran (many sites empty their search field after searching). If searching was the whole task, write done now instead of searching again."
                    .into(),
            );
        }
    }

    // Tip 2: `play_pause` — pressed Play/Pause button once; warn not to press a second time blindly!
    if !given.contains("play_pause") {
        if let Some(pressed_name) = lines.iter().rev().find_map(|r| {
            if !r.ok || !matches!(r.verb.as_str(), "el_press" | "el_named") {
                return None;
            }
            let el = r.element.as_ref()?;
            player_button_state(el)?;
            el.display_name().map(ToString::to_string)
        }) {
            given.insert("play_pause".into());
            out.push(format!(
                "Tip: Play and Pause are one toggle (a second press undoes the first). You pressed \"{pressed_name}\": check whether playback is already active before pressing it again."
            ));
        }
    }

    // Tip 3: `mail_empty_mailbox` — current mailbox shows "0 messages", check other mailboxes first!
    if !given.contains("mail_mailboxes") {
        let is_mail = table
            .app_name
            .as_deref()
            .is_some_and(|a| {
                let al = a.to_lowercase();
                al.contains("mail") || al.contains("outlook") || al.contains("thunderbird")
            });
        if is_mail {
            let empty_box = table.elements.values().any(|el| {
                [el.value.as_deref(), el.title.as_deref(), el.label.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|s| {
                        let n = same_name(s);
                        n == "0 messages" || n == "no messages" || n == "没有邮件" || n == "0 封邮件"
                    })
            });
            if empty_box {
                given.insert("mail_mailboxes".into());
                out.push(
                    "Tip: The mailbox shown has no messages. Before telling the user an email isn't there, check the other folders/inboxes in the sidebar."
                        .into(),
                );
            }
        }
    }

    // Tip 4: `windows_settings_search` — Windows Settings showing search dropdown results; click a result to actually open the pane!
    if !given.contains("win_settings") {
        let is_settings = table
            .app_name
            .as_deref()
            .is_some_and(|a| {
                let al = a.to_lowercase();
                al.contains("systemsettings") || al.contains("sechealthui")
            });
        if is_settings {
            let has_toggle = table.elements.values().any(|el| {
                matches!(crate::readback::role_key(&el.role).as_str(), "checkbox" | "switch")
            });
            if has_toggle {
                given.insert("win_settings".into());
                out.push(
                    "Tip: This Settings page exposes live toggle states (= 1 is ON, = 0 is OFF) in the element list. Prefer `press #N` or `press \"Name\"` and confirm the value changed before writing done."
                        .into(),
                );
            }
        }
    }

    out
}

/// Detect whether planner's own prose claims a step is still pending (`done_plan.py` parity).
pub fn has_pending_plan_words(prose: &str) -> bool {
    static PENDING_RE: OnceLock<Regex> = OnceLock::new();
    let re = PENDING_RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:not\s+(?:yet|been)\s+(?:confirmed|saved|created|set|added|applied|done)|still\s+needs?\s+to|before\s+(?:finishing|writing\s+done|calling\s+it\s+done))\b|(?:还没(?:有)?(?:完成|保存|生效|设置)|还需要(?:确认|设置|点击))",
        )
        .unwrap()
    });
    re.is_match(prose)
}

/// Detect whether the last acting turn retyped text already appended in an earlier turn (`done_recheck.py`).
pub fn retyped_same_append(lines: &[RanRecord]) -> bool {
    let ok: Vec<&RanRecord> = lines.iter().filter(|r| r.ok).collect();
    let Some(last_turn) = ok.iter().map(|r| r.turn).max() else {
        return false;
    };
    let mut by_text: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    for r in &ok {
        if r.verb == "type" && !r.text.trim().is_empty() {
            by_text
                .entry(r.text.trim().to_lowercase())
                .or_default()
                .insert(r.turn);
        }
    }
    by_text
        .values()
        .any(|turns| turns.contains(&last_turn) && turns.len() >= 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn say_turn_distinguishes_narration_from_questions_refusals_and_confirm_asks() {
        assert!(is_narration_only(&["好的，我先帮你打开设置".into()], "关闭防火墙"));
        assert!(is_narration_only(&["I'll open Calendar next.".into()], "put Dentist in calendar"));
        assert!(!is_narration_only(&["你是想把窗口最小化吗？".into()], "缩小窗口"));
        assert!(!is_narration_only(&["目标窗口需要管理员权限，无法点击。".into()], "关闭防火墙"));
        assert!(!is_narration_only(&["你好，我在这里。".into()], "你好"));

        let ask = said_confirm_ask(&["请确认是否要发送这封邮件？".into()], "发送邮件给张三");
        assert!(ask.is_some());
        assert!(said_confirm_ask(&["请确认是否要删除？".into()], "打开浏览器").is_none());
    }

    #[test]
    fn done_state_and_contradictions_catch_wrong_toggle_glued_text_and_results_only() {
        let toggle = AxElement {
            n: Some(7),
            role: "checkbox".into(),
            title: Some("Microsoft Defender 防火墙".into()),
            value: Some("1".into()),
            x: 200,
            y: 300,
            w: 60,
            h: 24,
            ..Default::default()
        };
        let tbl = ElementTable::from_elements("t1", 1, 1280, 720, vec![toggle], false);

        // Asked to turn OFF firewall, but toggle still reads = 1!
        let err = check_done_contradictions("关闭防火墙", "已关闭防火墙", &[], &tbl).unwrap();
        assert!(err.contains("#7"));
        assert!(err.contains("= 1"));

        // Results-only summary for an "open/find" task is rejected
        let res_err = check_done_contradictions(
            "find the Eiffel Tower on Google Maps",
            "Search results are now showing.",
            &[],
            &tbl,
        )
        .unwrap();
        assert!(res_err.contains("search results"));

        // Glued text caught
        let field = AxElement {
            n: Some(2),
            role: "field".into(),
            title: Some("Exposure".into()),
            value: Some("0.01.0".into()),
            x: 100,
            y: 100,
            w: 80,
            h: 24,
            ..Default::default()
        };
        let tbl2 = ElementTable::from_elements("t2", 2, 1280, 720, vec![field.clone()], false);
        let ran = vec![RanRecord {
            turn: 1,
            verb: "el_type".into(),
            ok: true,
            asked: false,
            element: Some(field),
            text: "1.0".into(),
            keys: Vec::new(),
            table: None,
        }];
        let glue_err = check_done_contradictions("set exposure to 1.0", "done", &ran, &tbl2).unwrap();
        assert!(glue_err.contains("glued"));
    }

    #[test]
    fn search_proved_and_mail_subject_guard_work() {
        let mut addr_before = AxElement {
            n: Some(1),
            role: "field".into(),
            title: Some("Address and search bar".into()),
            value: Some("https://www.google.com/".into()),
            ..Default::default()
        };
        let t_before = ElementTable::from_elements("t1", 1, 1280, 720, vec![addr_before.clone()], false);
        addr_before.value = Some("https://www.google.com/search?q=tomorrow+weather".into());
        let t_after = ElementTable::from_elements("t2", 2, 1280, 720, vec![addr_before], false);

        let lines = vec![
            RanRecord {
                turn: 1,
                verb: "type".into(),
                ok: true,
                asked: false,
                element: None,
                text: "tomorrow weather".into(),
                keys: Vec::new(),
                table: Some(t_before.clone()),
            },
            RanRecord {
                turn: 1,
                verb: "press".into(),
                ok: true,
                asked: false,
                element: None,
                text: String::new(),
                keys: vec!["return".into()],
                table: Some(t_before.clone()),
            },
        ];
        assert!(search_proved("search for tomorrow weather", &lines, &t_after, Some(&t_before)));

        let subj = AxElement {
            role: "field".into(),
            title: Some("Subject".into()),
            value: Some("Re: Project kickoff".into()),
            ..Default::default()
        };
        assert!(is_kept_reply_subject(Some(&subj), "reply to Bob saying I'll be there"));
        assert!(!is_kept_reply_subject(Some(&subj), "change the subject to Update"));
    }
}
