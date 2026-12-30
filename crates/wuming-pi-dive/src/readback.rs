//! Per-step Act-Then-Read-Back verification — 1:1 Rust port of Freefall's `brain/readback.py`.
//!
//! After each acting command line executes, reads the app's accessibility state to verify
//! that the line actually took effect BEFORE the next command in the same turn runs:
//! - `type` / `type #N`: confirms typed text landed in the field (detects missing text and
//!   doubled single-line text like `"CoffeeCoffee"`); NEVER reads password fields.
//! - `checkbox` / `switch` / `radio` toggle press: checks if state flipped and reports the new
//!   state (`"... is now on/off"`) so the planner never double-clicks and undoes it.
//! - Label-swapping buttons (`Play`/`Pause`, `Mute`/`Unmute`, `播放`/`暂停`, `静音`/`取消静音`):
//!   detects label change at the same coordinates and reports the new label.
//! - Arrow keys on a slider/stepper/spinner: checks that numeric value actually moved.
//! - Click / press / shortcut: checks that UIA signature, focus, or screen pixels changed;
//!   when nothing changed, stops the remaining lines of the turn with actionable feedback.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use regex::Regex;

use crate::commands::Command;
use crate::elements::ElementTable;
use crate::protocol::AxElement;

pub const READBACK_WAIT_MS: u64 = 800;
pub const FIRST_READ_MS: u64 = 220;
pub const POLL_MS: u64 = 100;
pub const HOLDS_CHARS: usize = 80;
pub const PLACE_PX: i64 = 6;

