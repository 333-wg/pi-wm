//! Instant local phrase intelligence & streaming pre-aim extractor ported from `Lenfaa/sayhand`
//! (`phrases.rs` + `vision.rs` streaming Aim detection).
//!
//! Runs locally in microseconds (zero LLM roundtrip):
//! - Immediate spoken stop / confirmation / refusal / mid-sentence turnaround detection
//! - Actionable vs casual-chatter classification (for Sayhand's speech-pause auto-dispatch)
//! - Early `(x, y)` extraction from still-streaming command lines so the AI cursor starts
//!   gliding BEFORE the model finishes generating the rest of the step!

use crate::commands::{CoordinateSpace, GRID_MAX};

fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The whole utterance is a plain yes/confirm for a pending risky step.
pub fn is_confirm(utterance: &str) -> bool {
    let c = clean(utterance);
    let c = c.trim_start_matches(['嗯', '好', '对', '我', '是', '的']);
    if let Some(r) = c.strip_prefix("确认") {
        return matches!(
            r,
            "" | "确认"
                | "吧"
                | "了"
                | "好了"
                | "可以"
                | "没问题"
                | "发送"
                | "发吧"
                | "发"
                | "删除"
                | "删吧"
                | "提交"
                | "执行"
                | "操作"
        );
    }
    matches!(c, "confirm" | "yesconfirm" | "approve" | "允许" | "同意" | "同意执行")
}

/// The utterance refuses or cancels a pending confirmation.
pub fn is_refusal(utterance: &str) -> bool {
    let c = clean(utterance);
    [
        "不确认", "别", "不要", "不用", "取消", "算了", "不行", "先不", "不发", "不删", "停",
        "cancel", "reject", "deny", "dont", "no",
    ]
    .iter()
    .any(|p| c.contains(p))
}

/// The whole utterance only says stop (instant kill switch without waiting for a model).
pub fn is_stop(utterance: &str) -> bool {
    let c = clean(utterance);
    let c = c.trim_end_matches(['吧', '啊', '了', '呀', '哦']);
    matches!(
        c,
        "停" | "停停"
            | "停下"
            | "停下来"
            | "停止"
            | "停一下"
            | "别动"
            | "取消"
            | "快停"
            | "住手"
            | "先停"
            | "先停一下"
            | "停止执行"
            | "停止操作"
            | "stop"
            | "halt"
            | "abort"
    )
}

/// The whole utterance only says the task is over.
pub fn is_finished(utterance: &str) -> bool {
    let c = clean(utterance);
    matches!(
        c.as_str(),
        "好了"
            | "可以了"
            | "行了"
            | "就这样"
            | "就这样吧"
            | "没事了"
            | "谢谢"
            | "好了谢谢"
            | "可以了谢谢"
            | "搞定"
            | "没了"
            | "done"
            | "thanks"
            | "thankyou"
    )
}

/// Pure trailing particle or punctuation carrying no new command content.
pub fn is_tail(words: &str) -> bool {
    words
        .chars()
        .filter(|c| c.is_alphanumeric())
        .all(|c| "吧了啊呢哦嗯呀嘛啦哈呃额".contains(c))
}

const TURNAROUND_CUES: [&str; 15] = [
    "不对", "不是", "错了", "算了", "等等", "等一下", "等下", "先别", "别点", "别动", "停一下",
    "停下", "取消", "不要", "说错",
];

/// Did the newest `added` bytes of `heard` just complete a phrase that reverses the current request?
pub fn turned_around(heard: &str, added: usize) -> bool {
    let old = heard.len().saturating_sub(added);
    TURNAROUND_CUES
        .iter()
        .any(|c| heard.rfind(c).is_some_and(|p| p + c.len() > old))
}

