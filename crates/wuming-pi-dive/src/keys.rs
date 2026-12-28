//! Key normalization and shortcut combo parsing across macOS, Windows, and Linux.
//!
//! Canonical names match Freefall's grammar:
//! - modifiers: `cmd` (Command on macOS, Win/Super on Windows/Linux), `control`, `option` (Alt), `shift`, `fn`
//! - right modifiers: `rightcmd`, `rightcontrol`, `rightoption`, `rightshift`
//! - editing/navigation: `return`, `tab`, `space`, `delete` (backspace), `forwarddelete` (del), `escape`,
//!   `up`, `down`, `left`, `right`, `home`, `end`, `pageup`, `pagedown`, `f1`..`f20`

pub const MODIFIER_KEYS: &[&str] = &[
    "cmd",
    "control",
    "option",
    "shift",
    "fn",
    "rightcmd",
    "rightcontrol",
    "rightoption",
    "rightshift",
];

pub const CHORD_MODIFIERS: &[&str] = &["cmd", "control", "option"];

pub fn is_modifier(key: &str) -> bool {
    MODIFIER_KEYS.contains(&key)
}

pub fn unside(key: &str) -> &str {
    match key {
        "rightcmd" => "cmd",
        "rightcontrol" => "control",
        "rightoption" => "option",
        "rightshift" => "shift",
        other => other,
    }
}

/// Normalize a single key token into canonical form.
pub fn normalize_key(raw: &str) -> Option<String> {
    let k = raw.trim().to_ascii_lowercase();
    if k.is_empty() {
        return None;
    }
    let mapped = match k.as_str() {
        // Modifiers
        "cmd" | "command" | "meta" | "super" | "win" | "windows" | "lwin" | "lcmd" => "cmd",
        "rcmd" | "rightcmd" | "right_cmd" | "rightcommand" | "rwin" | "rightwin" => "rightcmd",
        "ctrl" | "control" | "ctl" | "lctrl" | "lcontrol" => "control",
        "rctrl" | "rightctrl" | "rightcontrol" | "right_control" => "rightcontrol",
        "alt" | "opt" | "option" | "lalt" | "loption" => "option",
        "ralt" | "rightalt" | "rightoption" | "right_option" | "altgr" => "rightoption",
        "shift" | "lshift" => "shift",
        "rshift" | "rightshift" | "right_shift" => "rightshift",
        "fn" | "function" => "fn",
        // Special keys
        "enter" | "return" | "ret" | "cr" => "return",
        "esc" | "escape" => "escape",
        "tab" => "tab",
        "space" | "spacebar" | "spc" => "space",
        "backspace" | "bs" | "back" | "delete" => "delete",
        "del" | "forwarddelete" | "forward_delete" | "fwddelete" => "forwarddelete",
        "up" | "arrowup" | "up_arrow" => "up",
        "down" | "arrowdown" | "down_arrow" => "down",
        "left" | "arrowleft" | "left_arrow" => "left",
        "right" | "arrowright" | "right_arrow" => "right",
        "home" => "home",
        "end" => "end",
        "pageup" | "page_up" | "pgup" => "pageup",
        "pagedown" | "page_down" | "pgdn" => "pagedown",
        "capslock" | "caps_lock" | "caps" => "capslock",
        "insert" | "ins" => "insert",
        "plus" => "+",
        "minus" | "hyphen" => "-",
        "equal" | "equals" => "=",
        "comma" => ",",
        "period" | "dot" => ".",
        "slash" => "/",
        "backslash" => "\\",
        "semicolon" => ";",
        "quote" | "apostrophe" => "'",
        "grave" | "backtick" | "tilde" => "`",
        "lbracket" | "leftbracket" => "[",
        "rbracket" | "rightbracket" => "]",
        _ => {
            if let Some(num) = k.strip_prefix('f') {
                if let Ok(n) = num.parse::<u8>() {
                    if (1..=20).contains(&n) {
                        return Some(k);
                    }
                }
            }
            if k.chars().count() == 1 {
                let ch = k.chars().next().unwrap();
                if ch.is_ascii_alphanumeric()
                    || matches!(
                        ch,
                        '-' | '=' | '[' | ']' | '\\' | ';' | '\'' | ',' | '.' | '/' | '`' | '+'
                    )
                {
                    return Some(k);
                }
            }
            return None;
        }
    };
    Some(mapped.to_string())
}

