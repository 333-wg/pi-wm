//! OS-neutral Windows client core ported from `walidboulanouar/freefall` (`clients/windows/src/`):
//! - `winlist`: Store app `ApplicationFrameHost` -> `CoreWindow` attribution, shell/folder filtering,
//!   `background_key_target` (`Focus`/`ClickedText`/`UniqueText`/`Clicked`/`AmbiguousText`/`TopFallback`),
//!   password manager occlusion rects, stale monitor keys, `find_target_in` (refusing WindowsTerminal & FrameHost).
//! - `uia`: UIA control types, cached property IDs, dialog detection (`IsDialog`/`IsModal`/`#32770`),
//!   `UiaElement` tree -> `AxElement` table (password fields by role+rect only, dialog propagation),
//!   `locate()` exact match (±1px + pid + start_time), `plan_act()` (Invoke/Toggle/Select/Expand/
//!   DefaultAction/SetValue append/Focus + `#747` `background_focus` refusal).
//! - `background`: `messages()` (explicitly refusing modifier shortcuts in Background mode),
//!   exact Win32 `key_lparam` & `point_lparam`, `is_click_batch`, `readback_target`, and
//!   `verify_typed()` readback polling + UI-thread settle catching silent `WM_CHAR` drops.
//! - `keys`: `wheel_units` (40 per line = 120 per 3-line notch), `absolute` pixel-center mapping,
//!   `typed()` (CRLF/LF -> VK_RETURN, TAB -> VK_TAB, UTF-16 units), `pace_typing` (15ms gap),
//!   `TypingWatch`, `modifier_guard` (8 side-specific VKs), `require_on_target`, `HeldLayout`,
//!   `layout_vk`, `records_with`, `drive`, `ups_for`, `release_records`, `let_go_events`.
//! - `hooks`: `Pumped` (`GetMessageW == -1` fail-safe), `hooks_lost`, `counts_as_user_input`.

use crate::frame_gate::{Button, Held, PlannedEvent, LINES_PER_NOTCH};
use crate::privacy::{is_password_manager, visible_parts, TargetBinding, WindowInfo};
use crate::protocol::AxElement;
use crate::safety::{UserEvent, UserEventKind, EVENT_TAG};

pub const SECURE_ROLE: &str = "password";
pub const SECURE_FIELD: &str = "secure_field";
pub const SECURE_BACKGROUND_FOCUS: &str = "background_focus: a password field is focused before typing, which would steal the foreground in Background mode; click it, then type";
pub const MAX_ELEMENTS: usize = 150;
pub const DIALOG_LIMIT: usize = 200;

// ============================================================================
// winlist
// ============================================================================

pub mod winlist {
    use super::*;

    pub const FRAME_HOST_CLASS: &str = "ApplicationFrameWindow";
    pub const CORE_WINDOW_CLASS: &str = "Windows.UI.Core.CoreWindow";
    pub const FRAME_HOST_IMAGE: &str = "ApplicationFrameHost.exe";
    pub const TERMINAL: &str = "WindowsTerminal";

    pub const SHELL_CLASSES: [&str; 5] = [
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "#32769",
    ];

    pub const FOLDER_CLASSES: [&str; 2] = ["CabinetWClass", "ExploreWClass"];

    pub const ES_PASSWORD: u32 = 0x0020;
    pub const ES_READONLY: u32 = 0x0800;

    pub const MAY_BE_PASSWORD: &str = "type_not_delivered: the field these keys would go to is or may be a password \
         field; Background mode types into a password field only when the app reports it has keyboard focus";

    pub fn stale_monitor_keys(old: &[(isize, [i32; 4])], new: &[(isize, [i32; 4])]) -> Vec<isize> {
        let mut stale = Vec::new();
        for (i, (handle, rect)) in old.iter().enumerate() {
            let survives = new.get(i).is_some_and(|(h, r)| h == handle && r == rect);
            if !survives {
                stale.push(-((i as isize) + 1));
            }
        }
        stale
    }