/// True when a completed spoken utterance is pure greeting/backchannel/chatter rather than
/// a desktop instruction (used by Sayhand's Live auto-dispatch watchdog so greetings stay
/// conversational while real commands ALWAYS execute even if Live forgets to emit a tool call).
pub fn is_casual_chatter_only(utterance: &str) -> bool {
    let c = clean(utterance);
    if c.chars().count() < 2 {
        return true;
    }
    if is_tail(&c) || is_finished(&c) || is_stop(&c) {
        return true;
    }
    matches!(
        c.as_str(),
        "你好"
            | "您好"
            | "嗨"
            | "哈喽"
            | "hello"
            | "hi"
            | "hey"
            | "在吗"
            | "在不在"
            | "你在吗"
            | "听得到吗"
            | "能听到吗"
            | "听得见吗"
            | "测试"
            | "测试一下"
            | "喂"
            | "喂喂"
            | "贾维斯"
            | "小助手"
            | "好的"
            | "好吧"
            | "嗯嗯"
            | "哦哦"
            | "明白了"
            | "知道了"
            | "收到"
            | "哈哈"
            | "哈哈哈"
            | "谢谢你"
            | "拜拜"
            | "再见"
    )
}

/// True when an utterance clearly asks to operate the PC (open, click, scroll, type, search,
/// close, switch, find, copy, back, etc.) — triggers Sayhand's Vision Brain automatically if
/// Gemini Live forgot to invoke `operate` / `open_app` within the pause window.
/// Deliberately excludes bare standalone nouns like "浏览器" / "收藏夹" so trailing ASR fragments
/// after a tool call never trigger a phantom task.
pub fn looks_like_computer_request(utterance: &str) -> bool {
    let c = clean(utterance);
    if is_casual_chatter_only(&c) {
        return false;
    }
    const ACTION_VERBS: &[&str] = &[
        "打开", "启动", "关闭", "关掉", "关了", "关一下", "叉掉", "退出", "离开", "退出来",
        "最小化", "最大化", "最大", "最小", "全屏", "切换", "切到", "切回", "换到", "换成",
        "回到", "返回", "回退", "退回", "回去", "上一步", "下一步",
        "点击", "点开", "点一下", "双击", "右键", "按下", "按一下", "选中", "勾选", "拖到", "拉到",
        "进入", "进游戏", "右上角", "左上角", "右下角", "左下角",
        "往下", "往上", "向上", "向下", "滑到", "翻页", "翻一下", "滚一下", "拉到底", "回顶部",
        "搜索", "搜一下", "查一下", "查找", "找一下", "帮我", "输入", "打字", "写上", "填一下",
        "复制", "粘贴", "全选", "保存", "刷新", "新建", "播放", "暂停", "下一首", "静音", "取消静音",
        "截图", "截屏", "放大", "缩小", "翻译", "继续", "再来一次", "重试",
        "open", "click", "scroll", "search", "type", "close", "exit", "quit", "back",
    ];
    if ACTION_VERBS.iter().any(|h| c.contains(h)) {
        return true;
    }
    // Single-char verbs ("点", "滚", "翻", "搜", "找", "关") require at least 3 chars total to avoid noise
    const SHORT_VERBS: &[char] = &['点', '滚', '翻', '搜', '找', '关', '删', '发', '写', '填', '叉', '退'];
    c.chars().count() >= 3 && SHORT_VERBS.iter().any(|&v| c.contains(v))
}

/// True when a request explicitly chains two or more sequential actions (e.g. "先叉掉当前窗口，然后点右上角").
/// Used to prevent the Vision Brain from declaring `done` right after finishing only Step 1!
pub fn is_compound_multi_step_request(request: &str) -> bool {
    let low = request.trim().to_ascii_lowercase();
    if low.chars().count() < 6 {
        return false;
    }
    const CONNECTORS: &[&str] = &[
        "然后", "接着", "之后", "并且", "再去", "再点", "再按", "再把", "再关", "再开", "再找",
        "再搜", "再输", "再打", "并打开", "并点击", "并关闭", "并搜索", "并输入", "并退出",
        " and then ", " then ", " after that ",
    ];
    if CONNECTORS.iter().any(|c| low.contains(c)) {
        return true;
    }
    if let Some(p1) = request.find('先') {
        if request[p1 + '先'.len_utf8()..].contains('再') {
            return true;
        }
    }
    false
}