/// Parse a key combo string such as `cmd+shift+t`, `ctrl++`, `alt+f4`, `return`.
pub fn parse_combo(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty key combo".into());
    }
    let mut parts = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '+' {
            if buf.is_empty() {
                // Literal `+` key (e.g. `cmd++` or `+`)
                buf.push('+');
            } else {
                parts.push(std::mem::take(&mut buf));
            }
        } else {
            buf.push(ch);
        }
        i += 1;
    }
    if !buf.is_empty() {
        parts.push(buf);
    }
    if parts.is_empty() || parts.len() > 6 {
        return Err(format!("invalid key combo: {raw}"));
    }

    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        let key = normalize_key(&part).ok_or_else(|| format!("unknown key '{part}'"))?;
        if !out.contains(&key) {
            out.push(key);
        }
    }
    Ok(out)
}

/// Map canonical key name to Windows virtual key code (VK_*).
pub fn windows_vk(key: &str) -> Option<u16> {
    let vk: u16 = match key {
        "cmd" => 0x5B,          // VK_LWIN
        "rightcmd" => 0x5C,     // VK_RWIN
        "control" => 0xA2,      // VK_LCONTROL
        "rightcontrol" => 0xA3, // VK_RCONTROL
        "option" => 0xA4,       // VK_LMENU
        "rightoption" => 0xA5,  // VK_RMENU
        "shift" => 0xA0,        // VK_LSHIFT
        "rightshift" => 0xA1,   // VK_RSHIFT
        "return" => 0x0D,
        "escape" => 0x1B,
        "tab" => 0x09,
        "space" => 0x20,
        "delete" => 0x08,        // VK_BACK
        "forwarddelete" => 0x2E, // VK_DELETE
        "insert" => 0x2D,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "capslock" => 0x14,
        ";" => 0xBA,
        "=" | "+" => 0xBB,
        "," => 0xBC,
        "-" => 0xBD,
        "." => 0xBE,
        "/" => 0xBF,
        "`" => 0xC0,
        "[" => 0xDB,
        "\\" => 0xDC,
        "]" => 0xDD,
        "'" => 0xDE,
        _ => {
            if let Some(num) = key.strip_prefix('f') {
                if let Ok(n) = num.parse::<u16>() {
                    if (1..=20).contains(&n) {
                        return Some(0x6F + n); // VK_F1 = 0x70
                    }
                }
            }
            if key.len() == 1 {
                let b = key.as_bytes()[0];
                if b.is_ascii_lowercase() {
                    return Some((b - b'a' + b'A') as u16);
                }
                if b.is_ascii_digit() {
                    return Some(b as u16);
                }
            }
            return None;
        }
    };
    Some(vk)
}

/// Map canonical key name to macOS Quartz virtual keycode (CGKeyCode).
pub fn macos_keycode(key: &str) -> Option<u16> {
    let code: u16 = match key {
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "=" | "+" => 0x18,
        "9" => 0x19,
        "7" => 0x1A,
        "-" => 0x1B,
        "8" => 0x1C,
        "0" => 0x1D,
        "]" => 0x1E,
        "o" => 0x1F,
        "u" => 0x20,
        "[" => 0x21,
        "i" => 0x22,
        "p" => 0x23,
        "return" => 0x24,
        "l" => 0x25,
        "j" => 0x26,
        "'" => 0x27,
        "k" => 0x28,
        ";" => 0x29,
        "\\" => 0x2A,
        "," => 0x2B,
        "/" => 0x2C,
        "n" => 0x2D,
        "m" => 0x2E,
        "." => 0x2F,
        "tab" => 0x30,
        "space" => 0x31,
        "`" => 0x32,
        "delete" => 0x33,
        "escape" => 0x35,
        "rightcmd" => 0x36,
        "cmd" => 0x37,
        "shift" => 0x38,
        "capslock" => 0x39,
        "option" => 0x3A,
        "control" => 0x3B,
        "rightshift" => 0x3C,
        "rightoption" => 0x3D,
        "rightcontrol" => 0x3E,
        "fn" => 0x3F,
        "forwarddelete" => 0x75,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" => 0x74,
        "pagedown" => 0x79,
        "left" => 0x7B,
        "right" => 0x7C,
        "down" => 0x7D,
        "up" => 0x7E,
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_combos_including_plus() {
        assert_eq!(parse_combo("ctrl+shift+t").unwrap(), vec!["control", "shift", "t"]);
        assert_eq!(parse_combo("cmd++").unwrap(), vec!["cmd", "+"]);
        assert_eq!(parse_combo("alt+f4").unwrap(), vec!["option", "f4"]);
        assert_eq!(parse_combo("win+r").unwrap(), vec!["cmd", "r"]);
    }

    #[test]
    fn maps_windows_and_macos_keycodes() {
        assert_eq!(windows_vk("return"), Some(0x0D));
        assert_eq!(windows_vk("escape"), Some(0x1B));
        assert_eq!(macos_keycode("return"), Some(0x24));
        assert_eq!(macos_keycode("escape"), Some(0x35));
    }
}
