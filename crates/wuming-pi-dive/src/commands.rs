//! Freefall-compatible streaming line-by-line command grammar parser.
//!
//! Each line emitted by the planner model is parsed as soon as its newline arrives,
//! allowing the first action to run while the model is still writing subsequent lines.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::draw::{
    self, clip_rect, parse_style_tokens, DrawShape, MAX_STROKES_PER_TURN, MAX_STROKE_POINTS,
};
use crate::elements::ElementTable;
use crate::keys::{is_modifier, normalize_key, parse_combo};
use crate::links::link_error;

pub const MAX_WAIT_MS: i64 = 10_000;
pub const MIN_COPY_PX: i64 = 8;
pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_POINT_CHARS: usize = 200;
pub const MAX_OPEN_CHARS: usize = 200;
pub const MAX_LABEL_CHARS: usize = 120;
pub const MAX_ACT_LINES: usize = 12;
pub const GRID_MAX: i64 = 1000;

pub const MUTATING_VERBS: &[&str] = &[
    "click", "double", "drag", "scroll", "move", "type", "press", "hold", "release", "el_press",
    "el_named", "el_type", "el_focus", "open", "copy", "point",
];

pub const GUIDE_VERBS: &[&str] = &[
    "answer", "say", "note", "inspect", "look_closer", "look_back", "switch_display", "point_at",
    "box", "highlight", "circle", "ellipse", "arrow", "step", "label", "card", "line", "stroke",
    "pen", "marker", "erase", "clear", "done",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoordinateSpace {
    #[default]
    Pixels,
    Norm1000,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Command {
    pub verb: String,
    pub args: Map<String, Value>,
    pub raw: String,
    pub index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draw: Option<DrawShape>,
}

impl Command {
    pub fn is_mutating(&self) -> bool {
        MUTATING_VERBS.contains(&self.verb.as_str())
    }

    pub fn is_guide_allowed(&self) -> bool {
        GUIDE_VERBS.contains(&self.verb.as_str())
    }

    pub fn int(&self, key: &str) -> i64 {
        self.args.get(key).and_then(Value::as_i64).unwrap_or(0)
    }

    pub fn str_arg(&self, key: &str) -> Option<&str> {
        self.args.get(key).and_then(Value::as_str)
    }

    pub fn keys_arg(&self) -> Vec<String> {
        self.args
            .get("keys")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rejected {
    pub raw: String,
    pub reason: String,
    pub index: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Command(Command),
    Rejected(Rejected),
}

pub fn quote(text: &str) -> String {
    let s = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t");
    format!("\"{s}\"")
}

pub fn unquote(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= 2 && (chars[0] == '"' || chars[0] == '\'') {
        let q = chars[0];
        if *chars.last().unwrap() != q {
            return Err("unterminated quoted string".into());
        }
        let inner = &chars[1..chars.len() - 1];
        let mut out = String::new();
        let mut i = 0;
        while i < inner.len() {
            let c = inner[i];
            if c == '\\' && i + 1 < inner.len() {
                match inner[i + 1] {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    '\\' => out.push('\\'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                i += 2;
                continue;
            }
            out.push(c);
            i += 1;
        }
        return Ok(out);
    }
    if chars.first().is_some_and(|c| *c == '"' || *c == '\'') {
        return Err("unterminated quoted string".into());
    }
    Ok(s.to_string())
}

/// Extract a leading quoted string (if present) and the remaining tail.
fn split_quoted_arg(rest: &str) -> Result<(Option<String>, &str), String> {
    let s = rest.trim_start();
    if s.is_empty() {
        return Ok((None, ""));
    }
    let first = s.chars().next().unwrap();
    if first != '"' && first != '\'' {
        return Ok((None, s));
    }
    let mut escaped = false;
    for (idx, ch) in s.char_indices().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == first {
            let quoted_slice = &s[..=idx];
            let tail = s[idx + ch.len_utf8()..].trim();
            return Ok((Some(unquote(quoted_slice)?), tail));
        }
    }
    Err("unterminated quoted string".into())
}

fn normalize_outer_curly_quotes(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_ascii_quote: Option<char> = None;
    let mut escaped = false;
    for ch in line.chars() {
        if let Some(q) = in_ascii_quote {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_ascii_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                in_ascii_quote = Some(ch);
                out.push(ch);
            }
            '“' | '”' | '„' => out.push('"'),
            '‘' | '’' => out.push('\''),
            other => out.push(other),
        }
    }
    out
}

fn clean_line(line: &str) -> String {
    let normalized = normalize_outer_curly_quotes(line);
    let mut s = normalized.trim();
    // Strip markdown list bullets / numbering / inline backticks
    for prefix in ["- ", "* ", "• ", "> "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start();
        }
    }
    if let Some(dot_idx) = s.find(". ").or_else(|| s.find(") ")) {
        if dot_idx > 0 && dot_idx <= 3 && s[..dot_idx].bytes().all(|b| b.is_ascii_digit()) {
            s = s[dot_idx + 2..].trim_start();
        }
    }
    s = s.trim_matches('`').trim();
    // Convert function-call syntax `click(10, 20)` -> `click 10 20`
    if let Some(open) = s.find('(') {
        let head = &s[..open];
        if !head.is_empty()
            && head.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && s.ends_with(')')
        {
            let inner = &s[open + 1..s.len() - 1];
            return format!("{head} {inner}");
        }
    }
    s.to_string()
}

fn parse_i64(tok: &str) -> Option<i64> {
    let clean = tok.trim().trim_end_matches(',');
    let v = clean.parse::<f64>().ok()?;
    if !v.is_finite() || v < i32::MIN as f64 || v > i32::MAX as f64 {
        return None;
    }
    Some(v.round() as i64)
}

fn scale_coord(val: i64, max: i64, space: CoordinateSpace) -> i64 {
    match space {
        CoordinateSpace::Pixels => val,
        CoordinateSpace::Norm1000 => ((val as f64 / GRID_MAX as f64) * max as f64).round() as i64,
    }
}

fn check_point(x: i64, y: i64, width: i64, height: i64) -> Result<(), String> {
    if width > 0 && height > 0 && (x < 0 || y < 0 || x > width || y > height) {
        return Err(format!("coordinates ({x}, {y}) outside frame {width}x{height}"));
    }
    Ok(())
}

fn parse_element_id(tok: &str) -> Option<u32> {
    tok.strip_prefix('#')?.parse::<u32>().ok().filter(|&n| n >= 1 && n <= 100_000)
}

fn normalize_verb(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "left_click" | "leftclick" | "tap" => "click".into(),
        "doubleclick" | "double_click" | "dblclick" => "double".into(),
        "rightclick" | "right_click" => "click".into(),
        "mouse_move" | "hover" => "move".into(),
        "key" | "hotkey" | "keypress" => "press".into(),
        "sleep" => "wait".into(),
        "wait_screen" | "waitscreen" => "wait_screen".into(),
        "finish" => "done".into(),
        "write" | "type_text" | "typetext" | "input" => "type".into(),
        "open_app" | "openapp" | "launch" => "open".into(),
        "take_note" | "takenote" => "note".into(),
        "zoom" | "crop" => "inspect".into(),
        "lookcloser" => "look_closer".into(),
        "lookback" => "look_back".into(),
        "switch_screen" | "switchdisplay" | "display" => "switch_display".into(),
        other => draw::alias(other).to_string(),
    }
}

/// Return a concise syntax example when a command line was rejected so the model can self-correct on the next turn.
pub fn usage_hint_for_line(raw: &str) -> &'static str {
    let first = raw
        .trim()
        .split(|c: char| c.is_whitespace() || c == '(')
        .next()
        .unwrap_or("");
    match normalize_verb(first).as_str() {
        "click" => "click X Y [left|right|middle] [x2]",
        "double" => "double X Y",
        "move" => "move X Y",
        "drag" => "drag X1 Y1 X2 Y2",
        "scroll" => "scroll X Y DX DY  (DY > 0 scrolls down)",
        "type" => "type \"text\"  or  type #N \"text\"",
        "press" => "press ctrl+l  or  press return  or  press #N  or  press \"Button Name\"  or  press button \"Name\"",
        "hold" => "hold ctrl  or  hold mouse left",
        "release" => "release ctrl  or  release mouse  or  release all",
        "open" => "open \"AppName\"  or  open \"https://...\"",
        "wait" | "wait_screen" => "wait 1000  or  wait screen",
        "inspect" | "look_closer" => "inspect X Y W H  or  look_closer",
        "look_back" => "look_back 1 [2 ...]",
        "switch_display" => "switch_display 2",
        "note" => "note \"short discovery or plan\"",
        "say" => "say \"short message\"",
        "done" => "done \"short summary\"",
        _ => "use one command per line: click X Y | double X Y | type \"text\" | press KEY | scroll X Y 0 360 | open \"App\" | inspect X Y W H | look_closer | look_back ID | switch_display N | wait screen | note \"...\" | done \"...\"",
    }
}

fn split_tokens_preserving_quotes(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for ch in s.chars() {
        if let Some(q) = in_quote {
            cur.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            cur.push(ch);
        } else if ch.is_whitespace() || ch == ',' {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Parse one complete planner command line.
pub fn parse_line(
    raw_line: &str,
    width: i64,
    height: i64,
    space: CoordinateSpace,
    elements: Option<&ElementTable>,
    index: usize,
) -> Option<Parsed> {
    let cleaned = clean_line(raw_line);
    if cleaned.is_empty()
        || cleaned.starts_with("```")
        || cleaned.starts_with("~~~")
        || cleaned.starts_with("//")
        || cleaned.starts_with('#')
    {
        return None;
    }

    let (raw_verb, rest) = match cleaned.find(char::is_whitespace) {
        Some(pos) => (&cleaned[..pos], cleaned[pos..].trim()),
        None => (cleaned.as_str(), ""),
    };
    if !raw_verb
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }

    let is_right_click_alias =
        matches!(raw_verb.to_ascii_lowercase().as_str(), "rightclick" | "right_click");
    let verb = normalize_verb(raw_verb);

    let reject = |reason: String| {
        Some(Parsed::Rejected(Rejected {
            raw: cleaned.clone(),
            reason,
            index,
        }))
    };

    let make = |v: &str, args: Map<String, Value>, draw_shape: Option<DrawShape>| {
        Some(Parsed::Command(Command {
            verb: v.to_string(),
            args,
            raw: cleaned.clone(),
            index,
            source: (cleaned != raw_line.trim()).then(|| raw_line.trim().to_string()),
            draw: draw_shape,
        }))
    };

    match verb.as_str() {
        "move" => {
            let toks = split_tokens_preserving_quotes(rest);
            if toks.len() < 2 {
                return reject("move requires X Y".into());
            }
            let (Some(rx), Some(ry)) = (parse_i64(&toks[0]), parse_i64(&toks[1])) else {
                return reject("invalid move coordinates".into());
            };
            let x = scale_coord(rx, width, space);
            let y = scale_coord(ry, height, space);
            if let Err(e) = check_point(x, y, width, height) {
                return reject(e);
            }
            let mut m = Map::new();
            m.insert("x".into(), json!(x));
            m.insert("y".into(), json!(y));
            make("move", m, None)
        }
        "click" | "double" => {
            let toks = split_tokens_preserving_quotes(rest);
            if toks.len() < 2 {
                return reject(format!("{verb} requires X Y"));
            }
            let (Some(rx), Some(ry)) = (parse_i64(&toks[0]), parse_i64(&toks[1])) else {
                return reject(format!("invalid {verb} coordinates"));
            };
            let x = scale_coord(rx, width, space);
            let y = scale_coord(ry, height, space);
            if let Err(e) = check_point(x, y, width, height) {
                return reject(e);
            }
            let mut button = if is_right_click_alias { "right" } else { "left" };
            let mut count = if verb == "double" { 2i64 } else { 1i64 };
            for t in toks.iter().skip(2) {
                let tl = t.to_ascii_lowercase();
                match tl.as_str() {
                    "left" => button = "left",
                    "right" => button = "right",
                    "middle" => button = "middle",
                    "x1" => count = 1,
                    "x2" => count = 2,
                    "x3" => count = 3,
                    _ => return reject(format!("unknown click option '{t}'")),
                }
            }
            let mut m = Map::new();
            m.insert("x".into(), json!(x));
            m.insert("y".into(), json!(y));
            m.insert("button".into(), json!(button));
            m.insert("count".into(), json!(count));
            make(if verb == "double" { "double" } else { "click" }, m, None)
        }
        "drag" => {
            let toks = split_tokens_preserving_quotes(rest);
            if toks.len() < 4 {
                return reject("drag requires X1 Y1 X2 Y2".into());
            }
            let (Some(rx1), Some(ry1), Some(rx2), Some(ry2)) = (
                parse_i64(&toks[0]),
                parse_i64(&toks[1]),
                parse_i64(&toks[2]),
                parse_i64(&toks[3]),
            ) else {
                return reject("invalid drag coordinates".into());
            };
            let (x1, y1) = (scale_coord(rx1, width, space), scale_coord(ry1, height, space));
            let (x2, y2) = (scale_coord(rx2, width, space), scale_coord(ry2, height, space));
            if let Err(e) = check_point(x1, y1, width, height).and_then(|_| check_point(x2, y2, width, height)) {
                return reject(e);
            }
            let mut m = Map::new();
            m.insert("x1".into(), json!(x1));
            m.insert("y1".into(), json!(y1));
            m.insert("x2".into(), json!(x2));
            m.insert("y2".into(), json!(y2));
            make("drag", m, None)
        }
        "scroll" => {
            let toks = split_tokens_preserving_quotes(rest);
            if toks.len() < 4 {
                return reject("scroll requires X Y DX DY".into());
            }
            let (Some(rx), Some(ry), Some(dx), Some(dy)) = (
                parse_i64(&toks[0]),
                parse_i64(&toks[1]),
                parse_i64(&toks[2]),
                parse_i64(&toks[3]),
            ) else {
                return reject("invalid scroll arguments".into());
            };
            let x = scale_coord(rx, width, space);
            let y = scale_coord(ry, height, space);
            if let Err(e) = check_point(x, y, width, height) {
                return reject(e);
            }
            let mut m = Map::new();
            m.insert("x".into(), json!(x));
            m.insert("y".into(), json!(y));
            m.insert("dx".into(), json!(dx.clamp(-5000, 5000)));
            m.insert("dy".into(), json!(dy.clamp(-5000, 5000)));
            make("scroll", m, None)
        }
        "type" => {
            // Either `type #N "text"` or `type "text"`
            if let Some(stripped) = rest.strip_prefix('#') {
                let Some(sp) = stripped.find(char::is_whitespace) else {
                    return reject("type #N requires quoted text".into());
                };
                let n_str = &stripped[..sp];
                let Ok(n) = n_str.parse::<u32>() else {
                    return reject("invalid element number in type #N".into());
                };
                let text = match unquote(stripped[sp..].trim()) {
                    Ok(t) => t,
                    Err(e) => return reject(e),
                };
                if text.is_empty() || text.chars().count() > MAX_TYPE_CHARS {
                    return reject(format!("typed text must be 1..={MAX_TYPE_CHARS} chars"));
                }
                let mut m = Map::new();
                m.insert("n".into(), json!(n));
                m.insert("text".into(), json!(text));
                if let Some(el) = elements.and_then(|t| t.get(n)) {
                    m.insert("element".into(), serde_json::to_value(el).unwrap_or(Value::Null));
                }
                return make("el_type", m, None);
            }
            let text = match unquote(rest) {
                Ok(t) => t,
                Err(e) => return reject(e),
            };
            if text.is_empty() || text.chars().count() > MAX_TYPE_CHARS {
                return reject(format!("typed text must be 1..={MAX_TYPE_CHARS} chars"));
            }
            let mut m = Map::new();
            m.insert("text".into(), json!(text));
            make("type", m, None)
        }
        "press" => {
            let trimmed = rest.trim();
            if let Some(n) = parse_element_id(trimmed) {
                let mut m = Map::new();
                m.insert("n".into(), json!(n));
                if let Some(el) = elements.and_then(|t| t.get(n)) {
                    m.insert("element".into(), serde_json::to_value(el).unwrap_or(Value::Null));
                }
                return make("el_press", m, None);
            }
            // Freefall `named_press` syntax: `press "Name"` or `press <role> "Name"`
            if trimmed.starts_with('"') || trimmed.starts_with('\'') {
                let name = match unquote(trimmed) {
                    Ok(t) => t.trim().to_string(),
                    Err(e) => return reject(e),
                };
                if name.is_empty() || name.chars().count() > 120 {
                    return reject("press \"Name\" requires 1..=120 chars".into());
                }
                let mut m = Map::new();
                m.insert("name".into(), json!(name));
                return make("el_named", m, None);
            }
            if let Some(sp) = trimmed.find(char::is_whitespace) {
                let maybe_role = &trimmed[..sp];
                let tail = trimmed[sp..].trim();
                if (tail.starts_with('"') || tail.starts_with('\''))
                    && crate::named_press::role_word(maybe_role).is_some()
                {
                    let role = crate::named_press::role_word(maybe_role).unwrap();
                    let name = match unquote(tail) {
                        Ok(t) => t.trim().to_string(),
                        Err(e) => return reject(e),
                    };
                    if name.is_empty() || name.chars().count() > 120 {
                        return reject("press <role> \"Name\" requires 1..=120 chars".into());
                    }
                    let mut m = Map::new();
                    m.insert("name".into(), json!(name));
                    m.insert("role".into(), json!(role));
                    return make("el_named", m, None);
                }
            }
            let keys = match parse_combo(trimmed) {
                Ok(k) => k,
                Err(e) => return reject(e),
            };
            let mut m = Map::new();
            m.insert("keys".into(), json!(keys));
            make("press", m, None)
        }
        "focus" => {
            let Some(n) = parse_element_id(rest.trim()) else {
                return reject("focus requires #N".into());
            };
            let mut m = Map::new();
            m.insert("n".into(), json!(n));
            if let Some(el) = elements.and_then(|t| t.get(n)) {
                m.insert("element".into(), serde_json::to_value(el).unwrap_or(Value::Null));
            }
            make("el_focus", m, None)
        }
        "hold" | "release" => {
            let toks = split_tokens_preserving_quotes(rest);
            if toks.is_empty() {
                return reject(format!("{verb} requires a key or 'mouse'"));
            }
            let first = toks[0].to_ascii_lowercase();
            let mut m = Map::new();
            if first == "mouse" {
                let btn = toks.get(1).map(|s| s.to_ascii_lowercase()).unwrap_or_else(|| "left".into());
                if !matches!(btn.as_str(), "left" | "right" | "middle") {
                    return reject(format!("unknown mouse button '{btn}'"));
                }
                m.insert("key".into(), json!("mouse"));
                m.insert("button".into(), json!(btn));
                return make(&verb, m, None);
            }
            if verb == "release" && first == "all" {
                m.insert("key".into(), json!("all"));
                return make("release", m, None);
            }
            let Some(key) = normalize_key(&first) else {
                return reject(format!("unknown key '{first}'"));
            };
            m.insert("key".into(), json!(key));
            m.insert("modifier".into(), json!(is_modifier(&key)));
            make(&verb, m, None)
        }
        "wait" => {
            let trimmed = rest.trim().to_ascii_lowercase();
            if trimmed.is_empty() || matches!(trimmed.as_str(), "screen" | "for=screen" | "load" | "loading") {
                let mut m = Map::new();
                m.insert("for".into(), json!("screen"));
                return make("wait_screen", m, None);
            }
            let Some(ms) = parse_i64(rest) else {
                return reject("wait requires milliseconds or `wait screen`".into());
            };
            if !(0..=MAX_WAIT_MS).contains(&ms) {
                return reject(format!("wait must be 0..={MAX_WAIT_MS} ms"));
            }
            let mut m = Map::new();
            m.insert("ms".into(), json!(ms));
            make("wait", m, None)
        }
        "wait_screen" => {
            let mut m = Map::new();
            m.insert("for".into(), json!("screen"));
            make("wait_screen", m, None)
        }
        "look_closer" => {
            let toks = split_tokens_preserving_quotes(rest);
            if toks.is_empty() {
                return make("look_closer", Map::new(), None);
            }
            if toks.len() >= 4 {
                if let (Some(rx), Some(ry), Some(rw), Some(rh)) = (
                    parse_i64(&toks[0]),
                    parse_i64(&toks[1]),
                    parse_i64(&toks[2]),
                    parse_i64(&toks[3]),
                ) {
                    let x = scale_coord(rx, width, space);
                    let y = scale_coord(ry, height, space);
                    let w = scale_coord(rw, width, space);
                    let h = scale_coord(rh, height, space);
                    if w > 0 && h > 0 {
                        let mut m = Map::new();
                        m.insert("x".into(), json!(x));
                        m.insert("y".into(), json!(y));
                        m.insert("w".into(), json!(w));
                        m.insert("h".into(), json!(h));
                        return make("inspect", m, None);
                    }
                }
            }
            reject("look_closer takes no args (full-res screenshot) or X Y W H".into())
        }
        "look_back" => {
            let toks = split_tokens_preserving_quotes(rest);
            let pages: Vec<u32> = toks
                .iter()
                .filter_map(|t| t.trim_start_matches('#').parse::<u32>().ok())
                .filter(|&id| id >= 1)
                .take(4)
                .collect();
            if pages.is_empty() {
                return reject("look_back requires one or more page IDs (e.g. `look_back 1 2`)".into());
            }
            let mut m = Map::new();
            m.insert("pages".into(), json!(pages));
            make("look_back", m, None)
        }
        "switch_display" => {
            let toks = split_tokens_preserving_quotes(rest);
            let screen = toks
                .first()
                .and_then(|t| t.trim_start_matches('#').parse::<u32>().ok())
                .filter(|&n| (1..=16).contains(&n));
            let Some(screen) = screen else {
                return reject("switch_display requires display number (e.g. `switch_display 2`)".into());
            };
            let mut m = Map::new();
            m.insert("screen".into(), json!(screen));
            make("switch_display", m, None)
        }
        "inspect" | "copy" => {
            let toks = split_tokens_preserving_quotes(rest);
            if toks.len() < 4 {
                return reject(format!("{verb} requires X Y W H"));
            }
            let (Some(rx), Some(ry), Some(rw), Some(rh)) = (
                parse_i64(&toks[0]),
                parse_i64(&toks[1]),
                parse_i64(&toks[2]),
                parse_i64(&toks[3]),
            ) else {
                return reject(format!("invalid {verb} rectangle"));
            };
            let x = scale_coord(rx, width, space);
            let y = scale_coord(ry, height, space);
            let w = scale_coord(rw, width, space);
            let h = scale_coord(rh, height, space);
            if verb == "copy" && (w < MIN_COPY_PX || h < MIN_COPY_PX) {
                return reject(format!("copy region must be at least {MIN_COPY_PX}x{MIN_COPY_PX}"));
            }
            if w <= 0 || h <= 0 {
                return reject(format!("{verb} width and height must be positive"));
            }
            let mut m = Map::new();
            m.insert("x".into(), json!(x));
            m.insert("y".into(), json!(y));
            m.insert("w".into(), json!(w));
            m.insert("h".into(), json!(h));
            make(&verb, m, None)
        }
        "say" | "done" | "note" => {
            let text = if rest.is_empty() {
                String::new()
            } else {
                match unquote(rest) {
                    Ok(t) => t,
                    Err(e) => return reject(e),
                }
            };
            let mut m = Map::new();
            m.insert("text".into(), json!(text));
            make(&verb, m, None)
        }
        "open" => {
            let target = match unquote(rest) {
                Ok(t) => t.trim().to_string(),
                Err(e) => return reject(e),
            };
            if target.is_empty() || target.chars().count() > MAX_OPEN_CHARS {
                return reject(format!("open target must be 1..={MAX_OPEN_CHARS} chars"));
            }
            if let Some(err) = link_error(&target) {
                return reject(err);
            }
            let mut m = Map::new();
            m.insert("target".into(), json!(target));
            make("open", m, None)
        }
        "task" => {
            let (sub, tail) = match rest.find(char::is_whitespace) {
                Some(p) => (&rest[..p], rest[p..].trim()),
                None => (rest, ""),
            };
            let sub_l = sub.to_ascii_lowercase();
            let mut m = Map::new();
            match sub_l.as_str() {
                "add" => {
                    let text = match unquote(tail) {
                        Ok(t) if !t.trim().is_empty() => t,
                        _ => return reject("task add requires non-empty text".into()),
                    };
                    m.insert("op".into(), json!("add"));
                    m.insert("text".into(), json!(text));
                }
                "activate" | "done" => {
                    let Ok(id) = tail.parse::<u64>() else {
                        return reject(format!("task {sub_l} requires numeric id"));
                    };
                    m.insert("op".into(), json!(sub_l));
                    m.insert("id".into(), json!(id));
                }
                _ => return reject(format!("unknown task subcommand '{sub}'")),
            }
            make("task", m, None)
        }
        "point" => {
            // Either `point "Click Apply"` (pointer lane instruction)
            // OR `point X Y ["label"]` / `point #N ["label"]` (Guide overlay pointer)
            if rest.starts_with('"') || rest.starts_with('\'') {
                let instr = match unquote(rest) {
                    Ok(t) => t,
                    Err(e) => return reject(e),
                };
                if instr.is_empty() || instr.chars().count() > MAX_POINT_CHARS {
                    return reject(format!("point instruction must be 1..={MAX_POINT_CHARS} chars"));
                }
                let mut m = Map::new();
                m.insert("instruction".into(), json!(instr));
                return make("point", m, None);
            }
            let toks = split_tokens_preserving_quotes(rest);
            if toks.is_empty() {
                return reject("point requires X Y, #N, or \"instruction\"".into());
            }
            if let Some(n) = parse_element_id(&toks[0]) {
                let (cx, cy) = match elements.and_then(|t| t.get(n)) {
                    Some(el) => el.center(),
                    None => return reject(format!("unknown element #{n}")),
                };
                let tail_str = rest[toks[0].len()..].trim();
                let (label, opt_tail) = match split_quoted_arg(tail_str) {
                    Ok(v) => v,
                    Err(e) => return reject(e),
                };
                let opt_toks: Vec<&str> = opt_tail.split_whitespace().collect();
                let (style, _) = parse_style_tokens(&opt_toks);
                let shape = DrawShape::Point {
                    x: cx,
                    y: cy,
                    label: label.clone(),
                    style,
                };
                let mut m = Map::new();
                m.insert("x".into(), json!(cx));
                m.insert("y".into(), json!(cy));
                m.insert("n".into(), json!(n));
                if let Some(l) = label {
                    m.insert("label".into(), json!(l));
                }
                return make("point_at", m, Some(shape));
            }
            if toks.len() >= 2 {
                if let (Some(rx), Some(ry)) = (parse_i64(&toks[0]), parse_i64(&toks[1])) {
                    let x = scale_coord(rx, width, space);
                    let y = scale_coord(ry, height, space);
                    if let Err(e) = check_point(x, y, width, height) {
                        return reject(e);
                    }
                    let rest_after_xy = toks[2..].join(" ");
                    let (label, opt_tail) = match split_quoted_arg(&rest_after_xy) {
                        Ok(v) => v,
                        Err(e) => return reject(e),
                    };
                    let opt_toks: Vec<&str> = opt_tail.split_whitespace().collect();
                    let (style, _) = parse_style_tokens(&opt_toks);
                    let shape = DrawShape::Point {
                        x,
                        y,
                        label: label.clone(),
                        style,
                    };
                    let mut m = Map::new();
                    m.insert("x".into(), json!(x));
                    m.insert("y".into(), json!(y));
                    if let Some(l) = label {
                        m.insert("label".into(), json!(l));
                    }
                    return make("point_at", m, Some(shape));
                }
            }
            reject("invalid point command".into())
        }
        // Drawing verbs (Guide & overlay annotations)
        "box" | "highlight" | "ellipse" => {
            let toks = split_tokens_preserving_quotes(rest);
            if toks.is_empty() {
                return reject(format!("{verb} requires X Y W H or #N"));
            }
            let (x, y, w, h, tail_toks) = if let Some(n) = parse_element_id(&toks[0]) {
                let Some(el) = elements.and_then(|t| t.get(n)) else {
                    return reject(format!("unknown element #{n}"));
                };
                (el.x, el.y, el.w, el.h, &toks[1..])
            } else if toks.len() >= 4 {
                let (Some(rx), Some(ry), Some(rw), Some(rh)) = (
                    parse_i64(&toks[0]),
                    parse_i64(&toks[1]),
                    parse_i64(&toks[2]),
                    parse_i64(&toks[3]),
                ) else {
                    return reject(format!("invalid {verb} geometry"));
                };
                (
                    scale_coord(rx, width, space),
                    scale_coord(ry, height, space),
                    scale_coord(rw, width, space),
                    scale_coord(rh, height, space),
                    &toks[4..],
                )
            } else {
                return reject(format!("{verb} requires X Y W H or #N"));
            };
            let (cx, cy, cw, ch) = if width > 0 && height > 0 {
                match clip_rect(x, y, w, h, width, height) {
                    Some(r) => r,
                    None => return reject(format!("{verb} outside frame")),
                }
            } else {
                (x, y, w, h)
            };
            let tail_joined = tail_toks.join(" ");
            let (label, opt_tail) = match split_quoted_arg(&tail_joined) {
                Ok(v) => v,
                Err(e) => return reject(e),
            };
            let opt_refs: Vec<&str> = opt_tail.split_whitespace().collect();
            let (style, _) = parse_style_tokens(&opt_refs);
            let shape = if verb == "ellipse" {
                DrawShape::Ellipse {
                    x: cx,
                    y: cy,
                    w: cw,
                    h: ch,
                    label: label.clone(),
                    style,
                }
            } else {
                DrawShape::Box {
                    x: cx,
                    y: cy,
                    w: cw,
                    h: ch,
                    label: label.clone(),
                    style,
                }
            };
            let mut m = Map::new();
            m.insert("x".into(), json!(cx));
            m.insert("y".into(), json!(cy));
            m.insert("w".into(), json!(cw));
            m.insert("h".into(), json!(ch));
            if let Some(l) = label {
                m.insert("label".into(), json!(l));
            }
            make(&verb, m, Some(shape))
        }
        "circle" => {
            let toks = split_tokens_preserving_quotes(rest);
            let (x, y, r, tail_toks) = if let Some(n) = toks.first().and_then(|t| parse_element_id(t)) {
                let Some(el) = elements.and_then(|t| t.get(n)) else {
                    return reject(format!("unknown element #{n}"));
                };
                let (cx, cy) = el.center();
                let rad = (el.w.max(el.h) / 2).max(16);
                (cx, cy, rad, &toks[1..])
            } else if toks.len() >= 3 {
                let (Some(rx), Some(ry), Some(rr)) =
                    (parse_i64(&toks[0]), parse_i64(&toks[1]), parse_i64(&toks[2]))
                else {
                    return reject("invalid circle arguments".into());
                };
                (
                    scale_coord(rx, width, space),
                    scale_coord(ry, height, space),
                    scale_coord(rr, width.min(height).max(1), space).max(4),
                    &toks[3..],
                )
            } else {
                return reject("circle requires X Y R or #N".into());
            };
            let tail_joined = tail_toks.join(" ");
            let (label, opt_tail) = match split_quoted_arg(&tail_joined) {
                Ok(v) => v,
                Err(e) => return reject(e),
            };
            let opt_refs: Vec<&str> = opt_tail.split_whitespace().collect();
            let (style, _) = parse_style_tokens(&opt_refs);
            let shape = DrawShape::Circle {
                x,
                y,
                r,
                label: label.clone(),
                style,
            };
            let mut m = Map::new();
            m.insert("x".into(), json!(x));
            m.insert("y".into(), json!(y));
            m.insert("r".into(), json!(r));
            make("circle", m, Some(shape))
        }
        "arrow" | "line" => {
            let toks = split_tokens_preserving_quotes(rest);
            let (x1, y1, x2, y2, tail_toks) = if toks.len() >= 4 {
                let (Some(rx1), Some(ry1), Some(rx2), Some(ry2)) = (
                    parse_i64(&toks[0]),
                    parse_i64(&toks[1]),
                    parse_i64(&toks[2]),
                    parse_i64(&toks[3]),
                ) else {
                    return reject(format!("invalid {verb} coordinates"));
                };
                (
                    scale_coord(rx1, width, space),
                    scale_coord(ry1, height, space),
                    scale_coord(rx2, width, space),
                    scale_coord(ry2, height, space),
                    &toks[4..],
                )
            } else if verb == "arrow" && !toks.is_empty() {
                if let Some(n) = parse_element_id(&toks[0]) {
                    let Some(el) = elements.and_then(|t| t.get(n)) else {
                        return reject(format!("unknown element #{n}"));
                    };
                    let (cx, cy) = el.center();
                    ((cx - 80).max(0), (cy - 60).max(0), cx, cy, &toks[1..])
                } else {
                    return reject("arrow requires X1 Y1 X2 Y2 or #N".into());
                }
            } else {
                return reject(format!("{verb} requires X1 Y1 X2 Y2"));
            };
            if x1 == x2 && y1 == y2 {
                return reject(format!("{verb} start and end cannot be the same pixel"));
            }
            let tail_joined = tail_toks.join(" ");
            let (label, opt_tail) = match split_quoted_arg(&tail_joined) {
                Ok(v) => v,
                Err(e) => return reject(e),
            };
            let opt_refs: Vec<&str> = opt_tail.split_whitespace().collect();
            let (style, _) = parse_style_tokens(&opt_refs);
            let shape = if verb == "arrow" {
                DrawShape::Arrow {
                    x1,
                    y1,
                    x2,
                    y2,
                    label: label.clone(),
                    style,
                }
            } else {
                DrawShape::Line {
                    x1,
                    y1,
                    x2,
                    y2,
                    style,
                }
            };
            let mut m = Map::new();
            m.insert("x1".into(), json!(x1));
            m.insert("y1".into(), json!(y1));
            m.insert("x2".into(), json!(x2));
            m.insert("y2".into(), json!(y2));
            make(&verb, m, Some(shape))
        }
        "step" => {
            let toks = split_tokens_preserving_quotes(rest);
            if toks.len() < 2 {
                return reject("step requires K X Y [label] or K #N [label]".into());
            }
            let Some(k) = parse_i64(&toks[0]) else {
                return reject("invalid step number".into());
            };
            let (x, y, tail_toks) = if let Some(n) = parse_element_id(&toks[1]) {
                let Some(el) = elements.and_then(|t| t.get(n)) else {
                    return reject(format!("unknown element #{n}"));
                };
                let (cx, cy) = el.center();
                (cx, cy, &toks[2..])
            } else if toks.len() >= 3 {
                let (Some(rx), Some(ry)) = (parse_i64(&toks[1]), parse_i64(&toks[2])) else {
                    return reject("invalid step coordinates".into());
                };
                (scale_coord(rx, width, space), scale_coord(ry, height, space), &toks[3..])
            } else {
                return reject("step requires K X Y or K #N".into());
            };
            let tail_joined = tail_toks.join(" ");
            let (label, opt_tail) = match split_quoted_arg(&tail_joined) {
                Ok(v) => v,
                Err(e) => return reject(e),
            };
            let opt_refs: Vec<&str> = opt_tail.split_whitespace().collect();
            let (style, _) = parse_style_tokens(&opt_refs);
            let shape = DrawShape::Step {
                number: k,
                x,
                y,
                label: label.clone(),
                style,
            };
            let mut m = Map::new();
            m.insert("k".into(), json!(k));
            m.insert("x".into(), json!(x));
            m.insert("y".into(), json!(y));
            make("step", m, Some(shape))
        }
        "label" | "card" => {
            let toks = split_tokens_preserving_quotes(rest);
            if toks.len() < 2 {
                return reject(format!("{verb} requires X Y \"text\" or #N \"text\""));
            }
            let (x, y, tail_toks) = if let Some(n) = parse_element_id(&toks[0]) {
                let Some(el) = elements.and_then(|t| t.get(n)) else {
                    return reject(format!("unknown element #{n}"));
                };
                let (cx, cy) = el.center();
                (cx, cy, &toks[1..])
            } else if toks.len() >= 3 {
                let (Some(rx), Some(ry)) = (parse_i64(&toks[0]), parse_i64(&toks[1])) else {
                    return reject(format!("invalid {verb} coordinates"));
                };
                (scale_coord(rx, width, space), scale_coord(ry, height, space), &toks[2..])
            } else {
                return reject(format!("{verb} requires X Y \"text\""));
            };
            let tail_joined = tail_toks.join(" ");
            let (text, opt_tail) = match split_quoted_arg(&tail_joined) {
                Ok((Some(t), tail)) => (t, tail),
                Ok((None, _)) => return reject(format!("{verb} requires quoted text")),
                Err(e) => return reject(e),
            };
            let opt_refs: Vec<&str> = opt_tail.split_whitespace().collect();
            let (style, _) = parse_style_tokens(&opt_refs);
            let shape = if verb == "card" {
                DrawShape::Card {
                    x,
                    y,
                    text: text.clone(),
                    style,
                }
            } else {
                DrawShape::Label {
                    x,
                    y,
                    text: text.clone(),
                    style,
                }
            };
            let mut m = Map::new();
            m.insert("x".into(), json!(x));
            m.insert("y".into(), json!(y));
            m.insert("text".into(), json!(text));
            make(&verb, m, Some(shape))
        }
        "stroke" | "pen" | "marker" => {
            let toks = split_tokens_preserving_quotes(rest);
            let mut nums = Vec::new();
            let mut opt_start = toks.len();
            for (i, t) in toks.iter().enumerate() {
                if let Some(v) = parse_i64(t) {
                    nums.push(v);
                } else {
                    opt_start = i;
                    break;
                }
            }
            if nums.len() < 4 || nums.len() % 2 != 0 {
                return reject(format!("{verb} requires at least two coordinate pairs"));
            }
            let mut pts = Vec::new();
            if verb == "stroke" {
                for pair in nums.chunks_exact(2).take(MAX_STROKE_POINTS) {
                    pts.push([
                        scale_coord(pair[0], width, space),
                        scale_coord(pair[1], height, space),
                    ]);
                }
            } else {
                // pen / marker: starting X Y then relative DX DY pairs
                let mut cx = scale_coord(nums[0], width, space);
                let mut cy = scale_coord(nums[1], height, space);
                pts.push([cx, cy]);
                for pair in nums[2..].chunks_exact(2).take(MAX_STROKE_POINTS - 1) {
                    cx += scale_coord(pair[0], width, space);
                    cy += scale_coord(pair[1], height, space);
                    pts.push([cx, cy]);
                }
            }
            let opt_refs: Vec<&str> = toks[opt_start..].iter().map(String::as_str).collect();
            let (style, _) = parse_style_tokens(&opt_refs);
            let shape = DrawShape::Stroke {
                points: pts.clone(),
                marker: verb == "marker",
                style,
            };
            let mut m = Map::new();
            m.insert("points".into(), json!(pts));
            make(&verb, m, Some(shape))
        }
        "answer" => {
            let (x, y, text_part) = if let Some(stripped) = rest.strip_prefix('#') {
                if let Some(sp) = stripped.find(char::is_whitespace) {
                    if let Ok(n) = stripped[..sp].parse::<u32>() {
                        if let Some(el) = elements.and_then(|t| t.get(n)) {
                            let (cx, cy) = el.center();
                            (Some(cx), Some(cy), stripped[sp..].trim())
                        } else {
                            return reject(format!("unknown element #{n}"));
                        }
                    } else {
                        (None, None, rest)
                    }
                } else {
                    (None, None, rest)
                }
            } else {
                (None, None, rest)
            };
            let (text, opt_tail) = match split_quoted_arg(text_part) {
                Ok((Some(t), tail)) => (t, tail),
                Ok((None, s)) if !s.is_empty() => (s.to_string(), ""),
                Ok((None, _)) => return reject("answer requires text".into()),
                Err(e) => return reject(e),
            };
            let opt_refs: Vec<&str> = opt_tail.split_whitespace().collect();
            let (style, _) = parse_style_tokens(&opt_refs);
            let shape = DrawShape::Answer {
                text: text.clone(),
                x,
                y,
                style,
            };
            let mut m = Map::new();
            m.insert("text".into(), json!(text));
            make("answer", m, Some(shape))
        }
        "erase" => {
            let id = rest.trim().trim_start_matches('@');
            if id.is_empty() {
                return reject("erase requires @id".into());
            }
            let shape = DrawShape::Erase { id: id.to_string() };
            let mut m = Map::new();
            m.insert("id".into(), json!(id));
            make("erase", m, Some(shape))
        }
        "clear" => make("clear", Map::new(), Some(DrawShape::Clear)),
        _ => None,
    }
}

const COMMAND_VERBS: &[&str] = &[
    "move",
    "click",
    "double",
    "drag",
    "scroll",
    "type",
    "press",
    "hold",
    "release",
    "focus",
    "wait",
    "wait_screen",
    "waitscreen",
    "inspect",
    "look_closer",
    "lookcloser",
    "look_back",
    "lookback",
    "switch_display",
    "switchdisplay",
    "switch_screen",
    "copy",
    "say",
    "done",
    "note",
    "open",
    "task",
    "point",
    "box",
    "highlight",
    "ellipse",
    "circle",
    "arrow",
    "line",
    "step",
    "label",
    "card",
    "stroke",
    "pen",
    "marker",
    "answer",
    "erase",
    "clear",
    // Aliases handled by normalize_verb
    "left_click",
    "leftclick",
    "tap",
    "doubleclick",
    "double_click",
    "dblclick",
    "rightclick",
    "right_click",
    "mouse_move",
    "hover",
    "key",
    "hotkey",
    "keypress",
    "sleep",
    "finish",
    "write",
    "type_text",
    "typetext",
    "input",
    "open_app",
    "openapp",
    "launch",
    "take_note",
    "takenote",
    "zoom",
    "crop",
];

fn starts_with_command_verb(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    let mut end = 0usize;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    let word = s[..end].to_ascii_lowercase();
    if !COMMAND_VERBS.contains(&word.as_str()) {
        return false;
    }
    let rest = &s[end..];
    if rest.is_empty() {
        return matches!(
            word.as_str(),
            "done" | "clear" | "finish" | "look_closer" | "lookcloser" | "wait_screen" | "waitscreen" | "wait"
        );
    }
    let next = rest.chars().next().unwrap();
    if next == '=' {
        return false;
    }
    next.is_whitespace()
        || matches!(next, '"' | '\'' | '#' | '(')
        || (word == "clear" && starts_with_command_verb(rest))
}

/// Split multiple commands glued onto a single line without newlines (some relays/models
/// occasionally drop `\n` between short lines, e.g. `open "QQ"wait 2000` or `press #2wait 3000`).
/// Never splits text inside quotes, and never modifies non-command prose lines.
pub fn split_glued_commands(raw_line: &str) -> Vec<String> {
    let cleaned = clean_line(raw_line);
    if cleaned.is_empty() || !starts_with_command_verb(&cleaned) {
        return vec![raw_line.to_string()];
    }

    let mut out = Vec::new();
    let mut cur = cleaned.as_str();

    'outer: while !cur.is_empty() {
        cur = cur.trim();
        if cur.is_empty() {
            break;
        }

        // Special case: `press <combo><verb>` / `hold <key><verb>` / `release <key><verb>`
        // Only splits when the whole token fails `parse_combo` AND `<combo>` passes `parse_combo`.
        if let Some(sp) = cur.find(char::is_whitespace) {
            let head_verb = cur[..sp].to_ascii_lowercase();
            if matches!(head_verb.as_str(), "press" | "hold" | "release" | "key" | "hotkey" | "keypress") {
                let after_verb = &cur[sp..];
                let ws_len = after_verb.len() - after_verb.trim_start().len();
                let tok_start = sp + ws_len;
                let tok_rel_end = cur[tok_start..]
                    .find(char::is_whitespace)
                    .unwrap_or(cur.len() - tok_start);
                let tok_end = tok_start + tok_rel_end;
                let tok = &cur[tok_start..tok_end];
                if !tok.is_empty()
                    && !tok.starts_with('#')
                    && !tok.starts_with('"')
                    && !tok.starts_with('\'')
                    && crate::named_press::role_word(tok).is_none()
                    && parse_combo(tok).is_err()
                {
                    for (rel_idx, ch) in tok.char_indices().skip(1) {
                        if ch.is_ascii_alphabetic() {
                            let abs_idx = tok_start + rel_idx;
                            if starts_with_command_verb(&cur[abs_idx..])
                                && parse_combo(&cur[tok_start..abs_idx]).is_ok()
                            {
                                out.push(cur[..abs_idx].trim().to_string());
                                cur = cur[abs_idx..].trim_start();
                                continue 'outer;
                            }
                        }
                    }
                }
            }
        }

        // Special case: `clear<verb>...`
        if cur.len() > 5
            && cur[..5].eq_ignore_ascii_case("clear")
            && cur.as_bytes()[5].is_ascii_alphabetic()
            && starts_with_command_verb(&cur[5..])
        {
            out.push(cur[..5].to_string());
            cur = cur[5..].trim_start();
            continue;
        }

        let mut in_quote: Option<char> = None;
        let mut escaped = false;
        let mut prev_char: Option<char> = None;

        for (idx, ch) in cur.char_indices() {
            if let Some(q) = in_quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    in_quote = None;
                    let after = idx + ch.len_utf8();
                    let tail = &cur[after..];
                    let trimmed_tail = tail.trim_start();
                    if !trimmed_tail.is_empty() && starts_with_command_verb(trimmed_tail) {
                        out.push(cur[..after].trim().to_string());
                        cur = trimmed_tail;
                        continue 'outer;
                    }
                }
                prev_char = Some(ch);
                continue;
            }

            if ch == '"' || ch == '\'' {
                in_quote = Some(ch);
                prev_char = Some(ch);
                continue;
            }

            if ch == ';' {
                let tail = cur[idx + 1..].trim_start();
                if !tail.is_empty() && starts_with_command_verb(tail) {
                    let left = cur[..idx].trim();
                    if !left.is_empty() {
                        out.push(left.to_string());
                    }
                    cur = tail;
                    continue 'outer;
                }
            }

            if prev_char.is_some_and(|p| p.is_ascii_digit())
                && ch.is_ascii_alphabetic()
                && starts_with_command_verb(&cur[idx..])
            {
                let left = cur[..idx].trim();
                if !left.is_empty() {
                    out.push(left.to_string());
                }
                cur = cur[idx..].trim_start();
                continue 'outer;
            }

            prev_char = Some(ch);
        }

        out.push(cur.trim().to_string());
        break;
    }

    if out.is_empty() {
        vec![raw_line.to_string()]
    } else {
        out
    }
}