fn normalize_goal_core(goal: &str) -> String {
    let mut s = clean(goal);
    for filler in [
        "正在", "帮你", "帮我", "为你", "马上", "请", "一下", "当前", "活动", "浏览器", "菜单中",
        "收藏夹中", "收藏夹", "列表", "继续", "重新", "立即", "直接", "点击",
    ] {
        s = s.replace(filler, "");
    }
    s
}

/// True when an incoming `operate(goal)` call from Gemini Live is a redundant duplicate or degraded
/// shorter restatement of the currently running task (e.g. active="在收藏夹菜单中继续向下滚动找到中转站栏目"
/// vs incoming="在收藏夹菜单中继续向下滚动").
pub fn goals_substantially_similar(active_goal: &str, incoming_goal: &str) -> bool {
    let a_raw = clean(active_goal);
    let b_raw = clean(incoming_goal);
    if a_raw.is_empty() || b_raw.is_empty() {
        return false;
    }
    if a_raw == b_raw || a_raw.contains(&b_raw) || b_raw.contains(&a_raw) {
        return true;
    }
    let a = normalize_goal_core(active_goal);
    let b = normalize_goal_core(incoming_goal);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b || a.contains(&b) || b.contains(&a) {
        return true;
    }
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let shared = b_chars.iter().filter(|ch| a_chars.contains(ch)).count();
    let denom = a_chars.len().min(b_chars.len()).max(1);
    (shared as f64 / denom as f64) >= 0.65
}

/// Extract a direct quick-open app target for ultra-fast (< 0.3s) app launching
/// ONLY when the user's entire request is simply opening an app (no multi-step follow-up!).
pub fn extract_simple_open_app(utterance: &str) -> Option<String> {
    let trimmed = utterance
        .trim()
        .trim_matches(|c: char| "，。！？,.!? ".contains(c));
    if trimmed.is_empty() || trimmed.chars().count() > 22 {
        return None;
    }
    // Reject compound instructions like "打开 Edge 帮我搜天气" or "打开微信发消息"
    let compound_markers = [
        "然后", "并", "帮我", "搜索", "搜一下", "查一下", "发", "点", "找", "写", "看", "进入",
        "里面", "的", "and", "then", "search",
    ];
    if compound_markers.iter().any(|m| trimmed.contains(m)) {
        return None;
    }
    let prefixes = [
        "帮我打开一下",
        "帮我打开",
        "请打开",
        "给我打开",
        "打开一下",
        "打开",
        "启动一下",
        "启动",
        "open ",
    ];
    for p in prefixes {
        if let Some(rest) = trimmed.strip_prefix(p) {
            let target = rest
                .trim()
                .trim_matches(|c: char| "吧啊了呀哦，。！？,.!? ".contains(c));
            if !target.is_empty() && target.chars().count() <= 16 {
                return Some(target.to_string());
            }
        }
    }
    None
}

