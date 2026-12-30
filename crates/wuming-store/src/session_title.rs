//! Session title normalization, instant fallback extraction, and AI title sanitization.

pub const DEFAULT_SESSION_TITLE: &str = "新对话";

/// Visual width budget for Stage-1 fallback titles (CJK char = 2 units, ASCII = 1 unit).
/// 44 units ≈ 22 Chinese chars or 44 English chars — shows full intent in wide sidebars & tooltips
/// while keeping narrow sidebars clean via CSS fade-out.
const FALLBACK_MAX_WIDTH: usize = 44;

/// Visual width budget for Stage-2 AI-generated titles (CJK char = 2 units, ASCII = 1 unit).
/// 44 units ≈ 22 Chinese chars or 44 English chars.
const AI_TITLE_MAX_WIDTH: usize = 44;

/// Returns `true` if `title` is empty or one of the built-in placeholder titles
/// (including legacy `"新会话"`, `"未命名会话"`, `"New chat"`, and unedited legacy fork names).
pub fn is_default_session_title(title: &str) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return true;
    }
    let normalized = strip_fork_suffixes(trimmed);
    if normalized.is_empty() {
        return true;
    }
    matches!(
        normalized.to_ascii_lowercase().as_str(),
        "新对话"
            | "新会话"
            | "未命名会话"
            | "未命名对话"
            | "new chat"
            | "new session"
            | "untitled"
            | "session"
    )
}

fn strip_fork_suffixes(s: &str) -> &str {
    let mut cur = s.trim();
    loop {
        if let Some(rest) = cur.strip_suffix("(分支)") {
            cur = rest.trim_end();
            continue;
        }
        if let Some(rest) = cur.strip_suffix("（分支）") {
            cur = rest.trim_end();
            continue;
        }
        if let Some(tail) = cur
            .len()
            .checked_sub(6)
            .and_then(|start| cur.get(start..))
        {
            if tail.eq_ignore_ascii_case("(fork)") {
                cur = cur[..cur.len() - 6].trim_end();
                continue;
            }
        }
        break;
    }
    cur
}

fn char_visual_width(c: char) -> usize {
    let u = c as u32;
    let is_wide = matches!(
        u,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x2FA1F
    );
    if is_wide { 2 } else { 1 }
}

fn visual_width(s: &str) -> usize {
    s.chars().map(char_visual_width).sum()
}

pub fn truncate_visual_width(value: &str, max_units: usize) -> String {
    if visual_width(value) <= max_units {
        return value.to_string();
    }
    let budget = max_units.saturating_sub(1).max(2);
    let mut used = 0usize;
    let mut cut_byte = 0usize;
    for (idx, ch) in value.char_indices() {
        let w = char_visual_width(ch);
        if used + w > budget {
            break;
        }
        used += w;
        cut_byte = idx + ch.len_utf8();
    }
    let mut shortened = value[..cut_byte].trim_end().to_string();
    // Avoid splitting an English word in half when a space exists in the trailing 40%.
    if let Some(last_space) = shortened.rfind(' ') {
        if visual_width(&shortened[..last_space]) >= (budget * 6) / 10 {
            shortened.truncate(last_space);
            shortened = shortened.trim_end().to_string();
        }
    }
    let cleaned = shortened
        .trim_end_matches(|c: char| matches!(c, ',' | ';' | ':' | '-' | '，' | '、' | '：' | '；'))
        .trim_end();
    if cleaned.is_empty() {
        format!("{}…", shortened)
    } else {
        format!("{cleaned}…")
    }
}

/// Remove `[附件: filename (...)]` headers (and their inlined text payloads if separated from user text)
/// while collecting embedded attachment names so attachment-only prompts still produce clean titles.
fn split_inline_attachments(raw: &str) -> (String, Vec<String>) {
    let mut user_lines = Vec::new();
    let mut inline_names = Vec::new();
    let mut lines = raw.lines().peekable();

    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("[附件:") {
            if let Some(end_bracket) = rest.find(']') {
                let inner = rest[..end_bracket].trim();
                let name = inner
                    .split(" (")
                    .next()
                    .unwrap_or(inner)
                    .trim();
                if !name.is_empty() {
                    inline_names.push(name.to_string());
                }
                // Check if this was an inline file dump (`[附件: name (id)]\n<body...>`) where the
                // rest of the block is raw file content; stop skipping only when another blank line
                // or attachment header appears, unless there is already user text collected.
                let has_inline_body = inner.contains('(') && !inner.contains("bytes)");
                if has_inline_body {
                    // Drain lines that belong to the inlined text attachment if there is nothing
                    // else — wait: user text precedes attachments in `extract_prompt_and_artifacts`
                    // (parts.join("\n")), so once `[附件: ...]` starts, remaining lines are attachment data.
                    while let Some(peeked) = lines.peek() {
                        if peeked.trim().starts_with("[附件:") {
                            break;
                        }
                        lines.next();
                    }
                }
                continue;
            }
        }
        user_lines.push(line);
    }

    (user_lines.join("\n"), inline_names)
}

