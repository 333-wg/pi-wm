//! Instant local command matcher: executes common navigation/scroll/open/click/type
//! requests in <1ms without calling any LLM or requiring an API key.
//!
//! Supports Freefall's English/Spanish grammar PLUS Chinese natural commands so users
//! can say "往下滚", "下一页", "放大", "下一个标签页", "打开 记事本", "再来一次", etc.

use std::sync::OnceLock;
use regex::Regex;

use crate::commands::{quote, MAX_OPEN_CHARS, MAX_TYPE_CHARS};
use crate::elements::ElementTable;
use crate::keys::parse_combo;
use crate::links::instant_link;
use crate::named_press::instant_named_control;
use crate::open_sites::site_for;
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
    Open { target: String, switch: bool },
    Scroll { dx: i64, dy: i64, pages: f64 },
    Press(Vec<String>),
    Click { button: String, count: i64 },
    Type(String),
    RepeatScroll { scale: f64 },
    /// Instant 1ms press of a uniquely matched accessible control by name (`press Save`, `点击 确认`).
    Element { element: u32, name: String },
}

/// Map global desktop pointer coordinates `(gx, gy)` into frame pixels using `frame_region`
/// `[origin_x, origin_y, width_pt, height_pt]` and `[frame_w, frame_h]` (Freefall `pointer_in_frame` parity).
/// Returns `None` when the pointer is outside the captured frame.
pub fn pointer_in_frame(
    gx: f64,
    gy: f64,
    region: [f64; 4],
    frame_size: [u32; 2],
) -> Option<(i64, i64)> {
    let [ox, oy, w_pt, h_pt] = region;
    if !(gx.is_finite()
        && gy.is_finite()
        && ox.is_finite()
        && oy.is_finite()
        && w_pt > 0.0
        && h_pt > 0.0
        && frame_size[0] > 0
        && frame_size[1] > 0)
    {
        return None;
    }
    let lx = gx - ox;
    let ly = gy - oy;
    if lx < 0.0 || ly < 0.0 || lx >= w_pt || ly >= h_pt {
        return None;
    }
    let px = ((lx / w_pt) * frame_size[0] as f64).floor() as i64;
    let py = ((ly / h_pt) * frame_size[1] as f64).floor() as i64;
    Some((
        px.clamp(0, frame_size[0].saturating_sub(1) as i64),
        py.clamp(0, frame_size[1].saturating_sub(1) as i64),
    ))
}

impl InstantIntent {
    /// Convert matched instant intent into standard Pi-Dive command line(s)
    /// that still pass through the exact same SafetyGate and execution mode.
    pub fn to_command_line(
        &self,
        pointer: Option<(i64, i64)>,
        frame_width: i64,
        frame_height: i64,
        last_scroll: Option<(f64, i64, i64)>,
        now_s: f64,
    ) -> Option<String> {
        let (px, py) = pointer.unwrap_or((frame_width.max(2) / 2, frame_height.max(2) / 2));
        match self {
            InstantIntent::Open { target, .. } => Some(format!("open {}", quote(target))),
            InstantIntent::Element { element, .. } => {
                if *element >= 1 {
                    Some(format!("press #{element}"))
                } else {
                    None
                }
            }
            InstantIntent::Scroll { dx, dy, pages } => {
                let final_dy = if pages.abs() > f64::EPSILON {
                    let h = frame_height.max(600) as f64;
                    let raw = (pages * h * PAGE_FRACTION).round() as i64;
                    if raw.abs() < NOTCH_PX {
                        pages.signum() as i64 * NOTCH_PX
                    } else {
                        raw
                    }
                } else {
                    *dy
                };
                Some(format!("scroll {px} {py} {dx} {final_dy}"))
            }
            InstantIntent::Press(keys) => Some(format!("press {}", keys.join("+"))),
            InstantIntent::Click { button, count } => {
                let (cx, cy) = pointer?;
                if *count == 2 && button == "left" {
                    Some(format!("double {cx} {cy}"))
                } else if button == "left" && *count == 1 {
                    Some(format!("click {cx} {cy}"))
                } else {
                    Some(format!("click {cx} {cy} {button} x{count}"))
                }
            }
            InstantIntent::Type(text) => Some(format!("type {}", quote(text))),
            InstantIntent::RepeatScroll { scale } => {
                let (ts, ldx, ldy) = last_scroll?;
                if now_s - ts > REPEAT_WINDOW_S {
                    return None;
                }
                let scaled = |v: i64| -> i64 {
                    if v == 0 {
                        0
                    } else {
                        let mag = ((v.abs() as f64) * scale).round().max(40.0) as i64;
                        v.signum() * mag
                    }
                };
                let ndx = scaled(ldx);
                let ndy = scaled(ldy);
                if ndx == 0 && ndy == 0 {
                    return None;
                }
                Some(format!("scroll {px} {py} {ndx} {ndy}"))
            }
        }
    }
}

