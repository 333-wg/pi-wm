//! Multi-task list parser and sequential runner — 1:1 Rust port of Freefall's `tasks/queue.py`.
//!
//! Supports:
//! - Numbered or bulleted lists (`1. open Notepad\n2. open Chrome`)
//! - Markdown checklists (`- [ ] task A`, skipping already-checked `- [x] task B`)
//! - Explicit Chinese / Japanese task lists (`任务清单：\n1、打开记事本\n2、打开浏览器`)
//! - Optional `keep going if one fails` / `失败继续` / `出错继续` line
//! - Strict safety: never splits a single multi-step procedure (`Steps:` / conditional `如果...则...`)

use std::sync::OnceLock;

use regex::Regex;

pub const MAX_ITEMS: usize = 20;
pub const ALL_CHECKED: &str = "列表里的所有任务都已经勾选完成，没有待执行项。";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskList {
    pub items: Vec<String>,
    pub keep_going: bool,
    pub checked: Vec<String>,
}

fn item_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:\d{1,2}[.)]|[-*•])\s+(\S.*?)\s*$").unwrap())
}

fn box_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[([ xX])\]\s+(\S.*)$").unwrap())
}

fn heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?:please[,\s]+)?(?:(?:do|run)\s+(?:these|the\s+following)(?:\s+(?:tasks|things))?|(?:my\s+)?(?:tasks|to-?dos|todo\s+list|to\s+do\s+list))(?:\s+(?:in\s+order|one\s+(?:after|by)\s+(?:another|one)|for\s+me))?\s*:\s*$",
        )
        .unwrap()
    })
}

fn cjk_heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:任务清单|任务列表|任務清單|任務列表|タスク一覧|タスクリスト)\s*[:：]$").unwrap())
}

fn cjk_item_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:（([0-9０-９]{1,2}|[一二三四五六七八九十]{1,2})）|([0-9０-９]{1,2}|[一二三四五六七八九十]{1,2})[、．.）)])\s*(\S.*)$").unwrap()
    })
}

fn cjk_dependency_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:如果|若|假如|仅当|僅當|只有|除非|否则|否則|然后|然後|才|もし|ただし)|[后後]\s*(?:[,，、;；]|$|再|才|请|請|方可|发[送给]|發[送給]|下单|下單|に)|的[话話](?:[,，、]|就|才|$)|\b(?:if|unless|when|then|otherwise)\b",
        )
        .unwrap()
    })
}

fn cjk_reference_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"下列|如下|下記|上記|原样|原樣|上一[行条條项項]|下面|[后後]面|以下").unwrap()
    })
}

fn keep_going_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?:(?:please[,\s]+)?(?:keep\s+going|continue|carry\s+on|go\s+on|(?:do\s+not|don'?t|never)\s+stop)(?:\s+even)?\s+(?:if|when|on|after)(?:\s+(?:one|a\s+task|any\s+task|one\s+of\s+them|any\s+of\s+them|a\s+step|any|anything|something|it))?\s+(?:fails?|failed|errors?|failures?|goes\s+wrong|is\s+refused|gets\s+refused|refusals?)|(?:如果)?(?:有|某(?:个|项))?(?:失败|出错|报错)(?:也|就)?继续(?:执行)?|失败继续|出错继续)[\s.!。！]*$",
        )
        .unwrap()
    })
}

fn parse_cjk_number(num: &str) -> Option<usize> {
    let ascii: String = num
        .chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32('0' as u32 + (c as u32 - '０' as u32)).unwrap_or(c),
            other => other,
        })
        .collect();
    if let Ok(v) = ascii.parse::<usize>() {
        return Some(v);
    }
    const HAN: &[(&str, usize)] = &[
        ("一", 1), ("二", 2), ("三", 3), ("四", 4), ("五", 5),
        ("六", 6), ("七", 7), ("八", 8), ("九", 9), ("十", 10),
        ("十一", 11), ("十二", 12), ("十三", 13), ("十四", 14), ("十五", 15),
        ("十六", 16), ("十七", 17), ("十八", 18), ("十九", 19), ("二十", 20),
    ];
    HAN.iter().find_map(|&(k, v)| (k == num).then_some(v))
}

