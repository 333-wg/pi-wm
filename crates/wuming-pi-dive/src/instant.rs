//! Instant local command matcher: executes common navigation/scroll/open/click/type
//! requests in <1ms without calling any LLM or requiring an API key.
//!
//! Supports Freefall's English/Spanish grammar PLUS Chinese natural commands so users
//! can say "往下滚", "下一页", "放大", "下一个标签页", "打开 记事本", "再来一次", etc.

use std::sync::OnceLock;
use regex::Regex;

use crate::commands::{quote, MAX_OPEN_CHARS, MAX_TYPE_CHARS};
use crate::keys::parse_combo;
use crate::links::instant_link;
use crate::protocol::Platform;

pub const REPEAT_WINDOW_S: f64 = 15.0;
pub const NOTCH_PX: i64 = 120;
pub const DEFAULT_NOTCHES: i64 = 3;
pub const MAX_NOTCHES: i64 = 30;
pub const PAGE_FRACTION: f64 = 0.85;

const BROWSER_NAMES: &[&str] = &[
    "chrome",
    "msedge",
    "edge",
    "arc",
    "safari",
    "firefox",
    "brave",
    "opera",
    "vivaldi",
    "orion",
    "zen",
    "zen browser",
    "duckduckgo",
    "librewolf",
    "waterfox",
    "floorp",
    "chromium",
    "dia",
    "comet",
    "thorium",
    "yandex",
    "whale",
];

pub fn is_browser(app: Option<&str>) -> bool {
    let Some(raw) = app else { return false };
    let lower = raw
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches(".exe")
        .trim_end_matches(".app")
        .trim()
        .to_string();
    BROWSER_NAMES
        .iter()
        .any(|b| lower == *b || lower.starts_with(&format!("{b} ")) || lower.contains(b))
}

#[derive(Debug, Clone, PartialEq)]
pub enum InstantIntent {
    Open(String),
    Scroll { dx: i64, dy: i64, pages: f64 },
    Press(Vec<String>),
    Click { button: String, count: i64 },
    Type(String),
    RepeatScroll { scale: f64 },
}

impl InstantIntent {
    /// Convert matched instant intent into standard Pi-Dive command line(s)
    /// that still pass through the exact same SafetyGate and execution mode.
    pub fn to_command_line(
        &self,
        pointer: (i64, i64),
        frame_height: i64,
        last_scroll: Option<(f64, i64, i64)>,
        now_s: f64,
    ) -> Option<String> {
        let (px, py) = pointer;
        match self {
            InstantIntent::Open(target) => Some(format!("open {}", quote(target))),
            InstantIntent::Scroll { dx, dy, pages } => {
                let final_dy = if pages.abs() > f64::EPSILON {
                    let h = frame_height.max(600) as f64;
                    (pages * h * PAGE_FRACTION).round() as i64
                } else {
                    *dy
                };
                Some(format!("scroll {px} {py} {dx} {final_dy}"))
            }
            InstantIntent::Press(keys) => Some(format!("press {}", keys.join("+"))),
            InstantIntent::Click { button, count } => {
                if *count == 2 && button == "left" {
                    Some(format!("double {px} {py}"))
                } else if button == "left" && *count == 1 {
                    Some(format!("click {px} {py}"))
                } else {
                    Some(format!("click {px} {py} {button} x{count}"))
                }
            }
            InstantIntent::Type(text) => Some(format!("type {}", quote(text))),
            InstantIntent::RepeatScroll { scale } => {
                let (ts, ldx, ldy) = last_scroll?;
                if now_s - ts > REPEAT_WINDOW_S {
                    return None;
                }
                let ndx = ((ldx as f64) * scale).round() as i64;
                let ndy = ((ldy as f64) * scale).round() as i64;
                if ndx == 0 && ndy == 0 {
                    return None;
                }
                Some(format!("scroll {px} {py} {ndx} {ndy}"))
            }
        }
    }
}

fn tasky_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(and|then|in|into|on|onto|to|with|for|from|at|about|after|before|until|so|that|which|if)\b|[,;:!?，；：！？然后并接着]",
        )
        .unwrap()
    })
}

fn polite_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:please\s+|hey\s+(?:pi[\s-]?dive|freefall)[,\s]+|(?:pi[\s-]?dive|freefall)[,\s]+|can you\s+|could you\s+|请|帮我|麻烦)+").unwrap()
    })
}