    pub fn filetime(low: u32, high: u32) -> u64 {
        ((high as u64) << 32) | low as u64
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct RawWindow {
        pub hwnd: isize,
        pub pid: u32,
        pub visible: bool,
        pub cloaked: bool,
        pub iconic: bool,
        pub tool: bool,
        pub bounds: [i32; 4],
        pub class: String,
        pub hosted: Vec<(String, u32, isize)>,
        pub frame_host: bool,
        pub see_through: bool,
        pub excluded_from_capture: bool,
    }

    impl RawWindow {
        pub fn on_screen(&self) -> bool {
            self.visible
                && !self.cloaked
                && !self.iconic
                && self.bounds[2] > self.bounds[0]
                && self.bounds[3] > self.bounds[1]
        }

        pub fn rect(&self) -> [f64; 4] {
            let [l, t, r, b] = self.bounds;
            [l as f64, t as f64, (r - l) as f64, (b - t) as f64]
        }
    }

    pub fn is_shell_window(class: &str) -> bool {
        SHELL_CLASSES.contains(&class)
    }

    pub fn ax_windows(windows: &[(isize, &str)]) -> Vec<isize> {
        let folder = windows.iter().any(|(_, class)| FOLDER_CLASSES.contains(class));
        windows
            .iter()
            .filter(|(_, class)| !folder || !(class.is_empty() || is_shell_window(class)))
            .map(|(h, _)| *h)
            .collect()
    }

    pub fn is_frame_host_image(image_path: &str) -> bool {
        image_path
            .rsplit(['\\', '/'])
            .next()
            .is_some_and(|f| f.eq_ignore_ascii_case(FRAME_HOST_IMAGE))
    }

    /// Attribute Store app frames (`ApplicationFrameWindow` owned by `ApplicationFrameHost.exe`)
    /// to their hosted `Windows.UI.Core.CoreWindow` child's PID and HWND.
    pub fn owner(w: &RawWindow) -> (u32, isize) {
        if w.class == FRAME_HOST_CLASS && w.frame_host {
            if let Some((_, pid, hwnd)) = w
                .hosted
                .iter()
                .find(|(class, pid, _)| class == CORE_WINDOW_CLASS && *pid != w.pid)
            {
                return (*pid, *hwnd);
            }
        }
        (w.pid, w.hwnd)
    }

    pub fn window_infos(
        raws: &[RawWindow],
        start_time: &dyn Fn(u32) -> Option<u64>,
        image: &dyn Fn(u32) -> Option<String>,
        title: &dyn Fn(isize) -> String,
    ) -> Vec<(isize, WindowInfo)> {
        raws.iter()
            .filter(|w| w.visible)
            .filter_map(|w| {
                let (pid, _) = owner(w);
                let start = start_time(pid)?;
                Some((
                    w.hwnd,
                    WindowInfo {
                        owner: TargetBinding {
                            pid,
                            start_time: start,
                        },
                        exe_name: image(pid).unwrap_or_default(),
                        title: title(w.hwnd),
                        rect: w.rect(),
                        on_screen: w.on_screen(),
                    },
                ))
            })
            .collect()
    }

    /// Compute visible (unoccluded) password-manager rects from front-to-back `RawWindow` list,
    /// ignoring see-through (`WS_EX_LAYERED`/`WS_EX_TRANSPARENT`) and capture-excluded overlays.
    pub fn password_manager_rects(
        raws: &[RawWindow],
        exe: &dyn Fn(u32) -> Option<String>,
        title: &dyn Fn(isize) -> String,
    ) -> Vec<[f64; 4]> {
        let mut out = Vec::new();
        let mut above: Vec<[f64; 4]> = Vec::new();
        for w in raws {
            let (pid, _) = owner(w);
            if w.on_screen() && is_password_manager(&exe(pid).unwrap_or_default(), &title(w.hwnd)) {
                out.extend(visible_parts(w.rect(), &above));
            }
            if w.on_screen() && !w.see_through && !w.excluded_from_capture {
                above.push(w.rect());
            }
        }
        out
    }

    /// Windows of `binding` in paint order (bottom first) for Private-mode compositing.
    pub fn paint_order(windows: &[(isize, WindowInfo)], binding: TargetBinding) -> Vec<(isize, [f64; 4])> {
        windows
            .iter()
            .rev()
            .filter(|(_, w)| w.owner == binding && w.on_screen)
            .map(|(h, w)| (*h, w.rect))
            .collect()
    }

    pub fn first_window(candidates: &[isize], fallback: isize) -> isize {
        candidates.iter().copied().find(|h| *h != 0).unwrap_or(fallback)
    }

    pub fn is_text_control_class(class: &str) -> bool {
        let lower = class.to_ascii_lowercase();
        lower == "edit" || lower.starts_with("richedit")
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ChildWindow {
        pub hwnd: isize,
        pub text_control: bool,
        pub visible: bool,
        pub enabled: bool,
        pub has_area: bool,
        pub password: bool,
        pub read_only: bool,
        pub under_clicked: bool,
    }

    impl ChildWindow {
        pub fn is_writable_text(&self) -> bool {
            self.visible
                && self.enabled
                && self.has_area
                && !self.password
                && !self.read_only
                && self.text_control
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum LastClick {
        None,
        Window(isize),
        Lost,
    }

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct ThreadFocus {
        pub focus: (isize, bool),
        pub caret: (isize, bool),
        pub active: (isize, bool),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum KeyTarget {
        Focus(isize),
        ClickedText(isize),
        UniqueText(isize),
        Clicked(isize),
        AmbiguousText(isize),
        TopFallback(isize),
    }

    impl KeyTarget {
        pub fn hwnd(self) -> isize {
            match self {
                KeyTarget::Focus(h)
                | KeyTarget::ClickedText(h)
                | KeyTarget::UniqueText(h)
                | KeyTarget::Clicked(h)
                | KeyTarget::AmbiguousText(h)
                | KeyTarget::TopFallback(h) => h,
            }
        }
    }

    /// Exact Freefall public #1155 background key target resolver.
    pub fn background_key_target(
        thread: ThreadFocus,
        last_click: LastClick,
        children: &[ChildWindow],
        top: isize,
    ) -> Result<KeyTarget, &'static str> {
        let ThreadFocus {
            focus,
            caret,
            active,
        } = thread;
        if [focus, caret, active].iter().any(|&(h, own)| h != 0 && !own) {
            return Err("off_target_window");
        }
        if let Some(h) = [focus.0, caret.0].into_iter().find(|h| *h != 0) {
            return Ok(KeyTarget::Focus(h));
        }
        let fallback = if active.0 != 0 { active.0 } else { top };
        let clicked = match last_click {
            LastClick::None => None,
            LastClick::Window(c) if c == 0 || c == top => {
                return Ok(KeyTarget::TopFallback(fallback))
            }
            LastClick::Lost => return Ok(KeyTarget::TopFallback(fallback)),
            LastClick::Window(c) => Some(c),
        };
        let writable: Vec<&ChildWindow> = children.iter().filter(|c| c.is_writable_text()).collect();
        let mut clicked_window = None;
        if let Some(clicked) = clicked {
            let Some(exact) = children.iter().find(|c| c.hwnd == clicked) else {
                return Err(MAY_BE_PASSWORD);
            };
            if exact.password || children.iter().any(|c| c.under_clicked && c.password) {
                return Err(MAY_BE_PASSWORD);
            }
            if exact.is_writable_text() {
                return Ok(KeyTarget::ClickedText(clicked));
            }
            let under: Vec<isize> = writable
                .iter()
                .filter(|c| c.under_clicked)
                .map(|c| c.hwnd)
                .collect();
            if under.len() == 1 {
                return Ok(KeyTarget::ClickedText(under[0]));
            }
            clicked_window = Some(exact);
        }
        if writable.len() == 1 {
            return Ok(KeyTarget::UniqueText(writable[0].hwnd));
        }
        if writable.len() > 1 {
            return Ok(KeyTarget::AmbiguousText(fallback));
        }
        if let Some(c) = clicked_window {
            if c.visible && c.enabled {
                return Ok(KeyTarget::Clicked(c.hwnd));
            }
        }
        Ok(KeyTarget::TopFallback(fallback))
    }

    pub fn exe_matches(image_path: &str, name: &str) -> bool {
        let file = image_path.rsplit(['\\', '/']).next().unwrap_or(image_path);
        let stem = file
            .strip_suffix(".exe")
            .or_else(|| file.strip_suffix(".EXE"))
            .unwrap_or(file);
        let want = name.rsplit(['\\', '/']).next().unwrap_or(name);
        let want = want
            .strip_suffix(".exe")
            .or_else(|| want.strip_suffix(".EXE"))
            .unwrap_or(want);
        !want.is_empty() && stem.eq_ignore_ascii_case(want)
    }

    pub fn refusal(name: &str) -> Option<String> {
        if exe_matches(name, TERMINAL) {
            return Some(
                "Private mode cannot share Windows Terminal because its tabs can hold other programs. \
                 Start the shell in conhost.exe instead."
                    .into(),
            );
        }
        if exe_matches(name, FRAME_HOST_IMAGE) {
            return Some(
                "Private mode cannot share ApplicationFrameHost directly; name the Store app itself \
                 (for example Notepad or CalculatorApp)."
                    .into(),
            );
        }
        None
    }
}

// ============================================================================
// uia
// ============================================================================

pub mod uia {
    use super::*;

    pub mod control {
        pub const BUTTON: i32 = 50000;
        pub const CHECK_BOX: i32 = 50002;
        pub const COMBO_BOX: i32 = 50003;
        pub const EDIT: i32 = 50004;
        pub const HYPERLINK: i32 = 50005;
        pub const IMAGE: i32 = 50006;
        pub const LIST_ITEM: i32 = 50007;
        pub const MENU: i32 = 50009;
        pub const MENU_BAR: i32 = 50010;
        pub const MENU_ITEM: i32 = 50011;
        pub const RADIO_BUTTON: i32 = 50013;
        pub const SLIDER: i32 = 50015;
        pub const SPINNER: i32 = 50016;
        pub const TAB_ITEM: i32 = 50019;
        pub const TEXT: i32 = 50020;
        pub const TREE_ITEM: i32 = 50024;
        pub const DATA_ITEM: i32 = 50029;
        pub const DOCUMENT: i32 = 50030;
        pub const SPLIT_BUTTON: i32 = 50031;
        pub const WINDOW: i32 = 50032;
        pub const PANE: i32 = 50033;
    }

    pub mod property {
        pub const BOUNDING_RECTANGLE: i32 = 30001;
        pub const PROCESS_ID: i32 = 30002;
        pub const CONTROL_TYPE: i32 = 30003;
        pub const NAME: i32 = 30005;
        pub const HAS_KEYBOARD_FOCUS: i32 = 30008;
        pub const IS_ENABLED: i32 = 30010;
        pub const AUTOMATION_ID: i32 = 30011;
        pub const CLASS_NAME: i32 = 30012;
        pub const HELP_TEXT: i32 = 30013;
        pub const IS_PASSWORD: i32 = 30019;
        pub const NATIVE_WINDOW_HANDLE: i32 = 30020;
        pub const IS_OFFSCREEN: i32 = 30022;
        pub const VALUE_VALUE: i32 = 30045;
        pub const RANGE_VALUE: i32 = 30047;
        pub const WINDOW_IS_MODAL: i32 = 30077;
        pub const SELECTION_IS_SELECTED: i32 = 30079;
        pub const TOGGLE_STATE: i32 = 30086;
        pub const IS_DIALOG: i32 = 30174;

        pub const CACHED: [i32; 11] = [
            BOUNDING_RECTANGLE,
            PROCESS_ID,
            CONTROL_TYPE,
            NAME,
            HAS_KEYBOARD_FOCUS,
            IS_ENABLED,
            AUTOMATION_ID,
            HELP_TEXT,
            IS_PASSWORD,
            NATIVE_WINDOW_HANDLE,
            IS_OFFSCREEN,
        ];

        pub const DIALOG: [i32; 3] = [CLASS_NAME, WINDOW_IS_MODAL, IS_DIALOG];

        /// Optional single-trip cached value properties (zero extra COM IPC roundtrips!).
        pub const VALUES: [i32; 4] = [
            VALUE_VALUE,
            RANGE_VALUE,
            SELECTION_IS_SELECTED,
            TOGGLE_STATE,
        ];
    }

    pub const MAX_NODES: usize = 800;
    pub const MAX_SEEN: usize = 8_000;
    pub const MAX_DEPTH: usize = 24;

    #[derive(Debug, Clone, Copy, Default)]
    pub struct Budget {
        pub kept: usize,
        pub seen: usize,
        pub deadline: Option<std::time::Instant>,
    }

    impl Budget {
        pub fn with_timeout(max_dur: std::time::Duration) -> Self {
            Self {
                kept: 0,
                seen: 0,
                deadline: Some(std::time::Instant::now() + max_dur),
            }
        }

        pub fn spent(&self) -> bool {
            if self.kept >= MAX_NODES || self.seen >= MAX_SEEN {
                return true;
            }
            if let Some(dl) = self.deadline {
                if (self.seen & 15) == 0 && std::time::Instant::now() >= dl {
                    return true;
                }
            }
            false
        }
    }

    pub trait Cached: Sized {
        fn is_offscreen(&self) -> Option<bool>;
        fn is_password(&self) -> bool;
        fn has_focus(&self) -> bool;
        fn rect(&self) -> [i64; 4];
        fn children(&self) -> impl Iterator<Item = Self>;
    }

    fn shown(rect: [i64; 4], view: Option<[i64; 4]>) -> bool {
        let (cx, cy) = (rect[0] + rect[2] / 2, rect[1] + rect[3] / 2);
        rect[2] > 1
            && rect[3] > 1
            && view.is_none_or(|v| cx >= v[0] && cy >= v[1] && cx < v[0] + v[2] && cy < v[1] + v[3])
    }

    fn narrow(view: Option<[i64; 4]>, rect: [i64; 4]) -> Option<[i64; 4]> {
        if rect[2] <= 0 || rect[3] <= 0 {
            return view;
        }
        let Some(v) = view else {
            return Some(rect);
        };
        let (left, top) = (v[0].max(rect[0]), v[1].max(rect[1]));
        let (right, bottom) = (
            (v[0] + v[2]).min(rect[0] + rect[2]),
            (v[1] + v[3]).min(rect[1] + rect[3]),
        );
        Some(if right > left && bottom > top {
            [left, top, right - left, bottom - top]
        } else {
            rect
        })
    }

    /// Freefall `clients/windows/src/uia.rs::read_subtree` parity:
    /// skips offscreen items from the visible `MAX_NODES` budget while keeping focused/password elements
    /// and preserving early offscreen nodes separately for safety gate & `named_press` ambiguity checks.
    pub fn read_subtree<E: Cached>(
        e: &E,
        under_password: bool,
        depth: usize,
        view: Option<[i64; 4]>,
        budget: &mut Budget,
        read: &mut dyn FnMut(&E, bool) -> UiaElement,
    ) -> Option<UiaElement> {
        budget.seen += 1;
        let first_read = budget.seen <= MAX_NODES;
        let rect = e.rect();
        let in_view = depth == 0 || e.is_offscreen() != Some(true) || shown(rect, view);
        let listed = in_view || e.is_password() || e.has_focus();
        if listed {
            budget.kept += 1;
        }
        let mut children = Vec::new();
        if depth < MAX_DEPTH && !budget.spent() {
            let under = under_password || e.is_password();
            let next_view = if in_view { narrow(view, rect) } else { view };
            for c in e.children() {
                if budget.spent() {
                    break;
                }
                if let Some(child) = read_subtree(&c, under, depth + 1, next_view, budget, read) {
                    children.push(child);
                }
            }
        }
        if !listed && !first_read && children.is_empty() {
            return None;
        }
        let mut out = read(e, under_password);
        out.offscreen = !listed;
        out.first_read = first_read;
        out.children = children;
        Some(out)
    }

    pub fn is_menu_layer(e: &UiaElement) -> bool {
        e.control_type == control::MENU
            || e.class_name == "#32768"
            || e.class_name.eq_ignore_ascii_case("Popup")
            || e.class_name.eq_ignore_ascii_case("Flyout")
            || e.class_name.contains("PopupHost")
    }

    pub const DIALOG_CLASS: &str = "#32770";
    pub const MAX_VALUE_CHARS: usize = 200;

    pub fn role(control_type: i32) -> &'static str {
        use control::*;
        match control_type {
            BUTTON | SPLIT_BUTTON => "button",
            EDIT => "field",
            DOCUMENT => "document",
            HYPERLINK => "link",
            TAB_ITEM => "tab",
            MENU_ITEM => "menuitem",
            DATA_ITEM => "cell",
            LIST_ITEM | TREE_ITEM => "row",
            CHECK_BOX => "checkbox",
            RADIO_BUTTON => "radio",
            COMBO_BOX => "combobox",
            SLIDER | SPINNER => "slider",
            TEXT => "text",
            IMAGE => "image",
            WINDOW => "window",
            _ => "group",
        }
    }

    pub fn is_dialog(e: &UiaElement) -> bool {
        e.is_dialog
            || e.is_modal
            || (e.control_type == control::WINDOW && e.class_name == DIALOG_CLASS)
    }

    pub fn reads_value(control_type: i32, is_password: bool, under_password: bool) -> bool {
        !is_password
            && !under_password
            && matches!(control_type, control::EDIT | control::COMBO_BOX)
    }

    pub fn clip_value(v: &str) -> String {
        v.chars().take(MAX_VALUE_CHARS).collect()
    }

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct Patterns {
        pub invoke: bool,
        pub toggle: bool,
        pub selection_item: bool,
        pub expand_collapse: bool,
        pub value: bool,
        pub default_action: bool,
    }

    #[derive(Debug, Clone, Default)]
    pub struct UiaElement {
        pub handle: usize,
        pub patterns: Patterns,
        pub control_type: i32,
        pub name: String,
        pub automation_id: String,
        pub help_text: String,
        pub value: Option<String>,
        pub is_enabled: bool,
        pub is_password: bool,
        pub has_keyboard_focus: bool,
        pub native_window: isize,
        pub process_id: u32,
        pub rect: [i64; 4],
        pub class_name: String,
        pub is_dialog: bool,
        pub is_modal: bool,
        pub offscreen: bool,
        pub first_read: bool,
        pub children: Vec<UiaElement>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum AxAction {
        Press,
        Focus,
        Insert(String),
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum UiaAct {
        Invoke,
        Toggle,
        Select,
        Expand,
        DefaultAction,
        Focus,
        SetValue(String),
    }

    impl UiaAct {
        pub fn via(&self) -> &'static str {
            match self {
                UiaAct::Invoke
                | UiaAct::Toggle
                | UiaAct::Select
                | UiaAct::Expand
                | UiaAct::DefaultAction => "ax-press",
                UiaAct::Focus => "ax-focus",
                UiaAct::SetValue(_) => "ax-value",
            }
        }
    }

    pub fn mark_focus_window(e: &mut UiaElement, hwnd: isize) {
        if hwnd != 0 && e.native_window == hwnd {
            e.has_keyboard_focus = true;
        }
        for c in &mut e.children {
            mark_focus_window(c, hwnd);
        }
    }

    pub fn frame_rect(screen: [f64; 4], region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
        let sx = frame[0].max(1) as f64 / region[2].max(1.0);
        let sy = frame[1].max(1) as f64 / region[3].max(1.0);
        [
            ((screen[0] - region[0]) * sx).round() as i64,
            ((screen[1] - region[1]) * sy).round() as i64,
            (screen[2] * sx).round() as i64,
            (screen[3] * sy).round() as i64,
        ]
    }

    fn non_empty(s: &str) -> Option<String> {
        (!s.trim().is_empty()).then(|| s.to_string())
    }

    fn collect_dialog_text(e: &UiaElement, target: Option<TargetBinding>, start: &dyn Fn(u32) -> Option<u64>) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(own) = non_empty(&e.name).or_else(|| non_empty(&e.help_text)) {
            parts.push(own);
        }
        let mut stack: Vec<&UiaElement> = e.children.iter().rev().collect();
        let mut seen = 0usize;
        while let Some(n) = stack.pop() {
            if seen >= 80 {
                break;
            }
            seen += 1;
            if n.is_password {
                continue;
            }
            if let Some(b) = target {
                if n.process_id != b.pid || start(n.process_id) != Some(b.start_time) {
                    continue;
                }
            }
            if role(n.control_type) == "text" {
                if let Some(t) = non_empty(&n.name).or_else(|| n.value.as_deref().and_then(non_empty)) {
                    parts.push(t);
                }
            }
            stack.extend(n.children.iter().rev());
        }
        let mut dedup = Vec::new();
        for p in parts {
            let clean = p.split_whitespace().collect::<Vec<_>>().join(" ");
            if !clean.is_empty() && !dedup.contains(&clean) {
                dedup.push(clean);
            }
        }
        dedup.join(" ").chars().take(DIALOG_LIMIT).collect()
    }

    const CONTROLS: [&str; 13] = [
        "button", "field", "link", "tab", "menuitem", "cell", "row", "checkbox", "radio",
        "combobox", "slider", "document", "terminal",
    ];
    const CONTENT: [&str; 2] = ["text", "image"];

    /// Build Freefall-ordered numbered `AxElement` list + offscreen list from cached `UiaElement` roots.
    /// Lists open menu/dialog layer controls FIRST, then enabled controls, disabled controls, then text/images.
    /// Password fields are emitted by role (`"password"`) and rect only (zero name/value/children).
    pub fn build_element_table_full(
        roots: &[UiaElement],
        target: Option<TargetBinding>,
        start: &dyn Fn(u32) -> Option<u64>,
        frame: [u32; 2],
    ) -> (Vec<AxElement>, Vec<AxElement>, bool) {
        type Found<'a> = Vec<(u8, &'a UiaElement, Option<String>, Option<String>)>;
        let mut found: Found<'_> = Vec::new();
        let mut offscreen_nodes: Vec<(&UiaElement, Option<String>, Option<String>)> = Vec::new();

        fn walk<'a>(
            e: &'a UiaElement,
            target: Option<TargetBinding>,
            start: &dyn Fn(u32) -> Option<u64>,
            frame: [u32; 2],
            dialog: Option<&str>,
            layer: Option<&str>,
            out: &mut Found<'a>,
            off: &mut Vec<(&'a UiaElement, Option<String>, Option<String>)>,
        ) {
            if let Some(b) = target {
                if e.process_id != b.pid || start(e.process_id) != Some(b.start_time) {
                    return;
                }
            }
            let (cx, cy) = (e.rect[0] + e.rect[2] / 2, e.rect[1] + e.rect[3] / 2);
            let inside = cx >= 0 && cy >= 0 && cx < frame[0] as i64 && cy < frame[1] as i64;
            let own_layer = if is_menu_layer(e) {
                Some("menu")
            } else if is_dialog(e) {
                Some("dialog")
            } else {
                None
            };
            let cur_layer = own_layer.or(layer);

            if e.is_password {
                if !e.offscreen && inside && e.rect[2] > 1 && e.rect[3] > 1 {
                    let g = if cur_layer.is_some() { 0 } else if e.is_enabled { 1 } else { 2 };
                    out.push((g, e, None, cur_layer.map(str::to_string)));
                } else if e.offscreen && e.first_read {
                    off.push((e, None, cur_layer.map(str::to_string)));
                }
                return;
            }
            let r = role(e.control_type);
            let base_group = if CONTROLS.contains(&r) {
                Some(if e.is_enabled { 1u8 } else { 2u8 })
            } else if CONTENT.contains(&r) {
                Some(3u8)
            } else {
                None
            };
            if let Some(bg) = base_group {
                if !e.offscreen && inside && e.rect[2] > 1 && e.rect[3] > 1 {
                    let g = if cur_layer.is_some() && bg <= 2 { 0 } else { bg };
                    out.push((
                        g,
                        e,
                        dialog.map(str::to_string),
                        cur_layer.map(str::to_string),
                    ));
                } else if e.offscreen && e.first_read {
                    off.push((e, dialog.map(str::to_string), cur_layer.map(str::to_string)));
                }
            }
            let own_dlg = if is_dialog(e) {
                let txt = collect_dialog_text(e, target, start);
                (!txt.is_empty()).then_some(txt)
            } else {
                None
            };
            let inner_dlg = own_dlg.as_deref().or(dialog);
            for c in &e.children {
                walk(c, target, start, frame, inner_dlg, cur_layer, out, off);
            }
        }

        for r in roots {
            walk(r, target, start, frame, None, None, &mut found, &mut offscreen_nodes);
        }
        found.sort_by_key(|(g, e, _, _)| (*g, e.rect[1], e.rect[0]));
        let truncated = found.len() > MAX_ELEMENTS;
        let to_ax_el = |n: Option<u32>,
                        e: &UiaElement,
                        dialog: Option<String>,
                        transient: Option<String>,
                        is_off: bool| {
            if e.is_password {
                AxElement {
                    n,
                    role: SECURE_ROLE.to_string(),
                    focused: e.has_keyboard_focus.then_some(true),
                    offscreen: is_off.then_some(true),
                    transient,
                    x: e.rect[0],
                    y: e.rect[1],
                    w: e.rect[2],
                    h: e.rect[3],
                    ..Default::default()
                }
            } else {
                AxElement {
                    n,
                    role: role(e.control_type).to_string(),
                    title: non_empty(&e.name),
                    label: non_empty(&e.help_text),
                    id: non_empty(&e.automation_id),
                    value: e.value.clone(),
                    enabled: (!e.is_enabled).then_some(false),
                    focused: e.has_keyboard_focus.then_some(true),
                    offscreen: is_off.then_some(true),
                    pid: (e.process_id != 0).then_some(e.process_id as i32),
                    dialog,
                    transient,
                    x: e.rect[0],
                    y: e.rect[1],
                    w: e.rect[2],
                    h: e.rect[3],
                    ..Default::default()
                }
            }
        };
        let table = found
            .into_iter()
            .take(MAX_ELEMENTS)
            .enumerate()
            .map(|(i, (_, e, dialog, layer))| to_ax_el(Some((i + 1) as u32), e, dialog, layer, false))
            .collect();
        let offscreen = offscreen_nodes
            .into_iter()
            .take(MAX_ELEMENTS)
            .map(|(e, dialog, layer)| to_ax_el(None, e, dialog, layer, true))
            .collect();
        (table, offscreen, truncated)
    }

    pub fn build_element_table(
        roots: &[UiaElement],
        target: Option<TargetBinding>,
        start: &dyn Fn(u32) -> Option<u64>,
        frame: [u32; 2],
    ) -> (Vec<AxElement>, bool) {
        let (table, _, truncated) = build_element_table_full(roots, target, start, frame);
        (table, truncated)
    }

    /// True if a password field in `roots` currently has keyboard focus or sits under `clicked`.
    pub fn types_into_secure(
        roots: &[UiaElement],
        target: Option<TargetBinding>,
        start: &dyn Fn(u32) -> Option<u64>,
        clicked: Option<(i64, i64)>,
    ) -> bool {
        fn walk(
            e: &UiaElement,
            target: Option<TargetBinding>,
            start: &dyn Fn(u32) -> Option<u64>,
            clicked: Option<(i64, i64)>,
        ) -> bool {
            if let Some(b) = target {
                if e.process_id != b.pid || start(e.process_id) != Some(b.start_time) {
                    return false;
                }
            }
            if e.is_password {
                let [x, y, w, h] = e.rect;
                return e.has_keyboard_focus
                    || clicked.is_some_and(|(cx, cy)| cx >= x && cy >= y && cx < x + w && cy < y + h);
            }
            e.children.iter().any(|c| walk(c, target, start, clicked))
        }
        roots.iter().any(|r| walk(r, target, start, clicked))
    }

    /// Locate the live cached `UiaElement` matching `el` by role, names, and rect (±1px).
    pub fn locate<'a>(
        roots: &'a [UiaElement],
        el: &AxElement,
        start: &dyn Fn(u32) -> Option<u64>,
        target: Option<TargetBinding>,
    ) -> Option<&'a UiaElement> {
        fn walk<'a>(
            e: &'a UiaElement,
            el: &AxElement,
            start: &dyn Fn(u32) -> Option<u64>,
            target: Option<TargetBinding>,
        ) -> Option<&'a UiaElement> {
            if let Some(b) = target {
                if e.process_id != b.pid || start(e.process_id) != Some(b.start_time) {
                    return None;
                }
            }
            let close = |a: i64, b: i64| (a - b).abs() <= 1;
            let rect_close = |r: [i64; 4]| {
                close(r[0], el.x) && close(r[1], el.y) && close(r[2], el.w) && close(r[3], el.h)
            };
            if e.is_password {
                return (el.role == SECURE_ROLE && rect_close(e.rect)).then_some(e);
            }
            let r = role(e.control_type);
            if r == el.role
                && (non_empty(&e.name), non_empty(&e.help_text), non_empty(&e.automation_id))
                    == (el.title.clone(), el.label.clone(), el.id.clone())
                && rect_close(e.rect)
            {
                return Some(e);
            }
            e.children.iter().find_map(|c| walk(c, el, start, target))
        }
        roots.iter().find_map(|r| walk(r, el, start, target))
    }

    /// Pick the exact UIA pattern action (matches Freefall `uia::plan_act` + `#747` focus rule).
    pub fn plan_act(
        e: &UiaElement,
        action: &AxAction,
        current: Option<&str>,
        background: bool,
    ) -> Result<UiaAct, String> {
        if background && e.is_password {
            return Err(SECURE_BACKGROUND_FOCUS.into());
        }
        if background {
            let wants_focus = match action {
                AxAction::Focus => true,
                AxAction::Press => {
                    matches!(role(e.control_type), "field" | "combobox" | "document")
                }
                AxAction::Insert(_) => false,
            };
            if wants_focus {
                return Err(
                    "background_focus: focusing would steal the foreground in Background mode; use coordinates or Drive mode"
                        .into(),
                );
            }
        }
        if e.is_password {
            return match action {
                AxAction::Focus | AxAction::Press => Ok(UiaAct::Focus),
                AxAction::Insert(_) => {
                    Err("bad_command: secure text fields are never read or typed by element".into())
                }
            };
        }
        let p = e.patterns;
        let field = matches!(role(e.control_type), "field" | "combobox" | "document");
        Ok(match action {
            AxAction::Focus => UiaAct::Focus,
            AxAction::Press if p.invoke => UiaAct::Invoke,
            AxAction::Press if p.toggle => UiaAct::Toggle,
            AxAction::Press if p.selection_item => UiaAct::Select,
            AxAction::Press if p.expand_collapse => UiaAct::Expand,
            AxAction::Press if field => UiaAct::Focus,
            AxAction::Press if p.default_action => UiaAct::DefaultAction,
            AxAction::Press => return Err("bad_command: element has no press action".into()),
            AxAction::Insert(text) if p.value => {
                let current =
                    current.ok_or("bad_command: could not read the current field value")?;
                UiaAct::SetValue(format!("{current}{text}"))
            }
            AxAction::Insert(_) => return Err("bad_command: element takes no text".into()),
        })
    }
}