fn split_cjk_list(lines: &[&str]) -> Option<TaskList> {
    let mut keep_going = false;
    let mut content_lines: Vec<&str> = Vec::new();
    for &ln in lines {
        if keep_going_re().is_match(ln) {
            keep_going = true;
        } else {
            content_lines.push(ln);
        }
    }
    if !(2..=MAX_ITEMS).contains(&content_lines.len()) {
        return None;
    }
    let mut items = Vec::with_capacity(content_lines.len());
    for (idx, &ln) in content_lines.iter().enumerate() {
        let caps = cjk_item_re().captures(ln.trim())?;
        let num_str = caps.get(1).or_else(|| caps.get(2))?.as_str();
        if parse_cjk_number(num_str) != Some(idx + 1) {
            return None;
        }
        let text = caps.get(3)?.as_str().trim();
        if text.is_empty()
            || text.ends_with([':', '：', ',', '，', '、'])
            || text.starts_with('再')
            || cjk_dependency_re().is_match(text)
            || cjk_reference_re().is_match(text)
        {
            return None;
        }
        if text.matches('"').count() % 2 != 0 || text.matches('`').count() % 2 != 0 {
            return None;
        }
        items.push(text.to_string());
    }
    Some(TaskList {
        items,
        keep_going,
        checked: Vec::new(),
    })
}

/// Split a multi-task list request into sequential tasks, or `None` when `text` is a single task.
/// Returns `Some(TaskList { items: [], checked: [...] })` when every checklist item is already checked.
pub fn split_task_list(text: &str) -> Option<TaskList> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 2 {
        return None;
    }
    if cjk_heading_re().is_match(lines[0]) {
        return split_cjk_list(&lines[1..]);
    }
    let mut items = Vec::new();
    let mut checked = Vec::new();
    let mut keep_going = false;
    for (i, &line) in lines.iter().enumerate() {
        if let Some(caps) = item_re().captures(line) {
            let body = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
            if let Some(bc) = box_re().captures(body) {
                let mark = bc.get(1).map(|m| m.as_str()).unwrap_or(" ");
                let task_body = bc.get(2).map(|m| m.as_str()).unwrap_or("").trim();
                if mark == " " {
                    items.push(task_body.to_string());
                } else {
                    checked.push(task_body.to_string());
                }
            } else {
                items.push(body.to_string());
            }
        } else if keep_going_re().is_match(line) {
            keep_going = true;
        } else if i == 0 && heading_re().is_match(line) {
            continue;
        } else {
            return None;
        }
    }
    if items.len() + checked.len() < 2 || items.len() > MAX_ITEMS {
        return None;
    }
    Some(TaskList {
        items,
        keep_going,
        checked,
    })
}

#[derive(Debug, Clone, Default)]
pub struct ListSummary {
    pub ran: Vec<(String, String)>,
    pub not_run: Vec<String>,
    pub why: String,
}

impl ListSummary {
    pub fn format_report(&self, total: usize) -> String {
        let done = self.ran.iter().filter(|(_, s)| s == "done").count();
        let head = format!("任务清单执行完成：已完成 {done}/{total} 项");
        if self.not_run.is_empty() {
            let failed: Vec<&str> = self
                .ran
                .iter()
                .filter(|(_, s)| s != "done" && s != "skipped")
                .map(|(t, _)| t.as_str())
                .collect();
            if failed.is_empty() {
                head
            } else {
                format!("{head}；未完成：{}", failed.join("；"))
            }
        } else {
            let rest = self.not_run.join("；");
            if self.why == "stopped" {
                format!("{head}；已停止，未启动：{rest}")
            } else {
                format!(
                    "{head}；{}，以下任务未启动：{rest}（可在末尾加上「失败继续」跳过失败项）",
                    self.why
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_numbered_markdown_checklist_and_cjk_task_lists() {
        let list = split_task_list("Tasks:\n1. open Notepad\n2. open Chrome\nkeep going if one fails").unwrap();
        assert_eq!(list.items, vec!["open Notepad", "open Chrome"]);
        assert!(list.keep_going);

        let chk = split_task_list("- [x] already done\n- [ ] open Calculator").unwrap();
        assert_eq!(chk.checked, vec!["already done"]);
        assert_eq!(chk.items, vec!["open Calculator"]);

        let all_done = split_task_list("- [x] first\n- [x] second").unwrap();
        assert!(all_done.items.is_empty());
        assert_eq!(all_done.checked.len(), 2);

        let zh = split_task_list("任务清单：\n1、打开记事本\n2、打开计算器\n失败继续").unwrap();
        assert_eq!(zh.items, vec!["打开记事本", "打开计算器"]);
        assert!(zh.keep_going);

        // Single-task procedure with non-list heading must NOT be split!
        assert!(split_task_list("Steps:\n1. open Chrome\n2. search weather").is_none());
        // Dependent CJK steps stay a single task
        assert!(split_task_list("任务清单：\n1、打开微信\n2、然后给张三发消息").is_none());
    }
}