/// Extract an early `(x, y)` pixel target from a still-streaming incomplete command line
/// so Sayhand's pre-aiming cursor can start gliding BEFORE the full command line arrives!
///
/// Only triggers once BOTH `x` and `y` have a delimiter after them (whitespace or newline),
/// guaranteeing `y` is not half-streamed (e.g. `click 400 3` won't aim at `y=3` while `320` streams).
pub fn extract_streaming_aim_point(
    partial_line: &str,
    frame_w: i64,
    frame_h: i64,
    space: CoordinateSpace,
) -> Option<(i64, i64)> {
    let trimmed = partial_line
        .trim_start()
        .trim_start_matches(|c: char| matches!(c, '-' | '*' | '•' | '>' | '`'));
    let mut parts = trimmed.split_whitespace();
    let verb = parts.next()?.to_ascii_lowercase();
    if !matches!(
        verb.as_str(),
        "click" | "double" | "move" | "scroll" | "drag" | "right_click" | "left_click"
    ) {
        return None;
    }
    let x_tok = parts.next()?;
    let y_tok = parts.next()?;
    // If there are only 3 tokens so far and the partial line does NOT end with whitespace or newline,
    // `y_tok` may still have more digits arriving! Wait until a trailing space/newline or 4th token arrives.
    let has_fourth = parts.next().is_some();
    let ends_delim = partial_line
        .chars()
        .last()
        .is_some_and(|c| c.is_whitespace() || c == ')');
    if !has_fourth && !ends_delim {
        return None;
    }
    let raw_x = x_tok.trim_end_matches(',').parse::<f64>().ok()?;
    let raw_y = y_tok.trim_end_matches([',', ')']).parse::<f64>().ok()?;
    if !raw_x.is_finite() || !raw_y.is_finite() || raw_x < 0.0 || raw_y < 0.0 {
        return None;
    }
    let (px, py) = match space {
        CoordinateSpace::Pixels => (raw_x.round() as i64, raw_y.round() as i64),
        CoordinateSpace::Norm1000 => (
            ((raw_x / GRID_MAX as f64) * frame_w as f64).round() as i64,
            ((raw_y / GRID_MAX as f64) * frame_h as f64).round() as i64,
        ),
    };
    if px <= 0 || py <= 0 || px >= frame_w || py >= frame_h {
        return None;
    }
    Some((px, py))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirm_stop_and_turnaround_match_sayhand_semantics() {
        assert!(is_confirm("确认"));
        assert!(is_confirm("嗯，确认发送。"));
        assert!(!is_confirm("确认一下地址对不对"));
        assert!(is_refusal("算了吧不要发"));
        assert!(is_stop("停下来吧！"));
        assert!(!is_stop("把音乐停了再打开微信"));
        assert!(turned_around("打开记事本，哦不对", "对".len()));
        assert!(!turned_around("打开记事本，哦不对，打开", "打开".len()));
        assert!(is_casual_chatter_only("你好"));
        assert!(!looks_like_computer_request("你好在吗"));
        assert!(!looks_like_computer_request("浏览器"));
        assert!(!looks_like_computer_request("收藏夹"));
        assert!(looks_like_computer_request("往下翻"));
        assert!(looks_like_computer_request("离开游戏。"));
        assert!(looks_like_computer_request("退出。"));
        assert!(looks_like_computer_request("右上角叉。"));
        assert!(looks_like_computer_request("帮我打开Edge浏览器找收藏夹"));
        assert!(is_compound_multi_step_request("关闭当前设置窗口，然后点击右上角关闭按钮退出游戏"));
        assert!(is_compound_multi_step_request("先把这个关掉再点确定"));
        assert!(!is_compound_multi_step_request("点击八尺公益站"));
        assert!(goals_substantially_similar(
            "在收藏夹菜单中继续向下滚动找到中转站栏目",
            "在收藏夹菜单中继续向下滚动"
        ));
        assert!(goals_substantially_similar("点击收藏夹中的八尺公益站", "点击八尺公益站"));
        assert!(!goals_substantially_similar("点击八尺公益站", "返回上一页"));
        assert_eq!(extract_simple_open_app("打开 Edge 浏览器。"), Some("Edge 浏览器".into()));
        assert_eq!(extract_simple_open_app("打开 Edge 帮我搜天气"), None);
    }

    #[test]
    fn streaming_aim_waits_for_complete_y_digit() {
        assert_eq!(
            extract_streaming_aim_point("click 400 32", 1920, 1080, CoordinateSpace::Pixels),
            None
        );
        assert_eq!(
            extract_streaming_aim_point("click 400 320 ", 1920, 1080, CoordinateSpace::Pixels),
            Some((400, 320))
        );
        assert_eq!(
            extract_streaming_aim_point("scroll 500 500 0 480", 1920, 1080, CoordinateSpace::Norm1000),
            Some((960, 540))
        );
        assert_eq!(
            extract_streaming_aim_point("type \"hello\"", 1920, 1080, CoordinateSpace::Pixels),
            None
        );
    }
}