const TEXT_ROLES: &[&str] = &[
    "AXTextField",
    "AXTextArea",
    "AXSearchField",
    "AXComboBox",
    "field",
    "text",
    "entry",
    "edit",
    "combobox",
];
const VALUE_ROLES: &[&str] = &[
    "AXSlider",
    "AXIncrementor",
    "AXStepper",
    "AXValueIndicator",
    "AXDateTimeArea",
    "AXDateField",
    "AXTimeField",
    "slider",
    "spinbutton",
    "spin button",
];
const ARROWS: &[&str] = &[
    "up", "down", "left", "right", "pageup", "pagedown", "home", "end",
];
const MODIFIERS: &[&str] = &[
    "cmd", "command", "ctrl", "control", "alt", "option", "shift", "fn", "win", "super", "meta",
];
const PRESS_KEYS: &[&str] = &["return", "enter", "space"];
const QUIET_CHORD_KEYS: &[&str] = &["c", "a"];
const TOGGLE_KEYS: &[&str] = &["checkbox", "radiobutton", "switch"];
const SELECT_KEYS: &[&str] = &["radiobutton", "tab"];
const SINGLE_LINE_KEYS: &[&str] = &["textfield", "searchfield", "combobox", "field"];
const LABEL_TOGGLES: &[&str] = &[
    "play", "pause", "mute", "unmute", "resume", "播放", "暂停", "静音", "取消静音",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadbackStatus {
    Ok,
    Failed,
    Unread,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadbackKind {
    Text,
    Change,
    Value,
    Secure,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadbackResult {
    pub status: ReadbackStatus,
    pub kind: ReadbackKind,
    pub note: String,
    pub feedback: String,
}

impl ReadbackResult {
    pub fn failed(&self) -> bool {
        self.status == ReadbackStatus::Failed
    }

    pub fn ok(kind: ReadbackKind) -> Self {
        Self {
            status: ReadbackStatus::Ok,
            kind,
            note: String::new(),
            feedback: String::new(),
        }
    }

    pub fn unread(kind: ReadbackKind) -> Self {
        Self {
            status: ReadbackStatus::Unread,
            kind,
            note: String::new(),
            feedback: String::new(),
        }
    }
}

/// Canonical role key matching Freefall's `readback.role_key`.
pub fn role_key(role: &str) -> String {
    let r = role.strip_prefix("AX").unwrap_or(role);
    let compact: String = r
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-'))
        .collect::<String>()
        .to_ascii_lowercase();
    match compact.as_str() {
        "radio" => "radiobutton".into(),
        "togglebutton" => "checkbox".into(),
        "securetextfield" | "password" => "textfield".into(),
        "tabbutton" | "tabitem" => "tab".into(),
        other => other.to_string(),
    }
}

/// Which read-back check a command gets (`None` for waits, copy/select-all chords, `open`, etc.).
pub fn kind_of(cmd: &Command, focus: Option<&AxElement>) -> Option<ReadbackKind> {
    match cmd.verb.as_str() {
        "type" | "el_type" => Some(ReadbackKind::Text),
        "click" | "double" => {
            let btn = cmd.str_arg("button").unwrap_or("left");
            (cmd.args.contains_key("x") && btn == "left").then_some(ReadbackKind::Change)
        }
        "el_press" | "el_named" => Some(ReadbackKind::Change),
        "press" => {
            let keys: BTreeSet<String> = cmd
                .keys_arg()
                .into_iter()
                .map(|k| k.to_ascii_lowercase())
                .collect();
            let plain: Vec<&str> = keys
                .iter()
                .map(String::as_str)
                .filter(|k| !MODIFIERS.contains(k))
                .collect();
            if plain.is_empty() {
                return None;
            }
            if plain.iter().all(|k| ARROWS.contains(k)) {
                let is_val = focus.is_some_and(|f| VALUE_ROLES.contains(&f.role.as_str()));
                return is_val.then_some(ReadbackKind::Value);
            }
            let has_mod = keys.iter().any(|k| MODIFIERS.contains(&k.as_str()));
            if has_mod {
                let has_non_shift_mod = keys
                    .iter()
                    .any(|k| MODIFIERS.contains(&k.as_str()) && k != "shift");
                if !has_non_shift_mod {
                    return None;
                }
                return if plain.iter().all(|k| QUIET_CHORD_KEYS.contains(k)) {
                    None
                } else {
                    Some(ReadbackKind::Change)
                };
            }
            if plain.iter().all(|k| PRESS_KEYS.contains(k)) {
                let in_text = focus.is_some_and(|f| TEXT_ROLES.contains(&f.role.as_str()));
                if in_text && plain.contains(&"space") {
                    return None;
                }
                return Some(ReadbackKind::Change);
            }
            None
        }
        _ => None,
    }
}

fn norm(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{00AD}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
            )
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_snippet(s: &str) -> String {
    let clean = norm(s);
    if clean.is_empty() {
        return "nothing".into();
    }
    let clipped: String = if clean.chars().count() > HOLDS_CHARS {
        let mut t: String = clean.chars().take(HOLDS_CHARS - 1).collect();
        t.push('…');
        t
    } else {
        clean
    };
    format!("\"{}\"", clipped.replace('"', "'"))
}

fn describe_el(el: &AxElement) -> String {
    let r = el.role.strip_prefix("AX").unwrap_or(&el.role).to_ascii_lowercase();
    let role = if r.is_empty() { "field" } else { r.as_str() };
    if let Some(name) = el.display_name() {
        let clip: String = name.chars().take(60).collect();
        format!("{role} \"{clip}\"")
    } else {
        role.to_string()
    }
}

pub fn leaves_field(text: &str) -> bool {
    text.chars().any(|c| c.is_control())
}

/// Element-table comparable signature (password fields never expose values).
pub fn table_signature(table: &ElementTable) -> Vec<(String, String, String, String, bool)> {
    table
        .elements
        .values()
        .map(|el| {
            let role = norm(&el.role);
            let name = norm(el.display_name().unwrap_or(""));
            let layer = el.transient.clone().unwrap_or_default();
            if el.is_password() {
                (role, name, String::new(), layer, true)
            } else {
                let val = norm(el.value.as_deref().unwrap_or(""));
                (role, name, val, layer, el.enabled != Some(false))
            }
        })
        .collect()
}

/// Find the element in a fresh table corresponding to `target` (same role and name, nearest old position).
pub fn find_matching<'a>(table: &'a ElementTable, target: &AxElement) -> Option<&'a AxElement> {
    let want_role = role_key(&target.role);
    if want_role.is_empty() {
        return None;
    }
    let want_name = norm(target.display_name().unwrap_or(""));
    let same: Vec<&AxElement> = table
        .elements
        .values()
        .filter(|e| role_key(&e.role) == want_role && norm(e.display_name().unwrap_or("")) == want_name)
        .collect();
    if same.is_empty() {
        return None;
    }
    if same.len() == 1 {
        return Some(same[0]);
    }
    same.into_iter()
        .min_by_key(|e| (e.x - target.x).abs() + (e.y - target.y).abs())
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9_]{3,}|[\u{4e00}-\u{9fff}]+").unwrap())
}