// ============================================================================
// keys (SendInput planning + TypingWatch + HeldLayout)
// ============================================================================

pub mod keys {
    use super::*;

    pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    pub const KEYEVENTF_KEYUP: u32 = 0x0002;
    pub const KEYEVENTF_UNICODE: u32 = 0x0004;
    pub const VK_TAB: u16 = 0x09;
    pub const VK_RETURN: u16 = 0x0D;
    pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
    pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
    pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
    pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
    pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
    pub const WHEEL_DELTA: i64 = 120;
    pub const TYPE_GAP_MS: u64 = 4;
    pub const CLICK_HOLD_MS: u64 = 18;
    pub const DOUBLE_GAP_MS: u64 = 28;
    pub const KEY_STAGGER_MS: u64 = 10;
    pub const KEY_HOLD_MS: u64 = 20;
    pub const WHEEL_NOTCH_GAP_MS: u64 = 10;
    pub const DRAG_TAKE_MS: u64 = 55;
    pub const DRAG_DROP_MS: u64 = 65;
    pub const WINDOWS_DRIVE_TYPE_CHARS: usize = 1_000;

    /// Side-specific modifier virtual keys (left & right Shift, Ctrl, Alt, Win).
    pub const MODIFIER_VKS: [u16; 8] = [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C];

