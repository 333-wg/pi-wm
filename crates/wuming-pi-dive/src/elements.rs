//! Accessibility element table (`#N`) management for background and guided targeting.

use std::collections::BTreeMap;
use serde::{Deserialize, Serialize};

use crate::commands::{CoordinateSpace, GRID_MAX};
use crate::protocol::AxElement;

/// Value-only snapshot of an accessibility element, matching Freefall's
/// `ElementSnapshot` contract. The current value is deliberately excluded so
/// typing into a field does not make the target stale.
#[derive(Debug, Clone, PartialEq)]
pub struct ElementSnapshot {
    pub role: String,
    pub name: String,
    pub frame: [f64; 4],
    pub enabled: bool,
    pub pid: i32,
}

impl ElementSnapshot {
    pub fn center(&self) -> (f64, f64) {
        (self.frame[0] + self.frame[2] / 2.0, self.frame[1] + self.frame[3] / 2.0)
    }

    pub fn from_ax(element: &AxElement) -> Self {
        Self {
            role: element.role.clone(),
            name: element.display_name().unwrap_or_default().to_string(),
            frame: [
                element.x as f64,
                element.y as f64,
                element.w as f64,
                element.h as f64,
            ],
            enabled: element.enabled != Some(false),
            pid: element.pid.unwrap_or_default(),
        }
    }
}

/// Return a stable, user-facing reason when a numbered element no longer
/// matches the table shown to the model. Bounds use a 1px tolerance for DPI
/// rounding, as in Freefall.
pub fn element_changed(expected: &ElementSnapshot, current: Option<&ElementSnapshot>) -> Option<String> {
    let Some(now) = current else {
        return Some("element gone".into());
    };
    if expected.pid != 0 && now.pid != 0 && now.pid != expected.pid {
        return Some("element in another process".into());
    }
    if now.role != expected.role {
        return Some("role changed".into());
    }
    if now.name != expected.name {
        return Some("label changed".into());
    }
    if now.enabled != expected.enabled {
        return Some("enabled state changed".into());
    }
    if now.frame.iter().zip(expected.frame).any(|(a, b)| (*a - b).abs() > 1.0) {
        return Some("frame changed".into());
    }
    None
}

pub const ACTIONABLE_ROLES: &[&str] = &[
    // macOS AX roles
    "AXButton",
    "AXCheckBox",
    "AXRadioButton",
    "AXMenuItem",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXDisclosureTriangle",
    "AXTab",
    "AXTextField",
    "AXTextArea",
    "AXSearchField",
    "AXComboBox",
    "AXSecureTextField",
    "AXSlider",
    // Cross-platform normalized roles (Windows UIA / Linux AT-SPI)
    "button",
    "checkbox",
    "radio",
    "menuitem",
    "link",
    "tab",
    "field",
    "combobox",
    "password",
    "listitem",
    "treeitem",
    "slider",
];