/// True when `value` contains `text` (case/spacing folded, tolerating minor autocorrect on 4/5 words).
/// Returns `None` when judgment is inconclusive (control-only or tiny uncheckable punctuation).
pub fn holds_text(value: &str, text: &str) -> Option<bool> {
    let parts: Vec<String> = text
        .split(|c: char| c.is_control())
        .map(norm)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let have = norm(value).to_lowercase();
    for part in parts {
        let p = part.to_lowercase();
        if have.contains(&p) {
            continue;
        }
        let words: Vec<&str> = word_re().find_iter(&p).map(|m| m.as_str()).collect();
        if words.is_empty() {
            return None;
        }
        let found = words.iter().filter(|w| have.contains(**w)).count();
        if found * 5 < words.len() * 4 {
            return Some(false);
        }
    }
    Some(true)
}

fn is_doubled(value: &str, text: &str) -> bool {
    let compact = |s: &str| -> String {
        norm(s)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_lowercase()
    };
    let t = compact(text);
    let v = compact(value);
    if t.chars().count() < 3 || v.len() < 2 * t.len() || t.is_empty() {
        return false;
    }
    let repeats = v.len() / t.len();
    repeats >= 2 && v == t.repeat(repeats)
}

fn on_off(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" => "on".into(),
        "0" | "false" | "off" => "off".into(),
        other => quote_snippet(other),
    }
}

/// Judge a typing line (`type` / `type #N`) against before/after field elements.
pub fn judge_text(
    line: &str,
    text: &str,
    field_before: Option<&AxElement>,
    field_after: Option<&AxElement>,
    secure: bool,
    quote_value: bool,
) -> ReadbackResult {
    if secure
        || field_after.is_some_and(|e| e.is_password())
        || field_before.is_some_and(|e| e.is_password())
    {
        return ReadbackResult {
            status: ReadbackStatus::Ok,
            kind: ReadbackKind::Secure,
            note: "typed into a secure field, not read back".into(),
            feedback: String::new(),
        };
    }
    if leaves_field(text) {
        return ReadbackResult::unread(ReadbackKind::Text);
    }
    let Some(after) = field_after else {
        return ReadbackResult::unread(ReadbackKind::Text);
    };
    let Some(val) = after.value.as_deref() else {
        return ReadbackResult::unread(ReadbackKind::Text);
    };
    let mut ok = holds_text(val, text);
    let mut doubled = false;
    if ok == Some(true)
        && SINGLE_LINE_KEYS.contains(&role_key(&after.role).as_str())
        && is_doubled(val, text)
    {
        ok = Some(false);
        doubled = true;
    }
    match ok {
        Some(true) => ReadbackResult::ok(ReadbackKind::Text),
        None => ReadbackResult::unread(ReadbackKind::Text),
        Some(false) => {
            let before_val = field_before.and_then(|b| b.value.as_deref());
            let unchanged = before_val.is_some_and(|b| norm(b) == norm(val));
            if !norm(val).is_empty() && !unchanged && !doubled {
                // Value changed into a formatted variant (e.g. phone/date/currency)
                return ReadbackResult::unread(ReadbackKind::Text);
            }
            let holds = if quote_value {
                quote_snippet(&crate::safety::redact_secrets(val))
            } else {
                "something else (not shown)".into()
            };
            ReadbackResult {
                status: ReadbackStatus::Failed,
                kind: ReadbackKind::Text,
                note: "text not in the field".into(),
                feedback: format!(
                    "{line}: read back, {} does not hold the typed text; it holds {holds}. The rest of this reply was not run. Fix the field first (focus it, select all, type again), or type into the right field.",
                    describe_el(after)
                ),
            }
        }
    }
}