    pub const EXTENDED_VKS: [u16; 16] = [
        0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2E, 0x5B, 0x5C, 0xA3, 0xA5, 0xAD, 0xAE,
        0xAF,
    ];

    const NAMED: &[(&str, u16)] = &[
        ("delete", 0x08),
        ("backspace", 0x08),
        ("tab", 0x09),
        ("return", 0x0D),
        ("enter", 0x0D),
        ("capslock", 0x14),
        ("escape", 0x1B),
        ("esc", 0x1B),
        ("space", 0x20),
        ("pageup", 0x21),
        ("pagedown", 0x22),
        ("end", 0x23),
        ("home", 0x24),
        ("left", 0x25),
        ("up", 0x26),
        ("right", 0x27),
        ("down", 0x28),
        ("insert", 0x2D),
        ("forwarddelete", 0x2E),
        ("help", 0x2F),
        ("cmd", 0x5B),
        ("win", 0x5B),
        ("rightcmd", 0x5C),
        ("shift", 0xA0),
        ("rightshift", 0xA1),
        ("control", 0xA2),
        ("ctrl", 0xA2),
        ("rightcontrol", 0xA3),
        ("option", 0xA4),
        ("alt", 0xA4),
        ("rightoption", 0xA5),
        ("mute", 0xAD),
        ("volumedown", 0xAE),
        ("volumeup", 0xAF),
    ];

    const EXTENDED: &[&str] = &[
        "pageup",
        "pagedown",
        "end",
        "home",
        "left",
        "up",
        "right",
        "down",
        "insert",
        "forwarddelete",
        "cmd",
        "win",
        "rightcmd",
        "rightcontrol",
        "rightoption",
        "mute",
        "volumedown",
        "volumeup",
    ];

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Vk {
        Code(u16),
        NeedsLayout(char),
    }