fn strip_markdown_code_fences(raw: &str) -> String {
    let mut outside = Vec::new();
    let mut inside_first: Option<String> = None;
    let mut in_fence = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            if inside_first.is_none() && !trimmed.is_empty() {
                inside_first = Some(trimmed.to_string());
            }
        } else {
            outside.push(line);
        }
    }
    let outside_joined = outside.join("\n");
    if outside_joined.trim().is_empty() {
        inside_first.unwrap_or_default()
    } else {
        outside_joined
    }
}

fn strip_leading_command_prefix(raw: &str) -> (&str, Option<&'static str>) {
    let trimmed = raw.trim();
    for (prefix, fallback_label) in [("/team", "团队协作"), ("/goal", "目标任务")] {
        if let Some(head) = trimmed.get(..prefix.len()) {
            if head.eq_ignore_ascii_case(prefix) {
                let after = &trimmed[prefix.len()..];
                if after.is_empty() {
                    return ("", Some(fallback_label));
                }
                if after.starts_with(char::is_whitespace) {
                    return (after.trim(), Some(fallback_label));
                }
            }
        }
    }
    (trimmed, None)
}

fn compact_line_for_title(raw: &str) -> String {
    let mut s = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cur = s.as_str().trim();
    // Strip leading markdown markers: headings, blockquotes, list bullets
    loop {
        if let Some(rest) = cur.strip_prefix('#') {
            cur = rest.trim_start_matches('#').trim_start();
            continue;
        }
        if let Some(rest) = cur.strip_prefix('>') {
            cur = rest.trim_start();
            continue;
        }
        if let Some(rest) = cur.strip_prefix("- ").or_else(|| cur.strip_prefix("* ")) {
            cur = rest.trim_start();
            continue;
        }
        break;
    }
    cur.trim().to_string()
}

fn is_generic_image_filename(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let stem = lower.rsplit_once('.').map(|(s, _)| s).unwrap_or(&lower);
    matches!(
        stem,
        "" | "image"
            | "img"
            | "photo"
            | "picture"
            | "paste"
            | "pasted"
            | "clipboard"
            | "screenshot"
            | "attachment"
    ) || stem.starts_with("media_")
        || stem.starts_with("screenshot_")
        || stem.starts_with("clipboard_")
        || stem.starts_with("pasted_")
        || stem.starts_with("image_")
        || stem.starts_with("img_")
        || stem.starts_with("wx_camera_")
        || stem.starts_with("mmexport")
}

/// Clean user prompt for AI summarization input (strips inline attachment bodies & collapses noise).
pub fn extract_clean_prompt_excerpt(prompt: &str, max_chars: usize) -> String {
    let (without_attachments, _) = split_inline_attachments(prompt);
    let (without_cmd, _) = strip_leading_command_prefix(&without_attachments);
    let collapsed = without_cmd
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    collapsed.chars().take(max_chars).collect()
}

