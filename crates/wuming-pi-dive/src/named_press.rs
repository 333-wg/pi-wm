//! `press "Name"` and `press <role> "Name"` — 1:1 Rust port of Freefall's `named_press.py`.
//!
//! Resolves a control by its exact visible name (and optional role) against the LIVE
//! accessibility element table when the line executes — even if that control had not
//! appeared yet when the planner wrote its reply (`open "Settings"` -> `press "Bluetooth"`).
//!
//! Safety & precision guarantees matching Freefall:
//! - Never guesses between two controls of the same name (`ambiguous`)
//! - Refuses if another matching control is scrolled out of view (`hidden`)
//! - Refuses password fields (`secure`) and disabled controls (`disabled`)
//! - Refuses pressing behind a newly-opened menu/popover/sheet/dialog (`behind_layer`)
//! - Prefers matching controls inside open layers over background controls of the same name
//! - Supports open-layer text rows (e.g. GitHub label menus) and prefix matching (`"bug"` -> `"bug Popular"`)
//! - Supports search-results-page title prefix matching (2+ words) and video `"Skip Ad"` matching
//! - Returns rich refusal feedback listing up to 6 near candidates + truncated-table hints

use std::collections::BTreeSet;
use std::sync::OnceLock;

use regex::Regex;

use crate::elements::ElementTable;
use crate::protocol::AxElement;

/// How long a named press waits for its control to appear (seconds).
pub const NAMED_WAIT_S: f64 = 6.0;
/// How long an already-visible refusal (ambiguous/hidden/secure/behind_layer) waits before reporting.
pub const NAMED_SEEN_S: f64 = 1.5;
/// Quiet settle duration before pressing a newly appeared control (seconds).
pub const NAMED_QUIET_S: f64 = 0.25;
/// Slightly longer settle on search results pages as rows stream in.
pub const RESULTS_QUIET_S: f64 = 0.50;
/// Maximum candidate rows listed in refusal feedback.
pub const MAX_CANDIDATES: usize = 6;
/// Truncated prompt label threshold (matching `elements.rs`).
const PROMPT_VALUE_CHARS: usize = 48;

pub const CUT_SHORT: &str = "(the table was cut short)";
pub const CUT_SHORT_HINT: &str = " The element list was cut short, so a control you see in the screenshot may have no row and no name finds it: use the app's menu bar or its keyboard shortcut, or click it at its place in the screenshot, rather than pressing that name again.";

const PRESSABLE_ROLES: &[&str] = &[
    "AXButton",
    "AXCheckBox",
    "AXRadioButton",
    "AXMenuItem",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXTab",
    "AXDisclosureTriangle",
    "button",
    "link",
    "tab",
    "menuitem",
    "checkbox",
    "radio",
];

const NOT_ACTED_ON: &[&str] = &[
    "statictext",
    "text",
    "label",
    "image",
    "group",
    "heading",
    "scrollarea",
    "splitgroup",
    "toolbar",
    "window",
    "webarea",
    "layoutarea",
    "layoutitem",
    "unknown",
    "element",
];

const TEXT_ROW_ROLES: &[&str] = &["statictext", "text", "label"];
const ROW_WORDS: &[&str] = &["row", "item", "menuitem"];
const ADDRESS_ROLES: &[&str] = &["textfield", "searchfield", "textarea", "combobox", "field"];
const CHROME_NAMES: &[&str] = &["WindowSharingSessionButton"];

/// Normalize a role word written in `press <role> "Name"` to canonical role category, or `None`.
pub fn role_word(word: &str) -> Option<&'static str> {
    let clean: String = word
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-'))
        .collect();
    match clean.as_str() {
        "button" | "btn" | "按钮" => Some("button"),
        "link" | "链接" => Some("link"),
        "tab" | "标签" | "标签页" => Some("tab"),
        "checkbox" | "check" | "toggle" | "switch" | "复选框" | "开关" => Some("checkbox"),
        "radio" | "radiobutton" | "option" | "单选" | "选项" => Some("radio"),
        "menuitem" | "菜单项" => Some("menuitem"),
        "menu" | "菜单" => Some("menu"),
        "popup" | "popupbutton" | "dropdown" | "combobox" | "下拉" => Some("popup"),
        "field" | "textfield" | "textbox" | "input" | "searchfield" | "输入框" | "搜索框" => Some("field"),
        "row" | "listitem" | "行" => Some("row"),
        "cell" | "单元格" => Some("cell"),
        "item" | "file" | "folder" | "icon" | "项目" => Some("item"),
        "disclosure" => Some("disclosure"),
        _ => None,
    }
}