/// Extract a button/control name from `"press <Name>"`, `"click <Name>"`, `"点击 <按钮>"`, or `None`.
/// Matches Freefall's `instant.button_name()` semantics (keys/chords and pointer-only words return `None`).
pub fn button_name(raw_text: &str) -> Option<String> {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.chars().count() > 240 {
        return None;
    }
    let request = polite_prefix_re()
        .replace(trimmed, "")
        .trim()
        .trim_end_matches(|c| matches!(c, '。' | '！' | '.' | '!'))
        .to_string();
    let request = request
        .strip_suffix(" please")
        .unwrap_or(&request)
        .trim()
        .to_string();
    let low_start = request.to_ascii_lowercase();
    let rest = if low_start.starts_with("press ") {
        request[6..].trim()
    } else if low_start.starts_with("click ") {
        request[6..].trim()
    } else if let Some(r) = request.strip_prefix("点击") {
        r.trim()
    } else if let Some(r) = request.strip_prefix("点一下") {
        r.trim()
    } else if let Some(r) = request.strip_prefix("按一下") {
        r.trim()
    } else {
        return None;
    };
    if rest.is_empty() {
        return None;
    }
    let name = if let Some(q) = strip_quotes(rest) {
        q.trim().to_string()
    } else {
        let mut s = rest.to_string();
        for p in ["on the ", "on ", "the "] {
            if s.to_ascii_lowercase().starts_with(p) {
                s = s[p.len()..].trim().to_string();
                break;
            }
        }
        if s.to_ascii_lowercase().ends_with(" button") {
            s = s[..s.len() - " button".len()].trim().to_string();
        }
        if let Some(zh) = s.strip_suffix("按钮") {
            s = zh.trim().to_string();
        }
        s
    };
    let collapsed = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty()
        || collapsed.chars().count() > 60
        || collapsed.split_whitespace().count() > 6
        || collapsed.contains(['"', '“', '”', '«', '»'])
    {
        return None;
    }
    let low = collapsed.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "here" | "there" | "it" | "that" | "this" | "them" | "on" | "me" | "again" | "twice"
            | "这里" | "那里" | "这个" | "那个" | "一下"
    ) {
        return None;
    }
    // Keys and chords stay keyboard presses, never button names
    let chord_check = |s: &str| {
        let c = s
            .trim()
            .to_ascii_lowercase();
        let c = c.strip_prefix("the ").unwrap_or(&c);
        let c = c
            .strip_suffix(" key")
            .or_else(|| c.strip_suffix(" keys"))
            .unwrap_or(c)
            .trim();
        let parts: Vec<&str> = c.split(|ch: char| ch.is_whitespace() || ch == '+').filter(|x| !x.is_empty()).collect();
        !parts.is_empty() && parts.len() <= 5 && parse_combo(&parts.join("+")).is_ok()
    };
    if chord_check(rest) || chord_check(&collapsed) {
        return None;
    }
    Some(collapsed)
}

/// Match an instant named-control press against the live accessibility table (`press Save`, `点击 确认`).
pub fn match_instant_named(raw_text: &str, table: Option<&ElementTable>) -> Option<InstantIntent> {
    let name = button_name(raw_text)?;
    let n = instant_named_control(table, &name)?;
    Some(InstantIntent::Element { element: n, name })
}