/// Incremental streaming parser that buffers partial chunks from the LLM, strips
/// `<think>...</think>` blocks, enforces drawing stroke caps, and emits complete commands line by line.
pub struct LineParser {
    buffer: String,
    in_think: bool,
    width: i64,
    height: i64,
    space: CoordinateSpace,
    index: usize,
    strokes_seen: usize,
}

impl LineParser {
    pub fn new(width: i64, height: i64, space: CoordinateSpace) -> Self {
        Self {
            buffer: String::new(),
            in_think: false,
            width,
            height,
            space,
            index: 0,
            strokes_seen: 0,
        }
    }

    pub fn feed(&mut self, chunk: &str, elements: Option<&ElementTable>) -> Vec<Parsed> {
        self.buffer.push_str(chunk);
        let mut out = Vec::new();
        while let Some(nl) = self.buffer.find('\n') {
            let line = self.buffer[..nl].to_string();
            self.buffer.drain(..=nl);
            out.extend(self.process_line(&line, elements));
        }
        out
    }

    pub fn flush(&mut self, elements: Option<&ElementTable>) -> Vec<Parsed> {
        if self.buffer.trim().is_empty() {
            self.buffer.clear();
            return Vec::new();
        }
        let line = std::mem::take(&mut self.buffer);
        self.process_line(&line, elements)
    }

