//! OS-neutral macOS client core ported from `walidboulanouar/freefall` (`app/Sources/FreefallClient/`):
//! - `chords`: `sessionChords` (Control+Cmd+Q, Cmd+Shift+Q, Cmd+Option+Esc refused in every acting mode),
//!   `appOnlyChords` (Spotlight, Cmd+Tab, Screenshots, Dock, VoiceOver refused in Background & Private Drive),
//!   `modifiedTypeRefused` (never type text while Cmd/Control is held).
//! - `ax_text`: `normalize_ax_text`, `did_ax_insert` (Chromium/Electron `contenteditable` NBSP & `\n` sentinel handling),
//!   `is_select_all` (`Cmd+A` verification), `is_secure_role`.
//! - `element_check`: `ElementSnapshot` drift verification (`stale_target` when role/name/bounds drift).
//! - `click_stack`: `StackedWindow` front-to-back window occlusion checker for Private Drive mode.
//! - `secure_field`: `SecureFieldVerdict` & fail-closed focused-field classification.
//! - `open_target`: macOS app/folder/link resolution rules (identity match > localized match, no ambiguity).

use std::collections::BTreeSet;

use crate::elements::ElementSnapshot;
use crate::keys::unside;

// ============================================================================
// System & App-Only Chord Guards (`Executor.swift`)
// ============================================================================

pub const SESSION_CHORD_REFUSED: &str =
    "bad_command: system chord (lock, log out or Force Quit) is never sent";
pub const APP_ONLY_CHORD_REFUSED: &str =
    "bad_command: system shortcut (Spotlight, app switcher, screenshot, Dock, VoiceOver or focus key) is not sent while keys go only to the shared app";
pub const MODIFIED_TYPE_REFUSED: &str =
    "bad_command: text is not typed while cmd or control is held (it would run shortcuts); release them first";

const SESSION_CHORDS: &[&[&str]] = &[
    &["control", "cmd", "q"],
    &["cmd", "shift", "q"],
    &["cmd", "option", "shift", "q"],
    &["cmd", "option", "escape"],
    &["cmd", "option", "shift", "escape"],
];

const APP_ONLY_CHORDS: &[&[&str]] = &[
    &["cmd", "space"],
    &["cmd", "option", "space"],
    &["cmd", "tab"],
    &["cmd", "shift", "tab"],
    &["cmd", "option", "d"],
    &["cmd", "f5"],
    &["cmd", "option", "f5"],
    &["control", "f2"],
    &["control", "f3"],
    &["control", "f8"],
    &["cmd", "shift", "3"],
    &["cmd", "shift", "4"],
    &["cmd", "shift", "5"],
    &["cmd", "shift", "control", "3"],
    &["cmd", "shift", "control", "4"],
    &["cmd", "shift", "control", "5"],
];

pub fn chord_keys(keys: &[String]) -> BTreeSet<String> {
    keys.iter()
        .filter_map(|raw| {
            let base = unside(&raw.to_ascii_lowercase()).to_string();
            if base == "fn" || base == "globe" {
                None
            } else {
                Some(base)
            }
        })
        .collect()
}

fn matches_exact_set(set: &BTreeSet<String>, list: &[&[&str]]) -> bool {
    list.iter()
        .any(|combo| combo.len() == set.len() && combo.iter().all(|k| set.contains(*k)))
}

/// Returns `Some(reason)` if `keys` down together must never be posted on macOS.
pub fn refused_chord(keys: &[String], app_only: bool) -> Option<&'static str> {
    let set = chord_keys(keys);
    if matches_exact_set(&set, SESSION_CHORDS) {
        return Some(SESSION_CHORD_REFUSED);
    }
    if app_only && matches_exact_set(&set, APP_ONLY_CHORDS) {
        return Some(APP_ONLY_CHORD_REFUSED);
    }
    None
}

pub fn shortcut_modifier_held(held_keys: &[String]) -> bool {
    let set = chord_keys(held_keys);
    set.contains("cmd") || set.contains("control")
}

pub fn is_select_all(keys: &[String], held_empty: bool) -> bool {
    if !held_empty || keys.len() != 2 {
        return false;
    }
    let set = chord_keys(keys);
    set.contains("a") && set.contains("cmd")
}

// ============================================================================
// AX Text Insertion Verification (`Executor.swift`)
// ============================================================================

pub fn is_secure_role(role: &str, subrole: &str) -> bool {
    role == "AXSecureTextField"
        || subrole == "AXSecureTextField"
        || role.eq_ignore_ascii_case("password")
}

pub fn normalize_ax_text(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\u{00A0}', " ")
}

fn occurrence_count(needle: &str, haystack: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    haystack.matches(needle).count()
}

/// True when `after` reflects inserting `text` into `before`, accounting for
/// Chromium/Electron `contenteditable` normalization (NBSP spaces, empty `"\n"` sentinel).
pub fn did_ax_insert(text: &str, before: &str, after: &str, require_count_increase: bool) -> bool {
    let norm_text = normalize_ax_text(text);
    if norm_text.is_empty() {
        return false;
    }
    let norm_before = normalize_ax_text(before);
    let norm_after = normalize_ax_text(after);
    if norm_after == norm_before || !norm_after.contains(&norm_text) {
        return false;
    }
    if require_count_increase && norm_before.contains(&norm_text) {
        return occurrence_count(&norm_text, &norm_after)
            > occurrence_count(&norm_text, &norm_before);
    }
    true
}