    pub fn virtual_key(key: &str) -> Result<Vk, String> {
        let k = key.to_ascii_lowercase();
        if let Some((_, vk)) = NAMED.iter().find(|(n, _)| *n == k) {
            return Ok(Vk::Code(*vk));
        }
        if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()) {
            if (1..=20).contains(&n) {
                return Ok(Vk::Code(0x70 + n - 1));
            }
        }
        let mut chars = k.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii_alphanumeric() => {
                Ok(Vk::Code(c.to_ascii_uppercase() as u16))
            }
            (Some(c), None) => Ok(Vk::NeedsLayout(c)),
            _ => Err(format!("unsupported Windows key: {key}")),
        }
    }

    pub fn is_extended(key: &str) -> bool {
        EXTENDED.contains(&key.to_ascii_lowercase().as_str())
    }

    pub fn wheel_units(lines: i64) -> Option<i16> {
        lines
            .checked_mul(WHEEL_DELTA / LINES_PER_NOTCH)
            .and_then(|u| i16::try_from(u).ok())
    }

    /// Global pixel -> SendInput 0..65535 absolute space, aiming at the center of the pixel.
    pub fn absolute(point: f64, origin: i32, size: i32) -> Result<i32, String> {
        let pixel = point.floor() as i64 - origin as i64;
        if !(0 < size && size <= 65536 && 0 <= pixel && pixel < size as i64) {
            return Err("pointer outside the addressable Windows desktop".into());
        }
        Ok((((pixel as f64 + 0.5) * 65536.0 / size as f64) - 0.5).ceil() as i32)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Typed {
        Key(u16),
        Unit(u16),
    }

    pub fn typed(text: &str) -> Vec<Typed> {
        let mut out = Vec::new();
        let mut buf = [0u16; 2];
        for ch in text.replace("\r\n", "\n").chars() {
            match ch {
                '\n' | '\r' => out.push(Typed::Key(VK_RETURN)),
                '\t' => out.push(Typed::Key(VK_TAB)),
                _ => out.extend(ch.encode_utf16(&mut buf).iter().map(|&u| Typed::Unit(u))),
            }
        }
        out
    }

    /// Pace Drive-mode events with human-like Windows timing (`sayhand` parity):
    /// - Mouse move separates cleanly before MouseDown (so OS cursor-arrival check runs before press)
    /// - MouseDown holds `CLICK_HOLD_MS` (18ms) before MouseUp; double-clicks pause `DOUBLE_GAP_MS` (28ms)
    /// - Drags pause `DRAG_TAKE_MS` (55ms) after initial grab and `DRAG_DROP_MS` (65ms) before release
    /// - Multi-notch scrolls split into single ±3-line notches with `WHEEL_NOTCH_GAP_MS` (10ms) gaps
    /// - Multi-key chords stagger modifier down -> key down -> hold -> reverse up
    /// - Typing uses fast adaptive gap (2..=4ms, capped so long text finishes within ~1.2s)
    pub fn pace_typing(events: &[PlannedEvent]) -> (Vec<PlannedEvent>, Vec<bool>) {
        let mut out = Vec::with_capacity(events.len() * 2);
        let mut gap = Vec::with_capacity(events.len() * 2);
        let push_ev = |out: &mut Vec<PlannedEvent>, gap: &mut Vec<bool>, ev: PlannedEvent, is_gap: bool| {
            out.push(ev);
            gap.push(is_gap);
        };

        let is_drag = events.iter().any(|e| matches!(e, PlannedEvent::MouseDown { .. }))
            && events.iter().filter(|e| matches!(e, PlannedEvent::MouseMove { .. })).count() >= 3;

        for (idx, e) in events.iter().enumerate() {
            let next = events.get(idx + 1);
            match e {
                PlannedEvent::Unicode { text } => {
                    let normalized = text.replace("\r\n", "\n");
                    let char_count = normalized.chars().count().max(1) as u64;
                    let char_gap = TYPE_GAP_MS.min((1200 / char_count).max(2));
                    for (i, ch) in normalized.chars().enumerate() {
                        if i > 0 {
                            push_ev(&mut out, &mut gap, PlannedEvent::Sleep { ms: char_gap }, true);
                        }
                        push_ev(
                            &mut out,
                            &mut gap,
                            PlannedEvent::Unicode {
                                text: ch.to_string(),
                            },
                            false,
                        );
                    }
                }
                PlannedEvent::MouseMove { .. } => {
                    push_ev(&mut out, &mut gap, e.clone(), false);
                    // Flush MouseMove as its own batch before a press/scroll so Windows moves the
                    // pointer and updates hover/hit-test state before the button goes down!
                    if matches!(
                        next,
                        Some(PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. })
                    ) {
                        push_ev(&mut out, &mut gap, PlannedEvent::Sleep { ms: 6 }, false);
                    } else if is_drag && matches!(next, Some(PlannedEvent::MouseUp { .. })) {
                        push_ev(&mut out, &mut gap, PlannedEvent::Sleep { ms: DRAG_DROP_MS }, false);
                    }
                }
                PlannedEvent::MouseDown { .. } => {
                    push_ev(&mut out, &mut gap, e.clone(), false);
                    if matches!(next, Some(PlannedEvent::MouseUp { .. })) {
                        push_ev(&mut out, &mut gap, PlannedEvent::Sleep { ms: CLICK_HOLD_MS }, false);
                    } else if is_drag && matches!(next, Some(PlannedEvent::MouseMove { .. })) {
                        push_ev(&mut out, &mut gap, PlannedEvent::Sleep { ms: DRAG_TAKE_MS }, false);
                    }
                }
                PlannedEvent::MouseUp { .. } => {
                    push_ev(&mut out, &mut gap, e.clone(), false);
                    if matches!(next, Some(PlannedEvent::MouseDown { .. })) {
                        push_ev(&mut out, &mut gap, PlannedEvent::Sleep { ms: DOUBLE_GAP_MS }, false);
                    }
                }
                PlannedEvent::Scroll { dx, dy } => {
                    // Split multi-notch wheel bursts into individual notches (3 lines = 120 WHEEL_DELTA)
                    // so Chrome/WeChat/Electron smooth scrolling never swallows big single-shot deltas.
                    let step = LINES_PER_NOTCH;
                    let mut rem_x = *dx;
                    let mut rem_y = *dy;
                    let mut first = true;
                    let mut emitted = 0usize;
                    while (rem_x != 0 || rem_y != 0) && emitted < 24 {
                        let sx = if rem_x.abs() > step {
                            rem_x.signum() * step
                        } else {
                            rem_x
                        };
                        let sy = if rem_y.abs() > step {
                            rem_y.signum() * step
                        } else {
                            rem_y
                        };
                        if !first {
                            push_ev(&mut out, &mut gap, PlannedEvent::Sleep { ms: WHEEL_NOTCH_GAP_MS }, false);
                        }
                        first = false;
                        push_ev(&mut out, &mut gap, PlannedEvent::Scroll { dx: sx, dy: sy }, false);
                        rem_x -= sx;
                        rem_y -= sy;
                        emitted += 1;
                    }
                    if first {
                        push_ev(&mut out, &mut gap, e.clone(), false);
                    }
                }
                PlannedEvent::KeyDown { .. } => {
                    push_ev(&mut out, &mut gap, e.clone(), false);
                    if matches!(next, Some(PlannedEvent::KeyDown { .. })) {
                        push_ev(&mut out, &mut gap, PlannedEvent::Sleep { ms: KEY_STAGGER_MS }, false);
                    } else if matches!(next, Some(PlannedEvent::KeyUp { .. })) {
                        push_ev(&mut out, &mut gap, PlannedEvent::Sleep { ms: KEY_HOLD_MS }, false);
                    }
                }
                _ => {
                    push_ev(&mut out, &mut gap, e.clone(), false);
                }
            }
        }
        (out, gap)
    }

    pub struct TypingWatch<'a> {
        pub user_input: &'a dyn Fn() -> u64,
        pub modifiers: &'a dyn Fn(&Held) -> Result<(), String>,
        pub front: &'a dyn Fn() -> isize,
        pub on_target: &'a dyn Fn(isize) -> bool,
        input_at_start: u64,
        window: Option<isize>,
    }

    impl<'a> TypingWatch<'a> {
        pub fn new(
            user_input: &'a dyn Fn() -> u64,
            modifiers: &'a dyn Fn(&Held) -> Result<(), String>,
            front: &'a dyn Fn() -> isize,
            on_target: &'a dyn Fn(isize) -> bool,
        ) -> Self {
            Self {
                user_input,
                modifiers,
                front,
                on_target,
                input_at_start: user_input(),
                window: None,
            }
        }

        pub fn check(&mut self, held: &Held) -> Result<(), String> {
            let input = (self.user_input)();
            if input == u64::MAX {
                return Err("interrupted: the input hooks are lost".into());
            }
            if input != self.input_at_start {
                return Err("interrupted: user input while typing".into());
            }
            (self.modifiers)(held)?;
            let now = (self.front)();
            if !(self.on_target)(now) {
                return Err("off_target_window: the target app is no longer in front".into());
            }
            match self.window {
                None => self.window = Some(now),
                Some(w) if w != now => {
                    return Err(
                        "off_target_window: another window came to the front while typing".into(),
                    );
                }
                Some(_) => {}
            }
            Ok(())
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Record {
        Mouse {
            dx: i32,
            dy: i32,
            data: i32,
            flags: u32,
        },
        Key {
            vk: u16,
            scan: u16,
            flags: u32,
        },
        Sleep {
            ms: u64,
        },
    }

    pub type VirtualScreen = [i32; 4];

    fn buttons(b: Button) -> (u32, u32) {
        match b {
            Button::Left => (0x0002, 0x0004),
            Button::Right => (0x0008, 0x0010),
            Button::Middle => (0x0020, 0x0040),
        }
    }

    pub fn modifier_guard(
        is_down: &dyn Fn(u16) -> bool,
        agent_holds: &[u16],
    ) -> Result<(), String> {
        if MODIFIER_VKS
            .iter()
            .any(|vk| !agent_holds.contains(vk) && is_down(*vk))
        {
            return Err("bad_command: release Shift, Ctrl, Alt and Win before typing".into());
        }
        Ok(())
    }

    pub fn held_vks(held: &Held) -> Vec<u16> {
        held.keys()
            .iter()
            .filter_map(|k| match virtual_key(k) {
                Ok(Vk::Code(vk)) => Some(vk),
                _ => None,
            })
            .collect()
    }

    pub fn require_on_target(
        events: &[PlannedEvent],
        cursor: (f64, f64),
        on_target: &dyn Fn(f64, f64) -> bool,
        keys_on_target: bool,
    ) -> Result<(), String> {
        let mut at = cursor;
        for e in events {
            match e {
                PlannedEvent::MouseMove { x, y } => {
                    at = (*x, *y);
                    if !on_target(*x, *y) {
                        return Err("off_target_window".into());
                    }
                }
                PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. }
                    if !on_target(at.0, at.1) =>
                {
                    return Err("off_target_window".into());
                }
                PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. } if !keys_on_target => {
                    return Err("off_target_window: the target app is not in front".into());
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn layout_vk(c: char, scan: i16) -> Result<u16, String> {
        if scan == -1 {
            return Err(format!("key {c:?} is not on the target's keyboard layout"));
        }
        let [vk, shift] = (scan as u16).to_le_bytes();
        if shift & 0x07 != 0 {
            return Err(format!(
                "key {c:?} needs a modifier on the target's keyboard layout; use type \"{c}\""
            ));
        }
        Ok(vk as u16)
    }

    /// Fallback US OEM virtual key for punctuation when a layout lookup is unavailable.
    pub fn fallback_oem_vk(c: char) -> Option<u16> {
        Some(match c {
            ';' => 0xBA,
            '=' | '+' => 0xBB,
            ',' => 0xBC,
            '-' => 0xBD,
            '.' => 0xBE,
            '/' => 0xBF,
            '`' => 0xC0,
            '[' => 0xDB,
            '\\' => 0xDC,
            ']' => 0xDD,
            '\'' => 0xDE,
            _ => return None,
        })
    }

    /// Build a single absolute virtual-desktop mouse move record (used to return the leased pointer home).
    pub fn mouse_move_record(x: f64, y: f64, screen: VirtualScreen) -> Record {
        Record::Mouse {
            dx: absolute(x, screen[0], screen[2]).unwrap_or(0),
            dy: absolute(y, screen[1], screen[3]).unwrap_or(0),
            data: 0,
            flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        }
    }

    pub fn records_with(
        events: &[PlannedEvent],
        screen: VirtualScreen,
        layout: &dyn Fn(char) -> Option<i16>,
    ) -> Result<Vec<Record>, String> {
        let mut out = Vec::new();
        for e in events {
            match e {
                PlannedEvent::MouseMove { x, y } => out.push(Record::Mouse {
                    dx: absolute(*x, screen[0], screen[2])?,
                    dy: absolute(*y, screen[1], screen[3])?,
                    data: 0,
                    flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                }),
                PlannedEvent::MouseDown { button } => out.push(Record::Mouse {
                    dx: 0,
                    dy: 0,
                    data: 0,
                    flags: buttons(*button).0,
                }),
                PlannedEvent::MouseUp { button } => out.push(Record::Mouse {
                    dx: 0,
                    dy: 0,
                    data: 0,
                    flags: buttons(*button).1,
                }),
                PlannedEvent::Scroll { dx, dy } => {
                    let (Some(up), Some(left)) = (wheel_units(*dy), wheel_units(*dx)) else {
                        return Err("scroll distance exceeds the Windows wheel range".into());
                    };
                    for (flags, data) in [
                        (MOUSEEVENTF_WHEEL, i32::from(up)),
                        (MOUSEEVENTF_HWHEEL, -i32::from(left)),
                    ] {
                        if data != 0 {
                            out.push(Record::Mouse {
                                dx: 0,
                                dy: 0,
                                data,
                                flags,
                            });
                        }
                    }
                }
                PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                    let vk = match virtual_key(key)? {
                        Vk::Code(vk) => vk,
                        Vk::NeedsLayout(c) => match layout(c) {
                            Some(scan) => layout_vk(c, scan).or_else(|_| {
                                fallback_oem_vk(c)
                                    .ok_or_else(|| format!("key {c:?} needs layout"))
                            })?,
                            None => fallback_oem_vk(c).ok_or_else(|| {
                                format!("key {c:?} needs the target's keyboard layout")
                            })?,
                        },
                    };
                    let mut flags = if is_extended(key) {
                        KEYEVENTF_EXTENDEDKEY
                    } else {
                        0
                    };
                    if matches!(e, PlannedEvent::KeyUp { .. }) {
                        flags |= KEYEVENTF_KEYUP;
                    }
                    out.push(Record::Key { vk, scan: 0, flags });
                }
                PlannedEvent::Unicode { text } => {
                    for piece in typed(text) {
                        let (vk, scan, flags) = match piece {
                            Typed::Key(vk) => (vk, 0, 0),
                            Typed::Unit(unit) => (0, unit, KEYEVENTF_UNICODE),
                        };
                        out.push(Record::Key { vk, scan, flags });
                        out.push(Record::Key {
                            vk,
                            scan,
                            flags: flags | KEYEVENTF_KEYUP,
                        });
                    }
                }
                PlannedEvent::Sleep { ms } => out.push(Record::Sleep { ms: *ms }),
            }
        }
        Ok(out)
    }

    pub fn ups_for(prefix: &[Record]) -> Vec<Record> {
        let mut down: Vec<Record> = Vec::new();
        for r in prefix {
            match *r {
                Record::Key { vk, scan, flags } if flags & KEYEVENTF_KEYUP == 0 => {
                    down.push(Record::Key { vk, scan, flags })
                }
                Record::Key { vk, scan, .. } => {
                    down.retain(|d| !matches!(*d, Record::Key { vk: v, scan: s, .. } if v == vk && s == scan));
                }
                Record::Mouse { flags, .. } => {
                    for (dn, up) in [(0x0002, 0x0004), (0x0008, 0x0010), (0x0020, 0x0040)] {
                        if flags & dn != 0 {
                            down.push(Record::Mouse {
                                dx: 0,
                                dy: 0,
                                data: 0,
                                flags: up,
                            });
                        }
                        if flags & up != 0 {
                            down.retain(|d| !matches!(*d, Record::Mouse { flags: f, .. } if f == up));
                        }
                    }
                }
                Record::Sleep { .. } => {}
            }
        }
        down.into_iter()
            .rev()
            .map(|r| match r {
                Record::Key { vk, scan, flags } => Record::Key {
                    vk,
                    scan,
                    flags: flags | KEYEVENTF_KEYUP,
                },
                other => other,
            })
            .collect()
    }

    pub fn release_records(
        held: &Held,
        screen: VirtualScreen,
        layout: &dyn Fn(char) -> Option<i16>,
    ) -> Vec<Record> {
        held.release_events()
            .iter()
            .filter_map(|e| records_with(std::slice::from_ref(e), screen, layout).ok())
            .flatten()
            .collect()
    }

    pub fn let_go_records(
        held: &Held,
        screen: VirtualScreen,
        layout: &dyn Fn(char) -> Option<i16>,
    ) -> Vec<Record> {
        held.let_go_events()
            .iter()
            .filter_map(|e| records_with(std::slice::from_ref(e), screen, layout).ok())
            .flatten()
            .collect()
    }

    #[derive(Debug, Default)]
    pub struct HeldLayout<L>(Option<L>);

    impl<L: Copy> HeldLayout<L> {
        pub fn for_batch(&self, front: L) -> L {
            self.0.unwrap_or(front)
        }
        pub fn after_batch(&mut self, held: &Held, used: L) {
            self.0 = (!held.is_empty()).then_some(used);
        }
        pub fn for_release(&mut self, front: L) -> L {
            self.0.take().unwrap_or(front)
        }
    }

    /// Drive-mode SendInput scheduler with per-character 15ms pacing, `TypingWatch`,
    /// partial-send/UIPI detection, and automatic dangling-key release.
    pub fn drive(
        events: &[PlannedEvent],
        screen: VirtualScreen,
        layout: &dyn Fn(char) -> Option<i16>,
        held: &mut Held,
        send: &mut dyn FnMut(&[Record]) -> usize,
        sleep: &mut dyn FnMut(u64),
        pause: &mut dyn FnMut(u64, &Held) -> Result<(), String>,
    ) -> Result<(), String> {
        let (paced, gaps) = pace_typing(events);
        let events = &paced[..];
        let per_event: Vec<Vec<Record>> = events
            .iter()
            .map(|e| records_with(std::slice::from_ref(e), screen, layout))
            .collect::<Result<_, _>>()?;
        let mut i = 0;
        while i < events.len() {
            if let PlannedEvent::Sleep { ms } = events[i] {
                if !gaps[i] {
                    sleep(ms);
                } else if let Err(e) = pause(ms, held) {
                    let release = release_records(held, screen, layout);
                    held.clear();
                    if !release.is_empty() {
                        send(&release);
                    }
                    return Err(e);
                }
                i += 1;
                continue;
            }
            let end = (i..events.len())
                .find(|&k| matches!(events[k], PlannedEvent::Sleep { .. }))
                .unwrap_or(events.len());
            let batch: Vec<Record> = per_event[i..end].iter().flatten().cloned().collect();
            let sent = if batch.is_empty() {
                0
            } else {
                send(&batch).min(batch.len())
            };
            let mut left = sent;
            let mut dangling = Vec::new();
            for k in i..end {
                let n = per_event[k].len();
                if left >= n {
                    held.apply(&events[k]);
                    left -= n;
                } else {
                    dangling = ups_for(&per_event[k][..left]);
                    break;
                }
            }
            if sent < batch.len() {
                let mut release = dangling;
                release.extend(release_records(held, screen, layout));
                held.clear();
                if !release.is_empty() {
                    send(&release);
                }
                return Err(
                    "input: SendInput was blocked part way (UIPI or a secure desktop); held keys released"
                        .into(),
                );
            }
            i = end;
        }
        Ok(())
    }
}

// ============================================================================
// background (PostMessageW + UIA Readback Verification)
// ============================================================================

pub mod background {
    use super::*;

    pub const MAX_READBACK_CHARS: usize = 65_536;
    pub const READBACK_WAIT_MS: u64 = 1_000;
    pub const READBACK_STEP_MS: u64 = 25;
    pub const READBACK_SETTLE_MS: u64 = 300;
    pub const SETTLE_TIMEOUT_MS: u32 = 2_000;

    pub const WM_KEYDOWN: u32 = 0x0100;
    pub const WM_KEYUP: u32 = 0x0101;
    pub const WM_CHAR: u32 = 0x0102;
    pub const WM_LBUTTONDOWN: u32 = 0x0201;
    pub const WM_LBUTTONUP: u32 = 0x0202;
    pub const WM_RBUTTONDOWN: u32 = 0x0204;
    pub const WM_RBUTTONUP: u32 = 0x0205;
    pub const WM_MBUTTONDOWN: u32 = 0x0207;
    pub const WM_MBUTTONUP: u32 = 0x0208;
    pub const WM_MOUSEWHEEL: u32 = 0x020A;
    pub const WM_MOUSEHWHEEL: u32 = 0x020E;
    pub const MK_LBUTTON: usize = 0x0001;
    pub const MK_RBUTTON: usize = 0x0002;
    pub const MK_MBUTTON: usize = 0x0010;

    #[derive(Debug, Clone, PartialEq)]
    pub enum Msg {
        Mouse {
            msg: u32,
            x: f64,
            y: f64,
            wparam: usize,
        },
        Wheel {
            msg: u32,
            x: f64,
            y: f64,
            delta: i16,
        },
        Key {
            msg: u32,
            vk: u16,
        },
        Char {
            unit: u16,
        },
        Sleep {
            ms: u64,
        },
    }

    const MODIFIER_NAMES: [&str; 12] = [
        "cmd",
        "win",
        "rightcmd",
        "shift",
        "rightshift",
        "control",
        "ctrl",
        "rightcontrol",
        "option",
        "alt",
        "rightoption",
        "fn",
    ];

    fn button_msgs(b: Button) -> (u32, u32, usize) {
        match b {
            Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON),
            Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON),
            Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON),
        }
    }

    /// Translate planned events into pure background window messages.
    /// Explicitly refuses modifier shortcuts on Windows (`PostMessageW` cannot update keyboard state).
    pub fn messages(events: &[PlannedEvent]) -> Result<Vec<Msg>, String> {
        let mut out = Vec::new();
        let mut at: Option<(f64, f64)> = None;
        let mut buttons = 0usize;
        for e in events {
            match e {
                PlannedEvent::MouseMove { x, y } => at = Some((*x, *y)),
                PlannedEvent::MouseDown { button } | PlannedEvent::MouseUp { button } => {
                    let (x, y) = at.ok_or("bad_command: no point for the click")?;
                    let (down, up, mk) = button_msgs(*button);
                    let msg = if matches!(e, PlannedEvent::MouseDown { .. }) {
                        buttons |= mk;
                        down
                    } else {
                        buttons &= !mk;
                        up
                    };
                    out.push(Msg::Mouse {
                        msg,
                        x,
                        y,
                        wparam: buttons,
                    });
                }
                PlannedEvent::Scroll { dx, dy } => {
                    let (x, y) = at.ok_or("bad_command: no point for the scroll")?;
                    let (Some(up), Some(left)) = (keys::wheel_units(*dy), keys::wheel_units(*dx))
                    else {
                        return Err("scroll distance exceeds the Windows wheel range".into());
                    };
                    let right = left
                        .checked_neg()
                        .ok_or("scroll distance exceeds the Windows wheel range")?;
                    for (msg, delta) in [(WM_MOUSEWHEEL, up), (WM_MOUSEHWHEEL, right)] {
                        if delta != 0 {
                            out.push(Msg::Wheel { msg, x, y, delta });
                        }
                    }
                }
                PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                    if MODIFIER_NAMES.contains(&key.to_ascii_lowercase().as_str()) {
                        return Err(
                            "bad_command: shortcuts with modifiers need drive mode on Windows"
                                .into(),
                        );
                    }
                    let vk = match keys::virtual_key(key)? {
                        keys::Vk::Code(vk) => vk,
                        keys::Vk::NeedsLayout(c) => {
                            if matches!(e, PlannedEvent::KeyDown { .. }) {
                                out.extend(c.encode_utf16(&mut [0u16; 2]).iter().map(|&unit| {
                                    Msg::Char { unit }
                                }));
                            }
                            continue;
                        }
                    };
                    let msg = if matches!(e, PlannedEvent::KeyDown { .. }) {
                        WM_KEYDOWN
                    } else {
                        WM_KEYUP
                    };
                    out.push(Msg::Key { msg, vk });
                }
                PlannedEvent::Unicode { text } => {
                    for piece in keys::typed(text) {
                        match piece {
                            keys::Typed::Key(vk) => {
                                out.push(Msg::Key { msg: WM_KEYDOWN, vk });
                                out.push(Msg::Key { msg: WM_KEYUP, vk });
                            }
                            keys::Typed::Unit(unit) => out.push(Msg::Char { unit }),
                        }
                    }
                }
                PlannedEvent::Sleep { ms } => out.push(Msg::Sleep { ms: *ms }),
            }
        }
        Ok(out)
    }

    pub fn key_lparam(msg: u32, scan: u32, extended: bool) -> isize {
        let mut l = 1u32 | ((scan & 0xFF) << 16);
        if extended {
            l |= 1 << 24;
        }
        if msg == WM_KEYUP {
            l |= (1 << 30) | (1 << 31);
        }
        l as i32 as isize
    }

    pub fn point_lparam(x: i32, y: i32) -> isize {
        (((y as u16 as u32) << 16) | (x as u16 as u32)) as i32 as isize
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct FieldSnapshot {
        pub text: String,
        pub selection: Option<String>,
    }

    pub fn reads_back_control(control_type: i32) -> bool {
        matches!(
            control_type,
            uia::control::EDIT | uia::control::COMBO_BOX | uia::control::DOCUMENT
        )
    }

    pub fn has_unicode_text(events: &[PlannedEvent]) -> bool {
        events
            .iter()
            .any(|e| matches!(e, PlannedEvent::Unicode { text } if !text.is_empty()))
    }

    pub fn readback_target(events: &[PlannedEvent]) -> Option<String> {
        let mut expected = String::new();
        for e in events {
            match e {
                PlannedEvent::Unicode { text } => expected.push_str(text),
                PlannedEvent::Sleep { .. } => {}
                _ => return None,
            }
        }
        if expected.is_empty()
            || expected.chars().any(char::is_control)
            || expected.chars().count() > MAX_READBACK_CHARS
        {
            return None;
        }
        Some(expected)
    }

    /// Verify a UIA `ValuePattern::SetValue` write. Some Chromium/XAML controls
    /// return S_OK before applying the value; never report success until the
    /// control's own value readback reflects the write.
    pub fn verify_set_value(
        before: Option<&str>,
        expected: &str,
        read_after: &mut dyn FnMut() -> Option<String>,
        sleep: &mut dyn FnMut(u64),
    ) -> Result<(), String> {
        if expected.is_empty() {
            return Ok(());
        }
        let before = normalize_newlines(before.unwrap_or_default());
        let expected = normalize_newlines(expected);
        let mut waited = 0u64;
        while waited <= 500 {
            let Some(after) = read_after() else {
                return Err("type_not_delivered: UIA value readback unavailable".into());
            };
            let after = normalize_newlines(&after);
            if after == expected || (after != before && after.contains(&expected)) {
                return Ok(());
            }
            if waited == 500 {
                break;
            }
            let step = 20u64.min(500 - waited);
            sleep(step);
            waited += step;
        }
        Err("type_not_delivered: UIA SetValue returned success but the target value did not update".into())
    }

    pub fn normalize_newlines(s: &str) -> String {
        s.replace("\r\n", "\n").replace('\r', "\n")
    }

    pub fn is_click_batch(events: &[PlannedEvent]) -> bool {
        let [PlannedEvent::MouseMove { .. }, rest @ ..] = events else {
            return false;
        };
        let Some(PlannedEvent::MouseDown { button }) = rest.first() else {
            return false;
        };
        rest.len() % 2 == 0
            && rest.chunks(2).all(|pair| {
                matches!(
                    pair,
                    [
                        PlannedEvent::MouseDown { button: d },
                        PlannedEvent::MouseUp { button: u }
                    ] if d == button && u == button
                )
            })
    }

    fn unchanged_is_plausible(before: &FieldSnapshot, expected: &str) -> bool {
        let expected = normalize_newlines(expected);
        match before.selection.as_deref() {
            Some(sel) => normalize_newlines(sel) == expected,
            None => normalize_newlines(&before.text).contains(&expected),
        }
    }

    /// Poll target control text after background typing; returns `Err("type_not_delivered: ...")`
    /// if the UI thread answered `settle` and text still never changed (catches silent drops in Chrome/Electron).
    pub fn verify_typed(
        before: &FieldSnapshot,
        expected: &str,
        read_after: &mut dyn FnMut() -> Option<String>,
        settle: &mut dyn FnMut() -> bool,
        sleep: &mut dyn FnMut(u64),
    ) -> Result<(), String> {
        if expected.is_empty() || unchanged_is_plausible(before, expected) {
            return Ok(());
        }
        let before_text = normalize_newlines(&before.text);
        let mut changed_within = |limit: u64| -> Option<bool> {
            let mut waited = 0u64;
            loop {
                let after = read_after()?;
                if normalize_newlines(&after) != before_text {
                    return Some(true);
                }
                if waited >= limit {
                    return Some(false);
                }
                let step = READBACK_STEP_MS.min(limit - waited);
                sleep(step);
                waited += step;
            }
        };
        match changed_within(READBACK_WAIT_MS) {
            None | Some(true) => return Ok(()),
            Some(false) => {}
        }
        if !settle() {
            return Ok(());
        }
        match changed_within(READBACK_SETTLE_MS) {
            None | Some(true) => Ok(()),
            Some(false) => Err(
                "type_not_delivered: the target control's text did not change; switch to Drive mode or use #N element typing"
                    .into(),
            ),
        }
    }
}