/// Stage-1 immediate fallback title derived deterministically from the first user turn.
pub fn suggest_fallback_session_title(
    prompt: &str,
    attachment_names: &[String],
    image_count: usize,
) -> Option<String> {
    let (without_attachments, inline_names) = split_inline_attachments(prompt);
    let (without_cmd, cmd_fallback) = strip_leading_command_prefix(&without_attachments);
    let without_fences = strip_markdown_code_fences(without_cmd);

    // Prefer the first meaningful non-empty line so multi-paragraph prompts stay focused.
    let first_meaningful_line = without_fences
        .lines()
        .map(compact_line_for_title)
        .find(|l| !l.is_empty());

    let candidate_text = match first_meaningful_line {
        Some(first) if visual_width(&first) >= 8 => first,
        Some(_) => compact_line_for_title(&without_fences),
        None => String::new(),
    };

    if !candidate_text.is_empty() {
        return Some(truncate_visual_width(&candidate_text, FALLBACK_MAX_WIDTH));
    }

    if let Some(label) = cmd_fallback {
        return Some(label.to_string());
    }

    // Attachment / image-only fallback
    let all_names: Vec<&str> = attachment_names
        .iter()
        .map(String::as_str)
        .chain(inline_names.iter().map(String::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    if let Some(meaningful) = all_names
        .iter()
        .copied()
        .find(|name| !is_generic_image_filename(name))
    {
        return Some(truncate_visual_width(meaningful, FALLBACK_MAX_WIDTH));
    }

    if image_count > 1 {
        return Some(format!("分析 {image_count} 张图片"));
    }
    if image_count == 1 {
        return Some("图片分析".to_string());
    }
    if !all_names.is_empty() {
        return Some(truncate_visual_width(all_names[0], FALLBACK_MAX_WIDTH));
    }

    None
}

/// Stage-2 sanitizer for LLM-generated concise session titles.
pub fn sanitize_ai_session_title(raw: &str) -> Option<String> {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?;

    let mut s = compact_line_for_title(first_line);

    // Strip common LLM prefixes like "标题：" / "Title:" / "主题："
    for prefix in [
        "标题：",
        "标题:",
        "对话标题：",
        "对话标题:",
        "会话标题：",
        "会话标题:",
        "主题：",
        "主题:",
        "Title:",
        "title:",
        "TITLE:",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim().to_string();
        }
    }

    // Strip trailing punctuation and surrounding quotes/brackets repeatedly
    loop {
        let before = s.clone();
        s = s
            .trim()
            .trim_end_matches(|c: char| {
                matches!(c, '。' | '.' | '！' | '!' | '？' | '?' | '；' | ';' | '：' | ':')
            })
            .trim()
            .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '*'))
            .trim()
            .to_string();
        if let Some(inner) = s.strip_prefix('《').and_then(|r| r.strip_suffix('》')) {
            s = inner.trim().to_string();
        }
        if let Some(inner) = s.strip_prefix('「').and_then(|r| r.strip_suffix('」')) {
            s = inner.trim().to_string();
        }
        if let Some(inner) = s.strip_prefix('【').and_then(|r| r.strip_suffix('】')) {
            s = inner.trim().to_string();
        }
        if s == before {
            break;
        }
    }

    if s.is_empty() || is_default_session_title(&s) {
        return None;
    }

    // Reject single-char noise (except single CJK char is also too vague for a title)
    if s.chars().count() < 2 {
        return None;
    }

    Some(truncate_visual_width(&s, AI_TITLE_MAX_WIDTH))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_default_and_legacy_titles() {
        assert!(is_default_session_title(""));
        assert!(is_default_session_title("新对话"));
        assert!(is_default_session_title("新会话"));
        assert!(is_default_session_title("未命名会话"));
        assert!(is_default_session_title("New chat"));
        assert!(is_default_session_title("新会话 (分支)"));
        assert!(is_default_session_title("Session (fork) (fork)"));
        assert!(!is_default_session_title("优化侧边栏会话标题"));
        assert!(!is_default_session_title("Release review"));
    }

    #[test]
    fn fallback_cleans_markdown_commands_and_attachments() {
        assert_eq!(
            suggest_fallback_session_title("# 帮我修复登录跳转问题\n\n详细日志如下", &[], 0).as_deref(),
            Some("帮我修复登录跳转问题")
        );
        assert_eq!(
            suggest_fallback_session_title("/team 重构侧边栏组件并补齐测试", &[], 0).as_deref(),
            Some("重构侧边栏组件并补齐测试")
        );
        assert_eq!(
            suggest_fallback_session_title(
                "帮我看下这份报表\n[附件: sales.csv (art_1)]\ncol1,col2\n1,2",
                &[],
                0
            )
            .as_deref(),
            Some("帮我看下这份报表")
        );
        assert_eq!(
            suggest_fallback_session_title(
                "[附件: Q4财务报表.xlsx (id=art_2, 120000 bytes)]",
                &[],
                0
            )
            .as_deref(),
            Some("Q4财务报表.xlsx")
        );
        assert_eq!(
            suggest_fallback_session_title("", &["media_1798536393544_c77f4832.png".into()], 1)
                .as_deref(),
            Some("图片分析")
        );
        assert_eq!(
            suggest_fallback_session_title("", &[], 3).as_deref(),
            Some("分析 3 张图片")
        );
        assert_eq!(
            suggest_fallback_session_title("", &["架构设计图.png".into()], 1).as_deref(),
            Some("架构设计图.png")
        );
    }

    #[test]
    fn sanitizes_llm_generated_titles() {
        assert_eq!(
            sanitize_ai_session_title("标题：《优化侧边栏会话标题显示》。").as_deref(),
            Some("优化侧边栏会话标题显示")
        );
        assert_eq!(
            sanitize_ai_session_title("\"Fix login redirect bug\"\nSecond line ignored").as_deref(),
            Some("Fix login redirect bug")
        );
        assert_eq!(sanitize_ai_session_title("新对话"), None);
        assert_eq!(sanitize_ai_session_title("   "), None);
    }

    #[test]
    fn truncates_cjk_and_latin_cleanly() {
        let zh = suggest_fallback_session_title(
            "另外就是这个地方不管发什么都是显示新对话需要优化一下看看市面上怎么显示的",
            &[],
            0,
        )
        .unwrap();
        assert!(zh.ends_with('…'));
        assert!(visual_width(&zh) <= FALLBACK_MAX_WIDTH);

        let en = suggest_fallback_session_title(
            "Please help me refactor the sidebar session title display and add unit tests",
            &[],
            0,
        )
        .unwrap();
        assert!(en.ends_with('…'));
        assert!(visual_width(&en) <= FALLBACK_MAX_WIDTH);
    }
}