/// Strip Chromium/Electron's empty-block `"\n"` sentinel before appending dictated text.
pub fn next_ax_value(before: &str, text: &str) -> String {
    if (before == "\n" || before == "\r\n") && !text.starts_with('\n') {
        text.to_string()
    } else {
        format!("{before}{text}")
    }
}

// ============================================================================
// Element Drift Verification (`ElementTable.swift` / `Elements.swift`)
// ============================================================================


/// Verify that a re-read macOS AX element still matches the snapshot the model targeted.
pub fn element_changed(expected: &ElementSnapshot, current: Option<&ElementSnapshot>) -> Option<String> {
    crate::elements::element_changed(expected, current)
}

// ============================================================================
// Private Drive Window Stack Occlusion Check (`Executor.swift`)
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct StackedWindow {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub is_target: bool,
    pub owner: Option<String>,
}

impl StackedWindow {
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }
}

/// Check if clicking `(px, py)` in Private Drive mode would land on the bound target app
/// or be blocked by another app's window sitting on top of it.
pub fn check_click_stack(
    px: f64,
    py: f64,
    stack: &[StackedWindow],
    target_app_name: &str,
) -> Result<(), (String, Option<String>)> {
    for w in stack {
        if w.contains(px, py) {
            if w.is_target {
                return Ok(());
            }
            let local = w
                .owner
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|o| format!("Blocked by {o}"));
            return Err((
                "off_target_window: blocked by another app's window".into(),
                local,
            ));
        }
    }
    Err((
        format!(
            "off_target_window: point is not on a visible part of {target_app_name}'s windows"
        ),
        None,
    ))
}

// ============================================================================
// Mac Event Constants (shared for testing)
// ============================================================================

/// CGEvent field `kCGMouseEventWindowUnderMousePointer` (91) — required for `CGEventPostToPid`!
pub const CG_MOUSE_WINDOW_UNDER_POINTER: u32 = 91;
/// CGEvent field `kCGMouseEventWindowUnderMousePointerThatCanHandleThisEvent` (92).
pub const CG_MOUSE_WINDOW_THAT_CAN_HANDLE: u32 = 92;
/// `kCGEventTapDisabledByTimeout`
pub const CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
/// `kCGEventTapDisabledByUserInput`
pub const CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

/// Known Chromium / Electron bundle IDs or process names that require `AXManualAccessibility = true`.
pub const MANUAL_AX_APPS: &[&str] = &[
    "google chrome",
    "chromium",
    "microsoft edge",
    "brave",
    "arc",
    "vivaldi",
    "opera",
    "visual studio code",
    "code",
    "cursor",
    "electron",
    "slack",
    "discord",
    "notion",
    "figma",
    "obsidian",
    "spotify",
    "feishu",
    "lark",
    "wechat",
    "qq",
];

pub fn needs_manual_accessibility(app_name: &str) -> bool {
    let low = app_name.trim().to_ascii_lowercase();
    MANUAL_AX_APPS.iter().any(|k| low.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_lock_logout_and_app_only_shortcuts() {
        let lock = vec!["control".into(), "cmd".into(), "q".into()];
        assert_eq!(refused_chord(&lock, false), Some(SESSION_CHORD_REFUSED));
        assert_eq!(refused_chord(&lock, true), Some(SESSION_CHORD_REFUSED));

        let spotlight = vec!["cmd".into(), "space".into()];
        assert_eq!(refused_chord(&spotlight, false), None);
        assert_eq!(refused_chord(&spotlight, true), Some(APP_ONLY_CHORD_REFUSED));

        let addr = vec!["cmd".into(), "l".into()];
        assert_eq!(refused_chord(&addr, true), None);
        assert!(shortcut_modifier_held(&["rightcmd".into()]));
        assert!(is_select_all(&["cmd".into(), "a".into()], true));
    }

    #[test]
    fn ax_insert_verification_handles_electron_and_nbsp() {
        assert!(did_ax_insert("hello world", "", "hello\u{00A0}world\n", false));
        assert!(!did_ax_insert("hello", "hello", "hello", true));
        assert!(did_ax_insert("hello", "hello", "hello hello", true));
        assert_eq!(next_ax_value("\n", "hello"), "hello");
        assert_eq!(next_ax_value("hi ", "there"), "hi there");
    }

    #[test]
    fn click_stack_detects_occluding_window() {
        let stack = vec![
            StackedWindow {
                x: 0.0,
                y: 0.0,
                w: 200.0,
                h: 200.0,
                is_target: false,
                owner: Some("Slack".into()),
            },
            StackedWindow {
                x: 0.0,
                y: 0.0,
                w: 800.0,
                h: 600.0,
                is_target: true,
                owner: Some("Chrome".into()),
            },
        ];
        assert!(check_click_stack(500.0, 300.0, &stack, "Chrome").is_ok());
        let (err, note) = check_click_stack(50.0, 50.0, &stack, "Chrome").unwrap_err();
        assert!(err.starts_with("off_target_window"));
        assert_eq!(note.as_deref(), Some("Blocked by Slack"));
    }
}