// ============================================================================
// hooks
// ============================================================================

pub mod hooks {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Pumped {
        Message,
        Quit,
        Failed,
    }

    pub fn pumped(get_message: i32) -> Pumped {
        match get_message {
            0 => Pumped::Quit,
            -1 => Pumped::Failed,
            _ => Pumped::Message,
        }
    }

    pub fn hooks_lost(t: f64) -> [UserEvent; 2] {
        let esc = |t| UserEvent {
            kind: UserEventKind::KeyDown { escape: true },
            tag: 0,
            t,
        };
        [esc(t), esc(t + 0.01)]
    }

    pub fn counts_as_user_input(e: &UserEvent) -> bool {
        e.tag != EVENT_TAG
            && matches!(
                e.kind,
                UserEventKind::KeyDown { .. } | UserEventKind::MouseDown | UserEventKind::Scroll
            )
    }
}

// ============================================================================
// launch (Freefall `clients/windows/src/launch.rs` parity)
// ============================================================================

pub mod launch {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::winlist::{exe_matches, RawWindow};
    use crate::protocol::Mode;

    pub const FOLDER_CLASSES: [&str; 2] = ["CabinetWClass", "ExploreWClass"];
    pub const OPEN_WAIT: Duration = Duration::from_secs(12);
    pub const OPEN_POLL: Duration = Duration::from_millis(250);

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Launch {
        pub program: PathBuf,
        pub args: Vec<String>,
        pub shown: &'static str,
        pub folder: bool,
        pub also: &'static [&'static str],
    }

    pub fn launch_for(name: &str, windows_dir: &Path) -> Option<Launch> {
        let stem = name
            .trim()
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let stem = stem.strip_suffix(".exe").unwrap_or(&stem);
        let system = windows_dir.join("System32");
        let make = |program: PathBuf, args: &[&str], shown, folder| Launch {
            program,
            args: args.iter().map(|a| (*a).to_string()).collect(),
            shown,
            folder,
            also: &[],
        };
        match stem {
            "notepad" | "记事本" => Some(make(system.join("notepad.exe"), &[], "Notepad", false)),
            "calculatorapp" | "calculator" | "计算器" => Some(Launch {
                also: &["win32calc"],
                ..make(system.join("calc.exe"), &[], "Calculator", false)
            }),
            "systemsettings" | "settings" | "设置" => Some(make(
                windows_dir.join("explorer.exe"),
                &["ms-settings:"],
                "Settings",
                false,
            )),
            "explorer" | "文件资源管理器" => {
                Some(make(windows_dir.join("explorer.exe"), &[], "File Explorer", true))
            }
            _ => None,
        }
    }

    pub fn folder_owner(raws: &[RawWindow], image: &dyn Fn(u32) -> Option<String>) -> Option<u32> {
        raws.iter()
            .find(|w| {
                w.visible
                    && !w.cloaked
                    && FOLDER_CLASSES.contains(&w.class.as_str())
                    && image(w.pid).is_some_and(|p| exe_matches(&p, "explorer"))
            })
            .map(|w| w.pid)
    }

    pub fn windows_dir(system_root: Option<OsString>) -> PathBuf {
        let drive_path = |s: &str| {
            let b = s.as_bytes();
            b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
        };
        system_root
            .and_then(|s| s.into_string().ok())
            .filter(|s| drive_path(s))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn find_or_open<T: PartialEq>(
        name: &str,
        mode: Mode,
        windows_dir: &Path,
        find: &mut dyn FnMut(&str) -> Result<T, String>,
        folder: &mut dyn FnMut() -> Option<T>,
        start: &mut dyn FnMut(&Launch) -> Result<(), String>,
        wait: Duration,
        poll: Duration,
    ) -> Result<T, String> {
        let launch = match mode {
            Mode::Background | Mode::Drive => launch_for(name, windows_dir),
            _ => None,
        };
        let Some(launch) = launch else {
            return find(name);
        };
        let mut find_any = |target: &str| {
            if launch.folder {
                return folder().ok_or_else(|| "no File Explorer folder window".to_string());
            }
            let first = find(target);
            if first.is_ok() {
                return first;
            }
            launch
                .also
                .iter()
                .map(|other| find(other))
                .find(Result::is_ok)
                .unwrap_or(first)
        };
        if let Ok(found) = find_any(name) {
            return Ok(found);
        }
        start(&launch)
            .map_err(|e| format!("{} 未打开且无法自动启动: {e}", launch.shown))?;
        let deadline = Instant::now() + wait;
        let mut last: Option<T> = None;
        loop {
            std::thread::sleep(poll);
            let why = match find_any(name) {
                Ok(now) => {
                    if last.as_ref() == Some(&now) {
                        return Ok(now);
                    }
                    last = Some(now);
                    "窗口仍在初始化".to_string()
                }
                Err(e) => {
                    last = None;
                    e
                }
            };
            if Instant::now() >= deadline {
                return Err(format!(
                    "已启动 {}，但在 {} 秒内未检测到其窗口：{why}",
                    launch.shown,
                    wait.as_secs()
                ));
            }
        }
    }

    /// Start a Windows system app detached without leaking any API keys into its environment.
    pub fn start_detached(launch: &Launch, windows_dir: &Path) -> Result<(), String> {
        use std::process::{Command, Stdio};
        let mut cmd = Command::new(&launch.program);
        cmd.args(&launch.args)
            .current_dir(windows_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (key, _) in std::env::vars_os() {
            let k = key.to_string_lossy().to_ascii_uppercase();
            if k.ends_with("_API_KEY") || k.starts_with("FREEFALL_OWNER_") {
                cmd.env_remove(&key);
            }
        }
        cmd.spawn()
            .map(|_| ())
            .map_err(|e| format!("{}: {e}", launch.program.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_refuses_modifiers_and_verifies_typed_readback() {
        let ev = [
            PlannedEvent::KeyDown {
                key: "control".into(),
            },
            PlannedEvent::KeyDown { key: "l".into() },
        ];
        assert!(background::messages(&ev).unwrap_err().contains("drive mode"));

        // Silent drop caught cleanly without leaking secret text
        let snap = background::FieldSnapshot {
            text: "".into(),
            selection: Some("".into()),
        };
        let mut waited = 0u64;
        let err = background::verify_typed(
            &snap,
            "AI新闻",
            &mut || Some("".into()),
            &mut || true,
            &mut |ms| waited += ms,
        )
        .unwrap_err();
        assert!(err.starts_with("type_not_delivered:"));
        assert!(!err.contains("AI新闻"));
        assert_eq!(waited, background::READBACK_WAIT_MS + background::READBACK_SETTLE_MS);
    }

    #[test]
    fn uia_set_value_readback_rejects_silent_success_and_accepts_update() {
        let mut waited = 0u64;
        let mut unchanged = || Some("old".to_string());
        let err = background::verify_set_value(
            Some("old"),
            "new",
            &mut unchanged,
            &mut |ms| waited += ms,
        )
        .unwrap_err();
        assert!(err.starts_with("type_not_delivered:"));
        assert_eq!(waited, 500);

        let mut reads = 0;
        let mut changed = || {
            reads += 1;
            Some(if reads < 2 { "old" } else { "new" }.to_string())
        };
        background::verify_set_value(Some("old"), "new", &mut changed, &mut |_| {})
            .unwrap();
    }

    #[test]
    fn uia_plan_act_enforces_background_focus_and_legacy_default_action() {
        let mut field = uia::UiaElement {
            control_type: uia::control::EDIT,
            is_enabled: true,
            ..Default::default()
        };
        field.patterns.value = true;
        assert!(uia::plan_act(&field, &uia::AxAction::Focus, None, true)
            .unwrap_err()
            .starts_with("background_focus"));
        assert_eq!(
            uia::plan_act(&field, &uia::AxAction::Insert("abc".into()), Some("12"), true).unwrap(),
            uia::UiaAct::SetValue("12abc".into())
        );

        let mut legacy_btn = uia::UiaElement {
            control_type: uia::control::BUTTON,
            is_enabled: true,
            ..Default::default()
        };
        legacy_btn.patterns.default_action = true;
        assert_eq!(
            uia::plan_act(&legacy_btn, &uia::AxAction::Press, None, true).unwrap(),
            uia::UiaAct::DefaultAction
        );
    }

    #[test]
    fn store_app_frame_attributed_to_core_window_and_absolute_mapping_accurate() {
        let raw = winlist::RawWindow {
            hwnd: 1,
            pid: 500,
            visible: true,
            class: winlist::FRAME_HOST_CLASS.into(),
            frame_host: true,
            hosted: vec![(winlist::CORE_WINDOW_CLASS.into(), 42, 12)],
            bounds: [0, 0, 400, 300],
            ..Default::default()
        };
        assert_eq!(winlist::owner(&raw), (42, 12));
        assert_eq!(keys::absolute(0.0, 0, 1920).unwrap(), 17);
        assert_eq!(keys::absolute(1919.9, 0, 1920).unwrap(), 65519);
        assert_eq!(keys::wheel_units(-9), Some(-360));
    }

    #[test]
    fn drive_pacing_holds_clicks_staggers_chords_and_splits_scroll_notches() {
        let click = vec![
            PlannedEvent::MouseMove { x: 100.0, y: 200.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
        ];
        let (paced, _) = keys::pace_typing(&click);
        assert!(paced.iter().any(|e| matches!(e, PlannedEvent::Sleep { ms } if *ms == keys::CLICK_HOLD_MS)));

        let scroll = vec![
            PlannedEvent::MouseMove { x: 100.0, y: 200.0 },
            PlannedEvent::Scroll { dx: 0, dy: -9 },
        ];
        let (paced_scroll, _) = keys::pace_typing(&scroll);
        let wheel_count = paced_scroll
            .iter()
            .filter(|e| matches!(e, PlannedEvent::Scroll { dy: -3, .. }))
            .count();
        assert_eq!(wheel_count, 3);
    }
}