pub fn normalized_role(el: &AxElement) -> String {
    let r = el.role.trim();
    let stripped = r.strip_prefix("AX").unwrap_or(r);
    stripped
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-'))
        .collect::<String>()
        .to_ascii_lowercase()
}

fn role_word_matches_norm(role_cat: &str, norm_role: &str) -> bool {
    match role_cat {
        "button" => matches!(norm_role, "button" | "menubutton" | "popupbutton"),
        "link" => norm_role == "link",
        "tab" => matches!(norm_role, "tab" | "radiobutton" | "tabitem" | "pagetab"),
        "checkbox" => matches!(norm_role, "checkbox" | "switch" | "togglebutton"),
        "radio" => matches!(norm_role, "radiobutton" | "radio"),
        "menuitem" => matches!(norm_role, "menuitem" | "menubaritem"),
        "menu" => matches!(norm_role, "menubutton" | "menubaritem" | "popupbutton"),
        "popup" => matches!(norm_role, "popupbutton" | "combobox"),
        "field" => matches!(
            norm_role,
            "textfield" | "searchfield" | "textarea" | "combobox" | "edit" | "text" | "entry" | "field"
        ),
        "row" => matches!(norm_role, "row" | "cell" | "listitem" | "outlinerow" | "dataitem"),
        "cell" => matches!(norm_role, "cell" | "row" | "listitem" | "dataitem"),
        "item" => matches!(
            norm_role,
            "cell" | "row" | "listitem" | "image" | "group" | "dataitem"
        ),
        "disclosure" => norm_role == "disclosuretriangle",
        _ => false,
    }
}

pub fn is_chrome(el: &AxElement) -> bool {
    [el.title.as_deref(), el.label.as_deref(), el.id.as_deref()]
        .into_iter()
        .flatten()
        .any(|s| CHROME_NAMES.contains(&s))
}

/// Normalize a control name for comparison (case-folded, collapsed spaces, trailing ellipsis stripped).
pub fn same_name(name: &str) -> String {
    let collapsed = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    collapsed
        .trim_end_matches('…')
        .trim_end_matches("...")
        .trim()
        .to_string()
}

fn is_pressable(el: &AxElement) -> bool {
    PRESSABLE_ROLES.contains(&el.role.as_str())
}

fn is_layer_row(el: &AxElement) -> bool {
    el.transient.is_some()
        && TEXT_ROW_ROLES.contains(&normalized_role(el).as_str())
        && el.display_name().is_some()
}

fn role_matches(el: &AxElement, role: Option<&str>) -> bool {
    let nr = normalized_role(el);
    match role {
        None => is_pressable(el) || !NOT_ACTED_ON.contains(&nr.as_str()) || is_layer_row(el),
        Some(cat) => {
            role_word_matches_norm(cat, &nr) || (ROW_WORDS.contains(&cat) && is_layer_row(el))
        }
    }
}

fn element_all_names(el: &AxElement) -> Vec<&str> {
    [
        el.title.as_deref(),
        el.label.as_deref(),
        el.placeholder.as_deref(),
        el.id.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .collect()
}

fn named(el: &AxElement, want: &str) -> bool {
    if let Some(first) = el.display_name() {
        return same_name(first) == want;
    }
    element_all_names(el).into_iter().any(|n| same_name(n) == want)
}

fn leads_layer_row(el: &AxElement, want: &str) -> bool {
    let Some(first) = el.display_name() else {
        return false;
    };
    el.transient.is_some() && same_name(first).starts_with(&format!("{want} "))
}

fn results_address_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)/results\?|/search\?|[?&](?:q|query|search_query|k|p|text|wd)=").unwrap()
    })
}