/// Judge a checkbox / switch / radio button toggle press.
pub fn judge_toggle(
    line: &str,
    before: Option<&AxElement>,
    after: Option<&AxElement>,
    fresh: bool,
) -> ReadbackResult {
    let (Some(b), Some(a)) = (before, after) else {
        return ReadbackResult::unread(ReadbackKind::Change);
    };
    if !fresh {
        return ReadbackResult::unread(ReadbackKind::Change);
    }
    let bv = norm(b.value.as_deref().unwrap_or(""));
    let av = norm(a.value.as_deref().unwrap_or(""));
    if bv.is_empty() && av.is_empty() {
        return ReadbackResult::unread(ReadbackKind::Change);
    }
    if av != bv {
        return ReadbackResult {
            status: ReadbackStatus::Ok,
            kind: ReadbackKind::Change,
            note: String::new(),
            feedback: format!(
                "{line}: read back, {} is now {}.",
                describe_el(a),
                on_off(&av)
            ),
        };
    }
    if SELECT_KEYS.contains(&role_key(&a.role).as_str()) && on_off(&av) == "on" {
        return ReadbackResult::unread(ReadbackKind::Change);
    }
    ReadbackResult {
        status: ReadbackStatus::Failed,
        kind: ReadbackKind::Change,
        note: "did nothing".into(),
        feedback: format!(
            "{line}: {} still reads {}. The rest of this reply was not run. Read its value on the next screen before pressing it again: a second press turns it back.",
            describe_el(a),
            quote_snippet(&av)
        ),
    }
}

/// Detect a label-toggling button (`Play` -> `Pause`, `Mute` -> `Unmute`) at the same coordinates.
pub fn check_relabeled(
    line: &str,
    target: &AxElement,
    after: &ElementTable,
) -> Option<ReadbackResult> {
    let target_role = role_key(&target.role);
    let target_name = norm(target.display_name().unwrap_or(""));
    if target_role != "button" || !LABEL_TOGGLES.contains(&target_name.to_lowercase().as_str()) {
        return None;
    }
    for el in after.elements.values() {
        if role_key(&el.role) != target_role {
            continue;
        }
        if (el.x - target.x).abs() <= PLACE_PX && (el.y - target.y).abs() <= PLACE_PX {
            let now = norm(el.display_name().unwrap_or(""));
            if !now.is_empty() && now != target_name {
                return Some(ReadbackResult {
                    status: ReadbackStatus::Ok,
                    kind: ReadbackKind::Change,
                    note: String::new(),
                    feedback: format!(
                        "{line}: read back, the button now reads {}.",
                        quote_snippet(&now)
                    ),
                });
            }
        }
    }
    None
}

/// Judge arrow keys on a slider/stepper/spinner.
pub fn judge_value(
    line: &str,
    before: Option<&AxElement>,
    after: Option<&AxElement>,
) -> ReadbackResult {
    let (Some(b), Some(a)) = (before, after) else {
        return ReadbackResult::unread(ReadbackKind::Value);
    };
    let bv = norm(b.value.as_deref().unwrap_or(""));
    let av = norm(a.value.as_deref().unwrap_or(""));
    if bv.is_empty() && av.is_empty() {
        return ReadbackResult::unread(ReadbackKind::Value);
    }
    if av != bv {
        return ReadbackResult::ok(ReadbackKind::Value);
    }
    ReadbackResult {
        status: ReadbackStatus::Failed,
        kind: ReadbackKind::Value,
        note: "did nothing".into(),
        feedback: format!(
            "{line} did nothing: {} still reads {}. The rest of this reply was not run. Focus the control (press #N on it) and use the arrow keys, or set it another way.",
            describe_el(a),
            quote_snippet(&av)
        ),
    }
}

/// Judge a general click/press/shortcut by UIA table diff or pixel/focus change.
pub fn judge_change(
    line: &str,
    before: &ElementTable,
    after: &ElementTable,
    moved: bool,
    fresh: bool,
) -> ReadbackResult {
    if !fresh || before.elements.is_empty() || after.elements.is_empty() {
        return ReadbackResult::unread(ReadbackKind::Change);
    }
    if moved || table_signature(before) != table_signature(after) {
        return ReadbackResult::ok(ReadbackKind::Change);
    }
    ReadbackResult {
        status: ReadbackStatus::Failed,
        kind: ReadbackKind::Change,
        note: "did nothing".into(),
        feedback: format!(
            "{line} did nothing: no window, sheet, popover or menu opened or closed, no value, row or focus changed, and the screen stayed the same. The rest of this reply was not run. Press the control by its name (press \"Name\"), use its menu item, or try another way."
        ),
    }
}