    fn process_line(&mut self, raw_line: &str, elements: Option<&ElementTable>) -> Vec<Parsed> {
        let mut s = raw_line.to_string();
        loop {
            if self.in_think {
                if let Some(end) = s.find("</think>") {
                    s = s[end + "</think>".len()..].to_string();
                    self.in_think = false;
                } else {
                    return Vec::new();
                }
            } else if let Some(start) = s.find("<think>") {
                let before = s[..start].to_string();
                let after = s[start + "<think>".len()..].to_string();
                if let Some(end) = after.find("</think>") {
                    s = format!("{before}{}", &after[end + "</think>".len()..]);
                } else {
                    self.in_think = true;
                    s = before;
                    break;
                }
            } else {
                break;
            }
        }
        let mut results = Vec::new();
        for segment in split_glued_commands(&s) {
            let Some(mut parsed) =
                parse_line(&segment, self.width, self.height, self.space, elements, self.index)
            else {
                continue;
            };
            self.index += 1;
            if let Parsed::Command(ref cmd) = parsed {
                if matches!(cmd.verb.as_str(), "drag" | "stroke" | "pen" | "marker") {
                    self.strokes_seen += 1;
                    if self.strokes_seen > MAX_STROKES_PER_TURN {
                        parsed = Parsed::Rejected(Rejected {
                            raw: cmd.raw.clone(),
                            reason: format!("exceeded {MAX_STROKES_PER_TURN} strokes per turn"),
                            index: cmd.index,
                        });
                    }
                }
            }
            results.push(parsed);
        }
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_lines_and_strips_think_blocks() {
        let mut parser = LineParser::new(1000, 500, CoordinateSpace::Pixels);
        let p1 = parser.feed("<think>planning...\nstill thinking</think>\nclick 100 ", None);
        assert!(p1.is_empty());
        let p2 = parser.feed("200\ntype \"hello\\nworld\"\npress ctrl+t\n", None);
        assert_eq!(p2.len(), 3);
        match &p2[0] {
            Parsed::Command(c) => {
                assert_eq!(c.verb, "click");
                assert_eq!(c.int("x"), 100);
                assert_eq!(c.int("y"), 200);
            }
            _ => panic!("expected click"),
        }
        match &p2[1] {
            Parsed::Command(c) => {
                assert_eq!(c.verb, "type");
                assert_eq!(c.str_arg("text"), Some("hello\nworld"));
            }
            _ => panic!("expected type"),
        }
        match &p2[2] {
            Parsed::Command(c) => {
                assert_eq!(c.verb, "press");
                assert_eq!(c.keys_arg(), vec!["control", "t"]);
            }
            _ => panic!("expected press"),
        }
    }

    #[test]
    fn parses_guide_draw_commands_and_norm1000() {
        let parsed = parse_line(
            "box 100 200 300 400 \"Click here\" @b1 color=blue keep",
            1920,
            1080,
            CoordinateSpace::Norm1000,
            None,
            0,
        )
        .unwrap();
        match parsed {
            Parsed::Command(c) => {
                assert_eq!(c.verb, "box");
                assert_eq!(c.int("x"), 192);
                assert_eq!(c.int("y"), 216);
                assert!(matches!(c.draw, Some(DrawShape::Box { .. })));
            }
            _ => panic!("expected box"),
        }
    }

    #[test]
    fn rejects_forbidden_open_schemes() {
        let parsed = parse_line("open \"file:///etc/passwd\"", 1000, 1000, CoordinateSpace::Pixels, None, 0).unwrap();
        assert!(matches!(parsed, Parsed::Rejected(_)));
    }

    #[test]
    fn splits_glued_commands_without_breaking_quotes_or_styles() {
        let mut parser = LineParser::new(1920, 1080, CoordinateSpace::Pixels);
        let p1 = parser.feed("open \"QQ\"wait 2000\n", None);
        assert_eq!(p1.len(), 2);
        assert!(matches!(&p1[0], Parsed::Command(c) if c.verb == "open" && c.str_arg("target") == Some("QQ")));
        assert!(matches!(&p1[1], Parsed::Command(c) if c.verb == "wait" && c.int("ms") == 2000));

        let p2 = parser.feed("press #2wait 3000\n", None);
        assert_eq!(p2.len(), 2);
        assert!(matches!(&p2[0], Parsed::Command(c) if c.verb == "el_press" && c.int("n") == 2));
        assert!(matches!(&p2[1], Parsed::Command(c) if c.verb == "wait" && c.int("ms") == 3000));

        let p3 = parser.feed("say \"你好，请 wait 2000 然后 open QQ\"done \"已回复\"\n", None);
        assert_eq!(p3.len(), 2);
        assert!(matches!(&p3[0], Parsed::Command(c) if c.verb == "say" && c.str_arg("text") == Some("你好，请 wait 2000 然后 open QQ")));
        assert!(matches!(&p3[1], Parsed::Command(c) if c.verb == "done" && c.str_arg("text") == Some("已回复")));

        let p4 = parser.feed("press ctrl+ltype \"https://mail.qq.com\"press returnwait 1500\n", None);
        assert_eq!(p4.len(), 4);
        assert!(matches!(&p4[0], Parsed::Command(c) if c.verb == "press"));
        assert!(matches!(&p4[1], Parsed::Command(c) if c.verb == "type" && c.str_arg("text") == Some("https://mail.qq.com")));
        assert!(matches!(&p4[2], Parsed::Command(c) if c.verb == "press"));
        assert!(matches!(&p4[3], Parsed::Command(c) if c.verb == "wait" && c.int("ms") == 1500));

        // Ensure styled draw command is NEVER wrongly split
        let p5 = parser.feed("box 100 200 300 400 \"Click here\" @b1 color=blue keep\n", None);
        assert_eq!(p5.len(), 1);
        assert!(matches!(&p5[0], Parsed::Command(c) if c.verb == "box"));

        // Ensure Chinese curly quotes inside ASCII quotes are preserved without truncation
        let p6 = parser.feed(
            "answer \"打开记事本：点击左下角“开始”菜单，搜索“记事本”。\"\nstep 1 20 882 \"打开“开始”菜单\"\n",
            None,
        );
        assert_eq!(p6.len(), 2);
        assert!(matches!(
            &p6[0],
            Parsed::Command(c) if c.verb == "answer" && c.str_arg("text") == Some("打开记事本：点击左下角“开始”菜单，搜索“记事本”。")
        ));
        assert!(matches!(
            &p6[1],
            Parsed::Command(c) if c.verb == "step" && matches!(&c.draw, Some(DrawShape::Step { label: Some(l), .. }) if l == "打开“开始”菜单")
        ));
    }

    #[test]
    fn move_is_mutating_for_freshness_guard() {
        let Parsed::Command(cmd) = parse_line(
            "move 100 200",
            1280,
            720,
            CoordinateSpace::Pixels,
            None,
            0,
        )
        .unwrap() else {
            panic!("expected move command");
        };
        assert!(cmd.is_mutating());
        assert_eq!(cmd.verb, "move");
        assert_eq!(cmd.int("x"), 100);
        assert_eq!(cmd.int("y"), 200);
    }

    #[test]
    fn parses_new_long_task_commands_aliases_and_usage_hints() {
        let mut p = LineParser::new(1920, 1080, CoordinateSpace::Pixels);
        let batch = p.feed(
            "look_closer\nlook_closer 100 200 300 180\nlook_back 1 #3\nswitch_display 2\nwait screen\nleft_click 400 300\ntype_text \"你好世界\"\nopen_app \"记事本\"\ntake_note \"第一家 299 元\"\n",
            None,
        );
        assert_eq!(batch.len(), 9);
        assert!(matches!(&batch[0], Parsed::Command(c) if c.verb == "look_closer"));
        assert!(matches!(&batch[1], Parsed::Command(c) if c.verb == "inspect" && c.int("x") == 100 && c.int("w") == 300));
        assert!(matches!(&batch[2], Parsed::Command(c) if c.verb == "look_back"));
        assert!(matches!(&batch[3], Parsed::Command(c) if c.verb == "switch_display" && c.int("screen") == 2));
        assert!(matches!(&batch[4], Parsed::Command(c) if c.verb == "wait_screen"));
        assert!(matches!(&batch[5], Parsed::Command(c) if c.verb == "click" && c.int("x") == 400));
        assert!(matches!(&batch[6], Parsed::Command(c) if c.verb == "type" && c.str_arg("text") == Some("你好世界")));
        assert!(matches!(&batch[7], Parsed::Command(c) if c.verb == "open" && c.str_arg("target") == Some("记事本")));
        assert!(matches!(&batch[8], Parsed::Command(c) if c.verb == "note" && c.str_arg("text") == Some("第一家 299 元")));
        assert!(usage_hint_for_line("click only_one_arg").contains("click X Y"));
        assert!(usage_hint_for_line("look_back").contains("look_back"));
    }
}