pub fn results_address<'a>(table: &'a ElementTable) -> Option<&'a str> {
    for el in table.elements.values() {
        let nr = normalized_role(el);
        if ADDRESS_ROLES.contains(&nr.as_str()) {
            let name = el.display_name().unwrap_or("").to_ascii_lowercase();
            if name.contains("address")
                || name.contains("smart search")
                || name.contains("地址")
                || name.contains("搜索栏")
            {
                if let Some(val) = el.value.as_deref() {
                    if results_address_re().is_match(val) {
                        return Some(val);
                    }
                }
            }
        }
    }
    None
}

fn starts_result(el: &AxElement, want: &str) -> bool {
    let word_count = want.split_whitespace().count();
    let is_cjk = want.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
    if (!is_cjk && word_count < 2) || (is_cjk && want.chars().count() < 3) {
        return false;
    }
    let nr = normalized_role(el);
    if !role_word_matches_norm("link", &nr) && !role_word_matches_norm("row", &nr) {
        return false;
    }
    let Some(full) = el.display_name() else {
        return false;
    };
    let title = same_name(full);
    if let Some(rest) = title.strip_prefix(want) {
        if rest.is_empty() || !rest.chars().next().is_some_and(char::is_alphanumeric) {
            return true;
        }
    }
    if full.chars().count() > PROMPT_VALUE_CHARS {
        let prefix: String = full.chars().take(PROMPT_VALUE_CHARS).collect();
        if same_name(&prefix) == want {
            return true;
        }
    }
    false
}

fn ad_mark_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:sponsored|skip\s+ads?|ad(?:\s*[·•]|\s+\d+\s+of\s+\d+)?|advertisement|跳过广告|广告)").unwrap()
    })
}