/// Unified readback evaluator given before/after tables and optional target element.
pub fn evaluate_readback(
    kind: ReadbackKind,
    line: &str,
    typed_text: &str,
    target: Option<&AxElement>,
    before: &ElementTable,
    after: &ElementTable,
    moved: bool,
    fresh: bool,
    secure: bool,
) -> ReadbackResult {
    match kind {
        ReadbackKind::Secure => ReadbackResult {
            status: ReadbackStatus::Ok,
            kind: ReadbackKind::Secure,
            note: "typed into a secure field, not read back".into(),
            feedback: String::new(),
        },
        ReadbackKind::Text => {
            let b_el = target
                .and_then(|t| find_matching(before, t))
                .or_else(|| before.focused_element().map(|(_, e)| e));
            let a_el = target
                .and_then(|t| find_matching(after, t))
                .or_else(|| after.focused_element().map(|(_, e)| e));
            judge_text(line, typed_text, b_el, a_el, secure, !secure)
        }
        ReadbackKind::Value => {
            let b_el = target
                .and_then(|t| find_matching(before, t))
                .or_else(|| before.focused_element().map(|(_, e)| e));
            let a_el = target
                .and_then(|t| find_matching(after, t))
                .or_else(|| after.focused_element().map(|(_, e)| e));
            judge_value(line, b_el, a_el)
        }
        ReadbackKind::Change => {
            if let Some(t) = target {
                if let Some(rel) = check_relabeled(line, t, after) {
                    return rel;
                }
                if TOGGLE_KEYS.contains(&role_key(&t.role).as_str()) {
                    return judge_toggle(
                        line,
                        find_matching(before, t),
                        find_matching(after, t),
                        fresh,
                    );
                }
            }
            judge_change(line, before, after, moved, fresh)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_field(val: &str) -> AxElement {
        AxElement {
            n: Some(1),
            role: "field".into(),
            title: Some("Search".into()),
            value: Some(val.into()),
            focused: Some(true),
            x: 100,
            y: 40,
            w: 300,
            h: 28,
            ..Default::default()
        }
    }

    #[test]
    fn text_readback_catches_missing_and_doubled_text_and_skips_passwords() {
        let before = mk_field("");
        let after_ok = mk_field("hello world");
        let after_empty = mk_field("");
        let after_doubled = mk_field("hellohello");

        assert_eq!(
            judge_text("type \"hello world\"", "hello world", Some(&before), Some(&after_ok), false, true).status,
            ReadbackStatus::Ok
        );
        let miss = judge_text("type \"hello\"", "hello", Some(&before), Some(&after_empty), false, true);
        assert!(miss.failed());
        assert!(miss.feedback.contains("does not hold the typed text"));

        let dbl = judge_text("type \"hello\"", "hello", Some(&before), Some(&after_doubled), false, true);
        assert!(dbl.failed());

        let mut pw = mk_field("secret");
        pw.role = "password".into();
        let sec = judge_text("type \"secret\"", "secret", Some(&pw), Some(&pw), false, true);
        assert_eq!(sec.status, ReadbackStatus::Ok);
        assert_eq!(sec.kind, ReadbackKind::Secure);
    }

    #[test]
    fn toggle_and_relabeled_button_readback_work() {
        let cb_off = AxElement {
            n: Some(1),
            role: "checkbox".into(),
            title: Some("Dark mode".into()),
            value: Some("0".into()),
            x: 20,
            y: 20,
            w: 40,
            h: 20,
            ..Default::default()
        };
        let mut cb_on = cb_off.clone();
        cb_on.value = Some("1".into());

        let flipped = judge_toggle("press #1", Some(&cb_off), Some(&cb_on), true);
        assert_eq!(flipped.status, ReadbackStatus::Ok);
        assert!(flipped.feedback.contains("is now on"));

        let stuck = judge_toggle("press #1", Some(&cb_off), Some(&cb_off), true);
        assert!(stuck.failed());
        assert!(stuck.feedback.contains("still reads"));

        let play_btn = AxElement {
            n: Some(2),
            role: "button".into(),
            title: Some("Play".into()),
            x: 50,
            y: 50,
            w: 40,
            h: 40,
            ..Default::default()
        };
        let mut pause_btn = play_btn.clone();
        pause_btn.title = Some("Pause".into());
        let after_tbl = ElementTable::from_elements("t2", 2, 1280, 720, vec![pause_btn], false);
        let rel = check_relabeled("press #2", &play_btn, &after_tbl).unwrap();
        assert_eq!(rel.status, ReadbackStatus::Ok);
        assert!(rel.feedback.contains("\"Pause\""));
    }
}