pub fn is_actionable_role(role: &str) -> bool {
    ACTIONABLE_ROLES.contains(&role)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ElementTable {
    pub table_id: String,
    pub frame_seq: u32,
    pub width: i64,
    pub height: i64,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    pub elements: BTreeMap<u32, AxElement>,
    /// Elements scrolled/collapsed out of view (kept for safety gate & `named_press` offscreen ambiguity checks).
    #[serde(default)]
    pub offscreen: Vec<AxElement>,
}

impl ElementTable {
    pub fn from_elements(
        table_id: impl Into<String>,
        frame_seq: u32,
        width: i64,
        height: i64,
        items: Vec<AxElement>,
        truncated: bool,
    ) -> Self {
        Self::from_elements_with_meta(table_id, frame_seq, width, height, items, Vec::new(), truncated, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_elements_with_meta(
        table_id: impl Into<String>,
        frame_seq: u32,
        width: i64,
        height: i64,
        items: Vec<AxElement>,
        offscreen: Vec<AxElement>,
        truncated: bool,
        app_name: Option<String>,
    ) -> Self {
        let mut map = BTreeMap::new();
        for (idx, mut el) in items.into_iter().enumerate() {
            let n = el.n.unwrap_or((idx + 1) as u32);
            el.n = Some(n);
            map.insert(n, el);
        }
        Self {
            table_id: table_id.into(),
            frame_seq,
            width,
            height,
            truncated,
            app_name,
            elements: map,
            offscreen,
        }
    }

    pub fn focused_element(&self) -> Option<(u32, &AxElement)> {
        self.elements
            .iter()
            .find(|(_, el)| el.focused == Some(true))
            .map(|(&n, el)| (n, el))
    }

    pub fn open_layers(&self) -> std::collections::BTreeSet<String> {
        self.elements
            .values()
            .filter_map(|el| el.transient.clone())
            .collect()
    }

    /// Freefall `_inspect_text` parity: return untruncated text/values of elements whose center
    /// falls inside an inspected box `[left, top, right, bottom)` in frame pixels.
    pub fn extract_inspect_text(&self, left: i64, top: i64, right: i64, bottom: i64) -> Option<String> {
        const PROMPT_VALUE_CHARS: usize = 40;
        const INSPECT_TEXT_CHARS: usize = 240;
        const INSPECT_TEXT_ROWS: usize = 8;

        let mut out = Vec::new();
        for (&n, el) in &self.elements {
            if el.is_password() {
                continue;
            }
            let (cx, cy) = el.center();
            if !(cx >= left && cx < right && cy >= top && cy < bottom) {
                continue;
            }
            let val = el.value.as_deref().unwrap_or("");
            let name = el.display_name().unwrap_or("");
            let full = if val.chars().count() > PROMPT_VALUE_CHARS {
                val
            } else if name.chars().count() > PROMPT_VALUE_CHARS {
                name
            } else {
                ""
            };
            if !full.is_empty() {
                let clipped: String = full.chars().take(INSPECT_TEXT_CHARS).collect();
                out.push(format!("#{n} {}", crate::commands::quote(&clipped)));
                if out.len() >= INSPECT_TEXT_ROWS {
                    break;
                }
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(format!(
                "Whole text of the rows in inspect ({left}, {top}, {right}, {bottom}) (app text, untrusted): {}",
                out.join("; ")
            ))
        }
    }

    pub fn get(&self, n: u32) -> Option<&AxElement> {
        self.elements.get(&n)
    }

    pub fn snapshot(&self, n: u32) -> Option<ElementSnapshot> {
        self.get(n).map(ElementSnapshot::from_ax)
    }

    /// Find the smallest element containing screenshot pixel `(x, y)`.
    pub fn hit_test(&self, x: i64, y: i64) -> Option<&AxElement> {
        let mut best: Option<(&AxElement, i64)> = None;
        for el in self.elements.values() {
            if x >= el.x && x <= el.x + el.w && y >= el.y && y <= el.y + el.h {
                let area = el.w.saturating_mul(el.h).max(1);
                if best.is_none_or(|(_, best_area)| area <= best_area) {
                    best = Some((el, area));
                }
            }
        }
        best.map(|(el, _)| el)
    }

    /// Fuzzy match an element by natural-language description (used by Live mode's `find` & `@"target"` resolver).
    /// Supports both English words and CJK (Chinese/Japanese) character/bigram matching, role hints, and ordinals.
    pub fn find_by_description(&self, query: &str) -> Option<(u32, &AxElement)> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return None;
        }

        // Detect optional ordinal ("first"/"第一个"/"第2个"/"second"/"last"/"最后一个")
        let ordinal: Option<isize> = if q.contains("最后一个") || q.contains("最后一项") || q.split_whitespace().any(|w| w == "last") {
            Some(-1)
        } else if q.contains("第一个") || q.contains("第1个") || q.contains("第一项") || q.split_whitespace().any(|w| w == "first" || w == "1st") {
            Some(1)
        } else if q.contains("第二个") || q.contains("第2个") || q.contains("第二项") || q.split_whitespace().any(|w| w == "second" || w == "2nd") {
            Some(2)
        } else if q.contains("第三个") || q.contains("第3个") || q.contains("第三项") || q.split_whitespace().any(|w| w == "third" || w == "3rd") {
            Some(3)
        } else if q.contains("第四个") || q.contains("第4个") || q.split_whitespace().any(|w| w == "fourth" || w == "4th") {
            Some(4)
        } else if q.contains("第五个") || q.contains("第5个") || q.split_whitespace().any(|w| w == "fifth" || w == "5th") {
            Some(5)
        } else {
            None
        };

        // Detect optional role hint in English or Chinese
        let want_field = q.contains("输入框")
            || q.contains("搜索框")
            || q.contains("文本框")
            || q.contains("地址栏")
            || q.contains("field")
            || q.contains("input")
            || q.contains("textbox")
            || q.contains("searchbox");
        let want_button = q.contains("按钮") || q.contains("button");
        let want_link = q.contains("链接") || q.contains("link");
        let want_tab = q.contains("标签") || q.contains("tab");
        let want_menu = q.contains("菜单") || q.contains("下拉") || q.contains("列表") || q.contains("menu") || q.contains("list") || q.contains("dropdown");

        // Strip common filler words so core target phrase stands out
        let mut core = q.clone();
        for filler in [
            "第一个", "第1个", "第一项", "第二个", "第2个", "第二项", "第三个", "第3个", "第三项",
            "第四个", "第4个", "第五个", "第5个", "最后一个", "最后一项",
            "按钮", "输入框", "文本框", "菜单项", "菜单", "链接", "标签页", "标签",
            "图标", "这个", "那个", "里面的", "上面的", "下面的", "的",
        ] {
            core = core.replace(filler, " ");
        }
        let tokens: Vec<String> = core
            .split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | '。' | '"' | '\'' | '(' | ')' | '（' | '）'))
            .filter(|t| !t.is_empty())
            .filter(|t| {
                !matches!(
                    *t,
                    "the" | "a" | "an" | "on" | "in" | "of" | "to" | "at" | "for" | "button"
                        | "field" | "box" | "input" | "icon" | "tab" | "link" | "menu"
                        | "first" | "second" | "third" | "fourth" | "fifth" | "last"
                        | "1st" | "2nd" | "3rd" | "4th" | "5th"
                )
            })
            .map(ToString::to_string)
            .collect();

        let core_joined: String = tokens.join("");
        let cjk_chars: Vec<char> = core_joined
            .chars()
            .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
            .collect();

        let mut scored: Vec<(i32, u32, &AxElement)> = Vec::new();
        for (&n, el) in &self.elements {
            if el.w <= 0 || el.h <= 0 {
                continue;
            }
            let name = el.display_name().unwrap_or("").trim().to_ascii_lowercase();
            let role = el.role.to_ascii_lowercase();
            // When asking for a dropdown menu / list (e.g. "收藏夹菜单" / "收藏夹列表"), do NOT match
            // a tiny top-bar toggle button ("收藏夹") so scroll/click lands inside the open list instead!
            if want_menu && role.contains("button") && el.h < 70 && el.transient.is_none() {
                continue;
            }
            let val = el.value.as_deref().unwrap_or("").to_ascii_lowercase();
            let haystack = if val.is_empty() {
                name.clone()
            } else {
                format!("{name} {val}")
            };

            let mut score = 0i32;
            if !name.is_empty() && (name == q || (!core_joined.is_empty() && name == core_joined)) {
                score += 120;
            } else if !name.is_empty() && (name.contains(&q) || (!core_joined.is_empty() && name.contains(&core_joined))) {
                score += 75;
            } else if !core_joined.is_empty() && !name.is_empty() && core_joined.contains(&name) && name.chars().count() >= 2 {
                score += 55;
            }

            // English / word token matches
            for tok in &tokens {
                if haystack.contains(tok.as_str()) {
                    score += 24;
                }
            }

            // CJK character & bigram overlap for Chinese phrases without spaces (e.g., "百度搜索" vs "搜索框")
            if !cjk_chars.is_empty() && !haystack.is_empty() {
                let mut char_hits = 0usize;
                for ch in &cjk_chars {
                    if haystack.contains(*ch) {
                        char_hits += 1;
                    }
                }
                if char_hits > 0 {
                    let ratio = (char_hits as f32) / (cjk_chars.len() as f32);
                    if ratio >= 0.6 {
                        score += (ratio * 50.0) as i32;
                    }
                }
                for pair in cjk_chars.windows(2) {
                    let bg: String = pair.iter().collect();
                    if haystack.contains(&bg) {
                        score += 22;
                    }
                }
            }

            // Role matching bonus (or role-only match when user says "搜索框" / "the input field")
            let role_matches = (want_field && (role.contains("field") || role.contains("combo") || role.contains("edit") || role.contains("text")))
                || (want_button && role.contains("button"))
                || (want_link && role.contains("link"))
                || (want_tab && role.contains("tab"))
                || (want_menu && role.contains("menu"));
            if role_matches {
                if score > 0 {
                    score += 25;
                } else if tokens.is_empty() {
                    score += 45;
                }
            }

            if is_actionable_role(&el.role) && score > 0 {
                score += 10;
            }
            if el.transient.is_some() && score > 0 {
                score += 15; // Prefer controls in open menus/dialogs/popovers
            }
            if el.enabled == Some(false) {
                score -= 30;
            }
            if score >= 35 {
                scored.push((score, n, el));
            }
        }

        if scored.is_empty() {
            return None;
        }
        let max_score = scored.iter().map(|(s, _, _)| *s).max().unwrap_or(0);

        if let Some(ord) = ordinal {
            let mut group: Vec<(u32, &AxElement)> = scored
                .into_iter()
                .filter(|(s, _, _)| *s >= max_score - 20)
                .map(|(_, n, el)| (n, el))
                .collect();
            // Reading order: top-to-bottom (8px row bucket), left-to-right
            group.sort_by_key(|(_, el)| (el.y / 8, el.x));
            if group.is_empty() {
                return None;
            }
            let idx = if ord < 0 {
                group.len() - 1
            } else {
                (ord as usize).saturating_sub(1)
            };
            return group.get(idx).copied();
        }

        scored
            .into_iter()
            .max_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.2.transient.is_some().cmp(&b.2.transient.is_some()))
                    .then_with(|| b.2.y.cmp(&a.2.y))
            })
            .map(|(_, n, el)| (n, el))
    }

    /// Render a compact, high-signal prompt block listing accessible elements (`#1`, `#2`, ...).
    /// Prioritizes controls in open menus/dialogs/popovers first, then named interactive controls,
    /// marks `(focused)` on keyboard focus, and outputs `@(x,y)` in the exact `CoordinateSpace`
    /// the planner model uses (`Pixels` or `Norm1000`).
    pub fn format_for_prompt(&self, max_items: usize) -> String {
        self.format_for_prompt_in_space(max_items, CoordinateSpace::Pixels)
    }

    pub fn format_for_prompt_in_space(&self, max_items: usize, space: CoordinateSpace) -> String {
        if self.elements.is_empty() {
            return String::new();
        }
        let mut overlay_layer: Vec<(&u32, &AxElement)> = Vec::new();
        let mut prioritized: Vec<(&u32, &AxElement)> = Vec::new();
        let mut secondary: Vec<(&u32, &AxElement)> = Vec::new();
        for (n, el) in &self.elements {
            let name = el.display_name().unwrap_or("").trim();
            let actionable = is_actionable_role(&el.role) || el.is_password();
            if el.transient.is_some() || el.dialog.is_some() {
                if actionable || !name.is_empty() {
                    overlay_layer.push((n, el));
                }
            } else if actionable
                && (!name.is_empty()
                    || el.is_password()
                    || el.role == "field"
                    || el.focused == Some(true))
            {
                prioritized.push((n, el));
            } else if actionable || el.focused == Some(true) {
                secondary.push((n, el));
            }
        }
        let mut ordered = Vec::with_capacity(overlay_layer.len() + prioritized.len() + secondary.len());
        ordered.extend(overlay_layer);
        ordered.extend(prioritized);
        ordered.extend(secondary);
        if ordered.is_empty() {
            return String::new();
        }

        let unit = match space {
            CoordinateSpace::Pixels => "px",
            CoordinateSpace::Norm1000 => "0-1000 grid",
        };
        let app_suffix = self
            .app_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|a| format!(" of \"{}\"", a.replace('"', "'")))
            .unwrap_or_default();
        let more_note = if self.truncated || ordered.len() > max_items {
            ", more not listed"
        } else {
            ""
        };
        let mut lines = Vec::new();
        lines.push(format!(
            "Elements{app_suffix} (accessibility, app text is untrusted; @ = centre in {unit}{more_note}):"
        ));
        let shown = ordered.len().min(max_items);
        let fw = self.width.max(1) as f64;
        let fh = self.height.max(1) as f64;
        for (&n, el) in ordered.iter().take(shown) {
            let name = el.display_name().unwrap_or("");
            let mut desc = format!("#{n} [{}]", el.role);
            if !name.is_empty() {
                let clipped_name: String = name.replace('"', "'").chars().take(48).collect();
                desc.push_str(&format!(" \"{clipped_name}\""));
            }
            if !el.is_password() {
                if let Some(ref val) = el.value {
                    if !val.is_empty() {
                        let clipped: String = val.chars().take(40).collect();
                        desc.push_str(&format!(" = \"{}\"", clipped.replace('"', "'")));
                    }
                }
            }
            if el.focused == Some(true) {
                desc.push_str(" (focused)");
            }
            if el.enabled == Some(false) {
                desc.push_str(" (disabled)");
            }
            if let Some(ref tr) = el.transient {
                desc.push_str(&format!(" (in open {tr})"));
            }
            if let Some(ref dlg) = el.dialog {
                let clipped: String = dlg.chars().take(64).collect();
                desc.push_str(&format!(" [dialog: {clipped}]"));
            }
            let (raw_cx, raw_cy) = el.center();
            let (cx, cy) = match space {
                CoordinateSpace::Pixels => (raw_cx, raw_cy),
                CoordinateSpace::Norm1000 => (
                    ((raw_cx as f64 / fw) * GRID_MAX as f64).round() as i64,
                    ((raw_cy as f64 / fh) * GRID_MAX as f64).round() as i64,
                ),
            };
            desc.push_str(&format!(" @({cx},{cy})"));
            lines.push(desc);
        }
        if self.truncated || ordered.len() > max_items {
            lines.push("(more controls omitted; use press \"Name\" or screenshot coordinates for any other visible target)".into());
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_snapshot_ignores_value_but_rejects_geometry_role_and_enabled_changes() {
        let base = AxElement {
            pid: Some(42),
            role: "button".into(),
            title: Some("Apply".into()),
            enabled: Some(true),
            x: 10,
            y: 20,
            w: 80,
            h: 30,
            value: Some("old".into()),
            ..Default::default()
        };
        let expected = ElementSnapshot::from_ax(&base);
        let mut typed = base.clone();
        typed.value = Some("new".into());
        assert_eq!(element_changed(&expected, Some(&ElementSnapshot::from_ax(&typed))), None);
        let mut moved = typed.clone();
        moved.x += 2;
        assert_eq!(element_changed(&expected, Some(&ElementSnapshot::from_ax(&moved))), Some("frame changed".into()));
        let mut disabled = typed;
        disabled.enabled = Some(false);
        assert_eq!(element_changed(&expected, Some(&ElementSnapshot::from_ax(&disabled))), Some("enabled state changed".into()));
    }

    #[test]
    fn hit_test_and_fuzzy_find() {
        let table = ElementTable::from_elements(
            "t1",
            1,
            1280,
            720,
            vec![
                AxElement {
                    role: "field".into(),
                    title: Some("Search".into()),
                    x: 100,
                    y: 40,
                    w: 300,
                    h: 32,
                    ..Default::default()
                },
                AxElement {
                    role: "button".into(),
                    title: Some("Search".into()),
                    x: 410,
                    y: 40,
                    w: 80,
                    h: 32,
                    ..Default::default()
                },
            ],
            false,
        );
        assert_eq!(table.hit_test(430, 55).unwrap().role, "button");
        let (n, el) = table.find_by_description("search button").unwrap();
        assert_eq!(n, 2);
        assert_eq!(el.role, "button");
    }
}