fn skips_ad(el: &AxElement, want: &str, ad_present: bool) -> bool {
    let nr = normalized_role(el);
    if !role_word_matches_norm("button", &nr) && !role_word_matches_norm("link", &nr) {
        return false;
    }
    let name = same_name(el.display_name().unwrap_or(""));
    let is_skip_name = matches!(name.as_str(), "skip ad" | "skip ads" | "跳过广告");
    let want_skip = matches!(want, "skip" | "skip ad" | "skip ads" | "跳过广告" | "跳过");
    is_skip_name || (matches!(name.as_str(), "skip" | "跳过") && want_skip && ad_present)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveKind {
    Found,
    Missing,
    Ambiguous,
    Disabled,
    Secure,
    Hidden,
    BehindLayer,
    NoTable,
}

impl ResolveKind {
    pub fn is_seen_refusal(&self) -> bool {
        matches!(
            self,
            ResolveKind::Ambiguous
                | ResolveKind::Hidden
                | ResolveKind::Secure
                | ResolveKind::BehindLayer
        )
    }
}

#[derive(Debug, Clone)]
pub struct Resolution {
    pub n: Option<u32>,
    pub reason: String,
    pub kind: ResolveKind,
    pub candidates: Vec<String>,
    pub by_start: bool,
}

impl Resolution {
    pub fn found(&self) -> bool {
        self.n.is_some()
    }
}

fn format_row(n: u32, el: &AxElement) -> String {
    let nr = normalized_role(el);
    let label = el
        .display_name()
        .map(|s| {
            let clipped: String = s.chars().take(48).collect();
            format!(" \"{}\"", clipped.replace('"', "'"))
        })
        .unwrap_or_default();
    let off = if el.enabled == Some(false) { " (disabled)" } else { "" };
    let where_str = el
        .transient
        .as_deref()
        .map(|l| format!(" (in open {l})"))
        .unwrap_or_default();
    format!("#{n} {nr}{label}{off}{where_str}")
}

fn near_candidates(table: &ElementTable, want: &str, role: Option<&str>) -> Vec<String> {
    let words: Vec<&str> = want.split_whitespace().collect();
    let mut out = Vec::new();
    for (&n, el) in &table.elements {
        if is_chrome(el) || el.is_password() {
            continue;
        }
        let name = same_name(el.display_name().unwrap_or(""));
        if name.is_empty() {
            continue;
        }
        if name.contains(want)
            || want.contains(&name)
            || (!words.is_empty() && words.iter().all(|w| name.contains(w)))
        {
            if role.is_none() || role_matches(el, role) || is_pressable(el) {
                out.push(format_row(n, el));
                if out.len() >= MAX_CANDIDATES {
                    break;
                }
            }
        }
    }
    out
}

/// Resolve `press "Name"` or `press <role> "Name"` against `table`.
/// `seen_layers`: open layers visible to the planner when it emitted the line (`None` when current).
pub fn resolve(
    table: Option<&ElementTable>,
    name: &str,
    role: Option<&str>,
    seen_layers: Option<&BTreeSet<String>>,
) -> Resolution {
    let Some(table) = table else {
        return Resolution {
            n: None,
            reason: "no element table for the screen now".into(),
            kind: ResolveKind::NoTable,
            candidates: Vec::new(),
            by_start: false,
        };
    };
    let want = same_name(name);
    if want.is_empty() {
        return Resolution {
            n: None,
            reason: "the name is empty".into(),
            kind: ResolveKind::Missing,
            candidates: Vec::new(),
            by_start: false,
        };
    }

    let what = match role {
        Some(r) => format!("{r} \"{name}\""),
        None => format!("\"{name}\""),
    };

    let visible: Vec<(u32, &AxElement)> = table
        .elements
        .iter()
        .filter(|(_, el)| !is_chrome(el))
        .map(|(&n, el)| (n, el))
        .collect();

    let named_all: Vec<(u32, &AxElement)> = visible
        .iter()
        .copied()
        .filter(|(_, el)| named(el, &want))
        .collect();
    let mut hits: Vec<(u32, &AxElement)> = named_all
        .iter()
        .copied()
        .filter(|(_, el)| role_matches(el, role))
        .collect();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum MatchMode {
        Exact,
        SkipAd,
        LayerPrefix,
        ResultPrefix,
    }
    let mut mode = MatchMode::Exact;

    if hits.is_empty() {
        if matches!(want.as_str(), "skip" | "skip ad" | "skip ads" | "跳过广告" | "跳过") {
            let ad_present = visible.iter().any(|(_, el)| {
                let txt = el.value.as_deref().or_else(|| el.display_name()).unwrap_or("");
                ad_mark_re().is_match(txt)
            });
            let skip_hits: Vec<(u32, &AxElement)> = visible
                .iter()
                .copied()
                .filter(|(_, el)| skips_ad(el, &want, ad_present) && role_matches(el, role))
                .collect();
            if !skip_hits.is_empty() {
                hits = skip_hits;
                mode = MatchMode::SkipAd;
            }
        } else {
            let layer_hits: Vec<(u32, &AxElement)> = visible
                .iter()
                .copied()
                .filter(|(_, el)| leads_layer_row(el, &want) && role_matches(el, role))
                .collect();
            if !layer_hits.is_empty() {
                hits = layer_hits;
                mode = MatchMode::LayerPrefix;
            } else if results_address(table).is_some() {
                let res_hits: Vec<(u32, &AxElement)> = visible
                    .iter()
                    .copied()
                    .filter(|(_, el)| starts_result(el, &want) && role_matches(el, role))
                    .collect();
                if !res_hits.is_empty() {
                    hits = res_hits;
                    mode = MatchMode::ResultPrefix;
                }
            }
        }
    }

    let leading = matches!(mode, MatchMode::LayerPrefix | MatchMode::ResultPrefix);
    let by_start = mode == MatchMode::ResultPrefix;

    if hits.iter().any(|(_, el)| el.is_password()) {
        return Resolution {
            n: None,
            reason: format!("{what} is a password field: it is never pressed by name"),
            kind: ResolveKind::Secure,
            candidates: Vec::new(),
            by_start: false,
        };
    }

    let layers_now: BTreeSet<String> = visible
        .iter()
        .filter_map(|(_, el)| el.transient.clone())
        .collect();
    if !hits.is_empty() && !layers_now.is_empty() {
        let on_top: Vec<(u32, &AxElement)> = hits
            .iter()
            .copied()
            .filter(|(_, el)| el.transient.is_some())
            .collect();
        let new_layers: Vec<String> = match seen_layers {
            Some(seen) => layers_now.difference(seen).cloned().collect(),
            None => Vec::new(),
        };
        if !new_layers.is_empty() && on_top.is_empty() {
            let dlg = visible
                .iter()
                .find_map(|(_, el)| el.transient.as_ref().and(el.dialog.as_deref()))
                .unwrap_or("");
            let shown = if dlg.is_empty() {
                String::new()
            } else {
                let clip: String = dlg.chars().take(120).collect();
                format!(": {clip}")
            };
            let rows: Vec<String> = visible
                .iter()
                .filter(|(_, el)| el.transient.is_some() && is_pressable(el))
                .take(MAX_CANDIDATES)
                .map(|&(n, el)| format_row(n, el))
                .collect();
            return Resolution {
                n: None,
                reason: format!("a {} opened over {what}{shown}", new_layers[0]),
                kind: ResolveKind::BehindLayer,
                candidates: rows,
                by_start: false,
            };
        }
        if !on_top.is_empty() {
            hits = on_top;
        }
    }

    if hits.len() > 1 {
        let reason = if leading {
            format!("{} rows start with {what}", hits.len())
        } else {
            format!("{} controls are called {what}", hits.len())
        };
        return Resolution {
            n: None,
            reason,
            kind: ResolveKind::Ambiguous,
            candidates: hits
                .iter()
                .take(MAX_CANDIDATES)
                .map(|&(n, el)| format_row(n, el))
                .collect(),
            by_start: false,
        };
    }

    let hidden_match = table.offscreen.iter().any(|el| {
        role_matches(el, role)
            && (named(el, &want)
                || (mode == MatchMode::LayerPrefix && leads_layer_row(el, &want))
                || (mode == MatchMode::ResultPrefix && starts_result(el, &want)))
    });
    if !hits.is_empty() && hidden_match {
        return Resolution {
            n: None,
            reason: format!("one more {what} is scrolled out of view"),
            kind: ResolveKind::Hidden,
            candidates: hits.iter().map(|&(n, el)| format_row(n, el)).collect(),
            by_start: false,
        };
    }

    if hits.is_empty() {
        let others: Vec<String> = named_all
            .iter()
            .filter(|(_, el)| !el.is_password())
            .take(MAX_CANDIDATES)
            .map(|&(n, el)| format_row(n, el))
            .collect();
        if !others.is_empty() {
            let kinds: BTreeSet<String> = named_all.iter().map(|(_, el)| normalized_role(el)).collect();
            let kind_list: Vec<String> = kinds.into_iter().collect();
            return Resolution {
                n: None,
                reason: format!(
                    "no {} is called \"{name}\" (that name is on: {})",
                    role.unwrap_or("pressable control"),
                    kind_list.join(", ")
                ),
                kind: ResolveKind::Missing,
                candidates: others,
                by_start: false,
            };
        }
        let cut = if table.truncated {
            format!(" {CUT_SHORT}")
        } else {
            String::new()
        };
        return Resolution {
            n: None,
            reason: format!("nothing on screen is called {what}{cut}"),
            kind: ResolveKind::Missing,
            candidates: near_candidates(table, &want, role),
            by_start: false,
        };
    }

    let (n, el) = hits[0];
    if el.enabled == Some(false) {
        return Resolution {
            n: None,
            reason: format!("{what} is disabled"),
            kind: ResolveKind::Disabled,
            candidates: vec![format_row(n, el)],
            by_start: false,
        };
    }

    Resolution {
        n: Some(n),
        reason: String::new(),
        kind: ResolveKind::Found,
        candidates: Vec::new(),
        by_start,
    }
}

/// Format planner feedback for a named press that could not run.
pub fn refusal(line: &str, res: &Resolution, waited_s: f64) -> String {
    let waited = if waited_s >= 0.05 {
        format!(" after {waited_s:.1} s")
    } else {
        String::new()
    };
    let seen = if res.candidates.is_empty() {
        String::new()
    } else {
        format!(" The screen has: {}.", res.candidates.join("; "))
    };
    let cut = if res.kind == ResolveKind::Missing && res.reason.ends_with(CUT_SHORT) {
        CUT_SHORT_HINT
    } else {
        ""
    };
    format!(
        "{line} did not run: {}{waited}.{seen} The lines after it were skipped. Look at the new screenshot; press a control by its #N, or by a name the list shows exactly.{cut}",
        res.reason
    )
}

/// Instant single-control lookup (Freefall `instant.named_control` parity):
/// returns `#N` ONLY when table is not truncated, exactly one pressable visible control matches,
/// no matching control is offscreen, it is enabled and not a password, and no open layer covers it.
pub fn instant_named_control(table: Option<&ElementTable>, name: &str) -> Option<u32> {
    let table = table?;
    if table.truncated || name.trim().is_empty() {
        return None;
    }
    let want = same_name(name);
    let visible: Vec<(u32, &AxElement)> = table
        .elements
        .iter()
        .filter(|(_, el)| !is_chrome(el))
        .map(|(&n, el)| (n, el))
        .collect();
    let hits: Vec<(u32, &AxElement)> = visible
        .iter()
        .copied()
        .filter(|(_, el)| is_pressable(el) && named(el, &want))
        .collect();
    if hits.len() != 1 {
        return None;
    }
    if table.offscreen.iter().any(|el| named(el, &want)) {
        return None;
    }
    let (n, el) = hits[0];
    if el.is_password() || el.enabled == Some(false) {
        return None;
    }
    let any_layer = visible.iter().any(|(_, e)| e.transient.is_some());
    if any_layer && el.transient.is_none() {
        return None;
    }
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_el(n: u32, role: &str, title: &str) -> AxElement {
        AxElement {
            n: Some(n),
            role: role.into(),
            title: Some(title.into()),
            x: 10,
            y: (n as i64) * 30,
            w: 100,
            h: 24,
            ..Default::default()
        }
    }

    #[test]
    fn resolves_exact_role_layer_ambiguity_and_offscreen() {
        let mut t = ElementTable::from_elements_with_meta(
            "t1",
            1,
            1280,
            720,
            vec![
                mk_el(1, "field", "Search"),
                mk_el(2, "button", "Search"),
                mk_el(3, "button", "Save…"),
                AxElement {
                    n: Some(4),
                    role: "button".into(),
                    title: Some("Apply".into()),
                    enabled: Some(false),
                    x: 10,
                    y: 120,
                    w: 80,
                    h: 24,
                    ..Default::default()
                },
            ],
            vec![AxElement {
                role: "button".into(),
                title: Some("More".into()),
                offscreen: Some(true),
                ..Default::default()
            }],
            false,
            Some("Edge".into()),
        );

        // Two "Search" controls (field + button) without role -> ambiguous!
        let r_amb = resolve(Some(&t), "Search", None, None);
        assert_eq!(r_amb.kind, ResolveKind::Ambiguous);
        assert_eq!(r_amb.candidates.len(), 2);

        // With explicit role -> unique match!
        let r_btn = resolve(Some(&t), "Search", Some("button"), None);
        assert_eq!(r_btn.n, Some(2));

        // Trailing ellipsis stripped automatically
        let r_save = resolve(Some(&t), "Save", None, None);
        assert_eq!(r_save.n, Some(3));

        // Disabled control refused cleanly
        let r_dis = resolve(Some(&t), "Apply", None, None);
        assert_eq!(r_dis.kind, ResolveKind::Disabled);

        // Newly-opened dialog over "Save" refuses pressing behind it
        let mut dlg_btn = mk_el(5, "button", "Delete");
        dlg_btn.transient = Some("dialog".into());
        dlg_btn.dialog = Some("Delete file?".into());
        t.elements.insert(5, dlg_btn);
        let seen_none = BTreeSet::new();
        let r_behind = resolve(Some(&t), "Save", None, Some(&seen_none));
        assert_eq!(r_behind.kind, ResolveKind::BehindLayer);

        // Pressing control inside the new dialog succeeds
        let r_in_dlg = resolve(Some(&t), "Delete", None, Some(&seen_none));
        assert_eq!(r_in_dlg.n, Some(5));
    }

    #[test]
    fn resolves_search_result_prefix_and_skip_ad() {
        let mut addr = mk_el(1, "field", "Address and search bar");
        addr.value = Some("https://www.google.com/search?q=how+to+boil+eggs".into());
        let link = mk_el(2, "link", "How to boil eggs perfectly every time - Kitchen");
        let skip = mk_el(3, "button", "Skip");
        let ad = mk_el(4, "text", "Sponsored · 0:05");
        let table = ElementTable::from_elements("t2", 2, 1280, 720, vec![addr, link, skip, ad], false);

        let r_res = resolve(Some(&table), "How to boil", None, None);
        assert_eq!(r_res.n, Some(2));
        assert!(r_res.by_start);

        let r_ad = resolve(Some(&table), "Skip Ad", None, None);
        assert_eq!(r_ad.n, Some(3));
    }
}