/// Curated website fallback when an instant `open <name>` finds no local app or folder.
pub fn fallback_site_for_open(name: &str) -> Option<&'static str> {
    site_for(name)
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
                return Some(InstantIntent::Open {
                    target: url,
                    switch: false,
                });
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
        "new tab" | "open new tab" | "open a new tab" | "nueva pestaña" | "abrir nueva pestaña" => {
            return is_browser(app).then(|| InstantIntent::Press(vec![mod_key.into(), "t".into()]));
        }
        "buscar en esta página" | "buscar en la página" | "abre la barra de búsqueda" => {
            return is_browser(app).then(|| InstantIntent::Press(vec![mod_key.into(), "f".into()]));
        }
        "atrás" | "ir atrás" | "volver atrás" | "volver" | "regresar" => {
            return is_browser(app).then(|| {
                InstantIntent::Press(if mac {
                    vec!["cmd".into(), "[".into()]
                } else {
                    vec!["option".into(), "left".into()]
                })
            });
        }
        "adelante" | "ir adelante" | "avanzar" => {
            return is_browser(app).then(|| {
                InstantIntent::Press(if mac {
                    vec!["cmd".into(), "]".into()]
                } else {
                    vec!["option".into(), "right".into()]
                })
            });
        }
        "recargar" | "recargar la página" | "actualizar" | "actualizar la página" => {
            return is_browser(app).then(|| InstantIntent::Press(vec![mod_key.into(), "r".into()]));
        }
        _ => {}
    }

    // 3b. `switch to <App>` / `切换到 <App>` / `切到 <App>` (Freefall `instant._SWITCH` parity)
    if let Some(rest) = clean
        .strip_prefix("switch to ")
        .or_else(|| clean.strip_prefix("Switch to "))
        .or_else(|| clean.strip_prefix("切换到"))
        .or_else(|| clean.strip_prefix("切到"))
    {
        let name = rest
            .trim()
            .trim_start_matches("the ")
            .trim_start_matches("my ")
            .trim_end_matches(" app")
            .trim_end_matches(" application")
            .trim();
        let lower_name = name.to_ascii_lowercase();
        const NOT_AN_APP: &[&str] = &[
            "tab", "tabs", "window", "windows", "mode", "theme", "view", "account", "profile",
            "desktop", "space", "screen", "page", "list", "grid", "column", "columns", "one",
            "other", "next", "previous", "last", "first", "incognito", "fullscreen", "full",
            "split", "dark", "light", "english", "language", "keyboard", "layout", "drive",
            "background", "guide", "private", "dry-run", "it", "this", "that", "them", "him",
            "her", "深色模式", "浅色模式", "英文", "中文", "标签页", "下个标签页", "上个标签页",
            "驾驶模式", "后台模式", "向导模式",
        ];
        if !name.is_empty()
            && !name.contains(['.', '/'])
            && name.chars().count() <= 48
            && name.split_whitespace().count() <= 4
            && !tasky_re().is_match(name)
            && !lower_name
                .split_whitespace()
                .any(|w| NOT_AN_APP.contains(&w))
            && !NOT_AN_APP.contains(&lower_name.as_str())
        {
            return Some(InstantIntent::Open {
                target: name.to_string(),
                switch: true,
            });
        }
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
        let exact_known_zh_app = matches!(
            name,
            "设置"
                | "系统设置"
                | "蓝牙设置"
                | "网络设置"
                | "声音设置"
                | "显示设置"
                | "应用设置"
                | "主题设置"
                | "个性化"
                | "安全中心"
                | "windows安全中心"
                | "Windows安全中心"
                | "Windows 安全中心"
                | "防火墙"
                | "任务管理器"
                | "文件资源管理器"
                | "资源管理器"
                | "截图工具"
                | "记事本"
                | "计算器"
                | "画图"
        );
        let is_compound_zh = !exact_known_zh_app
            && (name.chars().filter(|c| ('\u{4E00}'..='\u{9FFF}').contains(c)).count() > 8
                || [
                    "的", "里", "中", "并", "然后", "再", "搜索", "搜一下", "查找", "发送", "发给",
                    "点击", "登录", "下载", "播放", "看看", "帮我", "给我", "里面", "更换", "切换",
                    "修改", "调整", "设置", "查看", "关闭", "退出", "删除", "新建", "创建", "添加",
                    "选择", "开启", "禁用", "界面", "页面", "菜单", "按钮", "选项", "模型", "语音",
                    "声音", "窗口", "标签",
                ]
                .iter()
                .any(|kw| name.contains(kw)));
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
            return Some(InstantIntent::Open {
                target: name.to_string(),
                switch: false,
            });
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
            Some(InstantIntent::Open {
                target: "https://github.com/trending".into(),
                switch: false,
            })
        );
        // Simple app open stays fast-path, while compound Chinese multi-step tasks go straight to the AI Vision Planner!
        assert_eq!(
            match_instant("打开qq", Platform::Windows, None, None, 10.0),
            Some(InstantIntent::Open {
                target: "qq".into(),
                switch: false,
            })
        );
        assert_eq!(
            match_instant("打开qq的qq邮箱", Platform::Windows, None, None, 10.0),
            None
        );
        assert_eq!(
            match_instant("打开设置界面更换语音模型", Platform::Windows, None, None, 10.0),
            None
        );
        assert_eq!(
            match_instant("打开设置", Platform::Windows, None, None, 10.0),
            Some(InstantIntent::Open {
                target: "设置".into(),
                switch: false,
            })
        );
        assert_eq!(
            match_instant("打开 记事本", Platform::Windows, None, None, 10.0),
            Some(InstantIntent::Open {
                target: "记事本".into(),
                switch: false,
            })
        );
        assert_eq!(
            match_instant("switch to Chrome", Platform::Windows, None, None, 10.0),
            Some(InstantIntent::Open {
                target: "Chrome".into(),
                switch: true,
            })
        );
        assert_eq!(
            match_instant("switch to dark mode", Platform::Windows, None, None, 10.0),
            None
        );
        // Pointer mapping across HiDPI scale
        assert_eq!(
            pointer_in_frame(1280.0, 800.0, [0.0, 0.0, 2560.0, 1600.0], [1280, 800]),
            Some((640, 400))
        );
        assert_eq!(
            pointer_in_frame(3000.0, 800.0, [0.0, 0.0, 2560.0, 1600.0], [1280, 800]),
            None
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