fn scroll_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^scroll\s+(up|down)(?:\s+(?:by\s+)?(\d{1,3})(?:\s+(?:times|notches|steps|lines))?|\s+(a\s+(?:little\s+)?bit|a\s+little|a\s+lot|more))?$",
        )
        .unwrap()
    })
}

fn page_scroll_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:scroll|go|move)\s+(up|down)\s+(?:by\s+)?(?:(half)\s+(?:a\s+|of\s+a\s+)?|(a|one|two|three|four|five|\d{1,2})\s+(?:full\s+|whole\s+|entire\s+)?)(?:page|screen)s?$",
        )
        .unwrap()
    })
}

fn strip_quotes(s: &str) -> Option<&str> {
    let t = s.trim();
    if t.len() >= 2 {
        let first = t.chars().next()?;
        let last = t.chars().last()?;
        if (first == '"' && last == '"')
            || (first == '\'' && last == '\'')
            || (first == '“' && last == '”')
        {
            return Some(&t[first.len_utf8()..t.len() - last.len_utf8()]);
        }
    }
    None
}

/// Match user speech or text against instant local commands. Returns `None` if it should go to the LLM planner.
pub fn match_instant(
    raw_text: &str,
    platform: Platform,
    app: Option<&str>,
    last_scroll: Option<(f64, i64, i64)>,
    now_s: f64,
) -> Option<InstantIntent> {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.chars().count() > MAX_TYPE_CHARS + 16 {
        return None;
    }

    let request = polite_prefix_re()
        .replace(trimmed, "")
        .trim()
        .trim_end_matches(|c| matches!(c, '。' | '！'))
        .to_string();
    let request = request
        .strip_suffix(" please")
        .or_else(|| request.strip_suffix(" please."))
        .unwrap_or(&request)
        .trim()
        .to_string();

    if request.is_empty() {
        return None;
    }

    let mac = platform == Platform::Macos;
    let mod_key = if mac { "cmd" } else { "control" };

    // 1. Open URL or bare domain before stripping trailing dots.
    if let Some(rest) = request
        .strip_prefix("open ")
        .or_else(|| request.strip_prefix("Open "))
        .or_else(|| request.strip_prefix("打开 "))
        .or_else(|| request.strip_prefix("打开"))
    {
        let target_raw = rest.trim();
        let quoted = strip_quotes(target_raw);
        let candidate = quoted.unwrap_or(target_raw);
        if quoted.is_some() || !candidate.chars().any(char::is_whitespace) {
            let mut link = instant_link(candidate);
            if link.is_none() && quoted.is_none() && candidate.ends_with('.') && !candidate.contains('/') {
                link = instant_link(candidate.trim_end_matches('.'));
            }
            if let Some(url) = link {
                return Some(InstantIntent::Open(url));
            }
        }
    }

    let clean = request.trim_end_matches(['.', '!']).trim();
    let low = clean.to_ascii_lowercase();

    // 2. Chinese natural instant shortcuts
    match clean {
        "往下滚" | "向下滚" | "往下滑" | "向下滑" | "往下滚动" | "向下滚动" => {
            return Some(InstantIntent::Scroll {
                dx: 0,
                dy: DEFAULT_NOTCHES * NOTCH_PX,
                pages: 0.0,
            });
        }
        "往上滚" | "向上滚" | "往上滑" | "向上滑" | "往上滚动" | "向上滚动" => {
            return Some(InstantIntent::Scroll {
                dx: 0,
                dy: -DEFAULT_NOTCHES * NOTCH_PX,
                pages: 0.0,
            });
        }
        "下一页" | "向下翻页" | "往下翻一页" => {
            return Some(InstantIntent::Scroll { dx: 0, dy: 0, pages: 1.0 });
        }
        "上一页" | "向上翻页" | "往上翻一页" => {
            return Some(InstantIntent::Scroll { dx: 0, dy: 0, pages: -1.0 });
        }
        "下一个标签页" | "下个标签页" | "切到下个标签页" => {
            return Some(InstantIntent::Press(vec!["control".into(), "tab".into()]));
        }
        "上一个标签页" | "上个标签页" | "切到上个标签页" => {
            return Some(InstantIntent::Press(vec![
                "control".into(),
                "shift".into(),
                "tab".into(),
            ]));
        }
        "最大化" | "窗口最大化" | "最大化窗口" | "浏览器放大" | "放大浏览器" | "放大窗口"
        | "窗口放大" | "把浏览器放大" | "把窗口放大" | "全屏" | "窗口全屏" | "全屏显示"
        | "将当前活动窗口最大化全屏" | "将当前窗口最大化" | "将浏览器窗口最大化" => {
            if mac {
                return Some(InstantIntent::Press(vec![
                    "control".into(),
                    "cmd".into(),
                    "f".into(),
                ]));
            }
            return Some(InstantIntent::Press(vec!["cmd".into(), "up".into()]));
        }
        "返回上一页" | "后退" | "回到上一页" | "先返回吧" if is_browser(app) => {
            if mac {
                return Some(InstantIntent::Press(vec!["cmd".into(), "[".into()]));
            }
            return Some(InstantIntent::Press(vec!["option".into(), "left".into()]));
        }
        "放大" | "页面放大" | "网页放大" | "字体放大" => {
            return Some(InstantIntent::Press(vec![mod_key.into(), "=".into()]));
        }
        "缩小" | "页面缩小" | "网页缩小" | "字体缩小" => {
            return Some(InstantIntent::Press(vec![mod_key.into(), "-".into()]));
        }
        "撤回" | "撤销" => {
            return Some(InstantIntent::Press(vec![mod_key.into(), "z".into()]));
        }
        "点击" | "点一下" | "左键点击" => {
            return Some(InstantIntent::Click {
                button: "left".into(),
                count: 1,
            });
        }
        "双击" | "双击这里" => {
            return Some(InstantIntent::Click {
                button: "left".into(),
                count: 2,
            });
        }
        "右键" | "右键点击" | "点右键" => {
            return Some(InstantIntent::Click {
                button: "right".into(),
                count: 1,
            });
        }
        "再来一次" | "继续滚" | "再滚一下" => {
            if last_scroll.is_some_and(|(ts, _, _)| now_s - ts <= REPEAT_WINDOW_S) {
                return Some(InstantIntent::RepeatScroll { scale: 1.0 });
            }
        }
        "再多一点" | "再滑一点" => {
            if last_scroll.is_some_and(|(ts, _, _)| now_s - ts <= REPEAT_WINDOW_S) {
                return Some(InstantIntent::RepeatScroll { scale: 0.5 });
            }
        }
        "刷新" | "刷新页面" if is_browser(app) => {
            return Some(InstantIntent::Press(vec![mod_key.into(), "r".into()]));
        }
        "新建标签页" | "新标签页" if is_browser(app) => {
            return Some(InstantIntent::Press(vec![mod_key.into(), "t".into()]));
        }
        "后退" | "返回上一页" if is_browser(app) => {
            return Some(InstantIntent::Press(if mac {
                vec!["cmd".into(), "[".into()]
            } else {
                vec!["option".into(), "left".into()]
            }));
        }
        "前进" if is_browser(app) => {
            return Some(InstantIntent::Press(if mac {
                vec!["cmd".into(), "]".into()]
            } else {
                vec!["option".into(), "right".into()]
            }));
        }
        _ => {}
    }

    // 3. Common English/Spanish exact shortcuts
    match low.as_str() {
        "next tab" | "go to next tab" | "switch to next tab" | "switch to the next tab" => {
            return Some(InstantIntent::Press(vec!["control".into(), "tab".into()]));
        }
        "previous tab" | "prev tab" | "go to previous tab" | "switch to previous tab" => {
            return Some(InstantIntent::Press(vec![
                "control".into(),
                "shift".into(),
                "tab".into(),
            ]));
        }
        "zoom in" => return Some(InstantIntent::Press(vec![mod_key.into(), "=".into()])),
        "zoom out" => return Some(InstantIntent::Press(vec![mod_key.into(), "-".into()])),
        "undo" | "undo that" | "undo it" | "deshacer" => {
            return Some(InstantIntent::Press(vec![mod_key.into(), "z".into()]));
        }
        "page down" => return Some(InstantIntent::Scroll { dx: 0, dy: 0, pages: 1.0 }),
        "page up" => return Some(InstantIntent::Scroll { dx: 0, dy: 0, pages: -1.0 }),
        "click" | "click here" | "click it" => {
            return Some(InstantIntent::Click {
                button: "left".into(),
                count: 1,
            });
        }
        "double click" | "double-click" | "double click here" => {
            return Some(InstantIntent::Click {
                button: "left".into(),
                count: 2,
            });
        }
        "right click" | "right-click" | "right click here" => {
            return Some(InstantIntent::Click {
                button: "right".into(),
                count: 1,
            });
        }
        "again" | "once more" | "one more time" | "keep scrolling" | "scroll more" | "more" => {
            if last_scroll.is_some_and(|(ts, _, _)| now_s - ts <= REPEAT_WINDOW_S) {
                return Some(InstantIntent::RepeatScroll { scale: 1.0 });
            }
        }
        "a little more" | "little more" | "a bit more" | "a little bit more" => {
            if last_scroll.is_some_and(|(ts, _, _)| now_s - ts <= REPEAT_WINDOW_S) {
                return Some(InstantIntent::RepeatScroll { scale: 0.5 });
            }
        }
        "another page" | "one more page" | "next page" => {
            if last_scroll.is_some_and(|(ts, _, _)| now_s - ts <= REPEAT_WINDOW_S) {
                return Some(InstantIntent::RepeatScroll { scale: 1.0 });
            }
            return Some(InstantIntent::Scroll { dx: 0, dy: 0, pages: 1.0 });
        }
        // Browser-only shortcuts
        "find" | "open the find bar" | "open find bar" | "find on page" | "find in page" => {
            return is_browser(app).then(|| InstantIntent::Press(vec![mod_key.into(), "f".into()]));
        }
        "go back" | "back" | "go back a page" => {
            return is_browser(app).then(|| {
                InstantIntent::Press(if mac {
                    vec!["cmd".into(), "[".into()]
                } else {
                    vec!["option".into(), "left".into()]
                })
            });
        }
        "go forward" => {
            return is_browser(app).then(|| {
                InstantIntent::Press(if mac {
                    vec!["cmd".into(), "]".into()]
                } else {
                    vec!["option".into(), "right".into()]
                })
            });
        }
        "reload" | "refresh" | "reload page" | "refresh page" | "reload the page" | "refresh the page" => {
            return is_browser(app).then(|| InstantIntent::Press(vec![mod_key.into(), "r".into()]));
        }
        "new tab" | "open new tab" | "open a new tab" => {
            return is_browser(app).then(|| InstantIntent::Press(vec![mod_key.into(), "t".into()]));
        }
        _ => {}
    }

    // 4. Scroll patterns (`scroll down`, `scroll up 5`, `scroll down a little`, `scroll down 2 pages`)
    if let Some(caps) = scroll_re().captures(&low) {
        let sign = if caps.get(1).map(|m| m.as_str()) == Some("down") { 1 } else { -1 };
        let notches = if let Some(n_str) = caps.get(2) {
            let n = n_str.as_str().parse::<i64>().ok()?;
            if !(1..=MAX_NOTCHES).contains(&n) {
                return None;
            }
            n
        } else if let Some(mod_str) = caps.get(3) {
            match mod_str.as_str() {
                "a lot" => 8,
                "more" => 5,
                _ => 1,
            }
        } else {
            DEFAULT_NOTCHES
        };
        return Some(InstantIntent::Scroll {
            dx: 0,
            dy: sign * notches * NOTCH_PX,
            pages: 0.0,
        });
    }

    if let Some(caps) = page_scroll_re().captures(&low) {
        let sign = if caps.get(1).map(|m| m.as_str()) == Some("down") { 1.0 } else { -1.0 };
        let pages = if caps.get(2).is_some() {
            0.5
        } else {
            match caps.get(3).map(|m| m.as_str()).unwrap_or("1") {
                "a" | "one" => 1.0,
                "two" => 2.0,
                "three" => 3.0,
                "four" => 4.0,
                "five" => 5.0,
                num => {
                    let v = num.parse::<f64>().ok()?;
                    if !(1.0..=10.0).contains(&v) {
                        return None;
                    }
                    v
                }
            }
        };
        return Some(InstantIntent::Scroll {
            dx: 0,
            dy: 0,
            pages: sign * pages,
        });
    }

    // 5. `press <combo>`
    if let Some(rest) = low.strip_prefix("press ").or_else(|| low.strip_prefix("press\t")) {
        let combo = rest.trim().trim_end_matches(" key").trim();
        if let Ok(keys) = parse_combo(combo) {
            return Some(InstantIntent::Press(keys));
        }
    }

    // 6. `type <text>`
    if let Some(rest) = clean
        .strip_prefix("type ")
        .or_else(|| clean.strip_prefix("Type "))
        .or_else(|| clean.strip_prefix("输入 "))
    {
        let body = if let Some(q) = strip_quotes(rest) {
            q
        } else {
            let t = rest.trim();
            if tasky_re().is_match(t) {
                return None;
            }
            t
        };
        if !body.is_empty() && body.chars().count() <= MAX_TYPE_CHARS && !body.contains('\n') {
            return Some(InstantIntent::Type(body.to_string()));
        }
    }

    // 7. `open <app or folder>`
    if let Some(rest) = clean
        .strip_prefix("open ")
        .or_else(|| clean.strip_prefix("Open "))
        .or_else(|| clean.strip_prefix("打开一下"))
        .or_else(|| clean.strip_prefix("打开 "))
        .or_else(|| clean.strip_prefix("打开"))
        .or_else(|| clean.strip_prefix("启动 "))
        .or_else(|| clean.strip_prefix("启动"))
        .or_else(|| clean.strip_prefix("开启 "))
    {
        let name = rest
            .trim()
            .trim_start_matches("一下")
            .trim_start_matches("the ")
            .trim_start_matches("my ")
            .trim_end_matches("一下")
            .trim_end_matches(" app")
            .trim_end_matches(" application")
            .trim_end_matches(" folder")
            .trim();
        let lower_name = name.to_ascii_lowercase();
        let is_compound_zh = [
            "的", "里", "中", "并", "然后", "再", "搜索", "搜一下", "查找", "发送", "发给",
            "点击", "登录", "下载", "播放", "看看", "帮我", "给我", "里面",
        ]
        .iter()
        .any(|kw| name.contains(kw));
        if !name.is_empty()
            && !is_compound_zh
            && name.chars().count() <= MAX_OPEN_CHARS.min(60)
            && name.split_whitespace().count() <= 4
            && !tasky_re().is_match(name)
            && !matches!(
                lower_name.as_str(),
                "tab" | "window" | "it" | "this" | "that" | "up" | "new tab" | "a new tab"
            )
        {
            return Some(InstantIntent::Open(name.to_string()));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_english_and_chinese_instant_commands() {
        assert_eq!(
            match_instant("scroll down", Platform::Windows, None, None, 10.0),
            Some(InstantIntent::Scroll { dx: 0, dy: 360, pages: 0.0 })
        );
        assert_eq!(
            match_instant("往下滑", Platform::Windows, None, None, 10.0),
            Some(InstantIntent::Scroll { dx: 0, dy: 360, pages: 0.0 })
        );
        assert_eq!(
            match_instant("open github.com/trending", Platform::Macos, None, None, 10.0),
            Some(InstantIntent::Open("https://github.com/trending".into()))
        );
        // Simple app open stays fast-path, while compound Chinese multi-step tasks go straight to the AI Vision Planner!
        assert_eq!(
            match_instant("打开qq", Platform::Windows, None, None, 10.0),
            Some(InstantIntent::Open("qq".into()))
        );
        assert_eq!(
            match_instant("打开qq的qq邮箱", Platform::Windows, None, None, 10.0),
            None
        );
        assert_eq!(
            match_instant("打开 记事本", Platform::Windows, None, None, 10.0),
            Some(InstantIntent::Open("记事本".into()))
        );
        assert_eq!(
            match_instant("again", Platform::Windows, None, Some((5.0, 0, 360)), 10.0),
            Some(InstantIntent::RepeatScroll { scale: 1.0 })
        );
        // Complex tasks must go to the LLM planner, not instant
        assert_eq!(
            match_instant("open settings and turn on dark mode", Platform::Windows, None, None, 10.0),
            None
        );
    }

    #[test]
    fn browser_only_shortcuts_gated_by_app() {
        assert_eq!(
            match_instant("reload", Platform::Windows, Some("notepad"), None, 0.0),
            None
        );
        assert_eq!(
            match_instant("reload", Platform::Windows, Some("Google Chrome"), None, 0.0),
            Some(InstantIntent::Press(vec!["control".into(), "r".into()]))
        );
        assert_eq!(
            match_instant("浏览器放大。", Platform::Windows, Some("msedge"), None, 0.0),
            Some(InstantIntent::Press(vec!["cmd".into(), "up".into()]))
        );
        assert_eq!(
            match_instant("全屏", Platform::Windows, Some("msedge"), None, 0.0),
            Some(InstantIntent::Press(vec!["cmd".into(), "up".into()]))
        );
        assert_eq!(
            match_instant("返回上一页", Platform::Windows, Some("msedge"), None, 0.0),
            Some(InstantIntent::Press(vec!["option".into(), "left".into()]))
        );
    }
}
